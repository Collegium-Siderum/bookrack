// SPDX-License-Identifier: Apache-2.0

//! The reranker backends a daemon runs, one slot per backend, each held
//! by the libraries mounted on it.
//!
//! A library whose index profile declares a reranker takes a slot when
//! it mounts and gives it back when it is unmounted; a library that
//! declares none takes nothing. The table starts empty and backends come
//! and go with the libraries that use them, so the daemon never runs a
//! backend no mounted library asked for, and a backend that cannot come
//! up refuses only the library that asked.
//!
//! A slot is keyed by `(kind, backend, model)`. The supervised
//! `llama-server` serves one model at a time: a library declaring
//! another model while it runs is refused, naming the libraries that
//! hold it. An operator-run server behind [`RERANKER_URL_ENV`] is not
//! the daemon's to share out, so each library probes it on its own and
//! takes no capacity. Every library is served a stage built from its
//! own profile's model tag and window, whichever slot it shares.
//!
//! A supervised backend stops when its last holder lets go. Stopping is
//! awaited, never done in a destructor: the slot moves to a retiring
//! cell, and the next start of a supervised backend waits for that cell
//! to empty, so two servers never run at once and never remove each
//! other's pid file. A lease dropped without [`RerankSlots::release`]
//! only asks its backend to stop; the table finishes the stop on its
//! next acquire, release, or [`RerankSlots::shutdown_all`].

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use bookrack_config::{Config, RERANKER_URL_ENV, RerankerConfig};
use bookrack_core::{Explain, Problem};
use bookrack_index_profile::{RerankerKind, RerankerSpec};
use bookrack_ops::RerankStage;
use bookrack_ops::registry::MountLease;
use bookrack_rerank::ServerHealth;

use crate::rerank_supervisor::{
    DEFAULT_TOP_K_IN, DEFAULT_TOP_K_OUT, RerankSupervisor, RerankerModelState, RerankerSpawnError,
    StartFault, StateCallback, SupervisorState, rerank_stage, start_supervised,
};

/// Consecutive respawn attempts within one reranker outage after
/// which the backend counts as crash-looping. Below the threshold a
/// restart is routine self-healing; at it, the exponential backoff
/// has already failed twice and the outage deserves operator
/// attention.
// setting: reranker.crashloop_attempts
pub(crate) const RERANK_CRASHLOOP_ATTEMPTS: u32 = 3;

/// Map a supervisor state transition onto the reranker degraded
/// cause: `Some(true)` enters, `Some(false)` exits, `None` leaves the
/// cause untouched. Only `Ready` clears — `Starting` oscillates with
/// `Restarting` inside one outage and must not end the condition.
fn rerank_degraded_transition(state: &SupervisorState) -> Option<bool> {
    match state {
        SupervisorState::Ready => Some(false),
        SupervisorState::Restarting { attempt, .. } if *attempt >= RERANK_CRASHLOOP_ATTEMPTS => {
            Some(true)
        }
        _ => None,
    }
}

/// Told whether a supervised backend is crash-looping: `true` when one
/// enters the condition, `false` when it leaves it or the backend that
/// was in it has stopped.
pub type CrashloopCallback = Arc<dyn Fn(bool) + Send + Sync>;

/// A library's reranker stage as its effective index profile declares
/// it: always a stage that wants a backend.
#[derive(Debug, Clone)]
pub struct Declaration {
    /// The profile that declares the stage.
    pub profile: String,
    /// The `[reranker]` section, never of kind `none`.
    pub spec: RerankerSpec,
}

/// The reranker stage `cfg`'s effective index profile declares, `None`
/// when the library references no profile or its profile declares no
/// stage. Fails when the profile does not resolve.
pub fn declaration(cfg: &Config) -> eyre::Result<Option<Declaration>> {
    Ok(crate::profile::effective_index_profile(cfg)?
        .filter(|effective| effective.profile.reranker.kind != RerankerKind::None)
        .map(|effective| Declaration {
            profile: effective.profile.name,
            spec: effective.profile.reranker,
        }))
}

/// Which process serves a slot.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Backend {
    /// A `llama-server` this daemon runs.
    Supervised,
    /// The operator's server at this URL.
    External(String),
}

/// What a slot is for. Two libraries share a slot exactly when their
/// keys are equal; their windows may differ.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SlotKey {
    kind: RerankerKind,
    backend: Backend,
    model: String,
}

