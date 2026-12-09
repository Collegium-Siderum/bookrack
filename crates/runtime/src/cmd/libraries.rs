// SPDX-License-Identifier: Apache-2.0

//! `bookrack libraries list` — render the registered library entries
//! straight from the on-disk registry.
//!
//! `bookrack libraries fork` — clone a data root into a sibling
//! library with no vector store of its own, so the next
//! `vectors reset` rebuilds the chunks table under a different model
//! without disturbing the source library.

use std::path::{Path, PathBuf};

use bookrack_config::{
    Config, LIBRARY_NAME_RULE, LibraryEntryFields, LibraryKind, load_manifest, new_manifest,
    upsert_library_entry, validate_library_name, write_manifest,
};
use eyre::{Context, ContextCompat, Result, bail};

use bookrack_core::Problem;

use crate::render;
use bookrack_ops::input_error::CmdInputError;

/// What a running daemon says about the registered libraries: the ones
/// it serves, and the ones it does not with the reason it recorded for
/// each. Built by the client from `daemon.status` and read
/// by the listing; a daemon that predates the unmounted list reports an
/// empty one.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DaemonLibraries {
    /// Names of the libraries the daemon serves.
    pub served: Vec<String>,
    /// Each library the daemon does not serve, with its reason.
    pub unmounted: Vec<(String, Problem)>,
}

impl DaemonLibraries {
    /// Whether the daemon serves `name`.
    pub fn serves(&self, name: &str) -> bool {
        self.served.iter().any(|served| served == name)
    }

    /// The reason `name` is not served, when the daemon recorded one.
    pub fn skipped(&self, name: &str) -> Option<&Problem> {
        self.unmounted
            .iter()
            .find(|(skipped, _)| skipped == name)
            .map(|(_, reason)| reason)
    }
}

/// Render the registry. `daemon` is what a running daemon said about
/// the entries, or `None` when the caller could not ask or was not
/// answered — the registry read itself never needs a daemon, so the
/// listing is the same either way apart from the served column and the
/// skipped libraries' reasons.
///
/// A key the registry carries that this build ignores is reported on
/// stderr, under either output mode, so the listing on stdout keeps
/// its shape.
pub fn list(json: bool, daemon: Option<&DaemonLibraries>) -> Result<()> {
    // root identity: registry
    let loaded = bookrack_config::list_libraries_with_notices().context("list libraries")?;
    let entries = loaded.as_ref().map(|loaded| loaded.entries.as_slice());
    if json {
        render::libraries_list_json(entries, daemon);
    } else {
        render::libraries_list(entries, daemon);
    }
    for notice in loaded.iter().flat_map(|loaded| &loaded.notices) {
        eprintln!(
            "notice: the registry key `{}` is {} and ignored: {}",
            notice.key(),
            notice.kind(),
            notice.help()
        );
    }
    Ok(())
}

/// How `fork` brings the envelope store across.
///
/// Hardlinks are the default: they share inodes with the source, so
/// the new library carries no extra envelope bytes. A cross-filesystem
/// target falls back to a byte-for-byte copy automatically. `Copy`
/// forces the byte copy regardless — useful when the caller wants the
/// new library completely independent on disk.
#[derive(clap::ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopyMode {
    /// Hardlink each envelope file; fall back to copy on cross-fs.
    Hardlink,
    /// Copy every envelope file's bytes; never hardlink.
    Copy,
}

