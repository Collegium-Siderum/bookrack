// SPDX-License-Identifier: Apache-2.0

//! Does a registered library's data root carry the identity the
//! registry cached for it?
//!
//! One judgement for the places a registry entry's root is about to be
//! used: bring-up's eager loop in [`crate::daemon`] and the runtime
//! [`crate::mount::Mounter::mount`], which serve the root, and the
//! commands that write to it from the CLI process with no daemon in
//! between ([`refuse_offline_write`]). `doctor` reads the same
//! judgement ([`bare_root`]).
//!
//! A root whose manifest records the uuid the entry caches is that
//! library, and so is one whose manifest has no cached uuid to compare
//! with. A manifest recording another uuid is another library's root.
//! A root with no manifest is judged by what else it holds:
//!
//! - **No library data** — no catalog on either side — is what an
//!   empty mount point looks like while its volume is not connected:
//!   the directory exists and holds nothing, so an existence check
//!   passes it, and serving it would answer searches with nothing and
//!   write an ingest into the mount point, where the volume covers it
//!   the moment it comes back. Refused, whether or not the entry caches
//!   a uuid.
//! - **Library data on a root the process can write** is the library
//!   with its manifest gone. Refused, naming `libraries reissue`, which
//!   writes it back from what the registry caches.
//! - **Library data on a root the process cannot write** — a read-only
//!   snapshot or optical volume, which `libraries add` registers
//!   without a manifest — is let through with its identity unverified:
//!   no manifest can be written there to check against, and `doctor`
//!   reports the gap. Whether such a root can then be opened is the
//!   stores' to say, not this check's.
//!
//! The check runs before the root is locked or anything is opened, so
//! a refused root is left as it was found; telling the last two cases
//! apart creates and removes one probe file in a root that holds
//! library data. A manifest that cannot be read is not this check's
//! business: `doctor` reports it as unreadable, and refusing on it
//! would block a whole bring-up on one damaged file of a root that is
//! otherwise present.
//!
//! The check returns an [`IdentityFault`], not a finished message. Its
//! reason names the repair and no retry: a daemon closes it with the
//! mount ([`crate::unmounted::close_with_mount`]), and an offline write
//! is closed here, by [`OfflineWriteRefusal`], with running the command
//! again.

use std::path::{Path, PathBuf};

use bookrack_config::{
    Config, ConfigError, LibraryEntry, MANIFEST_FILENAME, library_data_marker, list_libraries,
    load_manifest,
};
use bookrack_core::{Explain, Problem};

use crate::backend_probe::PreflightRefusal;

/// A registered library whose data root does not carry the identity
/// the registry cached for it.
#[derive(Debug, Clone)]
pub(crate) struct IdentityFault {
    library: String,
    root: PathBuf,
    /// The uuid the entry caches, when it caches one. A mismatch is
    /// only judged against one.
    cached: Option<String>,
    kind: FaultKind,
}

#[derive(Debug, Clone)]
enum FaultKind {
    /// The root carries neither a manifest nor library data.
    RootDisconnected,
    /// The root holds library data and no manifest.
    ManifestLost,
    /// The root's manifest records another uuid, under the name it
    /// gives.
    Mismatch { found: String, found_name: String },
}

/// A root the check let through, and how far it could check it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IdentityCheck {
    /// The root carries the identity the entry caches, a manifest with
    /// no cached uuid to compare, or a manifest left to `doctor`
    /// because it cannot be read.
    Passed,
    /// The root holds library data and no manifest, and cannot be
    /// written: nothing tells it apart from another library's data.
    Unverified,
}

impl IdentityCheck {
    /// Log a root let through with its identity unverified, once per
    /// mount.
    pub(crate) fn log_if_unverified(self, library: &str, root: &Path) {
        if self == IdentityCheck::Unverified {
            tracing::warn!(
                library = %library,
                root = %root.display(),
                "a read-only data root carries no identity manifest; its identity is unverified",
            );
        }
    }
}

/// What a data root that carries no identity manifest holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BareRoot {
    /// No library data: a volume that is not connected.
    Empty,
    /// Library data the process can write to: the manifest is gone.
    Lost,
    /// Library data on a root the process cannot write to.
    ReadOnly,
}

/// Judge a root that carries no identity manifest by what else it
/// holds. Probes writability only for a root holding library data.
pub(crate) fn bare_root(root: &Path) -> BareRoot {
    if library_data_marker(root).is_none() {
        BareRoot::Empty
    } else if bookrack_obs::probe_writable(root) {
        BareRoot::Lost
    } else {
        BareRoot::ReadOnly
    }
}