/// A supervised server in service, with the switch its state observer
/// reads: once the slot starts retiring the observer reports nothing,
/// so a restart callback still in flight cannot raise the crash-loop
/// cause after it was cleared.
struct Running {
    supervisor: Arc<RerankSupervisor>,
    live: Arc<AtomicBool>,
}

struct Slot {
    key: SlotKey,
    /// `None` for an operator-run server.
    running: Option<Running>,
    /// The libraries holding a lease on the slot, one entry per lease.
    holders: Vec<String>,
}

#[derive(Default)]
struct Table {
    slots: Vec<Slot>,
    /// Supervised servers asked to stop whose stop nobody has awaited
    /// to the end yet.
    retiring: Vec<Arc<RerankSupervisor>>,
}

/// What the table and every lease on it share.
struct Shared {
    table: Mutex<Table>,
    on_crashloop: Option<CrashloopCallback>,
}

type StartFuture = Pin<Box<dyn Future<Output = Result<RerankSupervisor, StartFault>> + Send>>;

/// Starts a supervised server for a model tag, reporting its state
/// transitions to the observer it is handed.
type Starter = Arc<dyn Fn(String, StateCallback) -> StartFuture + Send + Sync>;

/// The daemon's reranker backends; see the module documentation.
pub struct RerankSlots {
    shared: Arc<Shared>,
    /// Serializes acquires, so two mounts never both start a backend.
    gate: tokio::sync::Mutex<()>,
    /// The operator-run server, when one is named.
    url: Option<String>,
    starter: Starter,
}

/// A library's hold on a slot. Give it back with
/// [`RerankSlots::release`]; dropping it instead only asks a supervised
/// backend to stop, without waiting, and is safe with no runtime.
pub struct SlotLease {
    shared: Arc<Shared>,
    key: SlotKey,
    library: String,
    released: bool,
}

impl SlotLease {
    /// The lease as the library registry carries it.
    pub fn into_mount_lease(self) -> MountLease {
        Box::new(self)
    }
}

impl Drop for SlotLease {
    fn drop(&mut self) {
        if !self.released {
            retire_holder(&self.shared, &self.key, &self.library);
        }
    }
}

/// A slot a library now holds, and the stage it is served with.
pub struct Acquired {
    /// The stage built from the library's own profile.
    pub stage: RerankStage,
    /// The library's hold on the slot.
    pub lease: SlotLease,
}

/// One backend in the table, as `doctor` reports it.
#[derive(Debug, Clone)]
pub struct BackendView {
    /// The model tag the backend serves.
    pub model: String,
    /// The operator's server, `None` for a supervised one.
    pub url: Option<String>,
    /// The supervised server's state and restart count.
    pub supervised: Option<(SupervisorState, u32)>,
    /// The libraries holding it.
    pub holders: Vec<String>,
}

/// Why a library could not take a reranker backend.
enum Fault {
    NoModelNamed,
    Start(StartFault),
    SlotTaken { model: String, holders: Vec<String> },
    External { url: String, health: String },
    Client(String),
}

impl RerankSlots {
    /// An empty table that starts supervised servers from the pinned
    /// artifacts, under `reranker`'s context and thread settings, with
    /// their pid file in `runtime_dir`; or, when `reranker` names an
    /// operator-run server, never starts one.
    pub fn new(
        reranker: &RerankerConfig,
        runtime_dir: PathBuf,
        on_crashloop: Option<CrashloopCallback>,
    ) -> Arc<RerankSlots> {
        let settings = reranker.clone();
        let starter: Starter = Arc::new(move |model: String, on_state: StateCallback| {
            let settings = settings.clone();
            let runtime_dir = runtime_dir.clone();
            Box::pin(
                async move { start_supervised(&model, &settings, &runtime_dir, on_state).await },
            )
        });
        Self::with_starter(reranker.url.clone(), on_crashloop, starter)
    }

    fn with_starter(
        url: Option<String>,
        on_crashloop: Option<CrashloopCallback>,
        starter: Starter,
    ) -> Arc<RerankSlots> {
        Arc::new(RerankSlots {
            shared: Arc::new(Shared {
                table: Mutex::new(Table::default()),
                on_crashloop,
            }),
            gate: tokio::sync::Mutex::new(()),
            url,
            starter,
        })
    }

    /// The slot `library` needs, by its configuration: `None` when it
    /// declares no reranker. A profile that does not resolve takes no
    /// slot either; opening the library resolves it again and refuses
    /// with its own wording.
    pub async fn acquire_for(
        &self,
        library: &str,
        cfg: &Config,
    ) -> Result<Option<Acquired>, Problem> {
        let Ok(Some(declaration)) = declaration(cfg) else {
            return Ok(None);
        };
        self.acquire(library, &declaration).await.map(Some)
    }