/// Render `bookrack libraries fork` — clone the current data root's
/// catalog, corpus, and envelope store into a sibling library. The
/// vector store is NOT carried over; the caller runs `vectors reset`
/// against the new library to rebuild it under the new model.
///
/// `registry_path` names the registry file the new library is
/// registered in; the caller resolves it (normally via
/// [`bookrack_config::registry_target_path`]) so this function never
/// consults the process environment.
pub fn fork<F>(
    cfg: &Config,
    new_name: &str,
    target: &Path,
    registry_path: &Path,
    mode: CopyMode,
    yes: bool,
    ask: F,
) -> Result<()>
where
    F: FnOnce(&str) -> Result<bool>,
{
    validate_inputs(cfg, new_name, target, registry_path)?;

    let source_books = cfg.books_dir();
    let source_catalog = cfg.catalog_db();
    let source_corpus = cfg.corpus_db();
    if !source_catalog.exists() {
        bail!(
            "source catalog.db is missing at {} — fork needs an initialized library",
            source_catalog.display()
        );
    }
    if !source_corpus.exists() {
        bail!(
            "source corpus.db is missing at {} — fork needs an initialized library",
            source_corpus.display()
        );
    }

    let target_books = target.join("books");
    let target_catalog = target.join("catalog.db");
    let target_corpus = target.join("corpus.db");

    println!("fork plan:");
    println!("  source: {}", cfg.data_dir().display());
    println!(
        "  target: {} (library name '{}')",
        target.display(),
        new_name
    );
    println!(
        "  books/      {}",
        match mode {
            CopyMode::Hardlink => "hardlink (falls back to copy on cross-fs)",
            CopyMode::Copy => "copy (force)",
        }
    );
    println!("  catalog.db  copy");
    println!("  corpus.db   copy");
    println!("  lancedb/    NOT carried over (will be rebuilt by `vectors reset`)");
    println!("  sources/    NOT carried over");
    println!("  config.toml NOT carried over");

    if !yes && !ask("Type 'yes' to continue: ")? {
        println!("aborted; no changes written");
        return Ok(());
    }

    std::fs::create_dir_all(target).with_context(|| format!("create {}", target.display()))?;

    if source_books.exists() {
        copy_or_link_envelope_dir(&source_books, &target_books, mode).context("clone books/")?;
    } else {
        // A library with no ingested books has no books/ yet; nothing to copy.
        std::fs::create_dir_all(&target_books)
            .with_context(|| format!("create {}", target_books.display()))?;
    }

    // SQLite's `VACUUM INTO` materializes a consistent snapshot even
    // when the source has uncheckpointed WAL pages, so the fork is safe
    // to run while another process holds a writer. A plain file copy
    // would miss the `-wal`/`-shm` sidecars and risk a torn snapshot.
    bookrack_dbkit::backup_database(&source_catalog, &target_catalog).with_context(|| {
        format!(
            "backup {} -> {}",
            source_catalog.display(),
            target_catalog.display()
        )
    })?;
    bookrack_dbkit::backup_database(&source_corpus, &target_corpus).with_context(|| {
        format!(
            "backup {} -> {}",
            source_corpus.display(),
            target_corpus.display()
        )
    })?;

    // Fork is by definition a new library: it gets a freshly generated
    // uuid and its own manifest, never a copy of the source's. Kind is
    // inherited from the source when it carries a manifest, else `prod`.
    let source_kind = load_manifest(cfg.data_dir())
        .with_context(|| format!("read source manifest in {}", cfg.data_dir().display()))?
        .map(|m| m.kind)
        .unwrap_or(LibraryKind::Prod);
    let manifest = new_manifest(new_name, source_kind, None);
    write_manifest(target, &manifest)
        .with_context(|| format!("write manifest in {}", target.display()))?;

    let entry = LibraryEntryFields {
        data_dir: target.to_path_buf(),
        kind: manifest.kind,
        description: manifest.description.clone(),
        index_profile: None,
        created_at: manifest.created_at.clone(),
        uuid: Some(manifest.uuid.clone()),
        mount_at_start: None,
    };
    upsert_library_entry(registry_path, new_name, &entry)
        .with_context(|| format!("register '{}' in {}", new_name, registry_path.display()))?;

    println!();
    println!("forked '{}' at {}", new_name, target.display());
    println!("registry updated: {}", registry_path.display());
    Ok(())
}

