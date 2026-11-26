// SPDX-License-Identifier: Apache-2.0

//! First-run wizard, driver-agnostic.
//!
//! [`Wizard::run`] walks a fixed five-step state machine; every
//! interactive surface goes through [`WizardDriver`]. The first three
//! steps make no on-disk changes. Step one settles the data root and
//! the name the library is registered under, and the run refuses there
//! a root that already holds a library or is already registered, and a
//! name that cannot name one or already names another: nothing is
//! probed for a library the run would not create. Step four exercises
//! the full ingest -> embed -> query pipeline against a tempdir,
//! leaving the chosen data root untouched until validation passes.
//! Step five judges the root and the name again against the registry
//! as it is then, creates the real data root, writes its identity
//! manifest, and registers it under its name.
//!
//! A host whose registry location cannot be found is refused before
//! the first question: there would be nowhere to record the library.
//!
//! One answer to step one ends the run there: a `bookrack-data`
//! directory beside the binary that already holds a library is
//! registered as it stands, and mounted when a daemon is running,
//! instead of being created again.
//!
//! `CliWizardDriver` is the terminal implementation; a GUI front end
//! implements the same trait to drive the identical probes and writes.

use std::path::{Path, PathBuf};

use bookrack_config::{LIBRARY_NAME_RULE, LibraryEntry, LibraryManifest, LibraryNameError};
use bookrack_core::{Explain, Problem};
use eyre::Result;

use crate::backend_probe::EmbedBackendState;

mod cli_driver;
mod runner;

pub use cli_driver::CliWizardDriver;
/// Shared with `doctor` so the guard that refuses a bundle path and the
/// warning about one already in use judge by the same predicate.
pub(crate) use runner::enclosing_app_bundle;
pub use runner::{Wizard, WizardOpts};

/// The five wizard steps, in execution order. The runner never skips
/// or reorders them; drivers can use this to render progress.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WizardStep {
    DataRoot,
    Pdfium,
    Ollama,
    Smoke,
    Finalize,
}

/// A `bookrack-data` directory beside the running binary, as step 1
/// found it.
#[derive(Debug, Clone)]
pub struct PortableLayout {
    /// The directory, from `bookrack_config::portable_data_dir()`.
    pub path: PathBuf,
    /// The identity manifest the directory carries, when it carries one
    /// that reads: a library is already built there, so the wizard
    /// offers to register it rather than to create one.
    pub manifest: Option<LibraryManifest>,
}

/// Inputs the runner hands to the driver for step 1. `portable` is the
/// `bookrack-data` directory beside the binary, if one exists;
/// `data_dir` is the operator's `--data-dir` value, if any.
/// `registered` is the registry as the run read it, so the driver can
/// refuse a root before rendering its choice; the runner judges the
/// returned path again with the same predicate either way.
pub struct DataRootHint {
    /// An existing portable layout beside the running binary. A
    /// discovery, so it outranks `default_root` as the offer.
    pub portable: Option<PortableLayout>,
    /// Where a root would go on this host if nobody says otherwise,
    /// from `bookrack_config::default_data_root()`. A suggestion, not a
    /// discovery: nothing exists there yet.
    pub default_root: Option<PathBuf>,
    pub data_dir: Option<PathBuf>,
    pub non_interactive: bool,
    /// The registry's entries, sorted by name.
    pub registered: Vec<LibraryEntry>,
}

/// Inputs the runner hands to the driver for the name question, the
/// second half of step 1, once the data root is settled.
pub struct LibraryNameHint<'a> {
    /// The data root the library is created at.
    pub data_root: &'a Path,
    /// The operator's `--name` value, if any.
    pub name: Option<&'a str>,
    /// The data root's directory name: the name the library takes when
    /// none is given. `None` for a root with no final component, or
    /// one that is not UTF-8.
    pub suggested: Option<&'a str>,
    pub non_interactive: bool,
    /// The registry's entries, sorted by name.
    pub registered: &'a [LibraryEntry],
}

/// The driver's answer to step 1.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DataRootChoice {
    /// Create a library at this absolute root: the wizard goes on
    /// through its remaining four steps.
    Create(PathBuf),
    /// Register the library already built in the `bookrack-data`
    /// directory beside the binary, and end there: none of the probes,
    /// the smoke run, or the writes a new library needs.
    RegisterPortable(PathBuf),
}