impl IdentityFault {
    /// The three-part reason a daemon gives, its hint naming the repair
    /// and no retry.
    pub(crate) fn problem(&self) -> Problem {
        self.worded("serve")
    }

    /// The three-part reason with `verb` as what cannot be done to the
    /// library.
    fn worded(&self, verb: &str) -> Problem {
        let cached = self.cached.as_deref();
        match &self.kind {
            FaultKind::RootDisconnected => {
                root_disconnected_problem(verb, &self.library, &self.root, cached)
            }
            FaultKind::ManifestLost => {
                manifest_lost_problem(verb, &self.library, &self.root, cached)
            }
            FaultKind::Mismatch { found, found_name } => identity_mismatch_problem(
                verb,
                &self.library,
                &self.root,
                cached.unwrap_or_default(),
                found,
                found_name,
            ),
        }
    }

    /// The fault as the preflight refusal a runtime mount returns, its
    /// reason as [`IdentityFault::problem`] words it.
    pub(crate) fn refusal(&self) -> PreflightRefusal {
        PreflightRefusal {
            library: self.library.clone(),
            problem: self.problem(),
        }
    }
}

/// Fault `root` when it is not the library `entry` registers, by the
/// judgement the module header describes. `root` is the resolved form
/// of the entry's data root; the entry supplies the name and the cached
/// uuid.
pub(crate) fn verify_registered_identity(
    entry: &LibraryEntry,
    root: &Path,
) -> Result<IdentityCheck, IdentityFault> {
    let kind = match load_manifest(root) {
        Ok(Some(manifest)) => match entry.uuid.as_deref() {
            Some(cached) if cached != manifest.uuid => FaultKind::Mismatch {
                found: manifest.uuid,
                found_name: manifest.name,
            },
            _ => return Ok(IdentityCheck::Passed),
        },
        Ok(None) => match bare_root(root) {
            BareRoot::Empty => FaultKind::RootDisconnected,
            BareRoot::Lost => FaultKind::ManifestLost,
            BareRoot::ReadOnly => return Ok(IdentityCheck::Unverified),
        },
        Err(_) => return Ok(IdentityCheck::Passed),
    };
    Err(IdentityFault {
        library: entry.name.clone(),
        root: root.to_path_buf(),
        cached: entry.uuid.clone(),
        kind,
    })
}

/// The registry entry for `name`, read from the registry the
/// environment names. `Ok(None)` when no registry exists or none
/// carries the name — a resolution that succeeded a moment ago and an
/// entry that is gone now is a registry rewritten underneath the
/// daemon, which is not this check's fault to report.
pub(crate) fn registry_entry(name: &str) -> Result<Option<LibraryEntry>, ConfigError> {
    // root identity: registry
    Ok(bookrack_config::list_libraries()?
        .and_then(|entries| entries.into_iter().find(|entry| entry.name == name)))
}

/// A write from the CLI process refused before it touched the root: the
/// root carries no manifest and no library data, has lost its manifest,
/// or carries a manifest recording another uuid than the registry
/// caches.
#[derive(Debug, Clone)]
pub struct OfflineWriteRefusal(IdentityFault);

impl std::fmt::Display for OfflineWriteRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0.worded("write to").summary)
    }
}

impl std::error::Error for OfflineWriteRefusal {}

impl Explain for OfflineWriteRefusal {
    fn explain(&self) -> Problem {
        let mut problem = self.0.worded("write to");
        if let Some(hint) = problem.data.hint.take() {
            problem.data.hint = Some(format!("{hint} Then run this command again."));
        }
        problem
    }
}

/// Refuse a write to the root `config` resolved, when it is not the
/// library the registry entry it was resolved from registers. A
/// configuration built directly names no library, so no entry vouches
/// for its root and it passes; so does a name the registry no longer
/// carries. A root let through unverified passes too: whatever the
/// write does, the root's own permissions decide it.
///
/// A registry that cannot be read is an error, not a pass: the
/// resolution that produced `config` read the same file a moment ago.
pub fn refuse_offline_write(config: &Config) -> eyre::Result<()> {
    let Some(name) = config.library() else {
        return Ok(());
    };
    // root identity: registry; the offline gate looks its entry up here
    let entry = list_libraries()?
        .unwrap_or_default()
        .into_iter()
        .find(|entry| entry.name == name);
    match entry {
        Some(entry) => verify_registered_identity(&entry, config.data_dir())
            .map(|_| ())
            .map_err(|fault| OfflineWriteRefusal(fault).into()),
        None => Ok(()),
    }
}