/// Reject the obvious user errors before any filesystem write. The
/// duplicate-name check reads the same registry file `fork` writes,
/// so the two sides can never disagree on which registry governs.
fn validate_inputs(
    cfg: &Config,
    new_name: &str,
    target: &Path,
    registry_path: &Path,
) -> Result<()> {
    if let Err(reason) = validate_library_name(new_name) {
        return Err(refused(
            format!("cannot name a library \"{new_name}\": {reason}"),
            Some(&format!(
                "Pick another name: a library name is {LIBRARY_NAME_RULE}."
            )),
        ));
    }
    // The target arrives over the control socket, where a relative path
    // has no working directory to resolve against; the client resolves
    // it before sending.
    if !target.is_absolute() {
        return Err(refused(
            format!("--data-dir must be an absolute path: {}", target.display()),
            None,
        ));
    }
    let source = cfg.data_dir();
    let source_canonical = source
        .canonicalize()
        .with_context(|| format!("canonicalize source library {}", source.display()))?;
    // A parent that is not there yet is the one canonicalize failure
    // the caller can fix by changing an argument; the rest — a broken
    // symlink, a directory it may not traverse — are faults and keep
    // their own reporting.
    if let Some(parent) = target.parent()
        && !parent.exists()
    {
        return Err(refused(
            format!(
                "parent directory {} does not exist; fork does not create it",
                parent.display()
            ),
            Some("Create the parent directory, or point --data-dir at one that exists."),
        ));
    }
    let target_canonical = canonicalize_target(target)
        .with_context(|| format!("canonicalize target {}", target.display()))?;
    if target_canonical == source_canonical {
        return Err(refused(
            format!(
                "target {} resolves to the same path as the source library",
                target.display()
            ),
            Some("Point --data-dir at a directory outside the library being forked."),
        ));
    }
    // root identity: registry
    let entries = bookrack_config::list_libraries_at(registry_path)
        .with_context(|| format!("list libraries in registry {}", registry_path.display()))?;
    if entries.iter().any(|e| e.name == new_name) {
        return Err(refused(
            format!("registry already has a library named '{new_name}'"),
            Some("Choose a name no registered library carries."),
        ));
    }
    if target.exists() {
        // Accept an empty directory so a script that pre-creates the
        // mount point still works. Anything inside is refused.
        let mut iter =
            std::fs::read_dir(target).with_context(|| format!("read {}", target.display()))?;
        if iter.next().is_some() {
            return Err(refused(
                format!(
                    "target {} already exists and is not empty",
                    target.display()
                ),
                Some("Point --data-dir at a fresh path, or empty the one it names."),
            ));
        }
    }
    Ok(())
}

/// One refused fork input. Every check in [`validate_inputs`] answers
/// with the same variant: they map onto one wire code and the variant
/// name never leaves the process, so the summary is what distinguishes
/// them.
fn refused(summary: impl Into<String>, hint: Option<&str>) -> eyre::Report {
    CmdInputError::Refused {
        summary: summary.into(),
        hint: hint.map(str::to_string),
    }
    .into()
}

/// Canonicalize a fork target. The target may not exist on disk yet
/// «fork creates it», so falls back to canonicalizing the parent and
/// rejoining the requested file name. Both branches collapse symlinks,
/// `.`/`..` segments, and trailing slashes, which is the whole point:
/// the self-clone guard compares the result against the source's
/// canonical form rather than against the raw user input.
fn canonicalize_target(target: &Path) -> Result<PathBuf> {
    if target.exists() {
        return target
            .canonicalize()
            .with_context(|| format!("canonicalize {}", target.display()));
    }
    let parent = target
        .parent()
        .with_context(|| format!("target {} has no parent directory", target.display()))?;
    let file_name = target
        .file_name()
        .with_context(|| format!("target {} has no final path component", target.display()))?;
    let parent_canonical = parent
        .canonicalize()
        .with_context(|| format!("canonicalize parent {}", parent.display()))?;
    Ok(parent_canonical.join(file_name))
}

