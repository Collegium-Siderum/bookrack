// SPDX-License-Identifier: Apache-2.0

//! The wizard state machine and its on-disk side effects.
//!
//! Owns the fixed step order, the probes, the tempdir smoke run, and
//! every write that lands in the real data root. All rendering and
//! abort decisions that belong to the operator-facing surface live in
//! the [`WizardDriver`] implementations.

use std::path::{Path, PathBuf};

use bookrack_catalog::Catalog;
use bookrack_config::{
    AddOptions, AddOutcome, Config, DaemonConfig, DaemonFlags, DetectVerdict, EmbedConfig,
    EnvSnapshot, LibraryConfig, LibraryEntry, LibraryEntryFields, LibraryKind, LibraryManifest,
    MANIFEST_FILENAME, RootConfig, Signal, add_library, default_data_root, detect_library,
    list_libraries_at, load_manifest, locate_pdfium, new_manifest, pdfium_library_filename,
    portable_data_dir, registry_target_path, same_root, upsert_library_entry,
    validate_library_name, write_manifest,
};

use bookrack_corpus::Corpus;
use bookrack_embed::OllamaEmbedClient;
use bookrack_ops::pipeline::book::{IngestParams, ingest_book};
use bookrack_ops::{Caller, Ops, SearchOptions, reads};
use bookrack_query::Library;
use eyre::{Context, Result};

use super::{
    DataRootChoice, DataRootHint, FinalizeSummary, LibraryNameHint, MountOutcome, OllamaStep,
    PdfiumChoice, PdfiumInstallOutcome, PdfiumReport, PortableLayout, RegisterSummary,
    SmokeOutcome, SmokeReport, WizardDriver, WizardError,
};
use crate::backend_probe::check_embed_backend;

/// Synthetic fixture the smoke step ingests. Carries a unique marker
/// token so a query for it is guaranteed to hit this very chunk.
const SMOKE_FIXTURE: &[u8] = include_bytes!("fixtures/smoke.txt");

/// Marker token in the fixture. The smoke step queries for this and
/// expects at least one hit; zero hits indicates the embed -> search
/// pipeline is broken end-to-end.
const SMOKE_QUERY: &str = "grommet-zarpkin-3147";

/// How long the wizard waits for a running daemon to mount the library
/// it registered.
// setting: internal -- the wait on one mount call the wizard makes on the operator's behalf; exceeding it reports the mount as failed
const MOUNT_CALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

/// Subdirectories every data root carries, created by both the smoke
/// tempdir and the real root.
const SKELETON_SUBDIRS: [&str; 4] = ["sources", "books", "logs", "audit-rules"];

/// Driver-independent wizard parameters. The CLI builds one from its
/// parsed flags; a GUI builds one from its settings form.
#[derive(Debug, Clone, Default)]
pub struct WizardOpts {
    /// The name to register the library under. When `None`, the driver
    /// settles it, offering the data root's directory name.
    pub name: Option<String>,
    /// Skip the end-to-end smoke step. Useful when developing the
    /// wizard itself or when Ollama is intentionally offline.
    pub no_smoke: bool,
    /// Skip every prompt. Requires `data_dir`. Suitable for scripted
    /// installs and CI; an interactive operator should leave it off.
    pub non_interactive: bool,
    /// Where the library's data root should live. When `None`, the
    /// driver picks (interactively or by refusing).
    pub data_dir: Option<PathBuf>,
}

pub struct Wizard;

impl Wizard {
    /// Run the five steps in fixed order, registering the library in the
    /// registry the write-side commands edit
    /// ([`registry_target_path`]).
    pub async fn run<D: WizardDriver>(driver: &D, opts: WizardOpts) -> Result<()> {
        Self::run_with_registry(driver, opts, registry_target_path()).await
    }