/// What registering the library beside the binary did, for the driver
/// to report.
pub struct RegisterSummary {
    /// The registry name the library was recorded under: the name its
    /// manifest carries.
    pub name: String,
    /// The library's data root.
    pub data_root: PathBuf,
    /// The registry file the entry was written to.
    pub registry: PathBuf,
    /// Whether a running daemon now serves it.
    pub mount: MountOutcome,
}

/// Whether the library just registered is being served.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MountOutcome {
    /// A running daemon mounted it.
    Mounted,
    /// No daemon is running; the library mounts when one starts.
    NotRunning,
    /// A running daemon was asked to mount it and did not; the reason
    /// as the daemon gave it.
    Failed(String),
}

/// Result of step 2: the PDFium library search. Warn-only; EPUB and
/// TXT ingest still work without the library.
pub struct PdfiumReport {
    /// Platform filename of the dynamic library.
    pub filename: &'static str,
    /// Full path of the library, when the search found it.
    pub found: Option<PathBuf>,
    /// Every directory the search checked, in order.
    pub probed: Vec<PathBuf>,
    /// Whether a pinned binary is published for this platform, i.e.
    /// whether offering a download is meaningful.
    pub installable: bool,
}

/// Driver's answer to the PDFium step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PdfiumChoice {
    /// Proceed without the library; PDF ingest stays unavailable until
    /// it appears.
    Continue,
    /// Download the pinned binary into the managed directory. Only
    /// meaningful when the report says `installable` and nothing was
    /// found.
    Install,
}

/// Outcome of the wizard-initiated PDFium install, for presentation.
pub enum PdfiumInstallOutcome {
    /// The library now sits at this path.
    Installed(PathBuf),
    /// The download or unpack failed; the wizard continues without it.
    Failed(String),
}

/// Step 3 inputs. `backend` is the embed backend's state as the daemon's
/// own preflight judges it; `embed_model` is the model the smoke test
/// embeds with.
pub struct OllamaStep<'a> {
    pub url: &'a str,
    pub embed_model: &'a str,
    pub backend: &'a EmbedBackendState,
}

