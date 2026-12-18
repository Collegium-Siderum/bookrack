// SPDX-License-Identifier: Apache-2.0

//! Daemon-side process runtime behind `bookrack run`, and the
//! in-process hosts the tests build.
//!
//! [`DaemonRuntime::start`] brings the daemon up in two layers. The
//! process layer is the daemon's own, and any of it failing refuses the
//! start: the runtime directory, the session [`TtyLock`], the log, the
//! control socket, the MCP listener, the queue document, and the
//! library registry. The mount layer then decides which registered
//! libraries this start mounts and mounts each on its own: its root
//! lock ([`RootLock`]), its embed backend, its reranker slot, its warm
//! handle ([`build_library_handle`]: embedding clients, catalog
//! preflight, query [`Library`] opens, the [`Ops`] wrap). A library
//! that fails a step is recorded beside the [`LibraryRegistry`] with
//! its reason, and the daemon comes up with the rest, or with none.
//! Last come the queue rows the mount set leaves unrunnable, the
//! platform signal aggregator, and — in the `bookrack run` profile —
//! the queue worker.
//!
//! Callers spawn the MCP listener and a foreground task of their own
//! and hand both [`tokio::task::JoinHandle`]s to
//! [`DaemonRuntime::run_until_shutdown`], which waits on the shared
//! `broadcast::Sender<()>` and then drains them with the control
//! accept loop and the queue worker the runtime holds.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};

use bookrack_catalog::Catalog;
use bookrack_config::{
    Config, ConfigNotice, ConsoleDefault, DaemonConfig, DaemonFlags, EmbedConfig, EnvSnapshot,
    LibraryConfig, LibraryEntry, LibrarySelection,
};
use bookrack_core::DaemonIdentity;
use bookrack_core::queue::QueueState;
use bookrack_embed::OllamaEmbedClient;
use bookrack_obs::WorkerGuard;
use bookrack_obs::stream::LogStreamHandle;
use bookrack_ops::audit_overlay::{load_audit_profile, load_table};
use bookrack_ops::pipeline::book::IngestParams;
use bookrack_ops::pipeline::paper::GleanParams;
use bookrack_ops::reads::info::LibraryInfoContext;
use bookrack_ops::registry::{JobTemplates, LibraryHandle, LibraryRegistry, MountGuard, Mounted};
use bookrack_ops::{KindStores, Ops};
use bookrack_query::Library;
use bookrack_session::{
    RootLock, TtyLock, is_root_lock_conflict, resolve_runtime_dir, root_lock_path, tty_lock_name,
};
use eyre::{Context, Result};
use tokio::sync::broadcast;
use tokio::task::JoinHandle;

use crate::control::events::{
    DEFAULT_EVENT_CHANNEL_CAPACITY, DaemonState, DaemonStateFlag, DegradedCause, Event,
    EventStreamHandle, Stage,
};
use crate::control::methods::MethodContext;
use crate::control::methods::host_session::DaemonChangeSink;
use crate::control::progress::{
    EMBED_PROGRESS_INTERVAL, EventProgressSink, ProgressSink, embed_batch_reporter,
};
use crate::control::socket::{
    ControlSocketGuard, ControlSocketPath, bind as bind_control_socket, run_accept_loop,
};
use crate::queue;
use crate::unmounted::{self, Repair, Skips, StartRefusal};
use bookrack_ops::state_error::CmdStateError;

/// Caller-facing bring-up options. Public fields keep construction
/// declarative; helper constructors capture the two stable entry-point
/// profiles.
pub struct RuntimeOpts {
    /// The library the start is named with: `--library x` mounts `x`
    /// alone, and none mounts every registry entry whose
    /// `mount_at_start` is on.
    pub selection: LibrarySelection,
    /// Override the runtime directory. Falls back to `BOOKRACK_RUNTIME_DIR`
    /// or the platform default.
    pub runtime_dir: Option<PathBuf>,
    /// The process-level configuration, resolved by the host before the
    /// daemon starts: backends, pacing, the MCP listener (absent when
    /// the daemon serves none), log directives, the state directory.
    /// The daemon reads no environment for these itself.
    pub daemon_config: DaemonConfig,
    /// Spawn the persistent ingest queue worker. `false` leaves the
    /// queue state inert, exposed as zero counts; the [`headless`]
    /// preset and in-process hosts use it.
    ///
    /// [`headless`]: RuntimeOpts::headless
    pub spawn_queue_worker: bool,
    /// Every `BOOKRACK_…` variable some knob of this build reads,
    /// supplied by a host that links the whole knob inventory.
    /// `daemon.config` subtracts it from the environment to report the
    /// variables nothing reads; `None` leaves that section uncomputed.
    pub claimed_variables: Option<std::collections::BTreeSet<String>>,
    /// MCP tool surface, as published by the live `BookrackServer`.
    /// Empty for entry points that do not bring up the MCP listener;
    /// otherwise populated by the caller from
    /// `bookrack_mcp::list_tools()` so the control-plane
    /// `daemon.mcp_tools` method can answer without spinning up an
    /// MCP transport.
    pub mcp_tools: Vec<crate::control::methods::meta::McpToolInfo>,
}

impl RuntimeOpts {
    /// Preset with no queue worker and no MCP listener, the
    /// console layer mirroring the file directive, resolved from the
    /// process environment. For in-process hosts and tests.
    pub fn headless(library: Option<String>) -> Self {
        Self::headless_with_flags(
            library,
            DaemonFlags {
                no_mcp: true,
                ..DaemonFlags::default()
            },
        )
    }

    /// [`headless`](Self::headless) with the MCP flags the caller
    /// gives; the console layer still mirrors the file directive.
    pub fn headless_with_flags(library: Option<String>, flags: DaemonFlags) -> Self {
        let flags = DaemonFlags {
            console: ConsoleDefault::MirrorFile,
            ..flags
        };
        Self {
            selection: LibrarySelection { library },
            runtime_dir: None,
            daemon_config: DaemonConfig::resolve(&EnvSnapshot::capture(), &flags),
            claimed_variables: None,
            spawn_queue_worker: false,
            mcp_tools: Vec::new(),
        }
    }
}

