// SPDX-License-Identifier: Apache-2.0

//! Runtime mounting: add a registered library to the set a running
//! daemon serves, and take one back out.
//!
//! Bring-up decides its mount set once, in [`crate::daemon`], and this
//! module runs the same sequence one library at a time afterwards:
//! resolve the library's configuration through the registry, refuse a
//! root that does not carry the identity the entry cached, refuse a
//! root another mount already claims, probe the embed backend, take the
//! root's exclusive lock, take the library's reranker slot, open the
//! handle, and put it in the registry.
//!
//! Both directions keep the registry's record of the libraries it does
//! not serve current: an unmount records the library as unmounted by
//! the operator, and a refused mount records its reason, replacing the
//! one the record held. A call naming the library then reads why it is
//! not served rather than finding the name unknown.
//!
//! The root lock travels as the handle's
//! [`bookrack_ops::registry::MountGuard`], so unmounting hands the lock
//! to the last caller still holding the handle rather than dropping it
//! the moment the name leaves the registry. The reranker slot travels as
//! the registry entry's [`bookrack_ops::registry::MountLease`] instead:
//! unmounting hands it back at once, and the caller gives it up.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use bookrack_config::{Config, DaemonConfig, LibrarySelection};
use bookrack_core::Problem;
use bookrack_embed::OllamaEmbedClient;
use bookrack_ops::registry::{
    LibraryRegistry, MountGuard, MountLease, Mounted, RegistryError, UnmountedLibrary,
};
use bookrack_session::{RootLock, is_root_lock_conflict, root_lock_path};

use crate::backend_probe::PreflightRefusal;

/// Why a runtime mount or unmount was refused.
///
/// The variants split by what the caller can do about them, which is
/// also how [`crate::control::error_map`] picks a wire code: a name the
/// registry does not carry and a name already mounted are caller input,
/// a failed consistency check is a refusal with its own three-part
/// diagnostic, and anything else is a fault the caller cannot repair.
#[derive(Debug, thiserror::Error)]
pub enum MountRefusal {
    /// The name is not in the on-disk registry, or its entry cannot be
    /// resolved to a data root.
    #[error("library '{library}': {source}")]
    Unresolvable {
        /// The library the caller asked to mount.
        library: String,
        /// Why the registry entry did not resolve. Boxed to keep the
        /// refusal small on every `Result` that carries it.
        source: Box<bookrack_config::ConfigError>,
    },

