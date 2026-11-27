// SPDX-License-Identifier: Apache-2.0

//! Creating a library: a new data root, its identity manifest, and its
//! registry entry.
//!
//! [`create_library`] is the one way a library is created, whether by
//! `bookrack init` with no daemon running or by a daemon answering
//! `library.create`. It judges everything before it writes anything;
//! [`judge`] is that judgement on its own, for a caller that refuses an
//! answer before it does more work, as the setup wizard does before its
//! probes. A refusal is a [`CreateRefusal`], and each one has a next
//! step: a root that already holds a library is brought in with
//! `bookrack libraries register`, which keeps what is there.
//!
//! Only a root that holds no library is created at. Nothing here opens
//! a store: the catalogs and the vector stores come into being when the
//! library is first written to.

use std::path::{Path, PathBuf};

use bookrack_config::{
    DetectVerdict, LIBRARY_NAME_RULE, LibraryEntry, LibraryEntryFields, LibraryKind,
    LibraryNameError, MANIFEST_FILENAME, Signal, detect_library, list_libraries_at, new_manifest,
    same_root, upsert_library_entry, validate_library_name, write_manifest,
};
use bookrack_core::{Explain, Problem};
use eyre::{Context, Result};

/// Subdirectories every data root carries.
pub(crate) const SKELETON_SUBDIRS: [&str; 4] = ["sources", "books", "logs", "audit-rules"];

/// The library to create.
#[derive(Debug, Clone)]
pub struct CreateSpec {
    /// The name to register the library under.
    pub name: String,
    /// The data root to create it at, as an absolute path.
    pub root: PathBuf,
    /// The kind the manifest and the entry record.
    pub kind: LibraryKind,
    /// The index profile the library is built under, recorded in the
    /// manifest and cached in the entry; `None` for the defaults.
    pub index_profile: Option<String>,
}

/// What [`create_library`] wrote.
#[derive(Debug, Clone)]
pub struct Created {
    /// The name the library is registered under.
    pub name: String,
    /// The data root.
    pub data_dir: PathBuf,
    /// The identity the manifest carries and the entry caches.
    pub uuid: String,
    /// The identity manifest written under the data root.
    pub manifest_path: PathBuf,
    /// The registry file the entry was written to.
    pub registry: PathBuf,
}

/// Why a library cannot be created as asked. Nothing has been written
/// when one is returned.
///
/// `Display` is the summary alone; the detail and the hint come from
/// [`Explain`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CreateRefusal {
    /// The root is not an absolute path.
    #[error("cannot create a library at {}: the path is relative", .path.display())]
    RelativeRoot { path: PathBuf },
    /// The root sits inside a macOS application bundle, which an upgrade
    /// replaces wholesale.
    #[error("cannot use a data root inside the application bundle at {}", .bundle.display())]
    InsideBundle { path: PathBuf, bundle: PathBuf },
    /// The path exists and is not a directory.
    #[error("cannot use {} as a data root: not a directory", .path.display())]
    NotADirectory { path: PathBuf },
    /// The root already holds a library: its identity manifest, or the
    /// catalog of either side. `marker` is the file found.
    #[error("{} is already a bookrack data root", .path.display())]
    InUse { path: PathBuf, marker: &'static str },
    /// The root carries an identity manifest this build cannot read.
    #[error("cannot use {} as a data root: its identity manifest cannot be read", .path.display())]
    ManifestUnreadable { path: PathBuf, reason: String },
    /// A registry entry already names the root, which holds no library
    /// data.
    #[error("{} is already registered as \"{name}\"", .path.display())]
    RootRegistered { path: PathBuf, name: String },
    /// The name breaks [`LIBRARY_NAME_RULE`].
    #[error("cannot name a library \"{name}\": {reason}")]
    InvalidName {
        name: String,
        reason: LibraryNameError,
    },
    /// The registry already gives the name to another root.
    #[error("the name \"{name}\" already registers another library")]
    NameTaken {
        name: String,
        existing_root: PathBuf,
    },
    /// The index profile does not resolve on this host, or does not
    /// pass validation.
    #[error("cannot create a library under the index profile \"{name}\"")]
    BadIndexProfile { name: String, reason: String },
}