/// Shared daemon state. `bookrack run` builds one and hands it to the
/// MCP listener, the control plane, and the queue worker
/// as a single source of truth for the open library registry, the
/// broadcast shutdown channel, and the on-disk queue state.
pub struct DaemonRuntime {
    /// The process-level configuration this daemon was started with.
    pub daemon_config: Arc<DaemonConfig>,
    pub registry: Arc<LibraryRegistry<OllamaEmbedClient>>,
    pub log_stream: LogStreamHandle,
    pub queue_state: Arc<Mutex<QueueState>>,
    pub queue_state_path: PathBuf,
    pub shutdown_tx: broadcast::Sender<()>,
    pub runtime_dir: PathBuf,
    pub lock_path: PathBuf,
    pub started_at: Instant,
    /// Wall-clock instant the daemon entered service. Reported to
    /// control-plane clients through `daemon.version` so they can
    /// derive an uptime.
    pub started_at_wall: DateTime<Utc>,
    /// Which daemon this is: the six fields `daemon.version`, `status`,
    /// and the MCP `session.info` tool report.
    pub identity: DaemonIdentity,
    /// Address the MCP listener bound, or `disabled` when the session
    /// runs without one. Set from the socket's own `local_addr`, so a
    /// `port 0` configuration reports the port the kernel assigned.
    pub mcp_label: String,
    /// The bound MCP socket, taken by the host that spawns the
    /// listener task ([`bookrack_mcp::spawn_listener`]). `None` once
    /// taken, and from the start when the session runs without MCP.
    pub mcp_listener: Option<tokio::net::TcpListener>,
    /// Broadcast handle for control-plane events.
    pub event_stream: EventStreamHandle,
    /// Discovered path of the control-plane listener, used by callers
    /// (e.g. `bookrack rpc`) that read the session lock and want to
    /// reach the control plane.
    pub control_sock: ControlSocketPath,
    /// Set by the platform signal aggregator before forwarding the
    /// broadcast; callers read it to decide whether to fast-path
    /// through `std::process::exit` instead of waiting for the
    /// foreground future to drain.
    pub signal_triggered: Arc<AtomicBool>,
    /// Worker-loop pause flag. `queue.pause` flips it to `true`, the
    /// worker idles instead of pulling pending jobs; `queue.resume`
    /// flips it back. Mirrors `QueueState::paused` so the on-disk
    /// snapshot and the in-memory worker behaviour agree.
    pub queue_paused: Arc<AtomicBool>,
    /// Bundle of cheap shared handles the control-plane dispatcher
    /// runs against. An in-process host clones this to route calls
    /// through `control::methods::dispatch` without a socket
    /// round-trip.
    pub method_context: MethodContext,
    /// The reranker backends the mounted libraries hold, each started
    /// when the first library declaring its model mounted. Every one
    /// still running is stopped (TERM, grace, KILL) during shutdown.
    pub rerank_slots: Arc<crate::rerank_slots::RerankSlots>,
    /// Drop-only field: holds the session-scoped flock. The
    /// underscore prefix marks it as "kept alive for its destructor";
    /// no caller reads it.
    pub _tty_lock: TtyLock,
    /// Drop-only field: takes every library out of the registry, which
    /// releases each served root's lock as soon as the last caller
    /// still using that library is done. Each lock lives on its
    /// library's handle, so this is the one owner whose drop stands for
    /// "this daemon is done serving" — a spawned task holding a
    /// `MethodContext` clone keeps the registry alive on its own.
    _mounted_set: crate::mount::MountedSet,
    /// Drop-only field: holds the tracing non-blocking writer's
    /// background-thread guard. Dropping flushes buffered log lines
    /// and joins the writer thread, so this lives until the runtime
    /// is torn down (either because bring-up after `obs::init` failed
    /// or the daemon exited cleanly).
    _obs_guard: Option<WorkerGuard>,
    /// Receiver subscribed when the shutdown channel is created,
    /// consumed by [`DaemonRuntime::run_until_shutdown`]'s foreground
    /// wait. Held here — rather than subscribed inside the drain — so
    /// a shutdown fired between bring-up and the drain (a signal, an
    /// early `daemon.shutdown`, or an embedding caller's direct
    /// `shutdown_tx.send`) is buffered for the drain instead of lost:
    /// a broadcast subscriber only sees messages sent after it
    /// subscribes.
    shutdown_rx: broadcast::Receiver<()>,
    queue_worker: Option<JoinHandle<Result<()>>>,
    signal_handle: JoinHandle<Result<()>>,
    control_accept_handle: JoinHandle<Result<()>>,
}