/// A refusal the wizard makes on the operator's input or the host.
/// Each has a next step, so the CLI reports it as one line with a hint
/// and exits 2, where a failure without one keeps its cause chain.
///
/// `Display` is the summary alone; the detail and the hint come from
/// [`Explain`], so a surface that re-asks a question can print the
/// summary and the hint without the evidence between them.
#[derive(Debug, thiserror::Error)]
pub enum WizardError {
    /// `--non-interactive` without `--data-dir`: there is no prompt to
    /// get the root from.
    #[error("cannot choose a data root without a prompt")]
    DataRootRequired,
    /// An empty answer on a host that offers no default: no portable
    /// layout beside the binary and no platform data directory.
    #[error("a data root path is required")]
    NoDefaultDataRoot,
    /// The root sits inside a macOS application bundle, which an upgrade
    /// replaces wholesale.
    #[error("cannot use a data root inside the application bundle at {}", .bundle.display())]
    DataRootInsideBundle { path: PathBuf, bundle: PathBuf },
    /// The path exists and is not a directory.
    #[error("cannot use {} as a data root: not a directory", .path.display())]
    DataRootNotADirectory { path: PathBuf },
    /// The root already holds a library: its identity manifest, or the
    /// catalog of either side. `marker` is the file found.
    #[error("{} is already a bookrack data root", .path.display())]
    DataRootInUse { path: PathBuf, marker: &'static str },
    /// The root carries an identity manifest this build cannot read.
    #[error("cannot use {} as a data root: its identity manifest cannot be read", .path.display())]
    DataRootManifestUnreadable { path: PathBuf, reason: String },
    /// The registry already records an entry at the root, which holds no
    /// library data.
    #[error("{} is already registered as \"{name}\"", .path.display())]
    DataRootRegistered { path: PathBuf, name: String },
    /// No name was given and none can be taken from the data root's
    /// directory name.
    #[error("a library name is required")]
    LibraryNameRequired { root: PathBuf },
    /// The name breaks [`LIBRARY_NAME_RULE`]. `derived` says it was
    /// taken from the data root's directory name rather than given.
    #[error("cannot name a library \"{name}\": {reason}")]
    InvalidLibraryName {
        name: String,
        reason: LibraryNameError,
        derived: bool,
    },
    /// The registry already gives the name to another root.
    #[error("the name \"{name}\" already registers another library")]
    LibraryNameTaken {
        name: String,
        existing_root: PathBuf,
    },
    /// The embed backend is unreachable, lacks the model, or did not
    /// answer as Ollama; the state carries its own wording.
    #[error("{}", .0.explain().summary)]
    EmbedBackend(EmbedBackendState),
    /// The name the library beside the binary carries already registers
    /// another root.
    #[error("cannot register {}: the name \"{name}\" already registers another library", .root.display())]
    PortableNameTaken {
        root: PathBuf,
        name: String,
        existing_root: PathBuf,
    },
    /// The identity the library beside the binary carries is already
    /// registered, under another name.
    #[error("cannot register {}: its identity is already registered as \"{name}\"", .root.display())]
    PortableIdentityTaken {
        root: PathBuf,
        uuid: String,
        name: String,
        existing_root: PathBuf,
    },
    /// Neither the registry variable nor the platform config directory
    /// names a registry file to register the library in.
    #[error("cannot register a library: there is no registry location")]
    NoRegistryLocation,
}

impl Explain for WizardError {
    fn explain(&self) -> Problem {
        match self {
            Self::DataRootRequired => Problem::new(self.to_string())
                .detail(
                    "--non-interactive skips every prompt, including the one for the data root.",
                )
                .hint("Pass --data-dir <path>, or run without --non-interactive."),
            Self::NoDefaultDataRoot => Problem::new(self.to_string())
                .detail(
                    "This host has no portable layout beside the binary and no platform \
                     data directory to default to.",
                )
                .hint("Type a path, or pass --data-dir <path>."),
            Self::DataRootInsideBundle { path, bundle } => Problem::new(self.to_string())
                .detail(format!(
                    "{} is inside {}; upgrading replaces the whole bundle, and every book, \
                     index, and log under it goes with it.",
                    path.display(),
                    bundle.display()
                ))
                .hint("Pick a data root outside the bundle."),
            Self::DataRootNotADirectory { .. } => Problem::new(self.to_string())
                .hint("Pick a directory, or a path that does not exist yet."),
            Self::DataRootInUse { path, marker } => Problem::new(self.to_string())
                .detail(format!("{marker} is present."))
                .hint(format!(
                    "Register the library there with `bookrack libraries register {}`, or \
                     pick another root.",
                    path.display()
                )),
            Self::DataRootManifestUnreadable { reason, .. } => Problem::new(self.to_string())
                .detail(format!("Reading it failed: {reason}."))
                .hint("Pick another root."),
            Self::DataRootRegistered { name, .. } => Problem::new(self.to_string())
                .detail(format!(
                    "The registry records \"{name}\" at this root, which holds no library data."
                ))
                .hint(format!(
                    "Pick another root, or remove the entry with `bookrack libraries remove \
                     {name}` and run `bookrack init` again."
                )),
            Self::LibraryNameRequired { root } => Problem::new(self.to_string())
                .detail(format!(
                    "{} has no directory name that can name a library.",
                    root.display()
                ))
                .hint("Type a name, or pass --name <name>."),
            Self::InvalidLibraryName { derived, .. } => {
                let rule = format!("A library name is {LIBRARY_NAME_RULE}.");
                let detail = if *derived {
                    format!("{rule} The name was taken from the data root's directory name.")
                } else {
                    rule
                };
                Problem::new(self.to_string())
                    .detail(detail)
                    .hint("Type another name, or pass --name <name>.")
            }
            Self::LibraryNameTaken {
                name,
                existing_root,
            } => Problem::new(self.to_string())
                .detail(format!(
                    "The registry records \"{name}\" at {}.",
                    existing_root.display()
                ))
                .hint("Type another name, or pass --name <name>."),
            Self::EmbedBackend(state) => state.explain(),
            Self::PortableNameTaken {
                root,
                name,
                existing_root,
            } => Problem::new(self.to_string())
                .detail(format!(
                    "The registry records \"{name}\" at {}.",
                    existing_root.display()
                ))
                .hint(format!(
                    "Register it under another name with `bookrack libraries register {} \
                     --name <alias>`.",
                    root.display()
                )),
            Self::PortableIdentityTaken {
                root,
                uuid,
                name,
                existing_root,
            } => Problem::new(self.to_string())
                .detail(format!(
                    "The manifest at {} carries uuid {uuid}, which the registry records for \
                     \"{name}\" at {}.",
                    root.display(),
                    existing_root.display()
                ))
                .hint(format!(
                    "If the library moved, point the entry at it with `bookrack libraries add \
                     {name} {root}`; if this is a copy, register it with an identity of its \
                     own with `bookrack libraries register {root} --new-uuid --name <alias>`.",
                    root = root.display()
                )),
            Self::NoRegistryLocation => Problem::new(self.to_string())
                .detail(
                    "BOOKRACK_REGISTRY is unset and the platform config directory cannot be \
                     located.",
                )
                .hint(
                    "Set BOOKRACK_REGISTRY to the registry file, then run `bookrack init` again.",
                ),
        }
    }
}

/// Result of step 4. `Skipped` carries the `--no-smoke` decision so
/// the driver can render the right line.
pub enum SmokeOutcome {
    Skipped,
    Ran(SmokeReport),
}

pub struct SmokeReport {
    pub chunks_written: usize,
    pub hits: usize,
    pub marker_query: &'static str,
}

/// Result of step 5: what the run created and where it registered it.
pub struct FinalizeSummary {
    pub data_root: PathBuf,
    /// The registry name the library is registered under.
    pub name: String,
    pub manifest_path: PathBuf,
    /// The registry file the entry was written to.
    pub registry: PathBuf,
}

#[async_trait::async_trait]
pub trait WizardDriver: Send + Sync {
    /// Step 1: return the absolute data root the rest of the wizard
    /// will operate on, or the library beside the binary to register
    /// instead. Driver owns prompts, defaults, and refusal.
    async fn step_data_root(&self, hint: DataRootHint) -> Result<DataRootChoice>;

