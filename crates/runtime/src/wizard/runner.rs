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
    LibraryConfig, LibraryEntry, LibraryKind, LibraryOpError, MANIFEST_FILENAME, RootConfig,
    add_library, default_data_root, list_libraries_at, load_manifest, locate_pdfium,
    pdfium_library_filename, portable_data_dir, registry_target_path,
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
use crate::library_create::{CreateRefusal, CreateSpec, SKELETON_SUBDIRS, create_library};

/// Synthetic fixture the smoke step ingests. Carries a unique marker
/// token so a query for it is guaranteed to hit this very chunk.
const SMOKE_FIXTURE: &[u8] = include_bytes!("fixtures/smoke.txt");

/// Marker token in the fixture. The smoke step queries for this and
/// expects at least one hit; zero hits indicates the embed -> search
/// pipeline is broken end-to-end.
const SMOKE_QUERY: &str = "grommet-zarpkin-3147";

/// How long the wizard waits on one call to a running daemon: the
/// mount of a library it registered, or the creation and mount of one
/// it creates.
// setting: internal -- the wait on one call the wizard makes to a running daemon on the operator's behalf; a mount that exceeds it is reported as failed, a creation fails the run
const DAEMON_CALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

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
    /// before anything is written. With a daemon running, step 5 asks it
    /// to create the library with `library.create`, against the
    /// registry it reads; with none, the library is created here, in
    /// `registry`.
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

        let spec = CreateSpec {
            name,
            root: data_root,
            kind: LibraryKind::Prod,
            index_profile: None,
        };
        let summary = finalize(&spec, derived, &registry).await?;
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
/// registers another root is refused rather than repointed, and so are
/// a root another entry registers and an identity the registry records
/// under another name. Every refusal leaves the registry as it was.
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
    .map_err(|err| match err {
        LibraryOpError::InvalidName { name, reason, .. } => {
            eyre::Report::new(WizardError::PortableNameInvalid {
                root: root.to_path_buf(),
                name,
                reason,
            })
        }
        err => eyre::Report::new(err).wrap_err(format!("register {}", root.display())),
    })?;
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
        AddOutcome::RootRegistered { existing_key, .. } => {
            return Err(WizardError::PortableRootRegistered {
                root: root.to_path_buf(),
                name: existing_key,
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

/// The daemon this environment finds, as the wizard can reach it.
enum RunningDaemon {
    /// A daemon answers on the control socket.
    Connected(bookrack_control_client::ControlClient),
    /// No daemon is running.
    None,
    /// A daemon was found and could not be reached; the reason as the
    /// connection gave it.
    Unreachable(String),
}

/// Find the daemon this environment would talk to and connect to it.
async fn running_daemon() -> RunningDaemon {
    use bookrack_control_client::ControlError;
    let socket = match bookrack_control_client::discover(None) {
        Ok(socket) => socket,
        Err(ControlError::NotRunning) => return RunningDaemon::None,
        Err(err) => return RunningDaemon::Unreachable(err.to_string()),
    };
    match bookrack_control_client::connect_with_default_timeout(&socket, DAEMON_CALL_TIMEOUT).await
    {
        Ok(client) => RunningDaemon::Connected(client),
        Err(ControlError::NotRunning) => RunningDaemon::None,
        Err(err) => RunningDaemon::Unreachable(err.to_string()),
    }
}

/// Ask the daemon this environment finds, if any, to mount `name`.
async fn mount_if_running(name: &str) -> MountOutcome {
    let client = match running_daemon().await {
        RunningDaemon::Connected(client) => client,
        RunningDaemon::None => return MountOutcome::NotRunning,
        RunningDaemon::Unreachable(reason) => return MountOutcome::Failed(reason),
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

/// Judge `path` as the root of a new library, against the registry's
/// `registered` entries, as [`crate::library_create::judge_root`] does.
pub(super) fn judge_new_root(path: &Path, registered: &[LibraryEntry]) -> Result<(), WizardError> {
    crate::library_create::judge_root(path, registered).map_err(|refusal| WizardError::Refused {
        refusal,
        derived: false,
    })
}

/// Judge `name` as the name of a new library, against the registry's
/// `registered` entries, as [`crate::library_create::judge_name`] does.
/// `derived` says the name was taken from the data root's directory
/// name, which the refusal then says.
pub(super) fn judge_library_name(
    name: &str,
    derived: bool,
    registered: &[LibraryEntry],
) -> Result<(), WizardError> {
    crate::library_create::judge_name(name, registered)
        .map_err(|refusal| WizardError::Refused { refusal, derived })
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

/// Step 5: create the library `spec` describes.
///
/// With a daemon running, the daemon creates it with `library.create`
/// and mounts it; the reply says which registry it wrote and whether
/// the library is served. With none, it is created here in `registry`,
/// and mounts when a daemon starts. A daemon that was found and could
/// not be reached leaves the creation to this process too, and the
/// summary says the daemon did not mount it. Either way the root and
/// the name are judged again against the registry the creation writes,
/// as it is then — the probes and the smoke run leave time for either
/// to change.
async fn finalize(spec: &CreateSpec, derived: bool, registry: &Path) -> Result<FinalizeSummary> {
    let mount = match running_daemon().await {
        RunningDaemon::Connected(client) => return create_through_daemon(&client, spec).await,
        RunningDaemon::None => MountOutcome::NotRunning,
        RunningDaemon::Unreachable(reason) => MountOutcome::Failed(reason),
    };
    let created =
        create_library(spec, registry).map_err(|err| match err.downcast::<CreateRefusal>() {
            Ok(refusal) => eyre::Report::new(WizardError::Refused { refusal, derived }),
            Err(err) => err,
        })?;
    Ok(FinalizeSummary {
        data_root: created.data_dir,
        name: created.name,
        manifest_path: created.manifest_path,
        registry: created.registry,
        mount,
    })
}

/// Ask the running daemon behind `client` to create and mount the
/// library `spec` describes. A refusal arrives as the daemon worded it,
/// and fails the run with nothing written.
async fn create_through_daemon(
    client: &bookrack_control_client::ControlClient,
    spec: &CreateSpec,
) -> Result<FinalizeSummary> {
    let mut params = serde_json::json!({ "name": spec.name, "root": spec.root });
    if let Some(profile) = &spec.index_profile {
        params["index_profile"] = serde_json::json!(profile);
    }
    let reply = client
        .call_raw("library.create", params)
        .await
        .context("create the library through the running daemon")?;
    let reply: CreateReply =
        serde_json::from_value(reply).context("read the running daemon's library.create reply")?;
    let mount = if reply.mounted {
        MountOutcome::Mounted
    } else {
        MountOutcome::Failed(
            reply
                .reason
                .map(|reason| reason.summary)
                .unwrap_or_else(|| "the daemon gave no reason".to_string()),
        )
    };
    Ok(FinalizeSummary {
        manifest_path: reply.data_dir.join(MANIFEST_FILENAME),
        data_root: reply.data_dir,
        name: reply.name,
        registry: reply.registry,
        mount,
    })
}

/// The fields of a `library.create` reply the wizard reports.
#[derive(serde::Deserialize)]
struct CreateReply {
    name: String,
    data_dir: PathBuf,
    registry: PathBuf,
    mounted: bool,
    #[serde(default)]
    reason: Option<bookrack_core::Problem>,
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

    /// The wizard answers a name refusal with the two ways it takes a
    /// name, and says when the name was taken from the directory; the
    /// summary is the creation's own.
    #[test]
    fn a_name_refusal_points_at_the_question_and_the_flag() {
        let registered = [entry("alpha", Path::new("/roots/alpha"))];
        let taken = judge_library_name("alpha", false, &registered).expect_err("taken");
        assert_eq!(
            taken.to_string(),
            "the name \"alpha\" already registers another library"
        );
        let problem = taken.explain();
        assert_eq!(
            problem.data.hint.as_deref(),
            Some("Type another name, or pass --name <name>.")
        );
        assert_eq!(
            problem.data.detail.as_deref(),
            Some("The registry records \"alpha\" at /roots/alpha.")
        );

        let given = judge_library_name("my lib", false, &[]).expect_err("a space");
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

    /// A root refusal reads as the creation words it.
    #[test]
    fn a_root_refusal_is_the_creation_refusal_as_it_stands() {
        let tmp = tempfile::tempdir().expect("tempdir");
        std::fs::write(tmp.path().join("catalog.db"), b"fake").expect("seed catalog");
        let err = judge_new_root(tmp.path(), &[]).expect_err("should refuse");
        let WizardError::Refused { refusal, .. } = &err else {
            panic!("a root refusal is a creation refusal: {err:?}");
        };
        assert_eq!(refusal.explain(), err.explain());
    }
}