/// [`refuse_offline_write`] for a caller that took the root straight
/// from a registry entry: the entry's own data root is judged.
pub fn refuse_offline_write_to(entry: &LibraryEntry) -> Result<(), OfflineWriteRefusal> {
    verify_registered_identity(entry, &entry.data_dir)
        .map(|_| ())
        .map_err(OfflineWriteRefusal)
}

/// Whether the identity check lets the registered library `entry`
/// through at `root` unverified: a read-only root holding library data
/// and no manifest.
pub(crate) fn passes_unverified(entry: &LibraryEntry, root: &Path) -> bool {
    matches!(
        verify_registered_identity(entry, root),
        Ok(IdentityCheck::Unverified)
    )
}

/// The three-part refusal for a root with neither a manifest nor
/// library data: the detail what the registry expected to find there
/// and what the directory looks like instead, the hint the volume
/// coming back. An unconnected volume is not a move, so no move is
/// offered. An entry that caches no uuid may also name a root meant to
/// start empty, so its hint adds the registration that writes the
/// manifest, after the volume.
fn root_disconnected_problem(verb: &str, name: &str, root: &Path, cached: Option<&str>) -> Problem {
    let hint = match cached {
        Some(_) => "Reconnect the volume that holds it.".to_string(),
        None => format!(
            "Reconnect the volume that holds it. If the library is meant to start empty there, \
             give it a manifest with `bookrack libraries add {name} {}`.",
            root.display()
        ),
    };
    let detail = match cached {
        Some(cached) => format!(
            "The registry records uuid {cached} for \"{name}\" at '{}', but neither a \
             {MANIFEST_FILENAME} nor library data is there.",
            root.display()
        ),
        None => format!(
            "Neither a {MANIFEST_FILENAME} nor library data is at '{}', where the registry \
             records \"{name}\".",
            root.display()
        ),
    };
    Problem::new(format!(
        "cannot {verb} library \"{name}\": its data root carries no identity manifest"
    ))
    .detail(format!(
        "{detail} An empty mount point whose volume is not connected looks exactly like this."
    ))
    .hint(hint)
}

/// The three-part refusal for a root that holds library data and no
/// manifest: the detail what is there and what the registry caches,
/// the hint the reissue that writes the manifest back.
fn manifest_lost_problem(verb: &str, name: &str, root: &Path, cached: Option<&str>) -> Problem {
    let detail = match cached {
        Some(cached) => format!(
            "The registry records uuid {cached} for \"{name}\" at '{}', which holds library \
             data but no {MANIFEST_FILENAME}.",
            root.display()
        ),
        None => format!(
            "'{}' holds library data but no {MANIFEST_FILENAME}, and the registry caches no \
             uuid for \"{name}\".",
            root.display()
        ),
    };
    Problem::new(format!(
        "cannot {verb} library \"{name}\": its identity manifest is missing"
    ))
    .detail(detail)
    .hint(format!(
        "Rewrite it from the registry with `bookrack libraries reissue {name}`."
    ))
}