impl DaemonRuntime {
    /// Bring the daemon up. A process-layer step failing returns before
    /// the registry, queue worker, or signal task is left orphaned: the
    /// flock is released on drop, the broadcast hangs up on
    /// `shutdown_tx`'s last `Sender` going away, and any task already
    /// spawned receives the shutdown on its subscribed receiver. A
    /// library failing a mount-layer step fails no start.
    pub async fn start(opts: RuntimeOpts) -> Result<Self> {
        // 0. raise the soft RLIMIT_NOFILE before anything opens a
        //    descriptor; the outcome is logged once the tracing
        //    subscriber is installed in step 3a.
        let nofile = crate::rlimit::raise_nofile();

        // 1. resolve runtime_dir; mkdir -p
        let runtime_dir = resolve_runtime_dir(opts.runtime_dir.as_deref())
            .context("resolve BOOKRACK_RUNTIME_DIR")?;
        std::fs::create_dir_all(&runtime_dir).with_context(|| {
            format!(
                "create runtime directory {} for the bookrack session lock",
                runtime_dir.display()
            )
        })?;
        // The lock and the control socket are recorded under an
        // absolute path with no `.` or `..`, whatever spelling the
        // directory was given in: a client reads the recorded socket
        // from its own working directory.
        let runtime_dir = bookrack_session::normalize_runtime_dir(&runtime_dir)?;

        let daemon_config = Arc::new(opts.daemon_config);

        // 2. resolve the MCP listener address up front so the lock
        //    file records a complete session record from the instant
        //    it exists. This is the *intended* address; step 3c
        //    replaces it with the one the listener actually bound.
        let mcp_addr = daemon_config.mcp.as_ref().map(|mcp| mcp.addr.clone());
        let lock_path = runtime_dir.join(tty_lock_name());
        let mcp_intent = mcp_addr.clone().unwrap_or_else(|| "disabled".to_string());

        // 3. TtyLock acquire (control_sock added in step 3b once the
        //    socket is bound; recording the path before the listener
        //    actually came up would let `bookrack rpc` reach for a
        //    socket that never existed).
        let mut tty_lock = TtyLock::acquire(&lock_path, std::process::id(), &mcp_intent, None)?;
        let started_at = Instant::now();
        let started_at_wall = Utc::now();

        // 3a. The daemon state directory and the log. The state
        //     directory holds process-scoped assets that span
        //     libraries: the log stream and the queue snapshot (step
        //     3d). The subscriber is installed directly after the
        //     session lock: every event from here on reaches the log,
        //     and a second instance the lock refuses has written
        //     nothing into the running instance's log directory.
        let daemon_state_dir = daemon_config
            .require_daemon_state_dir()
            .context("resolve the daemon state directory")?
            .to_path_buf();
        std::fs::create_dir_all(&daemon_state_dir).with_context(|| {
            format!(
                "create daemon state directory {}",
                daemon_state_dir.display()
            )
        })?;
        let (obs_guard, log_stream) =
            bookrack_obs::init(&daemon_state_dir.join("logs"), &daemon_config.log);
        // The guard owns the non-blocking writer's background thread;
        // drop flushes buffered lines and joins the thread. Bind it
        // to `DaemonRuntime` so a `?` between here and the final
        // `Ok(Self)` runs the destructor cleanly instead of stranding
        // a writer thread on every failed bring-up.
        tracing::info!(
            path = %lock_path.display(),
            mcp = %mcp_intent,
            "bookrack session lock acquired",
        );
        match &nofile {
            Ok(None) => tracing::debug!("RLIMIT_NOFILE is unlimited"),
            Ok(Some(soft)) if *soft >= crate::rlimit::NOFILE_TARGET => {
                tracing::debug!(soft, "RLIMIT_NOFILE soft limit");
            }
            Ok(Some(soft)) => tracing::warn!(
                soft,
                target_limit = crate::rlimit::NOFILE_TARGET,
                "RLIMIT_NOFILE below target; a large ingest batch may exhaust file descriptors",
            ),
            Err(e) => tracing::warn!(error = %e, "failed to raise RLIMIT_NOFILE"),
        }
        for var in daemon_config.retired_seen() {
            tracing::warn!(
                variable = var.name,
                help = var.help,
                "a retired environment variable is set and ignored"
            );
        }

        // 3b. Bind the control-plane socket and record its path on
        //     the lock file. A bind failure releases the lock through
        //     the `TtyLock` drop and returns the error. The bound
        //     socket is held in a `ControlSocketGuard` so that any
        //     `?` between here and the final `Ok(Self)` unlinks the
        //     filesystem entry on the way out; once the runtime is
        //     fully stitched together the guard is `disarm`ed and
        //     ownership moves into `Self::control_sock`, after which
        //     cleanup happens in `run_until_shutdown`.
        let (control_listener, control_sock) =
            bind_control_socket(&runtime_dir).await.inspect_err(|_| {
                tracing::warn!("control socket bind failed; releasing session lock");
            })?;
        let control_sock_guard = ControlSocketGuard::new(control_sock);
        tty_lock
            .record_control_sock(control_sock_guard.path())
            .with_context(|| {
                format!(
                    "record control socket path {} in session lock",
                    control_sock_guard.path().display()
                )
            })?;
        tracing::info!(
            path = %control_sock_guard.path().display(),
            "control plane socket bound",
        );

        // 3c. Bind the MCP listener, and refuse the bring-up if the
        //     endpoint cannot be taken. Deliberately after the session
        //     lock: a second daemon on the same runtime directory must
        //     hear "already running", not "port in use". The bound
        //     socket travels to the listener task through
        //     `Self::mcp_listener`, so the address reported from here
        //     on is one this process owns — with `port 0` it is the
        //     port the kernel assigned, which no earlier step knows.
        let mcp_listener = match &mcp_addr {
            Some(addr) => Some(crate::mcp_endpoint::bind_listener(addr).await?),
            None => None,
        };
        let mcp_label = match &mcp_listener {
            Some(listener) => listener
                .local_addr()
                .context("read the bound MCP listener address")?
                .to_string(),
            None => "disabled".to_string(),
        };
        if mcp_listener.is_some() {
            tty_lock.record_mcp_addr(&mcp_label)?;
            tracing::info!(mcp = %mcp_label, "MCP listener bound");
        }

        // 3d. The queue document, the daemon's own: it lives in the
        //     state directory and spans libraries, each job naming the
        //     one it runs against. A document this binary will not read
        //     refuses the start. Its rows are adjusted to the mount set
        //     once that is known (step 9).
        let queue_state_path = daemon_state_dir.join("queue.json");
        // No eyre context: `QueueLoadError` is self-sufficient in the
        // log and carries its own three-part wording to the front end.
        let mut initial_queue_state = queue::load(&queue_state_path)?;

        // 3e. The registry the libraries are mounted from. No file is a
        //     machine where nothing is registered yet, and the daemon
        //     serves nothing; a file that cannot be read refuses the
        //     start, as an unreadable queue document does. A key the
        //     file carries that this build ignores is logged.
        let registry_path = bookrack_config::registry_target_path();
        let listing = match &registry_path {
            // root identity: mount-checked; step 4 judges each entry it mounts
            Some(path) => bookrack_config::list_libraries_with_notices_at_if_present(path)
                .map_err(|err| StartRefusal::unreadable_registry(&err))?,
            None => None,
        };
        let registry_present = listing.is_some();
        let bookrack_config::LoadedRegistry {
            entries: registry_entries,
            notices: registry_notices,
        } = listing.unwrap_or_default();
        for notice in &registry_notices {
            tracing::warn!(
                key = notice.key(),
                kind = notice.kind(),
                help = notice.help(),
                "the library registry carries a key this build ignores",
            );
        }

        // 4. The mount layer: which registered libraries this start
        //    mounts. A start named with `--library` mounts that library
        //    alone, and is refused when the registry does not carry it;
        //    one named with none mounts every entry whose
        //    `mount_at_start` is on. Every entry left out is recorded
        //    with why. From here to step 8 each candidate stands or
        //    falls on its own: one that fails a step is skipped with its
        //    reason, its lock is released with it, and the rest go on —
        //    to none, if none is left. The set changes at runtime
        //    through `library.mount` / `library.unmount`.
        let mut skips = Skips::default();
        let selected: Vec<&LibraryEntry> = match opts.selection.library.as_deref() {
            Some(selected) => {
                if !registry_entries.iter().any(|entry| entry.name == selected) {
                    let available: Vec<String> = registry_entries
                        .iter()
                        .map(|entry| entry.name.clone())
                        .collect();
                    return Err(StartRefusal::unknown_library(
                        selected,
                        registry_path.as_deref().filter(|_| registry_present),
                        &available,
                    )
                    .into());
                }
                for entry in registry_entries.iter().filter(|e| e.name != selected) {
                    skips.leave_out(
                        &entry.name,
                        entry.data_dir.clone(),
                        unmounted::mounted_only(&entry.name, selected),
                    );
                }
                registry_entries
                    .iter()
                    .filter(|e| e.name == selected)
                    .collect()
            }
            None => {
                for entry in registry_entries.iter().filter(|e| !e.mount_at_start) {
                    skips.leave_out(
                        &entry.name,
                        entry.data_dir.clone(),
                        unmounted::mount_at_start_off(&entry.name),
                    );
                }
                registry_entries
                    .iter()
                    .filter(|e| e.mount_at_start)
                    .collect()
            }
        };
        let mut candidates: Vec<Candidate> = Vec::with_capacity(selected.len());
        for entry in selected {
            let name = &entry.name;
            // root identity: mount-checked; verify_registered_identity below
            let lib_cfg = match Config::resolve(name, &daemon_config) {
                Ok(lib_cfg) => lib_cfg,
                Err(err) => {
                    skips.push(
                        name,
                        entry.data_dir.clone(),
                        unmounted::resolve_problem(name, &err),
                        Repair::InPlace,
                    );
                    continue;
                }
            };
            // A root that is not the library the entry registers is
            // skipped before it is locked: an empty mount point passes
            // the directory check and would otherwise be served as an
            // empty library.
            match crate::identity_check::verify_registered_identity(entry, lib_cfg.data_dir()) {
                Ok(check) => check.log_if_unverified(name, lib_cfg.data_dir()),
                Err(fault) => {
                    skips.push(name, lib_cfg.data_dir(), fault.problem(), Repair::InPlace);
                    continue;
                }
            }
            candidates.push(Candidate::new(name, Arc::new(lib_cfg)));
        }

        // 4c. One library per root, claimed in registry order: a later
        //     claimant on a claimed root is skipped with a reason naming
        //     both.
        let mut roots_seen: HashMap<PathBuf, String> = HashMap::new();
        candidates.retain(|candidate| {
            let root = candidate.cfg.data_dir();
            match claim_unique_root(&mut roots_seen, root, &candidate.name) {
                None => true,
                Some(previous) => {
                    skips.push(
                        &candidate.name,
                        root,
                        crate::mount::duplicate_root_problem(&previous, root),
                        Repair::InPlace,
                    );
                    false
                }
            }
        });

        // 4d. Take every candidate's root lock before anything expensive
        //     comes up, so a contended root is skipped with no reranker
        //     spawned and no half-open handle. A root that cannot host a
        //     lock file at all — a read-only volume, which `libraries
        //     add` already supports — is served unlocked: read-only
        //     media have no writers to exclude. The lock rides on the
        //     candidate, and from step 6 on the library's handle, so it
        //     is released when the holder is, not when this scope ends.
        let mut kept = Vec::with_capacity(candidates.len());
        for mut candidate in candidates {
            match RootLock::acquire(candidate.cfg.data_dir(), std::process::id(), "daemon") {
                Ok(lock) => {
                    tracing::info!(
                        library = %candidate.name,
                        path = %root_lock_path(candidate.cfg.data_dir()).display(),
                        "bookrack data root lock acquired",
                    );
                    candidate.guard = Some(Arc::new(lock) as MountGuard);
                    kept.push(candidate);
                }
                Err(err) if is_root_lock_conflict(&err) => {
                    skips.push(
                        &candidate.name,
                        candidate.cfg.data_dir(),
                        crate::mount::root_locked_problem(&err),
                        Repair::InPlace,
                    );
                }
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        library = %candidate.name,
                        root = %candidate.cfg.data_dir().display(),
                        "data root lock could not be created; serving the root unlocked",
                    );
                    kept.push(candidate);
                }
            }
        }
        let candidates = kept;

        // 5. Every candidate's embed configuration and backend, before
        //    anything expensive starts. Step 6 opens each library, and
        //    opening one probes `/api/embed` unconditionally — so a
        //    backend that cannot serve would fail the library anyway,
        //    just later and with the failure buried under a wrapper
        //    chain. Judging here costs nothing extra and puts one
        //    readable sentence and one command on the record; every
        //    candidate sharing an unusable backend is skipped, not only
        //    the first.
        //
        //    Ahead of 5b on purpose: taking a reranker slot may spawn a
        //    supervised llama-server and hold it to readiness, which is
        //    the most expensive step in the sequence. Paying for it for
        //    a library that is certain to fail is waste the operator
        //    waits through.
        let mut kept = Vec::with_capacity(candidates.len());
        for candidate in candidates {
            match crate::profile::effective_embed_model(&candidate.cfg) {
                Ok(_) => kept.push(candidate),
                Err(err) => {
                    let err = err.wrap_err(format!(
                        "resolve effective embed configuration for library '{}'",
                        candidate.name
                    ));
                    skips.push(
                        &candidate.name,
                        candidate.cfg.data_dir(),
                        crate::control::error_map::report_problem(&err),
                        Repair::InPlace,
                    );
                }
            }
        }
        let mounts: Vec<(String, Arc<Config>)> = kept
            .iter()
            .map(|candidate| (candidate.name.clone(), Arc::clone(&candidate.cfg)))
            .collect();
        let backend_problems =
            crate::backend_probe::embed_backend_problems(&mounts, &daemon_config).await;
        let mut candidates = Vec::with_capacity(kept.len());
        for candidate in kept {
            match backend_problems
                .iter()
                .find(|(name, _)| *name == candidate.name)
            {
                None => candidates.push(candidate),
                Some((_, problem)) => skips.push(
                    &candidate.name,
                    candidate.cfg.data_dir(),
                    problem.clone(),
                    Repair::InPlace,
                ),
            }
        }

        // Event stream and daemon-state flag come up before the
        // reranker slots so a supervisor's state observer can drive the
        // degraded source from bring-up onward. The broadcast has no
        // subscribers yet; `events.subscribe` snapshots are built per
        // connection, after everything below is loaded.
        let state_flag = Arc::new(DaemonStateFlag::new(DaemonState::Idle));
        let event_stream =
            EventStreamHandle::new(DEFAULT_EVENT_CHANNEL_CAPACITY, Arc::clone(&state_flag));

        // 5b. Each candidate's reranker slot, before any listener
        //     serves. The table starts empty; a candidate whose profile
        //     declares a reranker takes a slot, starting its backend
        //     when none serves its model yet, and one whose backend
        //     cannot come up is skipped with the reason — the rest come
        //     up without it.
        let events_for_rerank = event_stream.clone();
        let rerank_slots = crate::rerank_slots::RerankSlots::new(
            &daemon_config.reranker,
            runtime_dir.clone(),
            Some(Arc::new(move |active| {
                events_for_rerank.set_degraded(DegradedCause::RerankCrashloop, active);
            })),
        );
        let mut leased = Vec::with_capacity(candidates.len());
        for candidate in candidates {
            match rerank_slots
                .acquire_for(&candidate.name, &candidate.cfg)
                .await
            {
                Ok(acquired) => leased.push((candidate, acquired)),
                Err(problem) => skips.push(
                    &candidate.name,
                    candidate.cfg.data_dir(),
                    problem,
                    Repair::InPlace,
                ),
            }
        }

        // 6.-8. One warm handle per candidate, then the registry. A
        //    library that fails to come up is skipped with its reason;
        //    its root lock went in with the call and is released with
        //    it. The skipped libraries are recorded beside the served
        //    ones, so a call naming one is refused with the reason.
        let mut mounts = Vec::with_capacity(leased.len());
        for (candidate, acquired) in leased {
            let Candidate {
                name,
                cfg: lib_cfg,
                guard,
            } = candidate;
            match build_library_handle(
                Arc::clone(&lib_cfg),
                &daemon_config,
                &name,
                acquired.as_ref().map(|acquired| &acquired.stage),
                guard,
            )
            .await
            {
                Ok(handle) => mounts.push(Mounted {
                    handle,
                    lease: acquired.map(|acquired| acquired.lease.into_mount_lease()),
                }),
                Err(err) => {
                    if let Some(acquired) = acquired {
                        rerank_slots.release(acquired.lease).await;
                    }
                    let err = err.wrap_err(format!("bring up library '{name}'"));
                    let (reason, repair) =
                        crate::control::error_map::skip_reason(lib_cfg.library(), &err);
                    skips.push(&name, lib_cfg.data_dir(), reason, repair);
                }
            }
        }
        let served = mounts.len();
        // Every write session reports on the event stream: an exclusive
        // one pauses MCP and raises the write source while it runs.
        // The record of unserved libraries follows the registry file the
        // write verbs edit, so an entry removed while the daemon runs
        // leaves it.
        let registry = LibraryRegistry::from_mounts_with_sink(
            mounts,
            Arc::new(DaemonChangeSink::new(event_stream.clone())),
            registry_path.clone(),
        );
        for skip in skips.iter() {
            registry
                .record_unmounted(skip.library.clone())
                .context("record a library bring-up did not mount")?;
            let library = skip.library.name();
            let root = skip.library.data_dir().display();
            let reason = &skip.library.reason().summary;
            if skip.left_out {
                tracing::info!(
                    library = %library,
                    root = %root,
                    reason = %reason,
                    "library left out of this start",
                );
            } else {
                tracing::warn!(
                    library = %library,
                    root = %root,
                    reason = %reason,
                    hint = skip.library.reason().data.hint.as_deref().unwrap_or(""),
                    "library not mounted at bring-up",
                );
            }
        }
        tracing::info!(
            libraries = served,
            unmounted = skips.iter().count(),
            "library registry warmed up",
        );

        // 9. The queue rows this mount set leaves unrunnable. A row that
        //    names no library predates the field and is failed with the
        //    sentence saying to submit it again; a row against a library
        //    this start did not mount is failed with that library's
        //    reason. Both are redone at every start, so a save that
        //    fails is logged and the daemon comes up on the adjusted
        //    in-memory state.
        let mut adjusted = queue::fail_unnamed_jobs(&mut initial_queue_state);
        for failure in skips.queue_failures() {
            adjusted += queue::fail_jobs_against(
                &mut initial_queue_state,
                failure.library().name(),
                |job| failure.on(job),
            );
        }
        if adjusted > 0
            && let Err(err) = queue::save_atomic(&mut initial_queue_state, &queue_state_path)
        {
            tracing::error!(
                error = %err,
                path = %queue_state_path.display(),
                adjusted,
                "queue document could not be saved after bring-up adjusted its rows",
            );
        }

        // 10. broadcast::channel; signal_task::spawn
        let (shutdown_tx, shutdown_rx) = broadcast::channel::<()>(8);
        let signal_triggered = Arc::new(AtomicBool::new(false));
        let signal_handle = tokio::spawn(signal_task(
            shutdown_tx.clone(),
            Arc::clone(&signal_triggered),
            event_stream.clone(),
        ));

        // 11. The queue worker, in the `bookrack run` profile.
        let queue_paused = Arc::new(AtomicBool::new(initial_queue_state.paused));
        let queue_state = Arc::new(Mutex::new(initial_queue_state));
        let queue_worker = if opts.spawn_queue_worker {
            let registry = Arc::clone(&registry);
            let state = Arc::clone(&queue_state);
            let state_path = queue_state_path.clone();
            let shutdown_rx = shutdown_tx.subscribe();
            let events_for_loop = event_stream.clone();
            let events_for_runner = event_stream.clone();
            let queue_paused_worker = Arc::clone(&queue_paused);
            let daemon_config_worker = Arc::clone(&daemon_config);
            Some(tokio::spawn(queue::worker_loop(
                state_path,
                state,
                shutdown_rx,
                move |job| {
                    let registry = Arc::clone(&registry);
                    let daemon_config = Arc::clone(&daemon_config_worker);
                    let sink =
                        EventProgressSink::new(job.id.clone(), job.kind, events_for_runner.clone());
                    async move {
                        sink.report(Stage::Processing, None, None);
                        tokio::task::spawn_blocking(move || {
                            let runtime = tokio::runtime::Handle::current();
                            // A submit pins the job to a registry name
                            // at enqueue time, and bring-up fails every
                            // pending row that predates the field; a row
                            // retried after that still names none.
                            let library = job.library.clone();
                            let job_kind = job.kind;
                            let queue::IngestJob {
                                path,
                                force,
                                audit_profile,
                                input,
                            } = match job.op.clone() {
                                queue::JobOp::Ingest(ingest) => ingest,
                                _ => {
                                    return runtime
                                        .block_on(run_maintenance_job(&registry, &daemon_config, &job));
                                }
                            };
                            runtime.block_on(async move {
                                if library.is_empty() {
                                    return Err(queue::JobError::Book(queue::JobFailure::text(
                                        queue::UNNAMED_JOB_FAILURE,
                                    )));
                                }
                                let handle = registry.get(&library).map_err(|e| {
                                    queue::JobError::Book(queue::JobFailure::text(format!(
                                        "registry: {e}"
                                    )))
                                })?;
                                // Every pipeline leg below reports its
                                // embedding pass through one throttled
                                // reporter on the job's sink.
                                let on_embed_batch =
                                    embed_batch_reporter(&sink, EMBED_PROGRESS_INTERVAL);
                                if let queue::JobInput::Rule {
                                    source_pdf,
                                    allow_partial,
                                } = input
                                {
                                    // A rule builds a book. A job on any
                                    // other side that names one is failed
                                    // here, before a pipeline that reads
                                    // sources directly takes the rule file
                                    // for one.
                                    if job_kind != bookrack_core::ItemKind::Book {
                                        return Err(queue::JobError::Book(
                                            queue::JobFailure::text(format!(
                                                "{} job {} names a rule file as its input,                                                  and a rule builds a book",
                                                job_kind.as_scope_str(),
                                                path.display()
                                            )),
                                        ));
                                    }
                                    let params = prepare_book_params(
                                        &handle.templates().ingest,
                                        handle.cfg(),
                                        force,
                                        audit_profile.as_deref(),
                                    );
                                    let rule_params = bookrack_ops::pipeline::book::RuleIngestParams {
                                        source_pdf,
                                        allow_partial,
                                    };
                                    let report = handle
                                        .ingest_rule(&path, &rule_params, &params, &on_embed_batch)
                                        .await
                                        .map_err(|e| queue::classify_ingest_error(&e))?;
                                    return Ok::<queue::JobSuccess, queue::JobError>(
                                        queue::JobSuccess {
                                            no_op: report.no_op,
                                            needs_ocr: false,
                                            intake_id: Some(report.intake_id),
                                        },
                                    );
                                }
                                match job_kind {
                                    bookrack_core::ItemKind::Book => {
                                        let params = prepare_book_params(
                                            &handle.templates().ingest,
                                            handle.cfg(),
                                            force,
                                            audit_profile.as_deref(),
                                        );
                                        // A source with no usable text layer
                                        // is not a failure: ingest registered
                                        // a `needs_ocr` anchor before erroring,
                                        // so surface it as a non-failure
                                        // terminal carrying that anchor id.
                                        // Recognize it before `classify_ingest_error`
                                        // erases the typed error into a message.
                                        let report = match handle
                                            .ingest_book(&path, &params, &on_embed_batch)
                                            .await
                                        {
                                            Ok(report) => report,
                                            Err(e) => {
                                                if let Some(intake_id) = queue::ingest_needs_ocr(&e)
                                                {
                                                    return Ok::<queue::JobSuccess, queue::JobError>(
                                                        queue::JobSuccess {
                                                            no_op: false,
                                                            needs_ocr: true,
                                                            intake_id: Some(intake_id),
                                                        },
                                                    );
                                                }
                                                return Err(queue::classify_ingest_error(&e));
                                            }
                                        };
                                        Ok::<queue::JobSuccess, queue::JobError>(
                                            queue::JobSuccess {
                                                no_op: report.no_op,
                                                needs_ocr: false,
                                                intake_id: Some(report.intake_id),
                                            },
                                        )
                                    }
                                    bookrack_core::ItemKind::Paper => {
                                        // Paper jobs read their audit
                                        // profile from `glean_template`'s
                                        // paper-side field. The book-side
                                        // per-job override is enqueued as
                                        // `None` for paper kinds and is
                                        // intentionally not consulted here.
                                        let mut params = handle.templates().glean.clone();
                                        params.force = force;
                                        let report = handle
                                            .glean_paper(&path, &params, &on_embed_batch)
                                            .await
                                            .map_err(|e| queue::classify_ingest_error(&e))?;
                                        Ok::<queue::JobSuccess, queue::JobError>(
                                            queue::JobSuccess {
                                                no_op: report.no_op,
                                                needs_ocr: false,
                                                intake_id: Some(report.intake_id),
                                            },
                                        )
                                    }
                                    bookrack_core::ItemKind::Reference => {
                                        // The distill pipeline is not yet routed
                                        // through the queue worker. A reference
                                        // job that reaches this point is a
                                        // submission-side bug; record it as a
                                        // per-item failure so the worker keeps
                                        // pulling subsequent jobs instead of
                                        // panicking and surfacing the failure
                                        // as a book-side backtrace.
                                        Err(queue::JobError::Book(queue::JobFailure::text(
                                            format!(
                                                "reference job {} cannot be processed: \
                                             the distill pipeline is not yet wired \
                                             through the queue worker",
                                                path.display()
                                            ),
                                        )))
                                    }
                                }
                            })
                            .map(queue::JobSuccess::into_outcome)
                        })
                        .await
                        .map_err(|e| {
                            queue::JobError::Book(queue::JobFailure::text(format!(
                                "queue worker join: {e}"
                            )))
                        })?
                    }
                },
                events_for_loop,
                queue_paused_worker,
            )))
        } else {
            None
        };

        // Spawn the control-plane accept loop. The accept loop owns
        // the listener; per-connection tasks reuse the same broadcast
        // so a `shutdown_tx.send(())` tears down both the loop and
        // every attached client.
        let mcp_tools = Arc::new(opts.mcp_tools);
        let plan_registry = Arc::new(crate::control::plan_registry::PlanRegistry::new());
        let identity = DaemonIdentity {
            instance_id: uuid::Uuid::now_v7().to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            pid: std::process::id(),
            runtime_dir: runtime_dir.display().to_string(),
            control_sock: Some(control_sock_guard.path().display().to_string()),
            started_at: started_at_wall.to_rfc3339(),
        };
        let method_ctx = MethodContext {
            registry: Arc::clone(&registry),
            mcp_addr: mcp_label.clone(),
            queue_state: Arc::clone(&queue_state),
            queue_state_path: queue_state_path.clone(),
            event_stream: event_stream.clone(),
            shutdown_tx: shutdown_tx.clone(),
            identity: identity.clone(),
            daemon_config: Arc::clone(&daemon_config),
            config_snapshot: Arc::new(crate::config_snapshot::ProcessSnapshot::capture(
                &daemon_config,
                opts.claimed_variables.as_ref(),
                registry
                    .list()
                    .map(|mounted| mounted.into_iter().map(|library| library.name).collect())
                    .unwrap_or_default(),
            )),
            mcp_tools,
            queue_worker_enabled: opts.spawn_queue_worker,
            rerank_slots: Some(Arc::clone(&rerank_slots)),
            control_socket: Some(control_sock_guard.path().to_path_buf()),
            queue_paused: Arc::clone(&queue_paused),
            log_stream: log_stream.clone(),
            plan_registry,
            mounter: Some(Arc::new(crate::mount::Mounter::new(
                Arc::clone(&registry),
                Arc::clone(&rerank_slots),
                Arc::clone(&daemon_config),
            ))),
        };

        // Bridge the obs log stream into the control-plane event
        // stream so subscribers to the `log` channel receive every
        // tracing event the daemon emits. The bridge dies when the
        // log broadcast channel closes (i.e. when the obs guard
        // drops at runtime shutdown).
        let log_bridge_events = event_stream.clone();
        let mut log_rx = log_stream.subscribe();
        tokio::spawn(async move {
            loop {
                match log_rx.recv().await {
                    Ok(ev) => log_bridge_events.publish(Event::Log(ev)),
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });
        let control_accept_handle = tokio::spawn(run_accept_loop(
            control_listener,
            method_ctx.clone(),
            shutdown_tx.subscribe(),
        ));

        // Every fallible step has cleared. Move the socket path out
        // of the guard so `Drop` no longer unlinks it; cleanup now
        // belongs to `run_until_shutdown`.
        let control_sock = control_sock_guard.disarm();

        let mounted_set = crate::mount::MountedSet::new(Arc::clone(&registry));

        Ok(Self {
            daemon_config,
            registry,
            log_stream,
            queue_state,
            queue_state_path,
            shutdown_tx,
            runtime_dir,
            lock_path,
            started_at,
            started_at_wall,
            identity,
            mcp_label,
            mcp_listener,
            event_stream,
            control_sock,
            signal_triggered,
            queue_paused,
            method_context: method_ctx,
            rerank_slots,
            _tty_lock: tty_lock,
            _mounted_set: mounted_set,
            _obs_guard: obs_guard,
            shutdown_rx,
            queue_worker,
            signal_handle,
            control_accept_handle,
        })
    }

    /// Block on the shared shutdown broadcast, then drain the control
    /// accept loop, the MCP task, and the queue worker, each inside
    /// [`SESSION_TASK_JOIN_TIMEOUT`].
    ///
    /// `foreground_handle` is the caller's own task, the one that keeps
    /// the entry point alive until shutdown; it is aborted last, not
    /// joined. `mcp_handle` is optional because `--no-mcp` skips the
    /// listener entirely.
    pub async fn run_until_shutdown(
        self,
        mcp_handle: Option<JoinHandle<Result<()>>>,
        foreground_handle: JoinHandle<Result<()>>,
    ) -> Result<()> {
        let Self {
            shutdown_rx,
            signal_triggered,
            queue_worker,
            signal_handle,
            control_accept_handle,
            control_sock,
            event_stream,
            rerank_slots,
            // Fields not bound here stay in `self` and drop when this
            // function returns, after every binding: the log guard is
            // among them, so it outlives each drop that may still log.
            _tty_lock,
            _mounted_set,
            ..
        } = self;

        let mut foreground_rx = shutdown_rx;
        let _ = foreground_rx.recv().await;
        tracing::info!("shutdown signalled, joining session tasks");

        // Backstop for a caller that fired the broadcast without going
        // through `initiate_shutdown` — an embedder holding its own
        // `shutdown_tx` clone. It cannot rescue that caller's attached
        // subscribers: connection tasks wake on the same broadcast and
        // flush only what is already queued, so a transition published
        // here has already lost the race. The three in-tree entry points
        // publish ahead of the broadcast instead; the repeat is a no-op.
        event_stream.set_stopping();

        join_session_task("control accept loop", control_accept_handle).await;
        control_sock.cleanup();

        if let Some(handle) = mcp_handle {
            join_session_task("MCP task", handle).await;
        }

        if let Some(handle) = queue_worker {
            join_session_task("queue worker", handle).await;
        }

        // Bounded internally: TERM, the configured grace, then KILL,
        // for each backend still running. Awaited here rather than left
        // to the leases the mounted set drops below, which only ask.
        rerank_slots.shutdown_all().await;

        signal_handle.abort();
        // The caller's foreground task may not have seen the broadcast
        // yet; abort the join handle rather than wait on it.
        foreground_handle.abort();

        if signal_triggered.load(Ordering::SeqCst) {
            // `exit` runs no destructors: flush the non-blocking log
            // writer first, or lines still queued for it are lost.
            drop(self._obs_guard);
            std::process::exit(0);
        }
        Ok(())
    }
}