/// Walk `src` and either hardlink (with copy fallback) or always copy
/// each regular file into `dst`. The books/ layout is one directory
/// per intake, so a shallow walk over two levels is sufficient.
fn copy_or_link_envelope_dir(src: &Path, dst: &Path, mode: CopyMode) -> Result<()> {
    std::fs::create_dir_all(dst).with_context(|| format!("create {}", dst.display()))?;
    let entries = std::fs::read_dir(src).with_context(|| format!("read {}", src.display()))?;
    for entry in entries {
        let entry = entry.with_context(|| format!("read entry in {}", src.display()))?;
        let path = entry.path();
        let file_name = entry.file_name();
        let target = dst.join(&file_name);
        let kind = entry
            .file_type()
            .with_context(|| format!("file type for {}", path.display()))?;
        if kind.is_dir() {
            copy_or_link_envelope_dir(&path, &target, mode)?;
        } else if kind.is_file() {
            transfer_file(&path, &target, mode)?;
        }
        // Symlinks and special files under books/ are unexpected; skip
        // them silently rather than copy semantics no test exercises.
    }
    Ok(())
}

/// Move one file from `src` to `dst` per `mode`, falling back from
/// hardlink to copy when the link crosses a filesystem boundary.
fn transfer_file(src: &Path, dst: &Path, mode: CopyMode) -> Result<()> {
    match mode {
        CopyMode::Hardlink => match std::fs::hard_link(src, dst) {
            Ok(()) => Ok(()),
            Err(e) if is_cross_filesystem(&e) => {
                tracing::warn!(
                    src = %src.display(),
                    dst = %dst.display(),
                    "hardlink across filesystems failed; falling back to copy"
                );
                std::fs::copy(src, dst)
                    .with_context(|| format!("copy {} -> {}", src.display(), dst.display()))?;
                Ok(())
            }
            Err(e) => {
                Err(e).with_context(|| format!("hardlink {} -> {}", src.display(), dst.display()))
            }
        },
        CopyMode::Copy => {
            std::fs::copy(src, dst)
                .with_context(|| format!("copy {} -> {}", src.display(), dst.display()))?;
            Ok(())
        }
    }
}