    /// The registry refused the operation — already mounted, or not
    /// mounted at all.
    #[error(transparent)]
    Registry(#[from] RegistryError),

    /// A consistency check refused the mount: a root another mounted
    /// library already claims, an embed backend that cannot serve, or a
    /// reranker backend that cannot be had.
    #[error("library '{library}': {}", .problem.summary)]
    Refused {
        /// The library the check refused.
        library: String,
        /// The three-part diagnostic for the refusal.
        problem: Problem,
    },

    /// The library's data root is held by another process.
    #[error("library '{library}': {}", .problem.summary)]
    RootLocked {
        /// The library whose root could not be taken.
        library: String,
        /// The three-part diagnostic for the conflict.
        problem: Problem,
    },

    /// Opening the library's stores failed.
    #[error(transparent)]
    BringUp(#[from] eyre::Report),
}

impl From<PreflightRefusal> for MountRefusal {
    fn from(e: PreflightRefusal) -> Self {
        MountRefusal::Refused {
            library: e.library,
            problem: e.problem,
        }
    }
}

/// What an unmount has to know about the daemon around it.
///
/// Read by the handler from its own context and passed in, rather than
/// reached for here: the mounter owns the registry, and the two facts
/// below belong to the bring-up snapshot and the queue, which it does
/// not.
#[derive(Debug, Clone, Copy, Default)]
pub struct UnmountFacts<'a> {
    /// The library this daemon came up under, `None` for a root
    /// selected by path — which has no registry name to be.
    pub primary: Option<&'a str>,
    /// How many jobs against the library are pending or running.
    pub queued_jobs: usize,
}

/// Drop-only owner of a host's whole mounted set.
///
/// With each root's lock riding on its library's handle, the registry
/// has as many `Arc` holders as there are tasks carrying a
/// [`crate::control::methods::MethodContext`] — so no one of them
/// dropping releases anything, and a host that dies without an orderly
/// shutdown would hold its roots until the last spawned task noticed.
/// This guard restores the single owner: dropping it takes every
/// library out of the registry, and each root is released as soon as
/// the last caller still using that library is done.
pub struct MountedSet(Arc<LibraryRegistry<OllamaEmbedClient>>);

impl MountedSet {
    /// Bind the guard to the registry whose mounts it releases.
    pub fn new(registry: Arc<LibraryRegistry<OllamaEmbedClient>>) -> MountedSet {
        MountedSet(registry)
    }
}

impl Drop for MountedSet {
    fn drop(&mut self) {
        let names = match self.0.list() {
            Ok(rows) => rows,
            // A poisoned map cannot be walked; the roots are released
            // when the process exits, which a poisoned lock implies is
            // about to happen anyway.
            Err(_) => return,
        };
        for row in names {
            let _ = self.0.unmount(&row.name);
        }
    }
}

/// The daemon-side capability to change the mounted set.
///
/// Holds what a mount needs and a [`crate::control::methods::MethodContext`]
/// does not carry on its own: the reranker slots a library takes its
/// backend from, and the registry itself.
pub struct Mounter {
    registry: Arc<LibraryRegistry<OllamaEmbedClient>>,
    rerank_slots: Arc<crate::rerank_slots::RerankSlots>,
    daemon_config: Arc<DaemonConfig>,
}

impl Mounter {
    /// Bind a mounter to the registry it maintains.
    pub fn new(
        registry: Arc<LibraryRegistry<OllamaEmbedClient>>,
        rerank_slots: Arc<crate::rerank_slots::RerankSlots>,
        daemon_config: Arc<DaemonConfig>,
    ) -> Mounter {
        Mounter {
            registry,
            rerank_slots,
            daemon_config,
        }
    }

    /// Whether `name` is in the mounted set right now.
    pub fn is_mounted(&self, name: &str) -> bool {
        self.registry.get(Some(name)).is_ok()
    }

    /// Open a registered library and add it to the served set.
    ///
    /// Runs bring-up's checks in bring-up's order, so a library that
    /// starts cleanly also mounts cleanly and the two paths refuse the
    /// same inputs with the same wording. A refusal's reason names the
    /// repair and no retry, as bring-up's does before it records a
    /// skip; the control plane closes it with the mount command when it
    /// maps the refusal. `name` must already be in the
    /// on-disk registry: resolution goes through
    /// [`Config::resolve`]'s named-selection branch, so the root is the
    /// one the registry declares.
    ///
    /// A refusal of a registered library is recorded as the reason it
    /// is not served, worded as the control plane answers the mount;
    /// see [`Self::record_refusal`].
    pub async fn mount(&self, name: &str) -> Result<(), MountRefusal> {
        let result = self.open_and_mount(name).await;
        if let Err(refusal) = &result {
            self.record_refusal(name, refusal);
        }
        result
    }