    /// [`Wizard::run`] against the registry file `registry`; `None`
    /// stands for a host that names none, and is refused before the
    /// first question. The driver's `Err` is the only abort path; the
    /// runner does not retry or jump back.
    ///
    /// A step-1 answer to register the library beside the binary ends
    /// the run after that registration: nothing is probed, smoke-tested,
    /// or created for a library that already exists. Otherwise the root
    /// and the name step 1 settles are judged before step 2, and again
    /// before anything is written.
    pub async fn run_with_registry<D: WizardDriver>(
        driver: &D,
        opts: WizardOpts,
        registry: Option<PathBuf>,
    ) -> Result<()> {
        let registry = registry.ok_or(WizardError::NoRegistryLocation)?;
        let registered = read_registry(&registry)?;
        let hint = DataRootHint {
            portable: portable_layout(),
            default_root: default_data_root(),
            data_dir: opts.data_dir.clone(),
            non_interactive: opts.non_interactive,
            registered: registered.clone(),
        };
        let data_root = match driver.step_data_root(hint).await? {
            DataRootChoice::Create(root) => root,
            DataRootChoice::RegisterPortable(root) => {
                let summary = register_existing_library(&root, &registry).await?;
                driver.step_registered(&summary).await?;
                return Ok(());
            }
        };
        eyre::ensure!(
            data_root.is_absolute(),
            "the wizard driver answered step 1 with a relative data root: {}",
            data_root.display()
        );
        judge_new_root(&data_root, &registered)?;

        let suggested = directory_name(&data_root);
        let name = driver
            .step_library_name(&LibraryNameHint {
                data_root: &data_root,
                name: opts.name.as_deref(),
                suggested,
                non_interactive: opts.non_interactive,
                registered: &registered,
            })
            .await?;
        let derived = opts.name.is_none() && suggested == Some(name.as_str());
        judge_library_name(&name, derived, &registered)?;

        let pdfium = probe_pdfium();
        if driver.step_pdfium(&pdfium).await? == PdfiumChoice::Install {
            let outcome = match crate::pdfium_install::install_pinned_pdfium().await {
                Ok(outcome) => PdfiumInstallOutcome::Installed(outcome.path),
                Err(e) => PdfiumInstallOutcome::Failed(format!("{e:#}")),
            };
            driver.step_pdfium_install(&outcome).await?;
        }

        let (url, embed_model) = resolve_ollama_target();
        let backend = check_embed_backend(&url, &embed_model).await;
        driver
            .step_ollama(&OllamaStep {
                url: &url,
                embed_model: &embed_model,
                backend: &backend,
            })
            .await?;

        let outcome = if opts.no_smoke {
            SmokeOutcome::Skipped
        } else {
            let report = run_smoke(&url, &embed_model).await?;
            SmokeOutcome::Ran(report)
        };
        driver.step_smoke(&outcome).await?;

        let summary = finalize(&data_root, &name, derived, &registry)?;
        driver.step_finalize(&summary).await?;
        Ok(())
    }
}

/// The entries of the registry at `registry`, sorted by name; a file
/// not there yet lists none.
fn read_registry(registry: &Path) -> Result<Vec<LibraryEntry>> {
    // root identity: registry
    list_libraries_at(registry).with_context(|| format!("read the registry {}", registry.display()))
}

/// The name a library at `root` takes when none is given: the root's
/// final component, when it has one and it is UTF-8.
fn directory_name(root: &Path) -> Option<&str> {
    root.file_name().and_then(|name| name.to_str())
}

/// The `bookrack-data` directory beside the running binary, with the
/// manifest it carries. A manifest that does not read is taken as none:
/// the directory is then offered as the root to create, and the data
/// root guard judges it like any other.
fn portable_layout() -> Option<PortableLayout> {
    let path = portable_data_dir()?;
    let manifest = load_manifest(&path).ok().flatten();
    Some(PortableLayout { path, manifest })
}