impl Explain for CreateRefusal {
    fn explain(&self) -> Problem {
        let problem = Problem::new(self.to_string());
        match self {
            Self::RelativeRoot { .. } => problem.hint("Give the data root as an absolute path."),
            Self::InsideBundle { path, bundle } => problem
                .detail(format!(
                    "{} is inside {}; upgrading replaces the whole bundle, and every book, \
                     index, and log under it goes with it.",
                    path.display(),
                    bundle.display()
                ))
                .hint("Pick a data root outside the bundle."),
            Self::NotADirectory { .. } => {
                problem.hint("Pick a directory, or a path that does not exist yet.")
            }
            Self::InUse { path, marker } => {
                problem
                    .detail(format!("{marker} is present."))
                    .hint(format!(
                        "Register the library there with `bookrack libraries register {}`, or \
                     pick another root.",
                        path.display()
                    ))
            }
            Self::ManifestUnreadable { reason, .. } => problem
                .detail(format!("Reading it failed: {reason}."))
                .hint("Pick another root."),
            Self::RootRegistered { name, .. } => problem
                .detail(format!(
                    "The registry records \"{name}\" at this root, which holds no library data."
                ))
                .hint(format!(
                    "Pick another root, or remove the entry with `bookrack libraries remove \
                     {name}` first."
                )),
            Self::InvalidName { .. } => problem
                .detail(format!("A library name is {LIBRARY_NAME_RULE}."))
                .hint("Pick another name."),
            Self::NameTaken {
                name,
                existing_root,
            } => problem
                .detail(format!(
                    "The registry records \"{name}\" at {}.",
                    existing_root.display()
                ))
                .hint("Pick another name."),
            Self::BadIndexProfile { reason, .. } => problem
                .detail(format!("The profile reference was refused: {reason}."))
                .hint(
                    "Run `bookrack index-profile list` for the profiles this host defines, or \
                     create the library without one.",
                ),
        }
    }
}

/// Judge `spec` against the registry's `registered` entries, writing
/// nothing: the root first, then the name, then the index profile.
pub fn judge(spec: &CreateSpec, registered: &[LibraryEntry]) -> Result<(), CreateRefusal> {
    judge_root(&spec.root, registered)?;
    judge_name(&spec.name, registered)?;
    judge_index_profile(spec.index_profile.as_deref())
}

/// Judge `path` as the root of a new library, against the registry's
/// `registered` entries.
///
/// The root is refused when it is relative, sits inside a macOS
/// application bundle, is not a directory, already holds a library —
/// an identity manifest, readable or not, or the catalog of either side
/// — or is the root of a registry entry, under any name. A missing
/// directory and an empty one the operator just made are fine.
pub fn judge_root(path: &Path, registered: &[LibraryEntry]) -> Result<(), CreateRefusal> {
    if !path.is_absolute() {
        return Err(CreateRefusal::RelativeRoot {
            path: path.to_path_buf(),
        });
    }
    if let Some(bundle) = enclosing_app_bundle(path) {
        return Err(CreateRefusal::InsideBundle {
            path: path.to_path_buf(),
            bundle,
        });
    }
    if path.exists() && !path.is_dir() {
        return Err(CreateRefusal::NotADirectory {
            path: path.to_path_buf(),
        });
    }
    // A directory that went away since the check above holds nothing;
    // the judgement before the writes sees it again.
    if let Ok(verdict) = detect_library(path) {
        let found = match verdict {
            DetectVerdict::Confirmed(_) => Some(MANIFEST_FILENAME),
            DetectVerdict::Unreadable { reason } => {
                return Err(CreateRefusal::ManifestUnreadable {
                    path: path.to_path_buf(),
                    reason,
                });
            }
            DetectVerdict::Probable { signals } | DetectVerdict::NotALibrary { signals } => signals
                .into_iter()
                .find(|signal| matches!(signal, Signal::CatalogDb | Signal::PapersCatalogDb))
                .map(Signal::filename),
        };
        if let Some(marker) = found {
            return Err(CreateRefusal::InUse {
                path: path.to_path_buf(),
                marker,
            });
        }
    }
    if let Some(entry) = registered
        .iter()
        .find(|entry| same_root(&entry.data_dir, path))
    {
        return Err(CreateRefusal::RootRegistered {
            path: path.to_path_buf(),
            name: entry.name.clone(),
        });
    }
    Ok(())
}