    /// The steps of [`Self::mount`], each refusing on its own.
    async fn open_and_mount(&self, name: &str) -> Result<(), MountRefusal> {
        if self.is_mounted(name) {
            return Err(RegistryError::AlreadyMounted {
                name: name.to_string(),
            }
            .into());
        }

        let unresolvable = |source| MountRefusal::Unresolvable {
            library: name.to_string(),
            source: Box::new(source),
        };
        let cfg = Arc::new(
            // root identity: mount-checked; verify_registered_identity below
            Config::resolve(&LibrarySelection {
                library: Some(name.to_string()),
            })
            .map_err(unresolvable)?,
        );
        if let Some(entry) = crate::identity_check::registry_entry(name).map_err(unresolvable)? {
            crate::identity_check::verify_registered_identity(&entry, cfg.data_dir())
                .map_err(|fault| fault.refusal())?;
        }

        self.claim_root(name, &cfg)?;
        let mounts = [(name.to_string(), Arc::clone(&cfg))];
        crate::backend_probe::preflight_embed_backends(&mounts, &self.daemon_config).await?;

        let guard = self.lock_root(name, &cfg)?;
        let acquired = self
            .rerank_slots
            .acquire_for(name, &cfg)
            .await
            .map_err(|problem| MountRefusal::Refused {
                library: name.to_string(),
                problem,
            })?;
        // From here on a failure gives the slot back before it returns.
        let handle = match crate::daemon::build_library_handle(
            cfg,
            &self.daemon_config,
            name,
            acquired.as_ref().map(|acquired| &acquired.stage),
            guard,
        )
        .await
        {
            Ok(handle) => handle,
            Err(err) => {
                if let Some(acquired) = acquired {
                    self.rerank_slots.release(acquired.lease).await;
                }
                return Err(err.into());
            }
        };
        let entry = Mounted {
            handle,
            lease: acquired.map(|acquired| acquired.lease.into_mount_lease()),
        };
        if let Err((err, lease)) = self.registry.mount_leased(entry) {
            if let Some(lease) = lease {
                self.rerank_slots.release_mount_lease(lease).await;
            }
            return Err(err.into());
        }
        Ok(())
    }

    /// Record why a mount of `name` was refused, replacing whatever the
    /// record held for the library, so a call naming it reads this
    /// mount's reason. A refusal the registry worded — the name is
    /// already mounted — records nothing, and neither does a name the
    /// registry file does not carry, or a file that cannot be read: such
    /// a name is an unknown library and stays one.
    fn record_refusal(&self, name: &str, refusal: &MountRefusal) {
        let Some(reason) = crate::control::error_map::mount_record_reason(name, refusal) else {
            return;
        };
        let Ok(Some(entry)) = crate::identity_check::registry_entry(name) else {
            return;
        };
        let record = UnmountedLibrary::new(name, entry.data_dir, reason);
        if let Err(err) = self.registry.record_unmounted(record) {
            tracing::warn!(
                library = %name,
                error = %bookrack_core::error_chain(&err),
                "could not record why a mount was refused",
            );
        }
    }

    /// Take a library out of the served set and hand its entry back.
    ///
    /// Dropping the returned handle asks for the root lock to be
    /// released; the release itself happens when the last caller still
    /// holding that handle is done with it. The lease is the caller's
    /// to give up with [`Self::release`], outside any lock it holds:
    /// giving up the last lease on a backend waits for it to stop.
    ///
    /// Three libraries are refused, each because unmounting it would
    /// leave the daemon describing something it no longer serves:
    ///
    /// * the **primary** — the daemon's identity is a bring-up fact, so
    ///   the `status` card would go on naming a library that left;
    /// * the **last mounted library** — a daemon serves at least one;
    /// * a library with **queued work** — a pending or running job
    ///   against it would burn on the next pull, and the operator would
    ///   see a failed ingest rather than a refused unmount.
    ///
    /// The registry default is not protected: the registry routes an
    /// unnamed call by what is mounted, and refuses it while the
    /// declared default is not, so taking the default out costs the
    /// unnamed route rather than breaking it.
    ///
    /// The library leaves the served set and enters the record of
    /// unserved libraries in one step, as unmounted by the operator.
    pub fn unmount(
        &self,
        name: &str,
        facts: UnmountFacts<'_>,
    ) -> Result<Mounted<OllamaEmbedClient>, MountRefusal> {
        // Resolve first: a name the daemon does not serve gets the
        // "unknown library" refusal rather than one of the three below,
        // which would describe a library that is not there.
        self.registry
            .get(Some(name))
            .map_err(MountRefusal::Registry)?;

        if facts.primary == Some(name) {
            return Err(MountRefusal::Refused {
                library: name.to_string(),
                problem: Problem::new("cannot unmount the library the daemon came up under")
                    .detail(
                        "The daemon's identity — what `bookrack status` reports as its \
                         library and data root — is fixed at bring-up, so unmounting this \
                         one would leave the status card describing a library that is no \
                         longer served."
                            .to_string(),
                    )
                    .hint(
                        "Stop the daemon with `bookrack quit` and start it under another \
                         library; changing which library a daemon is identified by means \
                         changing the daemon."
                            .to_string(),
                    ),
            });
        }

        if self.registry.len() == 1 {
            return Err(MountRefusal::Refused {
                library: name.to_string(),
                problem: Problem::new("cannot unmount the last mounted library")
                    .detail(
                        "A daemon serves at least one library; with this one gone it would \
                         answer for none."
                            .to_string(),
                    )
                    .hint(
                        "Use `bookrack quit` to stop the daemon, or mount another library \
                         first with `bookrack libraries mount <name>`."
                            .to_string(),
                    ),
            });
        }

        // Pending and running both, not running alone: a pending job
        // left behind starts after the handle is gone and fails, which
        // is the silent loss this refusal exists to prevent.
        let queued = facts.queued_jobs;
        if queued > 0 {
            return Err(MountRefusal::Refused {
                library: name.to_string(),
                problem: Problem::new("cannot unmount a library with queued work")
                    .detail(format!(
                        "{queued} job(s) against this library are pending or running; \
                         each would fail on its next pull once the library stops being \
                         served.",
                    ))
                    .hint(
                        "Wait for the queue to drain, or drop the pending jobs with \
                         `bookrack queue clear`, then unmount."
                            .to_string(),
                    ),
            });
        }

        Ok(self
            .registry
            .unmount_and_record(name, crate::unmounted::unmounted_by_operator(name))?)
    }