/// How long shutdown waits for one session task to end before leaving
/// it behind.
// setting: internal -- teardown grace window for session tasks after shutdown is signalled
const SESSION_TASK_JOIN_TIMEOUT: Duration = Duration::from_secs(3);

/// Wait for the session task `name` to end, inside
/// [`SESSION_TASK_JOIN_TIMEOUT`]. A task that returns an error, panics,
/// or outlasts the window is logged under its name and left behind;
/// shutdown goes on either way.
async fn join_session_task(name: &'static str, handle: JoinHandle<Result<()>>) {
    match tokio::time::timeout(SESSION_TASK_JOIN_TIMEOUT, handle).await {
        Ok(Ok(Ok(()))) => {}
        Ok(Ok(Err(err))) => tracing::warn!(error = %err, "{name} returned error"),
        Ok(Err(err)) => tracing::warn!(error = %err, "{name} join failed"),
        Err(_) => tracing::warn!(
            "{name} did not exit within {}s; abandoning",
            SESSION_TASK_JOIN_TIMEOUT.as_secs()
        ),
    }
}

/// Register `root` as claimed by library `name`, canonicalizing so two
/// registry spellings of one directory collide. Returns the name that
/// already claimed the root, when one did: two entries naming the same
/// root is a registry error the operator must fix, and the second lock
/// acquisition would fail against the first, so the later claimant is
/// skipped up front with both entry names.
fn claim_unique_root(
    seen: &mut HashMap<PathBuf, String>,
    root: &Path,
    name: &str,
) -> Option<String> {
    let canonical = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    match seen.get(&canonical) {
        Some(previous) => Some(previous.clone()),
        None => {
            seen.insert(canonical, name.to_string());
            None
        }
    }
}