/// Judge `name` as the name of a new library, against the registry's
/// `registered` entries: it must keep to the library-name rule and name
/// no entry yet.
pub fn judge_name(name: &str, registered: &[LibraryEntry]) -> Result<(), CreateRefusal> {
    validate_library_name(name).map_err(|reason| CreateRefusal::InvalidName {
        name: name.to_string(),
        reason,
    })?;
    if let Some(entry) = registered.iter().find(|entry| entry.name == name) {
        return Err(CreateRefusal::NameTaken {
            name: name.to_string(),
            existing_root: entry.data_dir.clone(),
        });
    }
    Ok(())
}

/// Judge the index profile a new library is to be built under: it must
/// resolve and pass validation, so a reference that would fail at the
/// first mount is never written.
fn judge_index_profile(profile: Option<&str>) -> Result<(), CreateRefusal> {
    let Some(name) = profile else {
        return Ok(());
    };
    match crate::profile::refuse_bad_profile_reference(name) {
        Some(reason) => Err(CreateRefusal::BadIndexProfile {
            name: name.to_string(),
            reason,
        }),
        None => Ok(()),
    }
}

/// Create the library `spec` describes and register it in the registry
/// at `registry`.
///
/// The registry is read and the whole of `spec` judged against it
/// first; a refusal is a [`CreateRefusal`] in the returned error, and
/// nothing has been written. Then the skeleton is created, the identity
/// manifest written with a new uuid, and the entry registered with that
/// uuid cached and `mount_at_start` left unset, so a daemon mounts the
/// library when it starts. A failed write takes back what this call
/// wrote — the manifest, and each directory it created that is still
/// empty — so the root reads as it did before and the same call can be
/// made again.
pub fn create_library(spec: &CreateSpec, registry: &Path) -> Result<Created> {
    // root identity: registry
    let registered = list_libraries_at(registry)
        .with_context(|| format!("read the registry {}", registry.display()))?;
    judge(spec, &registered)?;

    let root = spec.root.as_path();
    let mut written = Written::default();
    let result = write_library(spec, registry, &mut written);
    if result.is_err() {
        written.take_back(root);
    }
    result
}

/// What [`write_library`] has written so far, for a failed call to take
/// back.
#[derive(Default)]
struct Written {
    /// Directories created, outermost first.
    dirs: Vec<PathBuf>,
    manifest: bool,
}

impl Written {
    /// Remove the manifest and every directory created that is still
    /// empty, innermost first. A removal that fails leaves the entry as
    /// it is: the root then holds a manifest no registry entry names,
    /// which `bookrack libraries register` brings in.
    fn take_back(&self, root: &Path) {
        if self.manifest {
            let _ = std::fs::remove_file(root.join(MANIFEST_FILENAME));
        }
        for dir in self.dirs.iter().rev() {
            let _ = std::fs::remove_dir(dir);
        }
    }
}

fn write_library(spec: &CreateSpec, registry: &Path, written: &mut Written) -> Result<Created> {
    let root = spec.root.as_path();
    create_skeleton(root, &mut written.dirs)?;

    let mut manifest = new_manifest(spec.name.clone(), spec.kind.clone(), None);
    manifest.index_profile = spec.index_profile.clone();
    write_manifest(root, &manifest)
        .with_context(|| format!("write the manifest in {}", root.display()))?;
    written.manifest = true;

    let entry = LibraryEntryFields {
        data_dir: root.to_path_buf(),
        kind: manifest.kind.clone(),
        description: None,
        index_profile: manifest.index_profile.clone(),
        created_at: manifest.created_at.clone(),
        uuid: Some(manifest.uuid.clone()),
        mount_at_start: None,
    };
    upsert_library_entry(registry, &spec.name, &entry)
        .with_context(|| format!("register \"{}\" in {}", spec.name, registry.display()))?;

    Ok(Created {
        name: spec.name.clone(),
        data_dir: root.to_path_buf(),
        uuid: manifest.uuid,
        manifest_path: root.join(MANIFEST_FILENAME),
        registry: registry.to_path_buf(),
    })
}

