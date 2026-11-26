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
    AddOptions, AddOutcome, Config, DaemonConfig, DaemonFlags, EmbedConfig, EnvSnapshot,
    LibraryConfig, LibraryEntryFields, LibraryKind, LibraryManifest, MANIFEST_FILENAME, RootConfig,
    add_library, default_data_root, load_manifest, locate_pdfium, new_manifest,
    pdfium_library_filename, portable_data_dir, registry_target_path,
    upsert_library_entry_claiming_default, write_manifest,
};

use bookrack_corpus::Corpus;
use bookrack_embed::OllamaEmbedClient;
use bookrack_ops::pipeline::book::{IngestParams, ingest_book};
use bookrack_ops::{Caller, Ops, SearchOptions, reads};
use bookrack_query::Library;
use eyre::{Context, Result};

use super::{
    DataRootChoice, DataRootHint, FinalizeSummary, MountOutcome, OllamaStep, PdfiumChoice,
    PdfiumInstallOutcome, PdfiumReport, PortableLayout, RegisterSummary, SmokeOutcome, SmokeReport,
    WizardDriver, WizardError,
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
    /// Accept an existing data root that already holds a `catalog.db`.
    /// Without this flag the wizard refuses, so a misconfigured run
    /// cannot silently graft itself onto a populated library.
    pub force: bool,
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
    /// Run the five steps in fixed order. The driver's `Err` is the
    /// only abort path; the runner does not retry or jump back.
    ///
    /// A step-1 answer to register the library beside the binary ends
    /// the run after that registration: nothing is probed, smoke-tested,
    /// or created for a library that already exists.
    pub async fn run<D: WizardDriver>(driver: &D, opts: WizardOpts) -> Result<()> {
        let hint = DataRootHint {
            portable: portable_layout(),
            default_root: default_data_root(),
            data_dir: opts.data_dir.clone(),
            non_interactive: opts.non_interactive,
            force: opts.force,
        };
        let data_root = match driver.step_data_root(hint).await? {
            DataRootChoice::Create(root) => root,
            DataRootChoice::RegisterPortable(root) => {
                let summary = register_existing_library(&root).await?;
                driver.step_registered(&summary).await?;
                return Ok(());
            }
        };
        validate_unused_or_force(&data_root, opts.force)?;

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

        let summary = finalize(&data_root)?;
        driver.step_finalize(&summary).await?;
        Ok(())
    }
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
/// then ask a running daemon to mount it.
///
/// The name is derived, not passed: a derived name that already
/// registers another root is refused rather than repointed, and so is
/// an identity the registry records under another name. Either refusal
/// leaves the registry as it was.
pub(super) async fn register_existing_library(root: &Path) -> Result<RegisterSummary> {
    let Some(registry) = registry_target_path() else {
        return Err(WizardError::NoRegistryLocation {
            root: root.to_path_buf(),
        }
        .into());
    };
    let outcome = add_library(
        &registry,
        None,
        root,
        None,
        None,
        AddOptions {
            new_uuid: false,
            default_when_absent: true,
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
        registry,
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

/// Refuse to write into an existing populated data root unless the
/// operator passed `force`. The marker tested is `catalog.db`: an
/// empty directory the user just made by hand is fine, but a directory
/// that already holds a library must not be silently re-init'd.
///
/// A path inside a macOS application bundle is refused outright, ahead
/// of the other two judgements and regardless of `force`: that flag
/// says the operator accepts an existing library at the root, which is
/// a different statement from accepting that the root disappears on the
/// next upgrade.
pub(super) fn validate_unused_or_force(path: &Path, force: bool) -> Result<(), WizardError> {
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
    if path.join("catalog.db").exists() && !force {
        return Err(WizardError::DataRootInUse {
            path: path.to_path_buf(),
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

/// Step 5: create the real data root, write its identity manifest, and
/// merge a pointer into the platform-default registry. No
/// `config.toml` is written: a library with none runs on the defaults,
/// and one an operator wrote by hand is left as it is.
fn finalize(data_root: &Path) -> Result<FinalizeSummary> {
    create_data_root_skeleton(data_root)?;
    let (manifest, manifest_kept) = ensure_library_manifest(data_root, "default")?;
    let registry = write_default_registry(data_root, &manifest)?;
    Ok(FinalizeSummary {
        data_root: data_root.to_path_buf(),
        name: String::from("default"),
        manifest_path: data_root.join(MANIFEST_FILENAME),
        manifest_kept,
        registry,
    })
}

fn create_data_root_skeleton(data_root: &Path) -> Result<()> {
    for sub in SKELETON_SUBDIRS {
        let path = data_root.join(sub);
        std::fs::create_dir_all(&path).with_context(|| format!("create {}", path.display()))?;
    }
    Ok(())
}

/// Ensure the data root carries an identity manifest, returning it. An
/// existing manifest is preserved so the library's uuid stays stable
/// across reruns — the manifest is identity, not configuration, so
/// `force` never regenerates it; only a root without one gets a freshly
/// generated uuid. The bool reports whether an existing manifest was
/// kept.
fn ensure_library_manifest(data_root: &Path, name: &str) -> Result<(LibraryManifest, bool)> {
    if let Some(existing) = load_manifest(data_root)
        .with_context(|| format!("read manifest in {}", data_root.display()))?
    {
        return Ok((existing, true));
    }
    let manifest = new_manifest(name, LibraryKind::Prod, None);
    write_manifest(data_root, &manifest)
        .with_context(|| format!("write manifest in {}", data_root.display()))?;
    Ok((manifest, false))
}

/// Register `default = <data_root>` in the registry the write-side
/// commands target (`BOOKRACK_REGISTRY` when set, else the
/// platform-default file), caching the manifest's identity fields in
/// the entry. Returns `None` when no registry path could be resolved;
/// the driver then says how to register the library later.
fn write_default_registry(data_root: &Path, manifest: &LibraryManifest) -> Result<Option<PathBuf>> {
    let Some(path) = registry_target_path() else {
        return Ok(None);
    };
    let entry = LibraryEntryFields {
        data_dir: data_root.to_path_buf(),
        kind: manifest.kind.clone(),
        description: manifest.description.clone(),
        index_profile: None,
        created_at: manifest.created_at.clone(),
        uuid: Some(manifest.uuid.clone()),
        mount_at_start: None,
    };
    upsert_library_entry_claiming_default(&path, "default", &entry)
        .with_context(|| format!("register {} into registry", data_root.display()))?;
    Ok(Some(path))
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

    #[test]
    fn validate_unused_or_force_accepts_an_empty_directory() {
        let tmp = tempfile::tempdir().expect("tempdir");
        validate_unused_or_force(tmp.path(), false).expect("empty dir is fine");
    }

    #[test]
    fn validate_unused_or_force_accepts_a_missing_directory() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let target = tmp.path().join("not-yet-created");
        validate_unused_or_force(&target, false).expect("missing dir is fine");
    }

    /// The refusal is typed, so the CLI can draw it as summary, detail
    /// and hint; the way out lives in the hint, not in the summary.
    #[test]
    fn validate_unused_or_force_refuses_populated_root_without_force() {
        let tmp = tempfile::tempdir().expect("tempdir");
        std::fs::write(tmp.path().join("catalog.db"), b"fake").expect("seed catalog");
        let err = validate_unused_or_force(tmp.path(), false).expect_err("should refuse");
        assert!(
            matches!(err, WizardError::DataRootInUse { .. }),
            "unexpected variant: {err:?}"
        );
        let hint = err
            .explain()
            .data
            .hint
            .expect("a refusal says what to do next");
        assert!(hint.contains("--force"), "missing --force hint: {hint}");
    }

    #[test]
    fn validate_unused_or_force_accepts_populated_root_with_force() {
        let tmp = tempfile::tempdir().expect("tempdir");
        std::fs::write(tmp.path().join("catalog.db"), b"fake").expect("seed catalog");
        validate_unused_or_force(tmp.path(), true).expect("--force overrides");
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
    fn validate_unused_or_force_refuses_a_path_inside_an_app_bundle() {
        let path = Path::new("/Applications/Bookrack.app/Contents/Resources/bookrack-data");
        let err = validate_unused_or_force(path, false).expect_err("should refuse");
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
    fn validate_unused_or_force_refuses_a_non_directory_path() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("not-a-dir");
        std::fs::write(&path, b"").expect("seed file");
        let err = validate_unused_or_force(&path, false).expect_err("should refuse");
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

    #[test]
    fn ensure_library_manifest_writes_a_new_manifest_and_preserves_it() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (first, kept) = ensure_library_manifest(tmp.path(), "default").expect("first");
        assert!(!kept, "a fresh root writes a new manifest");
        assert_eq!(first.name, "default");
        assert_eq!(first.kind, LibraryKind::Prod);
        assert!(load_manifest(tmp.path()).expect("load").is_some());
        // A rerun keeps the same identity — the uuid never regenerates.
        let (second, kept) = ensure_library_manifest(tmp.path(), "renamed").expect("second");
        assert!(kept, "an existing manifest is kept");
        assert_eq!(second.uuid, first.uuid);
        assert_eq!(second.name, "default");
    }
}