/// A library bring-up is still trying to serve: its name, its
/// configuration, and its root lock once taken. Dropping a candidate
/// releases the lock.
struct Candidate {
    name: String,
    cfg: Arc<Config>,
    guard: Option<MountGuard>,
}

impl Candidate {
    fn new(name: &str, cfg: Arc<Config>) -> Candidate {
        Candidate {
            name: name.to_string(),
            cfg,
            guard: None,
        }
    }
}

/// Build one library's warm [`LibraryHandle`]: resolve the library's
/// effective embed configuration, construct the books and papers
/// embedding clients, preflight both catalog schemas and the reference
/// store's, open both query libraries, and assemble the [`Ops`] the
/// handle wraps.
///
/// Inputs are one per-library [`Config`] plus process-level shared
/// state: the reranker stage, when the daemon brought one up; it is
/// cloned into the handle's `Ops`. The handle is registered under
/// `name`. Every handle built here is fully serveable
/// (`Ops::with_library`) — read, ingest, and glean paths all work,
/// unlike an `Ops::catalog_only` handle, whose pipeline entry points
/// report an error.
/// `err`, a failure to open one side of the library `cfg` serves, as
/// the refusal it reads as: a stamp mismatch on a library that has lost
/// the reference to the profile its vectors were built under is that
/// loss ([`crate::profile::lost_profile_reference`]), worded with the
/// profiles that match the vectors and the stamps it found in the
/// detail; anything else is `err` as it is, including a stamp mismatch
/// whose stores cannot be read back.
///
/// Judged only on this failure path: telling an empty vector table
/// from one that holds rows opens both stores again, which a library
/// that opens has no need for. The width is probed again, and the
/// embed client answers that from its cache.
async fn judge_open_failure(
    err: bookrack_query::QueryError,
    cfg: &Config,
    embed_cfg: &bookrack_config::EmbedConfig,
    name: &str,
) -> eyre::Report {
    let is_stamp_mismatch = matches!(
        &err,
        bookrack_query::QueryError::Corpus(bookrack_corpus::CorpusError::IndexStampMismatch { .. })
    );
    if !is_stamp_mismatch || crate::profile::names_a_profile(cfg) {
        return err.into();
    }
    let probed = match OllamaEmbedClient::new(
        &embed_cfg.ollama_url,
        &embed_cfg.model,
        embed_cfg.request_timeout,
        embed_cfg.max_retries,
        embed_cfg.backoff_base,
    ) {
        Ok(embedder) => bookrack_query::probe_dimension(&embedder).await.ok(),
        Err(_) => None,
    };
    let Some(probed) = probed.and_then(|dim| u32::try_from(dim).ok()) else {
        return err.into();
    };
    let Ok(facts) = bookrack_ops::reads::info::read_root_facts(cfg).await else {
        return err.into();
    };
    match crate::profile::lost_profile_reference(cfg, &facts, probed) {
        Some(built) => eyre::Report::new(CmdStateError::ProfileReferenceLost {
            library: name.to_string(),
            built,
            expected: (embed_cfg.model.clone(), probed),
            candidates: crate::profile::profiles_matching(&facts),
        }),
        None => err.into(),
    }
}