/// Register the library at `root` under the name its manifest carries,
/// in the registry at `registry`, then ask a running daemon to mount
/// it.
///
/// The name is derived, not passed: a derived name that already
/// registers another root is refused rather than repointed, and so is
/// an identity the registry records under another name. Either refusal
/// leaves the registry as it was.
pub(super) async fn register_existing_library(
    root: &Path,
    registry: &Path,
) -> Result<RegisterSummary> {
    let outcome = add_library(
        registry,
        None,
        root,
        None,
        None,
        AddOptions {
            new_uuid: false,
            mount_at_start: None,
        },
        // The root carries a manifest, so none is written and this is
        // never asked.
        |_| Ok(false),
    )
    .with_context(|| format!("register {}", root.display()))?;
    let report = match outcome {
        AddOutcome::Registered(report) => report,
        AddOutcome::KeyTaken { key, existing_path } => {
            return Err(WizardError::PortableNameTaken {
                root: root.to_path_buf(),
                name: key,
                existing_root: existing_path,
            }
            .into());
        }
        AddOutcome::UuidClash {
            uuid,
            existing_key,
            existing_path,
        } => {
            return Err(WizardError::PortableIdentityTaken {
                root: root.to_path_buf(),
                uuid,
                name: existing_key,
                existing_root: existing_path,
            }
            .into());
        }
        AddOutcome::Aborted => {
            eyre::bail!("{} no longer carries an identity manifest", root.display())
        }
    };
    let mount = mount_if_running(&report.key).await;
    Ok(RegisterSummary {
        name: report.key,
        data_root: report.data_dir,
        registry: registry.to_path_buf(),
        mount,
    })
}

/// Ask the daemon this environment finds, if any, to mount `name`.
async fn mount_if_running(name: &str) -> MountOutcome {
    use bookrack_control_client::ControlError;
    let socket = match bookrack_control_client::discover(None) {
        Ok(socket) => socket,
        Err(ControlError::NotRunning) => return MountOutcome::NotRunning,
        Err(err) => return MountOutcome::Failed(err.to_string()),
    };
    let client =
        match bookrack_control_client::connect_with_default_timeout(&socket, MOUNT_CALL_TIMEOUT)
            .await
        {
            Ok(client) => client,
            Err(ControlError::NotRunning) => return MountOutcome::NotRunning,
            Err(err) => return MountOutcome::Failed(err.to_string()),
        };
    match client
        .call_raw("library.mount", serde_json::json!({ "name": name }))
        .await
    {
        Ok(_) => MountOutcome::Mounted,
        Err(err) => MountOutcome::Failed(err.to_string()),
    }
}

/// Step 2 probe: walk the PDFium library search chain and note whether
/// a pinned binary could be installed for this platform.
fn probe_pdfium() -> PdfiumReport {
    let filename = pdfium_library_filename();
    let location = locate_pdfium(bookrack_extract::pdfium_pin::PDFIUM_RELEASE_TAG);
    PdfiumReport {
        filename,
        found: location.dir.map(|d| d.join(filename)),
        probed: location.probed,
        installable: bookrack_extract::pdfium_pin::pinned_pdfium_binary().is_some(),
    }
}