    /// Refuse a root another mounted library already serves, with the
    /// judgement bring-up makes at startup: two names on one root is a
    /// registry to fix, not a state to serve.
    fn claim_root(&self, name: &str, cfg: &Config) -> Result<(), MountRefusal> {
        let root = canonical(cfg.data_dir());
        let mounted = self
            .registry
            .list()
            .map_err(MountRefusal::Registry)?
            .into_iter()
            .map(|row| (canonical(&row.data_dir), row.name))
            .collect::<HashMap<PathBuf, String>>();
        if let Some(previous) = mounted.get(&root) {
            return Err(MountRefusal::Refused {
                library: name.to_string(),
                problem: duplicate_root_problem(previous, cfg.data_dir()),
            });
        }
        Ok(())
    }

    /// Give up the lease an unmount handed back.
    pub async fn release(&self, lease: MountLease) {
        self.rerank_slots.release_mount_lease(lease).await;
    }

    /// Take the data root's exclusive lock, or explain who holds it.
    ///
    /// A root that cannot host a lock file at all is served unlocked,
    /// exactly as bring-up serves it: read-only media have no writers
    /// to exclude. Such a library mounts with no guard, and unmounting
    /// it has no lock to release.
    fn lock_root(&self, name: &str, cfg: &Config) -> Result<Option<MountGuard>, MountRefusal> {
        match RootLock::acquire(cfg.data_dir(), std::process::id(), "daemon") {
            Ok(lock) => {
                tracing::info!(
                    library = %name,
                    path = %root_lock_path(cfg.data_dir()).display(),
                    "bookrack data root lock acquired",
                );
                Ok(Some(Arc::new(lock) as MountGuard))
            }
            Err(err) if is_root_lock_conflict(&err) => Err(MountRefusal::RootLocked {
                library: name.to_string(),
                problem: root_locked_problem(&err),
            }),
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    library = %name,
                    root = %cfg.data_dir().display(),
                    "data root lock could not be created; serving the root unlocked",
                );
                Ok(None)
            }
        }
    }
}

/// The refusal for a root another served library already claims:
/// bring-up and a runtime mount read it out alike.
pub(crate) fn duplicate_root_problem(previous: &str, root: &std::path::Path) -> Problem {
    Problem::new("cannot mount two libraries on one data root")
        .detail(format!(
            "Library {previous:?} is already served from {}.",
            root.display(),
        ))
        .hint(
            "Registry entries have to name distinct roots. Run `bookrack libraries list` to \
             see what each entry points at, then repoint or remove one of them.",
        )
}