pub(crate) async fn build_library_handle(
    cfg_arc: Arc<Config>,
    daemon: &DaemonConfig,
    name: &str,
    reranker_stage: Option<&bookrack_ops::RerankStage>,
    mount_guard: Option<MountGuard>,
) -> Result<Arc<LibraryHandle<OllamaEmbedClient>>> {
    let cfg = cfg_arc.as_ref();
    for notice in cfg.config_notices() {
        match crate::doctor::retired_endpoint_agrees(notice, daemon) {
            Some(true) => tracing::info!(
                library = name,
                key = notice.key(),
                help = notice.help(),
                "config.toml carries a retired key naming the endpoint already in use"
            ),
            Some(false) => {
                let ConfigNotice::Retired { value, .. } = notice else {
                    continue;
                };
                tracing::warn!(
                    library = name,
                    key = notice.key(),
                    file = value.as_str(),
                    daemon = crate::doctor::daemon_endpoint_for(notice.key(), daemon),
                    help = notice.help(),
                    "config.toml names another endpoint than the daemon uses; the key is retired and ignored"
                );
            }
            None => tracing::warn!(
                library = name,
                key = notice.key(),
                kind = notice.kind(),
                help = notice.help(),
                "config.toml carries a key this build ignores"
            ),
        }
    }
    // The embed model resolves per library from the index profile,
    // else the built-in default; an undefined or unloadable profile
    // refuses the handle with the repair spelled out, rather than
    // embedding under a combination the operator never declared.
    let (embed_cfg, declaration) = crate::profile::effective_embed_declaration(cfg, daemon)
        .context("resolve effective embed configuration")?;
    let profile_model = declaration.map(|d| d.profile.embed.model);
    let embedder = OllamaEmbedClient::new(
        &embed_cfg.ollama_url,
        &embed_cfg.model,
        embed_cfg.request_timeout,
        embed_cfg.max_retries,
        embed_cfg.backoff_base,
    )
    .context("build embedding client")?;

    // Catalog preflight: migrate each on-disk catalog forward to the
    // binary's `TARGET_VERSION` (with the usual one-shot backup)
    // before the handle serves, then drop the handle so
    // `Library::open` below claims the read-write connection fresh. A
    // read-only check would refuse a database one schema behind the
    // binary even though the migration step is forward-compatible —
    // read-write open lets routine binary upgrades just work.
    if cfg.catalog_db().exists() {
        Catalog::open_for_write(&cfg.catalog_db(), &cfg.backup_dir())
            .context("preflight catalog schema check failed")?;
    }
    if cfg.papers_catalog_db().exists() {
        Catalog::open_for_write(&cfg.papers_catalog_db(), &cfg.backup_dir())
            .context("preflight papers catalog schema check failed")?;
    }
    // The reference store takes the same step: its reads go through a
    // door that refuses a store behind this build, so one an earlier
    // release wrote is migrated here, after a snapshot of its overlays.
    if cfg.reference_db().exists() {
        bookrack_refs::Refs::open_for_write(&cfg.reference_db(), &cfg.backup_dir())
            .context("preflight reference store schema check failed")?;
    }

    // Library::open — books + papers. Papers warms unconditionally so
    // the first glean into an empty data dir lights up the read path
    // the same way the book side does.
    let search_cfg = LibraryConfig::resolve(cfg.root_config(), profile_model.as_deref()).search;
    let library = match Library::open(
        cfg.corpus_db(),
        cfg.catalog_db(),
        &cfg.lancedb_dir(),
        embedder,
        embed_cfg.model.clone(),
        search_cfg.top_k,
    )
    .await
    {
        Ok(library) => library,
        Err(err) => {
            return Err(judge_open_failure(err, cfg, &embed_cfg, name)
                .await
                .wrap_err("open query library"));
        }
    };
    let papers_embedder = OllamaEmbedClient::new(
        &embed_cfg.ollama_url,
        &embed_cfg.model,
        embed_cfg.request_timeout,
        embed_cfg.max_retries,
        embed_cfg.backoff_base,
    )
    .context("build papers embedding client")?;
    let papers_library = match Library::open(
        cfg.papers_corpus_db(),
        cfg.papers_catalog_db(),
        &cfg.papers_lancedb_dir(),
        papers_embedder,
        embed_cfg.model.clone(),
        search_cfg.top_k,
    )
    .await
    {
        Ok(library) => library.with_kind(bookrack_core::ItemKind::Paper),
        Err(err) => {
            return Err(judge_open_failure(err, cfg, &embed_cfg, name)
                .await
                .wrap_err("open papers query library"));
        }
    };
    let papers_stores = KindStores::from_config(cfg, bookrack_core::ItemKind::Paper)
        .expect("the paper kind has stores of its own");

    let ops = Ops::with_library(
        library,
        cfg.corpus_db(),
        cfg.catalog_db(),
        &cfg.lancedb_dir(),
        cfg.books_dir(),
        cfg.backup_dir(),
    )
    .with_papers(papers_library, papers_stores);
    let ops = match reranker_stage {
        Some(stage) => ops.with_reranker(stage.clone()),
        None => ops,
    };
    // Job templates resolve from this library's own configuration:
    // its `audit-rules/` overlays, its heading patterns, and the
    // embedding model its index profile declares.
    let templates = JobTemplates {
        ingest: build_queue_params_template(cfg, &embed_cfg),
        glean: build_glean_params_template(cfg, &embed_cfg),
    };
    // The library's rows as this mount resolved them, kept on the
    // handle so `daemon.config` reports what is in use rather than what
    // the files say now.
    let config_rows = bookrack_config::library_origins(cfg, profile_model.as_deref());
    Ok(LibraryHandle::with_templates(
        name,
        Arc::clone(&cfg_arc),
        ops,
        templates,
        config_rows,
        mount_guard,
    ))
}