/// Resolve the Ollama URL and embed model that downstream steps will
/// use.
///
/// The URL is the one a daemon started from this environment resolves.
/// The model is the one a library with no index profile resolves —
/// a root being initialized references none yet — through the same
/// resolution every other embed path uses, so what the probe and the
/// smoke test exercise is what the library will embed with.
fn resolve_ollama_target() -> (String, String) {
    let daemon = DaemonConfig::resolve(&EnvSnapshot::capture(), &DaemonFlags::default());
    let library = LibraryConfig::resolve(&RootConfig::default(), None);
    (daemon.ollama_url, library.embed_model)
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

/// Judge `path` as the root of a new library, against the registry's
/// `registered` entries.
///
/// The root is refused when it sits inside a macOS application bundle,
/// is not a directory, already holds a library — an identity manifest,
/// readable or not, or the catalog of either side — or is the root of a
/// registry entry, under any name. A missing directory and an empty one
/// the operator just made are fine. A root that holds a library is
/// brought in by `libraries register`, which keeps what is there; this
/// run would write a second identity over it.
pub(super) fn judge_new_root(path: &Path, registered: &[LibraryEntry]) -> Result<(), WizardError> {
    if let Some(bundle) = enclosing_app_bundle(path) {
        return Err(WizardError::DataRootInsideBundle {
            path: path.to_path_buf(),
            bundle,
        });
    }
    if path.exists() && !path.is_dir() {
        return Err(WizardError::DataRootNotADirectory {
            path: path.to_path_buf(),
        });
    }
    // A directory that went away since the check above holds nothing;
    // the judgement before the writes sees it again.
    if let Ok(verdict) = detect_library(path) {
        let found = match verdict {
            DetectVerdict::Confirmed(_) => Some(MANIFEST_FILENAME),
            DetectVerdict::Unreadable { reason } => {
                return Err(WizardError::DataRootManifestUnreadable {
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
            return Err(WizardError::DataRootInUse {
                path: path.to_path_buf(),
                marker,
            });
        }
    }
    if let Some(entry) = registered
        .iter()
        .find(|entry| same_root(&entry.data_dir, path))
    {
        return Err(WizardError::DataRootRegistered {
            path: path.to_path_buf(),
            name: entry.name.clone(),
        });
    }
    Ok(())
}

/// Judge `name` as the name of a new library, against the registry's
/// `registered` entries: it must keep to the library-name rule and name
/// no entry yet. `derived` says the name was taken from the data root's
/// directory name, which the refusal then says.
pub(super) fn judge_library_name(
    name: &str,
    derived: bool,
    registered: &[LibraryEntry],
) -> Result<(), WizardError> {
    validate_library_name(name).map_err(|reason| WizardError::InvalidLibraryName {
        name: name.to_string(),
        reason,
        derived,
    })?;
    if let Some(entry) = registered.iter().find(|entry| entry.name == name) {
        return Err(WizardError::LibraryNameTaken {
            name: name.to_string(),
            existing_root: entry.data_dir.clone(),
        });
    }
    Ok(())
}

/// Step 4: ingest a synthetic fixture into a tempdir and query for its
/// marker token. Proves the embed and search pipeline runs end-to-end
/// on this host before the wizard writes anything to the real data
/// root. The tempdir is `RemoveOnDrop`, so a failure here leaves no
/// residue regardless of where it fails. A zero-hit search is not an
/// error at this layer — the driver decides.
async fn run_smoke(ollama_url: &str, embed_model: &str) -> Result<SmokeReport> {
    let tmpdir = tempfile::tempdir().context("create smoke tempdir")?;
    let smoke_root = tmpdir.path().to_path_buf();
    for sub in SKELETON_SUBDIRS {
        std::fs::create_dir_all(smoke_root.join(sub))
            .with_context(|| format!("create smoke skeleton dir {sub}"))?;
    }
    let fixture_path = smoke_root.join("smoke.txt");
    std::fs::write(&fixture_path, SMOKE_FIXTURE).context("write smoke fixture")?;

    let cfg = Config::new(smoke_root.clone());
    let embed_cfg = EmbedConfig {
        ollama_url: ollama_url.to_string(),
        model: embed_model.to_string(),
        ..Default::default()
    };

    let report = smoke_ingest(&cfg, &embed_cfg, &fixture_path).await?;
    if report.chunks_written == 0 {
        eyre::bail!("smoke ingest produced zero chunks");
    }

    let hits = smoke_search(&cfg, &embed_cfg).await?;
    Ok(SmokeReport {
        chunks_written: report.chunks_written,
        hits,
        marker_query: SMOKE_QUERY,
    })
}

async fn smoke_ingest(
    cfg: &Config,
    embed_cfg: &EmbedConfig,
    fixture: &Path,
) -> Result<bookrack_ops::pipeline::book::IngestReport> {
    let mut corpus = Corpus::open_for_write(&cfg.corpus_db()).context("open smoke corpus")?;
    let mut catalog = Catalog::open_for_write(&cfg.catalog_db(), &cfg.backup_dir())
        .context("open smoke catalog")?;
    let embedder = build_embedder(embed_cfg)?;
    let params = IngestParams {
        embed: embed_cfg.clone(),
        ..Default::default()
    };
    ingest_book(
        fixture,
        &mut corpus,
        &mut catalog,
        &cfg.lancedb_dir(),
        &cfg.books_dir(),
        &embedder,
        &params,
    )
    .await
    .context("smoke ingest")
}

async fn smoke_search(cfg: &Config, embed_cfg: &EmbedConfig) -> Result<usize> {
    let embedder = build_embedder(embed_cfg)?;
    let library = Library::open(
        cfg.corpus_db(),
        cfg.catalog_db(),
        &cfg.lancedb_dir(),
        embedder,
        embed_cfg.model.clone(),
        1,
    )
    .await
    .context("open smoke library")?;
    let ops = Ops::with_library(
        library,
        cfg.corpus_db(),
        cfg.catalog_db(),
        &cfg.lancedb_dir(),
        cfg.books_dir(),
        cfg.backup_dir(),
    );
    let hits = reads::search::search(
        &ops,
        &Caller::cli(),
        SMOKE_QUERY,
        SearchOptions::default(),
        None,
    )
    .await
    .context("smoke search")?;
    Ok(hits.len())
}

fn build_embedder(embed_cfg: &EmbedConfig) -> Result<OllamaEmbedClient> {
    OllamaEmbedClient::new(
        &embed_cfg.ollama_url,
        &embed_cfg.model,
        embed_cfg.request_timeout,
        embed_cfg.max_retries,
        embed_cfg.backoff_base,
    )
    .context("build smoke embedder")
}

/// Step 5: judge the root and the name again against the registry as
/// it is now — the probes and the smoke run leave time for either to
/// change — then create the real data root, write its identity
/// manifest, and register it under `name` in `registry`. No
/// `config.toml` is written: a library with none runs on the defaults.
fn finalize(
    data_root: &Path,
    name: &str,
    derived: bool,
    registry: &Path,
) -> Result<FinalizeSummary> {
    let registered = read_registry(registry)?;
    judge_new_root(data_root, &registered)?;
    judge_library_name(name, derived, &registered)?;
    create_data_root_skeleton(data_root)?;
    let manifest = new_manifest(name, LibraryKind::Prod, None);
    write_manifest(data_root, &manifest)
        .with_context(|| format!("write manifest in {}", data_root.display()))?;
    write_registry_entry(registry, name, data_root, &manifest)?;
    Ok(FinalizeSummary {
        data_root: data_root.to_path_buf(),
        name: name.to_string(),
        manifest_path: data_root.join(MANIFEST_FILENAME),
        registry: registry.to_path_buf(),
    })
}

fn create_data_root_skeleton(data_root: &Path) -> Result<()> {
    for sub in SKELETON_SUBDIRS {
        let path = data_root.join(sub);
        std::fs::create_dir_all(&path).with_context(|| format!("create {}", path.display()))?;
    }
    Ok(())
}

/// Register `data_root` under `name` in the registry at `registry`,
/// caching the manifest's identity fields in the entry. The entry
/// leaves `mount_at_start` unset, so a daemon mounts the library when
/// it starts.
fn write_registry_entry(
    registry: &Path,
    name: &str,
    data_root: &Path,
    manifest: &LibraryManifest,
) -> Result<()> {
    let entry = LibraryEntryFields {
        data_dir: data_root.to_path_buf(),
        kind: manifest.kind.clone(),
        description: manifest.description.clone(),
        index_profile: None,
        created_at: manifest.created_at.clone(),
        uuid: Some(manifest.uuid.clone()),
        mount_at_start: None,
    };
    upsert_library_entry(registry, name, &entry)
        .with_context(|| format!("register {} into registry", data_root.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use bookrack_core::Explain;

    #[test]
    fn smoke_fixture_contains_the_query_marker() {
        let text = std::str::from_utf8(SMOKE_FIXTURE).expect("fixture is UTF-8");
        assert!(
            text.contains(SMOKE_QUERY),
            "fixture must carry the marker the smoke step searches for"
        );
    }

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

    #[test]
    fn a_new_root_may_be_an_empty_directory_or_not_exist_yet() {
        let tmp = tempfile::tempdir().expect("tempdir");
        judge_new_root(tmp.path(), &[]).expect("an empty directory is fine");
        judge_new_root(&tmp.path().join("not-yet-created"), &[])
            .expect("a missing directory is fine");
    }

    /// The refusal is typed, so the CLI can draw it as summary, detail
    /// and hint; the way out lives in the hint, not in the summary.
    #[test]
    fn a_root_holding_library_data_is_refused_with_register_as_the_way_out() {
        for marker in ["catalog.db", "papers_catalog.db"] {
            let tmp = tempfile::tempdir().expect("tempdir");
            std::fs::write(tmp.path().join(marker), b"fake").expect("seed catalog");
            let err = judge_new_root(tmp.path(), &[]).expect_err("should refuse");
            assert!(
                matches!(err, WizardError::DataRootInUse { marker: found, .. } if found == marker),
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
        let err = judge_new_root(tmp.path(), &[]).expect_err("a readable manifest");
        assert!(
            matches!(err, WizardError::DataRootInUse { marker, .. } if marker == MANIFEST_FILENAME),
            "{err:?}"
        );

        let tmp = tempfile::tempdir().expect("tempdir");
        std::fs::write(tmp.path().join(MANIFEST_FILENAME), b"not a manifest").expect("seed");
        let err = judge_new_root(tmp.path(), &[]).expect_err("an unreadable manifest");
        assert!(
            matches!(err, WizardError::DataRootManifestUnreadable { .. }),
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
        let err = judge_new_root(tmp.path(), &registered).expect_err("should refuse");
        assert!(
            matches!(&err, WizardError::DataRootRegistered { name, .. } if name == "beta"),
            "{err:?}"
        );
        let hint = err.explain().data.hint.unwrap_or_default();
        assert!(hint.contains("bookrack libraries remove beta"), "{hint}");
    }

    #[test]
    fn a_name_must_keep_to_the_rule_and_name_no_entry() {
        let registered = [entry("alpha", Path::new("/roots/alpha"))];
        judge_library_name("beta", false, &registered).expect("a free, well-formed name");

        let err = judge_library_name("alpha", false, &registered).expect_err("taken");
        assert!(
            matches!(&err, WizardError::LibraryNameTaken { existing_root, .. }
                if existing_root == Path::new("/roots/alpha")),
            "{err:?}"
        );
        assert_eq!(
            err.to_string(),
            "the name \"alpha\" already registers another library"
        );

        let given = judge_library_name("my lib", false, &[]).expect_err("a space");
        assert_eq!(
            given.to_string(),
            "cannot name a library \"my lib\": it contains ' '"
        );
        let detail = given.explain().data.detail.unwrap_or_default();
        assert!(
            detail.contains(bookrack_config::LIBRARY_NAME_RULE),
            "{detail}"
        );
        assert!(!detail.contains("directory name"), "{detail}");

        let derived = judge_library_name(".shelf", true, &[]).expect_err("a leading dot");
        let problem = derived.explain();
        let detail = problem.data.detail.unwrap_or_default();
        assert!(detail.contains("directory name"), "{detail}");
        let hint = problem.data.hint.unwrap_or_default();
        assert!(hint.contains("--name <name>"), "{hint}");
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
        let err = judge_new_root(path, &[]).expect_err("should refuse");
        assert!(
            matches!(err, WizardError::DataRootInsideBundle { .. }),
            "unexpected variant: {err:?}"
        );
        let rendered = format!("{err}");
        assert!(
            rendered.contains("/Applications/Bookrack.app"),
            "refusal must name the bundle: {rendered}"
        );
        let hint = err
            .explain()
            .data
            .hint
            .expect("a refusal says what to do next");
        assert!(
            hint.contains("outside the bundle"),
            "refusal must give the way out: {hint}"
        );
    }

    #[test]
    fn a_root_that_is_not_a_directory_is_refused() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("not-a-dir");
        std::fs::write(&path, b"").expect("seed file");
        let err = judge_new_root(&path, &[]).expect_err("should refuse");
        let rendered = format!("{err}");
        assert!(
            rendered.contains("not a directory"),
            "missing reason: {rendered}"
        );
    }

    #[test]
    fn create_data_root_skeleton_creates_each_subdir() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().join("library");
        create_data_root_skeleton(&root).expect("skeleton");
        for sub in SKELETON_SUBDIRS {
            assert!(root.join(sub).is_dir(), "{sub} not created");
        }
    }
}