    /// Take a slot for `library`, starting its backend when no slot
    /// serves the model yet. The refusal is the reason the library is
    /// not mounted.
    pub async fn acquire(
        &self,
        library: &str,
        declaration: &Declaration,
    ) -> Result<Acquired, Problem> {
        let refuse = |fault: Fault| fault_problem(library, declaration, fault);
        let spec = &declaration.spec;
        let model = spec
            .model
            .clone()
            .ok_or_else(|| refuse(Fault::NoModelNamed))?;
        let top_k_in = spec.top_k_in.map_or(DEFAULT_TOP_K_IN, |k| k as usize);
        let top_k_out = spec.top_k_out.map_or(DEFAULT_TOP_K_OUT, |k| k as usize);

        if let Some(url) = &self.url {
            match bookrack_rerank::probe_health(url).await {
                ServerHealth::Ready => {}
                not_ready => {
                    return Err(refuse(Fault::External {
                        url: url.clone(),
                        health: match not_ready {
                            ServerHealth::Starting => "it is still loading its model".to_string(),
                            ServerHealth::Unreachable(detail) => detail,
                            ServerHealth::Ready => unreachable!("matched above"),
                        },
                    }));
                }
            }
            let stage = rerank_stage(url, &model, top_k_in, top_k_out)
                .map_err(|e| refuse(Fault::Client(format!("{e:#}"))))?;
            let key = SlotKey {
                kind: spec.kind,
                backend: Backend::External(url.clone()),
                model,
            };
            self.hold_external(&key, library);
            return Ok(Acquired {
                stage,
                lease: self.lease(key, library),
            });
        }

        let key = SlotKey {
            kind: spec.kind,
            backend: Backend::Supervised,
            model: model.clone(),
        };
        let _gate = self.gate.lock().await;
        // A server still stopping is gone before another may start.
        self.settle_retiring().await;
        {
            let mut table = self.lock();
            if let Some(slot) = table.slots.iter_mut().find(|slot| slot.key == key) {
                let base_url = slot
                    .running
                    .as_ref()
                    .map(|running| running.supervisor.base_url().to_string())
                    .unwrap_or_default();
                let stage = rerank_stage(&base_url, &model, top_k_in, top_k_out)
                    .map_err(|e| refuse(Fault::Client(format!("{e:#}"))))?;
                slot.holders.push(library.to_string());
                return Ok(Acquired {
                    stage,
                    lease: self.lease(key, library),
                });
            }
            if let Some(taken) = table.slots.iter().find(|slot| slot.running.is_some()) {
                return Err(refuse(Fault::SlotTaken {
                    model: taken.key.model.clone(),
                    holders: taken.holders.clone(),
                }));
            }
        }

        let live = Arc::new(AtomicBool::new(true));
        let observer = crashloop_observer(Arc::clone(&live), self.shared.on_crashloop.clone());
        let supervisor = (self.starter)(model.clone(), observer)
            .await
            .map_err(|fault| refuse(Fault::Start(fault)))?;
        let stage = match rerank_stage(supervisor.base_url(), &model, top_k_in, top_k_out) {
            Ok(stage) => stage,
            Err(e) => {
                live.store(false, Ordering::SeqCst);
                supervisor.shutdown().await;
                return Err(refuse(Fault::Client(format!("{e:#}"))));
            }
        };
        self.lock().slots.push(Slot {
            key: key.clone(),
            running: Some(Running {
                supervisor: Arc::new(supervisor),
                live,
            }),
            holders: vec![library.to_string()],
        });
        Ok(Acquired {
            stage,
            lease: self.lease(key, library),
        })
    }

    /// Give a lease back. The last lease on a supervised backend stops
    /// it, and this returns once it has stopped and the crash-loop cause
    /// it may have raised is cleared.
    pub async fn release(&self, mut lease: SlotLease) {
        lease.released = true;
        retire_holder(&self.shared, &lease.key, &lease.library);
        self.settle_retiring().await;
    }

    /// [`Self::release`] for the lease the library registry handed
    /// back. A lease this table did not issue is dropped.
    pub async fn release_mount_lease(&self, lease: MountLease) {
        if let Ok(lease) = lease.downcast::<SlotLease>() {
            self.release(*lease).await;
        }
    }