/// The refusal for a root another process holds the lock on; `err` is
/// the lock conflict, whose chain names the holder.
pub(crate) fn root_locked_problem(err: &eyre::Report) -> Problem {
    Problem::new("cannot lock the library's data root")
        .detail(format!("{err:#}"))
        .hint(
            "Another process holds the root. Stop whatever is using it — a second daemon, \
             or an offline destructive command.",
        )
}

/// A path compared by identity where the filesystem can answer, by
/// spelling where it cannot — the same fallback bring-up's duplicate
/// check uses.
fn canonical(root: &std::path::Path) -> PathBuf {
    std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;
    use bookrack_ops::Ops;
    use bookrack_ops::registry::{JobTemplates, LibraryHandle};

    /// A catalog-only handle whose mount guard is the real root lock
    /// on `dir`, so releasing it is observable as the lock becoming
    /// takeable again.
    fn locked_handle(name: &str, dir: &std::path::Path) -> Arc<LibraryHandle<OllamaEmbedClient>> {
        let ops = Ops::<OllamaEmbedClient>::catalog_only(
            dir.join("corpus.db"),
            dir.join("catalog.db"),
            &dir.join("lancedb"),
            dir.join("books"),
            dir.join("backup"),
        );
        let cfg = Arc::new(Config::new(dir.to_path_buf()));
        let lock =
            RootLock::acquire(dir, std::process::id(), "daemon").expect("take the root lock");
        let guard: MountGuard = Arc::new(lock);
        LibraryHandle::with_templates(
            name,
            cfg,
            ops,
            JobTemplates::default(),
            Vec::new(),
            Some(guard),
        )
    }

    /// `Drop` walks the registry's listing. A listing that treated an
    /// unroutable unnamed call as its own failure would return early on
    /// a two-library set with no default and leave both roots locked.
    #[test]
    fn dropping_the_mounted_set_unmounts_every_library_without_a_default() {
        let a = tempfile::tempdir().expect("tempdir");
        let b = tempfile::tempdir().expect("tempdir");
        let registry = LibraryRegistry::from_handles(
            [locked_handle("a", a.path()), locked_handle("b", b.path())],
            None,
        )
        .expect("two libraries, no default");
        let observer = Arc::clone(&registry);

        drop(MountedSet::new(registry));

        assert!(
            observer.is_empty(),
            "every library leaves the registry on drop"
        );
        for root in [a.path(), b.path()] {
            RootLock::acquire(root, std::process::id(), "daemon")
                .expect("the root lock is released once its library is unmounted");
        }
    }

    /// A one-library daemon keeps its library: with no default rule to
    /// catch it, the last mounted library has a refusal of its own.
    #[test]
    fn unmount_refuses_the_last_mounted_library() {
        let only = tempfile::tempdir().expect("tempdir");
        let registry = LibraryRegistry::from_handles([locked_handle("only", only.path())], None)
            .expect("one library");
        let daemon = crate::cmd::test_fixtures::test_daemon();
        let mounter = Mounter::new(
            Arc::clone(&registry),
            crate::rerank_slots::RerankSlots::new(
                &daemon.reranker,
                only.path().to_path_buf(),
                None,
            ),
            Arc::new(daemon),
        );
        let facts = UnmountFacts {
            primary: None,
            queued_jobs: 0,
        };
        match mounter.unmount("only", facts) {
            Err(MountRefusal::Refused { library, problem }) => {
                assert_eq!(library, "only");
                assert!(problem.summary.contains("last"), "{}", problem.summary);
                let hint = problem.data.hint.expect("hint");
                assert!(hint.contains("bookrack quit"), "{hint}");
                assert!(hint.contains("libraries mount"), "{hint}");
            }
            Err(other) => panic!("expected a refusal, got {other:?}"),
            Ok(_) => panic!("the last mounted library must not unmount"),
        }
        assert_eq!(registry.len(), 1, "a refused unmount changes nothing");
    }
}