/// Create `root` and the [`SKELETON_SUBDIRS`] under it, recording in
/// `created` each directory that did not exist before, outermost first.
fn create_skeleton(root: &Path, created: &mut Vec<PathBuf>) -> Result<()> {
    let mut missing: Vec<PathBuf> = root
        .ancestors()
        .take_while(|dir| !dir.exists())
        .map(Path::to_path_buf)
        .collect();
    missing.reverse();
    for dir in missing
        .into_iter()
        .chain(SKELETON_SUBDIRS.iter().map(|sub| root.join(sub)))
    {
        if dir.is_dir() {
            continue;
        }
        std::fs::create_dir(&dir).with_context(|| format!("create {}", dir.display()))?;
        created.push(dir);
    }
    Ok(())
}

/// The macOS application bundle a path sits inside, if any.
///
/// Upgrading replaces a bundle wholesale, so every component under a
/// `*.app` directory is transient storage regardless of what put it
/// there. The check runs on every platform: the shape is a path, not a
/// syscall, and a bundle copied onto another host reads the same.
pub(crate) fn enclosing_app_bundle(path: &Path) -> Option<PathBuf> {
    let mut prefix = PathBuf::new();
    for component in path.components() {
        prefix.push(component);
        if prefix
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("app"))
        {
            return Some(prefix);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use bookrack_config::load_manifest;

    /// A registry entry naming `name` at `root`, as the registry reads it.
    fn entry(name: &str, root: &Path) -> LibraryEntry {
        LibraryEntry {
            name: name.to_string(),
            data_dir: root.to_path_buf(),
            kind: LibraryKind::Prod,
            description: None,
            index_profile: None,
            created_at: None,
            uuid: None,
            mount_at_start: true,
        }
    }

    fn spec(name: &str, root: &Path) -> CreateSpec {
        CreateSpec {
            name: name.to_string(),
            root: root.to_path_buf(),
            kind: LibraryKind::Prod,
            index_profile: None,
        }
    }

    #[test]
    fn a_new_root_may_be_an_empty_directory_or_not_exist_yet() {
        let tmp = tempfile::tempdir().expect("tempdir");
        judge_root(tmp.path(), &[]).expect("an empty directory is fine");
        judge_root(&tmp.path().join("not-yet-created"), &[]).expect("a missing directory is fine");
    }

    #[test]
    fn a_relative_root_is_refused() {
        let err = judge_root(Path::new("roots/shelf"), &[]).expect_err("relative");
        assert!(matches!(err, CreateRefusal::RelativeRoot { .. }), "{err:?}");
        let hint = err.explain().data.hint.unwrap_or_default();
        assert!(hint.contains("absolute"), "{hint}");
    }

    /// The refusal is typed, so a surface can draw it as summary,
    /// detail and hint; the way out lives in the hint, not in the
    /// summary.
    #[test]
    fn a_root_holding_library_data_is_refused_with_register_as_the_way_out() {
        for marker in ["catalog.db", "papers_catalog.db"] {
            let tmp = tempfile::tempdir().expect("tempdir");
            std::fs::write(tmp.path().join(marker), b"fake").expect("seed catalog");
            let err = judge_root(tmp.path(), &[]).expect_err("should refuse");
            assert!(
                matches!(err, CreateRefusal::InUse { marker: found, .. } if found == marker),
                "unexpected refusal: {err:?}"
            );
            let problem = err.explain();
            assert_eq!(
                problem.data.detail.as_deref(),
                Some(format!("{marker} is present.").as_str())
            );
            let hint = problem.data.hint.expect("a refusal says what to do next");
            assert!(
                hint.contains(&format!(
                    "bookrack libraries register {}",
                    tmp.path().display()
                )),
                "{hint}"
            );
        }
    }

    #[test]
    fn a_root_carrying_a_manifest_is_refused_whether_or_not_it_reads() {
        let tmp = tempfile::tempdir().expect("tempdir");
        write_manifest(tmp.path(), &new_manifest("shelf", LibraryKind::Prod, None))
            .expect("write manifest");
        let err = judge_root(tmp.path(), &[]).expect_err("a readable manifest");
        assert!(
            matches!(err, CreateRefusal::InUse { marker, .. } if marker == MANIFEST_FILENAME),
            "{err:?}"
        );

        let tmp = tempfile::tempdir().expect("tempdir");
        std::fs::write(tmp.path().join(MANIFEST_FILENAME), b"not a manifest").expect("seed");
        let err = judge_root(tmp.path(), &[]).expect_err("an unreadable manifest");
        assert!(
            matches!(err, CreateRefusal::ManifestUnreadable { .. }),
            "{err:?}"
        );
    }

    /// An entry at the root is refused under whatever name it carries:
    /// a second name for one root is two libraries the daemon has to
    /// choose between.
    #[test]
    fn a_root_a_registry_entry_names_is_refused_under_any_name() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let registered = [
            entry("alpha", Path::new("/elsewhere")),
            entry("beta", tmp.path()),
        ];
        let err = judge_root(tmp.path(), &registered).expect_err("should refuse");
        assert!(
            matches!(&err, CreateRefusal::RootRegistered { name, .. } if name == "beta"),
            "{err:?}"
        );
        let hint = err.explain().data.hint.unwrap_or_default();
        assert!(hint.contains("bookrack libraries remove beta"), "{hint}");
    }

    #[test]
    fn a_name_must_keep_to_the_rule_and_name_no_entry() {
        let registered = [entry("alpha", Path::new("/roots/alpha"))];
        judge_name("beta", &registered).expect("a free, well-formed name");

        let err = judge_name("alpha", &registered).expect_err("taken");
        assert!(
            matches!(&err, CreateRefusal::NameTaken { existing_root, .. }
                if existing_root == Path::new("/roots/alpha")),
            "{err:?}"
        );
        assert_eq!(
            err.to_string(),
            "the name \"alpha\" already registers another library"
        );

        let err = judge_name("my lib", &[]).expect_err("a space");
        assert_eq!(
            err.to_string(),
            "cannot name a library \"my lib\": it contains ' '"
        );
        let detail = err.explain().data.detail.unwrap_or_default();
        assert!(detail.contains(LIBRARY_NAME_RULE), "{detail}");
    }

    #[test]
    fn enclosing_app_bundle_finds_the_outermost_bundle() {
        let cases: [(&str, Option<&str>); 7] = [
            (
                "/Applications/Bookrack.app/Contents/Resources/data",
                Some("/Applications/Bookrack.app"),
            ),
            // The bundle need not be the `Contents` layout: anything
            // under the directory goes with the replaced bundle.
            (
                "/Applications/Bookrack.app/bookrack-data",
                Some("/Applications/Bookrack.app"),
            ),
            // macOS filesystems are case-insensitive by default.
            (
                "/Applications/Bookrack.APP/data",
                Some("/Applications/Bookrack.APP"),
            ),
            // The outermost bundle wins over a nested one.
            (
                "/Applications/Outer.app/Inner.app/data",
                Some("/Applications/Outer.app"),
            ),
            // The bundle directory itself, named as the data root.
            (
                "/Applications/Bookrack.app",
                Some("/Applications/Bookrack.app"),
            ),
            ("/srv/bookrack/library", None),
            // A relative path is judged on the same shape.
            ("Bookrack.app/data", Some("Bookrack.app")),
        ];
        for (input, expected) in cases {
            assert_eq!(
                enclosing_app_bundle(Path::new(input)).as_deref(),
                expected.map(Path::new),
                "wrong bundle for {input}"
            );
        }
    }

    #[test]
    fn a_root_inside_an_app_bundle_is_refused() {
        let path = Path::new("/Applications/Bookrack.app/Contents/Resources/bookrack-data");
        let err = judge_root(path, &[]).expect_err("should refuse");
        assert!(
            matches!(err, CreateRefusal::InsideBundle { .. }),
            "unexpected variant: {err:?}"
        );
        assert!(
            err.to_string().contains("/Applications/Bookrack.app"),
            "refusal must name the bundle: {err}"
        );
        let hint = err
            .explain()
            .data
            .hint
            .expect("a refusal says what to do next");
        assert!(hint.contains("outside the bundle"), "{hint}");
    }

    #[test]
    fn a_root_that_is_not_a_directory_is_refused() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("not-a-dir");
        std::fs::write(&path, b"").expect("seed file");
        let err = judge_root(&path, &[]).expect_err("should refuse");
        assert!(err.to_string().contains("not a directory"), "{err}");
    }

    /// The root is judged before the name, as the wizard asks them: an
    /// input wrong in both ways is refused for its root.
    #[test]
    fn the_root_is_judged_before_the_name() {
        let tmp = tempfile::tempdir().expect("tempdir");
        write_manifest(tmp.path(), &new_manifest("shelf", LibraryKind::Prod, None))
            .expect("write manifest");
        let err = judge(&spec(".bad", tmp.path()), &[]).expect_err("both wrong");
        assert!(matches!(err, CreateRefusal::InUse { .. }), "{err:?}");
    }

    /// One call writes the skeleton, a manifest under the name with a
    /// new identity and the profile reference, and an entry caching
    /// both; the entry leaves `mount_at_start` to its default.
    #[test]
    fn create_library_writes_the_skeleton_the_manifest_and_the_entry() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let registry = tmp.path().join("registry.toml");
        let root = tmp.path().join("nested").join("novels");

        let created = create_library(&spec("novels", &root), &registry).expect("create");

        for sub in SKELETON_SUBDIRS {
            assert!(root.join(sub).is_dir(), "{sub} not created");
        }
        let manifest = load_manifest(&root).expect("read").expect("a manifest");
        assert_eq!(manifest.name, "novels");
        assert_eq!(manifest.uuid, created.uuid);
        assert_eq!(created.manifest_path, root.join(MANIFEST_FILENAME));
        let text = std::fs::read_to_string(&registry).expect("registry");
        assert!(!text.contains("mount_at_start"), "{text}");
        let entry = bookrack_config::find_library(&registry, "novels")
            .expect("read")
            .expect("an entry");
        assert_eq!(entry.data_dir, root);
        assert_eq!(entry.uuid.as_deref(), Some(created.uuid.as_str()));
        assert_eq!(entry.created_at, manifest.created_at);
        assert_eq!(entry.kind, LibraryKind::Prod);
    }

    /// A refusal leaves the root and the registry as they were.
    #[test]
    fn a_refused_creation_writes_nothing() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let registry = tmp.path().join("registry.toml");
        let other = tmp.path().join("other");
        create_library(&spec("alpha", &other), &registry).expect("alpha");
        let before = std::fs::read_to_string(&registry).expect("registry");
        let root = tmp.path().join("fresh");

        let err = create_library(&spec("alpha", &root), &registry).expect_err("a taken name");

        assert!(
            matches!(
                err.downcast_ref::<CreateRefusal>(),
                Some(CreateRefusal::NameTaken { .. })
            ),
            "{err:#}"
        );
        assert!(!root.exists(), "the refused call created the root");
        assert_eq!(
            std::fs::read_to_string(&registry).expect("registry"),
            before
        );
    }

    /// A registry that cannot be written to fails the call after the
    /// skeleton and the manifest are on disk; both are taken back, and
    /// a directory that was there before stays.
    #[test]
    fn a_failed_registration_takes_back_what_the_call_wrote() {
        let tmp = tempfile::tempdir().expect("tempdir");
        // The registry reads as empty, and a directory where its write
        // lock goes refuses every write.
        let registry = tmp.path().join("registry.toml");
        std::fs::create_dir(tmp.path().join("registry.toml.lock")).expect("block the write");
        let parent = tmp.path().join("parent");
        let root = parent.join("novels");
        let kept = tmp.path().join("kept");
        std::fs::create_dir(&kept).expect("a root made beforehand");

        for root in [&root, &kept] {
            let err = create_library(&spec("novels", root), &registry);
            let Err(err) = err else {
                panic!("a registry that cannot be written must fail the call");
            };
            assert!(
                err.downcast_ref::<CreateRefusal>().is_none(),
                "a failed write is not a refusal: {err:#}"
            );
            assert!(
                !root.join(MANIFEST_FILENAME).exists(),
                "the manifest stayed"
            );
            for sub in SKELETON_SUBDIRS {
                assert!(!root.join(sub).exists(), "{sub} stayed");
            }
        }
        assert!(!parent.exists(), "a directory the call created stayed");
        assert!(kept.is_dir(), "a directory made beforehand was removed");
    }
}