    /// Stop every backend and wait until each has stopped. A lease
    /// dropped afterwards finds its slot gone and does nothing.
    pub async fn shutdown_all(&self) {
        let _gate = self.gate.lock().await;
        {
            let mut table = self.lock();
            let slots = std::mem::take(&mut table.slots);
            for slot in slots {
                if let Some(running) = slot.running {
                    retire(&mut table, running);
                }
            }
        }
        self.settle_retiring().await;
    }

    /// Every backend in the table, in the order they came up.
    pub async fn backends(&self) -> Vec<BackendView> {
        let entries: Vec<(SlotKey, Option<Arc<RerankSupervisor>>, Vec<String>)> = self
            .lock()
            .slots
            .iter()
            .map(|slot| {
                (
                    slot.key.clone(),
                    slot.running
                        .as_ref()
                        .map(|running| Arc::clone(&running.supervisor)),
                    slot.holders.clone(),
                )
            })
            .collect();
        let mut views = Vec::with_capacity(entries.len());
        for (key, supervisor, holders) in entries {
            let supervised = match supervisor {
                Some(supervisor) => Some((supervisor.state().await, supervisor.restarts())),
                None => None,
            };
            views.push(BackendView {
                model: key.model,
                url: match key.backend {
                    Backend::External(url) => Some(url),
                    Backend::Supervised => None,
                },
                supervised,
                holders,
            });
        }
        views
    }