/// Classify an io::Error as the "this would cross a filesystem" case.
/// `ErrorKind::CrossesDevices` is the canonical variant; older
/// Linux/macOS paths surface it as `Other` with errno EXDEV (18).
fn is_cross_filesystem(e: &std::io::Error) -> bool {
    if matches!(e.kind(), std::io::ErrorKind::CrossesDevices) {
        return true;
    }
    e.raw_os_error() == Some(18)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    use bookrack_config::upsert_library_entry;

    fn touch(path: &Path, content: &[u8]) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("parent");
        }
        fs::write(path, content).expect("write");
    }

    #[test]
    fn fork_mints_a_distinct_uuid_for_the_copy() {
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("source");
        std::fs::create_dir_all(&source).expect("source");
        // Initialize the two databases fork snapshots, and give the
        // source its own identity manifest.
        bookrack_catalog::Catalog::open_for_write_unbacked(&source.join("catalog.db"))
            .expect("catalog");
        bookrack_corpus::Corpus::open_for_write(&source.join("corpus.db")).expect("corpus");
        let source_manifest = new_manifest("source-lib", LibraryKind::Prod, None);
        write_manifest(&source, &source_manifest).expect("write source manifest");
        // Point the registry into the tempdir and register the source,
        // so fork's registry lookups and its own upsert stay contained.
        let registry_path = dir.path().join("registry.toml");
        let entry = LibraryEntryFields {
            data_dir: source.clone(),
            kind: LibraryKind::Prod,
            description: None,
            index_profile: None,
            created_at: source_manifest.created_at.clone(),
            uuid: Some(source_manifest.uuid.clone()),
            mount_at_start: None,
        };
        upsert_library_entry(&registry_path, "source-lib", &entry).expect("register source");

        let target = dir.path().join("copy");
        let cfg = Config::new(source.clone());
        fork(
            &cfg,
            "copy",
            &target,
            &registry_path,
            CopyMode::Copy,
            true,
            |_| Ok(true),
        )
        .expect("fork");

        let copied = load_manifest(&target)
            .expect("read copy manifest")
            .expect("fork writes a manifest");
        assert_ne!(
            source_manifest.uuid, copied.uuid,
            "fork must mint a fresh uuid, never carry the source's over"
        );
    }

    /// Every refusal `validate_inputs` makes is about an argument the
    /// caller passed, and the control plane classifies on the type
    /// rather than on the wording. Asserting the summaries alone would
    /// stay green if one of these went back to a bare `bail!`.
    #[test]
    fn every_validation_refusal_is_typed_as_caller_input() {
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("source");
        std::fs::create_dir_all(&source).expect("source");
        let registry_path = dir.path().join("registry.toml");
        let entry = LibraryEntryFields {
            data_dir: source.clone(),
            kind: LibraryKind::Prod,
            description: None,
            index_profile: None,
            created_at: Some("2020-01-01T00:00:00Z".to_string()),
            uuid: None,
            mount_at_start: None,
        };
        upsert_library_entry(&registry_path, "taken", &entry).expect("register source");
        let occupied = dir.path().join("occupied");
        touch(&occupied.join("someone-was-here"), b"x");
        let cfg = Config::new(source.clone());

        let cases: [(&str, &str, PathBuf); 5] = [
            ("empty name", "  ", dir.path().join("fresh")),
            ("relative target", "clone", PathBuf::from("relative/target")),
            ("self clone", "clone", source.clone()),
            ("name in use", "taken", dir.path().join("fresh")),
            ("non-empty target", "clone", occupied),
        ];
        for (what, name, target) in cases {
            let err = validate_inputs(&cfg, name, &target, &registry_path)
                .expect_err("{what} must be rejected");
            assert!(
                matches!(
                    err.root_cause().downcast_ref::<CmdInputError>(),
                    Some(CmdInputError::Refused { .. })
                ),
                "{what} must reach the caller as caller input: {err:#}"
            );
        }

        // A parent that is not there yet is the one canonicalize
        // failure that belongs with them.
        let err = validate_inputs(
            &cfg,
            "clone",
            &dir.path().join("no-such-parent").join("clone"),
            &registry_path,
        )
        .expect_err("a missing parent must be rejected");
        assert!(
            matches!(
                err.root_cause().downcast_ref::<CmdInputError>(),
                Some(CmdInputError::Refused { .. })
            ),
            "a missing parent directory is caller input: {err:#}"
        );
    }

    /// The copy's name keeps to the library-name rule `init` and
    /// `libraries add` hold names to, and the refusal says which
    /// character breaks it.
    #[test]
    fn a_fork_name_that_breaks_the_rule_is_refused() {
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("source");
        std::fs::create_dir_all(&source).expect("source");
        let cfg = Config::new(source);
        let registry_path = dir.path().join("registry.toml");
        for (name, summary) in [
            (
                "my copy",
                "cannot name a library \"my copy\": it contains ' '",
            ),
            (
                "-copy",
                "cannot name a library \"-copy\": it starts with '-'",
            ),
            ("", "cannot name a library \"\": the name is empty"),
        ] {
            let err = validate_inputs(&cfg, name, &dir.path().join("fresh"), &registry_path)
                .expect_err("a name that breaks the rule");
            let Some(CmdInputError::Refused {
                summary: said,
                hint,
            }) = err.root_cause().downcast_ref::<CmdInputError>()
            else {
                panic!("{name:?} must reach the caller as caller input: {err:#}");
            };
            assert_eq!(said, summary);
            let hint = hint.as_deref().unwrap_or_default();
            assert!(
                hint.contains(bookrack_config::LIBRARY_NAME_RULE),
                "the hint states the rule: {hint}"
            );
        }
    }

    #[test]
    fn validate_inputs_rejects_symlink_to_source() {
        // Symlinking the target to the source bypasses a raw `==`
        // comparison; canonicalize_target follows the link, so the
        // guard catches it before any clone runs.
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("source");
        std::fs::create_dir_all(&source).expect("source");
        let link = dir.path().join("link-to-source");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&source, &link).expect("symlink");
        #[cfg(windows)]
        std::os::windows::fs::symlink_dir(&source, &link).expect("symlink");

        let cfg = Config::new(source.clone());
        let err = validate_inputs(&cfg, "clone", &link, &dir.path().join("registry.toml"))
            .expect_err("symlink to source must be rejected");
        assert!(
            format!("{err:#}").contains("resolves to the same path"),
            "want self-clone bail, got: {err:#}",
        );
    }

    #[test]
    fn validate_inputs_rejects_dot_dot_loop_back_to_source() {
        // `<source>/../source` collapses to `<source>`; the raw
        // PathBuf equality misses it but canonicalize does not.
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("source");
        std::fs::create_dir_all(&source).expect("source");
        let loopy = source.join("..").join("source");

        let cfg = Config::new(source.clone());
        let err = validate_inputs(&cfg, "clone", &loopy, &dir.path().join("registry.toml"))
            .expect_err("dotdot loop must be rejected");
        assert!(
            format!("{err:#}").contains("resolves to the same path"),
            "want self-clone bail, got: {err:#}",
        );
    }

    #[test]
    fn validate_inputs_accepts_distinct_sibling_directory() {
        // A genuine sibling target — does not yet exist on disk — must
        // pass the guard. canonicalize_target falls back to canonicalizing
        // the parent and rejoining the file name.
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("source");
        std::fs::create_dir_all(&source).expect("source");
        let target = dir.path().join("clone");

        let cfg = Config::new(source.clone());
        validate_inputs(&cfg, "clone", &target, &dir.path().join("registry.toml"))
            .expect("sibling target accepted");
    }

    #[test]
    fn copy_or_link_envelope_dir_shares_inodes_on_hardlink() {
        let dir = tempfile::tempdir().expect("tempdir");
        let src = dir.path().join("books");
        let dst = dir.path().join("books-target");
        touch(&src.join("1").join("envelope.json"), b"book one");
        touch(&src.join("2").join("envelope.json"), b"book two");

        copy_or_link_envelope_dir(&src, &dst, CopyMode::Hardlink).expect("link");

        // Same content.
        assert_eq!(
            fs::read(dst.join("1").join("envelope.json")).expect("read"),
            b"book one"
        );
        assert_eq!(
            fs::read(dst.join("2").join("envelope.json")).expect("read"),
            b"book two"
        );

        // Inode is shared so the target reflects a later write to src.
        // (Skipping ino assertions to stay cross-platform — read-after-write
        // through one side is the user-observable invariant.)
        fs::write(src.join("1").join("envelope.json"), b"updated").expect("update src");
        assert_eq!(
            fs::read(dst.join("1").join("envelope.json")).expect("read"),
            b"updated",
            "hardlinked file must reflect the source's update"
        );
    }

    #[test]
    fn copy_or_link_envelope_dir_with_copy_mode_decouples_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let src = dir.path().join("books");
        let dst = dir.path().join("books-target");
        touch(&src.join("1").join("envelope.json"), b"book one");

        copy_or_link_envelope_dir(&src, &dst, CopyMode::Copy).expect("copy");

        // Modifying the source must NOT affect the target.
        fs::write(src.join("1").join("envelope.json"), b"updated").expect("update src");
        assert_eq!(
            fs::read(dst.join("1").join("envelope.json")).expect("read"),
            b"book one",
            "copy mode must produce an independent file"
        );
    }

    #[test]
    fn copy_or_link_envelope_dir_handles_empty_source() {
        let dir = tempfile::tempdir().expect("tempdir");
        let src = dir.path().join("books");
        let dst = dir.path().join("books-target");
        fs::create_dir_all(&src).expect("create empty src");

        copy_or_link_envelope_dir(&src, &dst, CopyMode::Hardlink).expect("empty");

        assert!(dst.exists());
        assert!(
            fs::read_dir(&dst).expect("read dst").next().is_none(),
            "target must be empty"
        );
    }
}