/// The three-part refusal for a manifest recording another uuid: the
/// detail names both sides, the hint the two readings — the root is
/// this library under a refreshed identity, or another library's
/// volume is mounted where this one's belongs.
fn identity_mismatch_problem(
    verb: &str,
    name: &str,
    root: &Path,
    cached: &str,
    found: &str,
    found_name: &str,
) -> Problem {
    Problem::new(format!(
        "cannot {verb} library \"{name}\": the identity manifest at its data root records \
         another uuid"
    ))
    .detail(format!(
        "The registry records uuid {cached} for \"{name}\"; the manifest at '{}' records uuid \
         {found} under the name \"{found_name}\".",
        root.display()
    ))
    .hint(format!(
        "If this root is \"{name}\", refresh the registry's cached identity with `bookrack \
         libraries add {name} {root}`; if another library's volume is mounted here, reconnect \
         the one that holds \"{name}\".",
        root = root.display(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use bookrack_config::{LibraryKind, new_manifest, write_manifest};

    fn entry(name: &str, root: &Path, uuid: Option<&str>) -> LibraryEntry {
        LibraryEntry {
            name: name.to_string(),
            data_dir: root.to_path_buf(),
            kind: LibraryKind::Test,
            description: None,
            index_profile: None,
            created_at: None,
            uuid: uuid.map(str::to_string),
            mount_at_start: true,
        }
    }

    fn hint(problem: &Problem) -> &str {
        problem.data.hint.as_deref().expect("hint")
    }

    /// A root holding a catalog, the library data the judgement keys on.
    fn with_library_data(root: &Path) {
        std::fs::write(root.join("catalog.db"), b"").expect("seed a catalog");
    }

    const UUID: &str = "01890a5d-0000-7000-8000-000000000000";

    #[test]
    fn a_manifest_with_nothing_cached_to_compare_passes() {
        let root = tempfile::tempdir().expect("tempdir");
        write_manifest(root.path(), &new_manifest("alpha", LibraryKind::Test, None))
            .expect("write manifest");
        let e = entry("alpha", root.path(), None);
        assert_eq!(
            verify_registered_identity(&e, root.path()).expect("passes"),
            IdentityCheck::Passed
        );
    }

    #[test]
    fn a_manifest_carrying_the_cached_uuid_passes() {
        let root = tempfile::tempdir().expect("tempdir");
        let manifest = new_manifest("alpha", LibraryKind::Test, None);
        write_manifest(root.path(), &manifest).expect("write manifest");
        let e = entry("alpha", root.path(), Some(&manifest.uuid));
        assert_eq!(
            verify_registered_identity(&e, root.path()).expect("passes"),
            IdentityCheck::Passed
        );
    }

    /// An empty root is an unconnected volume whether or not the entry
    /// caches a uuid; the hint names the volume first, and only an entry
    /// that caches none is offered the registration that writes a
    /// manifest.
    #[test]
    fn a_bare_root_is_refused_as_an_unconnected_volume_with_or_without_a_cached_uuid() {
        for cached in [Some(UUID), None] {
            let root = tempfile::tempdir().expect("tempdir");
            let e = entry("alpha", root.path(), cached);
            let fault =
                verify_registered_identity(&e, root.path()).expect_err("a bare root is refused");
            let refusal = fault.refusal();
            assert_eq!(refusal.library, "alpha");
            assert_eq!(
                refusal.problem.summary,
                "cannot serve library \"alpha\": its data root carries no identity manifest",
                "{cached:?}"
            );
            let hint = hint(&refusal.problem);
            assert!(
                hint.starts_with("Reconnect the volume that holds it."),
                "{cached:?}: {hint}"
            );
            assert_eq!(
                hint.contains(&format!(
                    "`bookrack libraries add alpha {}`",
                    root.path().display()
                )),
                cached.is_none(),
                "{cached:?}: {hint}"
            );
            assert!(!hint.contains("--repoint"), "{cached:?}: {hint}");
            let detail = refusal.problem.data.detail.as_deref().expect("detail");
            assert_eq!(detail.contains(UUID), cached.is_some(), "{detail}");
        }
    }

    /// A root holding library data and no manifest has lost it: the
    /// hint names the reissue, not the volume and not a move.
    #[test]
    fn a_root_holding_library_data_without_a_manifest_has_lost_it() {
        for marker in ["catalog.db", "papers_catalog.db"] {
            for cached in [Some(UUID), None] {
                let root = tempfile::tempdir().expect("tempdir");
                std::fs::write(root.path().join(marker), b"").expect("seed a catalog");
                let e = entry("alpha", root.path(), cached);
                let problem = verify_registered_identity(&e, root.path())
                    .expect_err("a lost manifest is refused")
                    .problem();
                assert_eq!(
                    problem.summary,
                    "cannot serve library \"alpha\": its identity manifest is missing",
                    "{marker} {cached:?}"
                );
                assert_eq!(
                    hint(&problem),
                    "Rewrite it from the registry with `bookrack libraries reissue alpha`.",
                    "{marker} {cached:?}"
                );
            }
        }
    }

    /// A read-only root holding library data cannot be given a manifest
    /// to check, so it passes unverified, and the probe leaves nothing
    /// behind.
    #[cfg(unix)]
    #[test]
    fn a_read_only_root_holding_library_data_passes_unverified() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().expect("tempdir");
        with_library_data(root.path());
        let e = entry("alpha", root.path(), Some(UUID));
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o555))
            .expect("make the root read-only");
        let check = verify_registered_identity(&e, root.path());
        let unverified = passes_unverified(&e, root.path());
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o755))
            .expect("make the root writable again");

        assert_eq!(check.expect("passes"), IdentityCheck::Unverified);
        assert!(unverified);
        let names: Vec<_> = std::fs::read_dir(root.path())
            .expect("read the root")
            .map(|e| e.expect("entry").file_name())
            .collect();
        assert_eq!(names, ["catalog.db"]);
    }

    /// The reason names the repair and stops there: the retry depends
    /// on whether a daemon is serving, which only the caller knows.
    #[test]
    fn no_reason_names_a_retry() {
        let bare = tempfile::tempdir().expect("tempdir");
        let lost = tempfile::tempdir().expect("tempdir");
        with_library_data(lost.path());
        for root in [bare.path(), lost.path()] {
            let e = entry("beta", root, Some("u"));
            let problem = verify_registered_identity(&e, root)
                .expect_err("refused")
                .problem();
            assert!(
                problem.summary.starts_with("cannot serve library \"beta\""),
                "{problem:?}"
            );
            assert!(!hint(&problem).contains("libraries mount"), "{problem:?}");
            assert!(!hint(&problem).contains("start the daemon"), "{problem:?}");
        }
    }

    #[test]
    fn a_manifest_with_another_uuid_names_both_sides() {
        let root = tempfile::tempdir().expect("tempdir");
        let present = new_manifest("other", LibraryKind::Test, None);
        write_manifest(root.path(), &present).expect("write manifest");
        let e = entry("alpha", root.path(), Some(UUID));
        let fault =
            verify_registered_identity(&e, root.path()).expect_err("a different uuid is refused");
        let problem = fault.problem();
        assert!(problem.summary.contains("another uuid"), "{problem:?}");
        let detail = problem.data.detail.as_deref().expect("detail");
        assert!(detail.contains(UUID), "{detail}");
        assert!(detail.contains(&present.uuid), "{detail}");
        assert!(detail.contains("\"other\""), "{detail}");
    }

    #[test]
    fn a_mismatchs_hint_names_both_readings_and_no_retry() {
        let root = tempfile::tempdir().expect("tempdir");
        write_manifest(root.path(), &new_manifest("other", LibraryKind::Test, None))
            .expect("write manifest");
        let e = entry("alpha", root.path(), Some("u"));
        let fault =
            verify_registered_identity(&e, root.path()).expect_err("a different uuid is refused");
        let problem = fault.problem();
        assert!(
            problem
                .summary
                .starts_with("cannot serve library \"alpha\""),
            "{problem:?}"
        );
        let hint = hint(&problem);
        assert!(hint.starts_with("If this root is \"alpha\""), "{hint}");
        assert!(
            hint.ends_with("reconnect the one that holds \"alpha\"."),
            "{hint}"
        );
    }

    /// An offline write says what it could not do, keeps the daemon's
    /// detail and repair, and closes with the one retry that fits a
    /// command run from the CLI process.
    #[test]
    fn an_offline_write_names_writing_and_closes_with_running_the_command_again() {
        let bare = tempfile::tempdir().expect("tempdir");
        let lost = tempfile::tempdir().expect("tempdir");
        with_library_data(lost.path());
        let foreign = tempfile::tempdir().expect("tempdir");
        write_manifest(
            foreign.path(),
            &new_manifest("other", LibraryKind::Test, None),
        )
        .expect("write manifest");
        for (root, tail) in [
            (bare.path(), "its data root carries no identity manifest"),
            (lost.path(), "its identity manifest is missing"),
            (
                foreign.path(),
                "the identity manifest at its data root records another uuid",
            ),
        ] {
            let e = entry("alpha", root, Some("u"));
            let refusal = refuse_offline_write_to(&e).expect_err("the root is refused");
            let served = verify_registered_identity(&e, root)
                .expect_err("the root is refused")
                .problem();
            let problem = refusal.explain();
            assert_eq!(
                problem.summary,
                format!("cannot write to library \"alpha\": {tail}")
            );
            assert_eq!(refusal.to_string(), problem.summary);
            assert_eq!(problem.data.detail, served.data.detail);
            assert_eq!(
                hint(&problem),
                format!("{} Then run this command again.", hint(&served))
            );
        }
    }

    #[test]
    fn an_unreadable_manifest_is_left_to_doctor() {
        let root = tempfile::tempdir().expect("tempdir");
        std::fs::write(root.path().join(MANIFEST_FILENAME), "not = valid = toml")
            .expect("seed a malformed manifest");
        let e = entry("alpha", root.path(), Some("u"));
        assert_eq!(
            verify_registered_identity(&e, root.path()).expect("passes"),
            IdentityCheck::Passed
        );
    }
}