    /// The supervised backend serving `model`, when one runs.
    pub async fn supervised(&self, model: &str) -> Option<BackendView> {
        self.backends()
            .await
            .into_iter()
            .find(|view| view.url.is_none() && view.model == model)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Table> {
        // A poisoned table is a panic on another task mid-update;
        // what it holds is still the best account of what runs.
        self.shared
            .table
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn lease(&self, key: SlotKey, library: &str) -> SlotLease {
        SlotLease {
            shared: Arc::clone(&self.shared),
            key,
            library: library.to_string(),
            released: false,
        }
    }

    fn hold_external(&self, key: &SlotKey, library: &str) {
        let mut table = self.lock();
        match table.slots.iter_mut().find(|slot| &slot.key == key) {
            Some(slot) => slot.holders.push(library.to_string()),
            None => table.slots.push(Slot {
                key: key.clone(),
                running: None,
                holders: vec![library.to_string()],
            }),
        }
    }

    /// Wait for every retiring server to stop, then forget it. Once no
    /// supervised server is left, the crash-loop cause is cleared: the
    /// server that raised it is gone.
    async fn settle_retiring(&self) {
        let retiring: Vec<Arc<RerankSupervisor>> = self.lock().retiring.clone();
        if retiring.is_empty() {
            return;
        }
        for supervisor in &retiring {
            supervisor.shutdown().await;
        }
        let cleared = {
            let mut table = self.lock();
            table
                .retiring
                .retain(|held| !retiring.iter().any(|done| Arc::ptr_eq(held, done)));
            table.retiring.is_empty() && !table.slots.iter().any(|slot| slot.running.is_some())
        };
        if cleared && let Some(on_crashloop) = &self.shared.on_crashloop {
            on_crashloop(false);
        }
    }
}

/// Take `library`'s hold off the slot `key`; the last hold on a
/// supervised slot moves its server to the retiring cell and asks it to
/// stop. Synchronous, so a lease's destructor can run it anywhere.
fn retire_holder(shared: &Shared, key: &SlotKey, library: &str) {
    let mut table = match shared.table.lock() {
        Ok(table) => table,
        Err(poisoned) => poisoned.into_inner(),
    };
    let Some(index) = table.slots.iter().position(|slot| &slot.key == key) else {
        return;
    };
    let slot = &mut table.slots[index];
    if let Some(position) = slot.holders.iter().position(|holder| holder == library) {
        slot.holders.remove(position);
    }
    if !slot.holders.is_empty() {
        return;
    }
    let slot = table.slots.remove(index);
    if let Some(running) = slot.running {
        retire(&mut table, running);
    }
}

/// Silence a server's observer, ask it to stop, and keep it until the
/// stop is awaited.
fn retire(table: &mut Table, running: Running) {
    running.live.store(false, Ordering::SeqCst);
    running.supervisor.request_stop();
    table.retiring.push(running.supervisor);
}

/// The state observer a supervised server is started with: crash-loop
/// transitions while `live`, nothing after.
fn crashloop_observer(
    live: Arc<AtomicBool>,
    on_crashloop: Option<CrashloopCallback>,
) -> StateCallback {
    Arc::new(move |state: &SupervisorState| {
        if !live.load(Ordering::SeqCst) {
            return;
        }
        if let (Some(on_crashloop), Some(active)) =
            (&on_crashloop, rerank_degraded_transition(state))
        {
            on_crashloop(active);
        }
    })
}

/// The reason `library` is not mounted. A fault the operator has to
/// act on is `cannot`; one that may clear on its own is `could not`
/// and retryable.
fn fault_problem(library: &str, declaration: &Declaration, fault: Fault) -> Problem {
    let profile = &declaration.profile;
    let stage = match declaration.spec.model.as_deref() {
        Some(model) => format!("Profile {profile:?} declares a cross-encoder stage on {model:?}"),
        None => format!("Profile {profile:?} declares a cross-encoder stage"),
    };
    let doctor = "Run `bookrack doctor` to see the reranker backend.";
    let (lasting, reason, hint): (bool, String, String) = match fault {
        Fault::NoModelNamed => (
            true,
            "it names no model".to_string(),
            "Name the model in the profile's `[reranker]` section; `bookrack index-profile \
             current` shows the profile the library resolves to."
                .to_string(),
        ),
        Fault::Start(StartFault::Model(state)) => (
            true,
            match &state {
                RerankerModelState::Unpinned { .. } => "the model has no pinned download",
                RerankerModelState::NotInstalled { .. } | RerankerModelState::Found(_) => {
                    "the model is not installed"
                }
            }
            .to_string(),
            state.explain().data.hint.unwrap_or_default(),
        ),
        Fault::Start(StartFault::NoServer) => (
            true,
            "no llama-server binary is installed".to_string(),
            "Run `bookrack setup reranker`.".to_string(),
        ),
        Fault::Start(StartFault::Spawn(err @ RerankerSpawnError::SpawnFailed { .. })) => (
            true,
            format!("llama-server could not be started: {err}"),
            "Run `bookrack setup reranker` to put the pinned build back.".to_string(),
        ),
        Fault::Start(StartFault::Spawn(err)) => (false, err.to_string(), doctor.to_string()),
        Fault::SlotTaken { model, holders } => {
            let named = holders
                .iter()
                .map(|holder| format!("{holder:?}"))
                .collect::<Vec<_>>()
                .join(", ");
            let first = holders.first().map(String::as_str).unwrap_or("<name>");
            (
                true,
                format!(
                    "the supervised reranker backend serves {model:?} for {named}, and it \
                     serves one model at a time"
                ),
                format!(
                    "Unmount the library holding it with `bookrack libraries unmount {first}`, \
                     or point the libraries at one reranker model."
                ),
            )
        }
        Fault::External { url, health } => (
            false,
            format!("the rerank server at {url} is not ready: {health}"),
            format!(
                "Check the server behind {RERANKER_URL_ENV}; `bookrack doctor` reports what it \
                 answers."
            ),
        ),
        Fault::Client(err) => (
            false,
            format!("the rerank client could not be built: {err}"),
            doctor.to_string(),
        ),
    };
    let summary = if lasting {
        format!("cannot mount library {library:?}")
    } else {
        format!("could not mount library {library:?}")
    };
    Problem::new(summary)
        .detail(format!("{stage}; {reason}."))
        .hint(hint)
        .retryable(!lasting)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::time::Duration;

    use crate::rerank_supervisor::tests::{dead_port, health_stub, script, test_config};
    use crate::rerank_supervisor::{LLAMA_SERVER_PID_FILENAME, process_is_alive};

    /// A fake server that runs until it is told to stop. Each fake
    /// leaves `<script>.up` once its signal handling is in place: the
    /// `/health` stub answers from the start, so a supervisor's
    /// readiness alone does not say the shell has got that far.
    const OBEYS_TERM: &str = "#!/bin/sh\n: > \"$0.up\"\nexec sleep 60\n";
    /// A fake server that ignores TERM and is killed after the grace.
    const IGNORES_TERM: &str = "#!/bin/sh\ntrap '' TERM\n: > \"$0.up\"\nexec sleep 60\n";

    /// What the fake starter saw.
    #[derive(Default)]
    struct Seen {
        /// The models started, in order.
        starts: Vec<String>,
        /// The observer each start was handed.
        observers: Vec<StateCallback>,
        /// Whether each pid in `watched` was alive when a start began.
        alive_at_start: Vec<bool>,
    }

    struct Harness {
        dir: tempfile::TempDir,
        seen: Arc<Mutex<Seen>>,
        /// What the table reported, with whether the watched pid was
        /// alive at that moment.
        crashloop: Arc<Mutex<Vec<(bool, bool)>>>,
        /// A pid to report on, when set.
        watched: Arc<std::sync::atomic::AtomicU32>,
    }

    impl Harness {
        fn new() -> Harness {
            Harness {
                dir: tempfile::tempdir().expect("tempdir"),
                seen: Arc::default(),
                crashloop: Arc::default(),
                watched: Arc::default(),
            }
        }

        /// A table whose supervised servers are fake ones running
        /// `body`, each in its own directory under the harness's.
        fn slots(&self, body: &'static str) -> Arc<RerankSlots> {
            let root = self.dir.path().to_path_buf();
            let seen = Arc::clone(&self.seen);
            let watched = Arc::clone(&self.watched);
            let starter: Starter = Arc::new(move |model: String, observer: StateCallback| {
                let dir = root.join(model.replace(['/', ':'], "-"));
                let seen = Arc::clone(&seen);
                let watched = Arc::clone(&watched);
                Box::pin(async move {
                    {
                        let mut seen = seen.lock().expect("seen");
                        let pid = watched.load(Ordering::SeqCst);
                        if pid != 0 {
                            seen.alive_at_start.push(process_is_alive(pid));
                        }
                        seen.starts.push(model);
                        seen.observers.push(Arc::clone(&observer));
                    }
                    std::fs::create_dir_all(&dir).expect("server directory");
                    let bin = script(&dir, "fake-server", body);
                    let port = health_stub().await;
                    let supervisor =
                        RerankSupervisor::start(test_config(bin, port, &dir), Some(observer))
                            .await
                            .map_err(StartFault::Spawn)?;
                    let up = dir.join("fake-server.up");
                    let deadline = std::time::Instant::now() + Duration::from_secs(5);
                    while !up.exists() {
                        assert!(
                            std::time::Instant::now() < deadline,
                            "the fake server never got past its signal setup"
                        );
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    Ok(supervisor)
                })
            });
            let crashloop = Arc::clone(&self.crashloop);
            let watched = Arc::clone(&self.watched);
            let on_crashloop: CrashloopCallback = Arc::new(move |active| {
                let pid = watched.load(Ordering::SeqCst);
                let alive = pid != 0 && process_is_alive(pid);
                crashloop.lock().expect("crashloop").push((active, alive));
            });
            RerankSlots::with_starter(None, Some(on_crashloop), starter)
        }

        /// The pid the fake server for `model` recorded.
        fn pid_of(&self, model: &str) -> u32 {
            let path = self
                .dir
                .path()
                .join(model.replace(['/', ':'], "-"))
                .join(LLAMA_SERVER_PID_FILENAME);
            std::fs::read_to_string(&path)
                .expect("the fake server recorded its pid")
                .lines()
                .next()
                .and_then(|line| line.trim().parse().ok())
                .expect("a pid")
        }

        fn starts(&self) -> Vec<String> {
            self.seen.lock().expect("seen").starts.clone()
        }

        fn observer(&self, index: usize) -> StateCallback {
            Arc::clone(&self.seen.lock().expect("seen").observers[index])
        }

        fn crashloop(&self) -> Vec<(bool, bool)> {
            self.crashloop.lock().expect("crashloop").clone()
        }
    }

    fn declaring(model: &str, top_k_out: u32) -> Declaration {
        Declaration {
            profile: "p".to_string(),
            spec: RerankerSpec {
                kind: RerankerKind::CrossEncoder,
                backend: Some("llama-server".to_string()),
                model: Some(model.to_string()),
                top_k_in: Some(50),
                top_k_out: Some(top_k_out),
            },
        }
    }

    fn crashlooping() -> SupervisorState {
        SupervisorState::Restarting {
            attempt: RERANK_CRASHLOOP_ATTEMPTS,
            next_delay: Duration::from_millis(1),
        }
    }

    async fn acquire(slots: &RerankSlots, library: &str, model: &str) -> Acquired {
        slots
            .acquire(library, &declaring(model, 10))
            .await
            .unwrap_or_else(|problem| panic!("{library} takes a slot for {model}: {problem:?}"))
    }

    #[tokio::test]
    async fn a_second_library_on_the_same_model_shares_the_backend_under_its_own_window() {
        let harness = Harness::new();
        let slots = harness.slots(OBEYS_TERM);

        let alpha = acquire(&slots, "alpha", "m-a").await;
        let beta = slots
            .acquire("beta", &declaring("m-a", 3))
            .await
            .expect("beta shares the backend");

        assert_eq!(harness.starts(), ["m-a"], "one server for one model");
        assert_eq!(alpha.stage.top_k_out, 10);
        assert_eq!(beta.stage.top_k_out, 3);
        let backends = slots.backends().await;
        assert_eq!(backends.len(), 1);
        assert_eq!(backends[0].holders, ["alpha", "beta"]);
        slots.shutdown_all().await;
    }

    #[tokio::test]
    async fn unmounting_the_slot_holder_frees_it_for_another_model() {
        let harness = Harness::new();
        let slots = harness.slots(OBEYS_TERM);

        let alpha = acquire(&slots, "alpha", "m-a").await;
        let refused = slots
            .acquire("beta", &declaring("m-b", 10))
            .await
            .map(|_| ())
            .expect_err("the supervised slot serves one model");
        assert_eq!(refused.summary, "cannot mount library \"beta\"");
        assert!(!refused.data.retryable, "{refused:?}");
        let detail = refused.data.detail.as_deref().unwrap_or_default();
        assert!(
            detail.contains("\"m-a\"") && detail.contains("\"alpha\""),
            "{refused:?}"
        );
        assert!(
            refused
                .data
                .hint
                .as_deref()
                .is_some_and(|hint| hint.contains("bookrack libraries unmount alpha")),
            "{refused:?}"
        );

        slots.release(alpha.lease).await;
        let _beta = acquire(&slots, "beta", "m-b").await;
        assert_eq!(harness.starts(), ["m-a", "m-b"]);
        slots.shutdown_all().await;
    }

    #[tokio::test]
    async fn releasing_the_last_lease_clears_the_crashloop_cause() {
        let harness = Harness::new();
        let slots = harness.slots(IGNORES_TERM);
        let alpha = acquire(&slots, "alpha", "m-a").await;
        let gamma = acquire(&slots, "gamma", "m-a").await;
        harness
            .watched
            .store(harness.pid_of("m-a"), Ordering::SeqCst);
        // The start reported its first `Ready`; only what follows counts.
        harness.crashloop.lock().expect("crashloop").clear();

        harness.observer(0)(&crashlooping());
        assert_eq!(harness.crashloop(), [(true, true)]);

        slots.release(gamma.lease).await;
        assert_eq!(
            harness.crashloop(),
            [(true, true)],
            "a backend another library still holds keeps its cause"
        );

        slots.release(alpha.lease).await;
        assert_eq!(
            harness.crashloop(),
            [(true, true), (false, false)],
            "the cause is cleared once, after the server has stopped"
        );
    }

    #[tokio::test]
    async fn a_restart_callback_after_release_does_not_raise_the_cause_again() {
        let harness = Harness::new();
        let slots = harness.slots(OBEYS_TERM);
        let alpha = acquire(&slots, "alpha", "m-a").await;

        slots.release(alpha.lease).await;
        let cleared = harness.crashloop();
        harness.observer(0)(&crashlooping());

        assert_eq!(
            harness.crashloop(),
            cleared,
            "a callback from a retired server raised the cause again"
        );
    }

    #[tokio::test]
    async fn a_new_supervised_backend_waits_for_the_retiring_one() {
        let harness = Harness::new();
        let slots = harness.slots(IGNORES_TERM);
        let alpha = acquire(&slots, "alpha", "m-a").await;
        harness
            .watched
            .store(harness.pid_of("m-a"), Ordering::SeqCst);

        // Dropped, not released: the server is only asked to stop, and
        // it ignores TERM for the grace before it is killed.
        drop(alpha);
        let _beta = acquire(&slots, "beta", "m-b").await;

        assert_eq!(
            harness.seen.lock().expect("seen").alive_at_start,
            [false],
            "the server for m-b started while the one for m-a was still running"
        );
        slots.shutdown_all().await;
    }

    #[tokio::test]
    async fn a_released_slot_takes_no_wait_from_the_next_acquire() {
        let harness = Harness::new();
        let slots = harness.slots(OBEYS_TERM);
        let alpha = acquire(&slots, "alpha", "m-a").await;
        slots.release(alpha.lease).await;

        assert!(slots.backends().await.is_empty(), "the slot is gone");
        let started = std::time::Instant::now();
        let _again = acquire(&slots, "alpha", "m-b").await;
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the next acquire waited on a slot already released"
        );
        slots.shutdown_all().await;
    }

    #[test]
    fn dropping_the_registry_without_a_runtime_does_not_panic() {
        use bookrack_embed::OllamaEmbedClient;
        use bookrack_ops::Ops;
        use bookrack_ops::registry::{LibraryHandle, LibraryRegistry, Mounted};

        let harness = Harness::new();
        let root = tempfile::tempdir().expect("tempdir");
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let (registry, slots) = runtime.block_on(async {
            let slots = harness.slots(OBEYS_TERM);
            let acquired = acquire(&slots, "alpha", "m-a").await;
            let dir = root.path();
            let ops = Ops::<OllamaEmbedClient>::catalog_only(
                dir.join("corpus.db"),
                dir.join("catalog.db"),
                &dir.join("lancedb"),
                dir.join("books"),
                dir.join("backup"),
            );
            let handle = LibraryHandle::new("alpha", Arc::new(Config::new(dir.to_path_buf())), ops);
            let registry = LibraryRegistry::from_mounts_with_sink(
                [Mounted {
                    handle,
                    lease: Some(acquired.lease.into_mount_lease()),
                }],
                None,
                Arc::new(bookrack_ops::write_session::NoopChangeSink),
                None,
            )
            .expect("one library");
            (registry, slots)
        });
        drop(runtime);

        drop(registry);
        assert!(
            slots.lock().slots.is_empty(),
            "the dropped lease let go of its slot"
        );
    }

    #[tokio::test]
    async fn an_operator_run_server_is_probed_for_each_library_and_takes_no_capacity() {
        let port = health_stub().await;
        let url = format!("http://127.0.0.1:{port}");
        let harness = Harness::new();
        let starter_slots = harness.slots(OBEYS_TERM);
        let slots =
            RerankSlots::with_starter(Some(url.clone()), None, Arc::clone(&starter_slots.starter));

        let alpha = acquire(&slots, "alpha", "m-a").await;
        let beta = acquire(&slots, "beta", "m-b").await;

        assert!(harness.starts().is_empty(), "nothing is spawned");
        assert_eq!((alpha.stage.top_k_out, beta.stage.top_k_out), (10, 10));
        let backends = slots.backends().await;
        assert_eq!(backends.len(), 2, "{backends:?}");
        for (view, model) in backends.iter().zip(["m-a", "m-b"]) {
            assert_eq!(view.model, model);
            assert_eq!(view.url.as_deref(), Some(url.as_str()));
            assert!(view.supervised.is_none());
        }
        assert!(
            !harness.dir.path().join(LLAMA_SERVER_PID_FILENAME).exists(),
            "an operator-run server takes no pid file"
        );
    }

    #[tokio::test]
    async fn an_operator_run_server_that_does_not_answer_refuses_with_a_retry() {
        let dead = dead_port();
        let slots = RerankSlots::with_starter(
            Some(format!("http://127.0.0.1:{}", dead.port())),
            None,
            Harness::new().slots(OBEYS_TERM).starter.clone(),
        );

        let refused = slots
            .acquire("alpha", &declaring("m-a", 10))
            .await
            .map(|_| ())
            .expect_err("a server that does not answer refuses the mount");

        assert_eq!(refused.summary, "could not mount library \"alpha\"");
        assert!(refused.data.retryable, "{refused:?}");
        assert!(
            refused
                .data
                .hint
                .as_deref()
                .is_some_and(|hint| hint.contains(RERANKER_URL_ENV)),
            "{refused:?}"
        );
        assert!(slots.backends().await.is_empty(), "a refusal holds nothing");
    }

    #[tokio::test]
    async fn a_declaration_without_a_model_is_refused_before_anything_starts() {
        let harness = Harness::new();
        let slots = harness.slots(OBEYS_TERM);
        let mut declaration = declaring("m-a", 10);
        declaration.spec.model = None;

        let refused = slots
            .acquire("alpha", &declaration)
            .await
            .map(|_| ())
            .expect_err("no model, no backend");

        assert_eq!(refused.summary, "cannot mount library \"alpha\"");
        assert!(harness.starts().is_empty());
    }

    #[test]
    fn rerank_degraded_transition_enters_at_threshold_and_exits_on_ready() {
        let restarting = |attempt| SupervisorState::Restarting {
            attempt,
            next_delay: Duration::from_secs(1),
        };
        let table: [(SupervisorState, Option<bool>); 6] = [
            (SupervisorState::Ready, Some(false)),
            (SupervisorState::Starting, None),
            (restarting(1), None),
            (restarting(RERANK_CRASHLOOP_ATTEMPTS - 1), None),
            (restarting(RERANK_CRASHLOOP_ATTEMPTS), Some(true)),
            (restarting(RERANK_CRASHLOOP_ATTEMPTS + 5), Some(true)),
        ];
        for (state, expected) in table {
            assert_eq!(
                rerank_degraded_transition(&state),
                expected,
                "state: {state:?}"
            );
        }
    }
}