/// Build the [`IngestParams`] template the queue worker reuses for
/// every job.
fn build_queue_params_template(cfg: &Config, embed_cfg: &EmbedConfig) -> IngestParams {
    IngestParams {
        embed: embed_cfg.clone(),
        force: false,
        audit_data: load_table(cfg),
        audit_profile: load_audit_profile(cfg, None),
        heading_patterns: load_table(cfg),
        ..Default::default()
    }
}

/// Run the maintenance job `job` on the library it names, through
/// [`LibraryRegistry::run_maintenance`], with the embedders the library's
/// configuration resolves to when the job runs. Its report becomes the
/// job's `result` ([`crate::control::methods::maintenance::job_result`]);
/// a failure is classified by
/// [`queue::classify_maintenance_error`].
async fn run_maintenance_job(
    registry: &LibraryRegistry<OllamaEmbedClient>,
    daemon: &DaemonConfig,
    job: &queue::QueueJob,
) -> std::result::Result<queue::JobOutcome, queue::JobError> {
    if job.library.is_empty() {
        return Err(queue::JobError::Book(queue::JobFailure::text(
            queue::UNNAMED_JOB_FAILURE,
        )));
    }
    let handle = registry
        .get(&job.library)
        .map_err(|e| queue::JobError::Book(queue::JobFailure::text(format!("registry: {e}"))))?;
    let embedders = crate::embed_helpers::JobEmbedders {
        cfg: handle.cfg(),
        daemon,
    };
    let report = registry
        .run_maintenance(&handle, job.kind, &job.op, &embedders)
        .await
        .map_err(|e| queue::classify_maintenance_error(job, &e))?;
    let result = crate::control::methods::maintenance::job_result(&report, handle.name())
        .map_err(|e| queue::JobError::Book(queue::JobFailure::text(e.message)))?;
    Ok(queue::JobOutcome::Done {
        result: Some(result),
    })
}