    /// Step 1, second half: return the name to register the library at
    /// `hint.data_root` under. Driver owns the prompt, the default, and
    /// refusal; the runner judges the returned name again.
    async fn step_library_name(&self, hint: &LibraryNameHint<'_>) -> Result<String>;

    /// The closing step of a run that registered the library beside the
    /// binary. Runner has already written the registry entry and asked
    /// a running daemon to mount it.
    async fn step_registered(&self, summary: &RegisterSummary) -> Result<()>;

    /// Step 2: present the library search finding and decide whether
    /// to install the pinned binary. Warn-only — driver must not abort
    /// on a missing library, and must answer
    /// [`PdfiumChoice::Continue`] when the library was found or no
    /// pinned binary exists for the platform.
    async fn step_pdfium(&self, report: &PdfiumReport) -> Result<PdfiumChoice>;

    /// Step 2b: present the install outcome. Only called when step 2
    /// answered [`PdfiumChoice::Install`]. Warn-only — a failed
    /// install leaves PDF ingest unavailable, nothing worse.
    async fn step_pdfium_install(&self, outcome: &PdfiumInstallOutcome) -> Result<()>;

    /// Step 3: present the embed backend's state. A terminal driver
    /// aborts on anything but `Ready`, returning
    /// [`WizardError::EmbedBackend`] so the refusal carries the state's
    /// own hint.
    async fn step_ollama(&self, step: &OllamaStep<'_>) -> Result<()>;

    /// Step 4: present the smoke outcome. Driver decides abort vs
    /// continue if `outcome.hits == 0`.
    async fn step_smoke(&self, outcome: &SmokeOutcome) -> Result<()>;

    /// Step 5: present the finalize summary. Runner has already
    /// written the config + registry; this is the closing line.
    async fn step_finalize(&self, summary: &FinalizeSummary) -> Result<()>;
}