/// Overlay the per-job overrides on top of the worker's startup
/// [`IngestParams`] template.
///
/// `force` comes straight off the
/// [`bookrack_core::queue::QueueJob`]. `audit_profile`, when present,
/// triggers a fresh [`load_audit_profile`] for the named built-in so
/// the override actually reaches the pipeline; when absent the
/// template's default profile passes through unchanged.
fn prepare_book_params(
    template: &IngestParams,
    cfg: &Config,
    force: bool,
    audit_profile: Option<&str>,
) -> IngestParams {
    let mut params = template.clone();
    params.force = force;
    if let Some(name) = audit_profile {
        params.audit_profile = load_audit_profile(cfg, Some(name));
    }
    params
}

/// Build the [`GleanParams`] template the queue worker reuses for
/// every paper-side job. Mirrors [`build_queue_params_template`] for
/// the book side: only `force` is patched per-job at dispatch time.
fn build_glean_params_template(cfg: &Config, embed_cfg: &EmbedConfig) -> GleanParams {
    GleanParams {
        embed: embed_cfg.clone(),
        extract_profile: load_audit_profile(cfg, None),
        heading_patterns: load_table(cfg),
        paper_audit_profile: load_audit_profile(cfg, None),
        paper_audit_data: load_table(cfg),
        ..Default::default()
    }
}

/// The static half of a library's status card: where it lives, what it
/// is called, and what it embeds with.
///
/// Derived from one library's [`Config`], so a caller holding a handle
/// builds the card's identity from that library rather than from a
/// bring-up snapshot of the selected one. `mcp_addr` is the exception
/// and is passed in: the listener is a property of the process, not of
/// any library it serves. So is `ollama_url`: the endpoint is the
/// machine's.
pub fn library_info_context(
    cfg: &Config,
    ollama_url: &str,
    embed_model: &str,
    mcp_addr: &str,
) -> LibraryInfoContext {
    LibraryInfoContext {
        data_dir: cfg.data_dir().display().to_string(),
        library_name: cfg.library().map(str::to_string),
        ollama_url: ollama_url.to_string(),
        embed_model_configured: embed_model.to_string(),
        mcp_addr: mcp_addr.to_string(),
    }
}

/// The static half of a library's status card, built from the library a
/// handle names: [`library_info_context`] over `cfg`, with the embedding
/// model taken from the library's effective index profile. Every front
/// end serving `library.info` for a selected library builds the card's
/// identity through this one function, so the identity and the counts
/// on one card always describe the same root. `ollama_url` and
/// `mcp_addr` are process-wide and are passed in by the caller.
///
/// Fails when the library's index profile does not resolve; the error
/// classifies as caller input through the control-plane error map.
pub fn library_info_context_for(
    cfg: &Config,
    ollama_url: &str,
    mcp_addr: &str,
) -> Result<LibraryInfoContext> {
    let model = crate::profile::effective_embed_model(cfg)?;
    Ok(library_info_context(cfg, ollama_url, &model, mcp_addr))
}

/// Aggregate the platform's shutdown signals onto the shared broadcast.
async fn signal_task(
    shutdown_tx: broadcast::Sender<()>,
    triggered: Arc<AtomicBool>,
    event_stream: EventStreamHandle,
) -> Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigint = signal(SignalKind::interrupt()).context("install SIGINT handler")?;
        let mut sigterm = signal(SignalKind::terminate()).context("install SIGTERM handler")?;
        let mut sighup = signal(SignalKind::hangup()).context("install SIGHUP handler")?;
        tokio::select! {
            _ = sigint.recv() => tracing::info!("received SIGINT"),
            _ = sigterm.recv() => tracing::info!("received SIGTERM"),
            _ = sighup.recv() => tracing::info!("received SIGHUP"),
        }
    }
    #[cfg(windows)]
    {
        let mut close =
            tokio::signal::windows::ctrl_close().context("install Ctrl-Close handler")?;
        tokio::select! {
            res = tokio::signal::ctrl_c() => {
                res.context("await Ctrl-C")?;
                tracing::info!("received Ctrl-C");
            }
            _ = close.recv() => tracing::info!("received Ctrl-Close"),
        }
    }
    triggered.store(true, Ordering::SeqCst);
    crate::control::events::initiate_shutdown(&event_stream, &shutdown_tx);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a [`Config`] rooted at a fresh temp directory so the
    /// per-job-override unit tests can call into the audit profile
    /// resolver without depending on the user's data root.
    fn synthetic_cfg() -> (Config, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        (Config::new(dir.path().to_path_buf()), dir)
    }

    #[test]
    fn claim_unique_root_rejects_two_entries_on_one_root() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut seen = HashMap::new();
        assert_eq!(claim_unique_root(&mut seen, dir.path(), "a"), None);
        assert_eq!(
            claim_unique_root(&mut seen, dir.path(), "b").as_deref(),
            Some("a"),
            "the later claimant learns who holds the root"
        );
    }

    #[test]
    fn claim_unique_root_accepts_distinct_roots() {
        let dir_a = tempfile::tempdir().expect("tempdir");
        let dir_b = tempfile::tempdir().expect("tempdir");
        let mut seen = HashMap::new();
        assert_eq!(claim_unique_root(&mut seen, dir_a.path(), "a"), None);
        assert_eq!(claim_unique_root(&mut seen, dir_b.path(), "b"), None);
    }

    #[test]
    fn prepare_book_params_threads_force() {
        let (cfg, _dir) = synthetic_cfg();
        let template = build_queue_params_template(&cfg, &EmbedConfig::default());
        let params = prepare_book_params(&template, &cfg, true, None);
        assert!(params.force);
        // No per-job override: the template's profile passes through.
        assert_eq!(params.audit_profile.name, template.audit_profile.name);
    }

    #[test]
    fn prepare_book_params_overrides_audit_profile_when_set() {
        let (cfg, _dir) = synthetic_cfg();
        let template = build_queue_params_template(&cfg, &EmbedConfig::default());
        let params = prepare_book_params(&template, &cfg, false, Some("strict"));
        // The override resolves through `load_audit_profile`, so the
        // result must be the named built-in -- not the template's
        // baseline profile.
        let expected: bookrack_ops::AuditProfile = load_audit_profile(&cfg, Some("strict"));
        assert_eq!(params.audit_profile.name, expected.name);
        assert_ne!(params.audit_profile.name, template.audit_profile.name);
    }
}
