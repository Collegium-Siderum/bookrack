// SPDX-License-Identifier: Apache-2.0

//! Path and environment resolution — the single entry point.
//!
//! Every filesystem path the program uses is derived here, from one
//! environment-configured data root. No path is ever a literal in
//! business code: callers ask a [`Config`] for the path they need.
//!
//! The data root is deliberately kept *outside* the project workspace.
//! It holds all book data — source files, the opaque intake store, the
//! databases, and the vector store — so book content, including real
//! titles, never sits next to the source code.

use std::collections::BTreeSet;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use bookrack_core::knob::{
    Candidate, DotenvSupply, KnobOrigin, KnobReach, Layer, ReadAt, resolve_knob,
};

pub mod advice_record;
mod daemon_config;
mod detect;
mod env;
mod knobs;
mod library_config;
pub mod llama_server_pin;
mod manifest;
mod profile_ref;
mod registry;
pub mod reranker_model_pin;

pub use daemon_config::{ConsoleDefault, DaemonConfig, DaemonFlags};
pub use detect::{
    DetectError, DetectVerdict, ScanOutcome, Signal, detect_library, library_data_marker,
    mounted_volumes, scan_for_libraries,
};
pub use env::EnvSnapshot;
pub use knobs::{
    NATIVE_DEPENDENCY_KNOBS, NativeDependencyKnob, NativeDependencyOrigin, knob_catalog,
    knob_origins, library_origins, native_dependency_origins, selection_origins,
};
pub use library_config::LibraryConfig;
pub use manifest::{
    LibraryManifest, MANIFEST_FILENAME, MANIFEST_FORMAT, MANIFEST_SCHEMA_VERSION, ManifestError,
    ManifestIdentitySeed, ManifestWriteError, load_manifest, new_manifest, render_manifest_toml,
    set_manifest_index_profile, write_manifest,
};
pub use profile_ref::{
    ProfileRefDrift, ProfileRefOrigin, effective_profile_reference, profile_reference_drift,
    registry_profile_ref_in,
};
pub use registry::{
    LIBRARY_NAME_RULE, LibraryKind, LibraryNameError, RawRegistryEntry, Registry,
    RegistryEntryTable, parse_registry, validate_library_name,
};

bookrack_core::fixed_settings! {
    owner = "config";
    "reranker.server_batch_size" = RERANKER_SERVER_BATCH_SIZE,
        "tokens one physical batch of the supervised rerank server holds",
        acts on "a rerank call, which fails outright on a pair larger than this";
}

/// Environment variable naming the library registry file (TOML). Optional;
/// only `--library` selection needs it. See [`registry`].
///
/// Set it, and it names the *only* registry anything consults: the
/// platform-default file at [`default_registry_path`] is then never
/// read, so no library configured on this machine can annotate or win a
/// resolution behind the caller's back. A blank value is treated as
/// unset.
pub const REGISTRY_ENV: &str = "BOOKRACK_REGISTRY";

/// Environment variable overriding the Ollama endpoint.
pub const OLLAMA_URL_ENV: &str = "BOOKRACK_OLLAMA_URL";

/// Ollama endpoint used when [`OLLAMA_URL_ENV`] is unset.
pub const DEFAULT_OLLAMA_URL: &str = "http://localhost:11434";

/// Environment variable naming an operator-run rerank server. Setting
/// it (or `reranker.url` in `config.toml`) switches the daemon from
/// spawning a supervised llama-server to probing the named endpoint.
pub const RERANKER_URL_ENV: &str = "BOOKRACK_RERANKER_URL";

/// Environment variable setting the `-c` context size of the supervised
/// rerank server.
pub const RERANKER_CTX_ENV: &str = "BOOKRACK_RERANKER_CTX";

/// Environment variable setting `--threads` for the supervised rerank
/// server.
pub const RERANKER_THREADS_ENV: &str = "BOOKRACK_RERANKER_THREADS";

/// `-b`/`-ub` batch sizes the supervised rerank server is launched with.
///
/// Rerank (`--pooling rank`) requires each query+document pair to fit
/// inside one physical batch, and the server rejects a pair larger than
/// `-ub` outright, failing the whole query. Chunked passages are capped
/// at 1000 characters (`ChunkParams::default` in the text crate),
/// which tokenizes to ~1300 tokens in the CJK worst case; 2048 covers
/// that with headroom to spare.
// setting: reranker.server_batch_size
pub const RERANKER_SERVER_BATCH_SIZE: u32 = 2048;

/// `-c` context size for the supervised rerank server when
/// `reranker.ctx` is unset.
///
/// Left unset, the server opens the model's full training context and
/// sizes its KV cache to match — gigabytes for a workload that only
/// ever holds one query+document pair per slot. The server defaults to
/// four parallel slots, so four pairs at
/// [`RERANKER_SERVER_BATCH_SIZE`] bound the whole working set.
///
/// Lives here rather than beside the supervisor because it is the
/// backstop layer of the `reranker.ctx` knob: a row that reported no
/// default would be describing a knob that has one.
// setting: internal -- the Default rung of `reranker.ctx`, reported by `config knobs`
pub const DEFAULT_RERANKER_CTX: u32 = 4 * RERANKER_SERVER_BATCH_SIZE;

/// Environment variable naming the directory database backups are written
/// to. When unset, a `backup/` directory under the data root is used.
pub const BACKUP_DIR_ENV: &str = "BOOKRACK_BACKUP_DIR";

/// Environment variable naming the daemon state directory. When unset,
/// the platform per-user data directory is used; see
/// [`daemon_state_dir`].
pub const DAEMON_STATE_DIR_ENV: &str = "BOOKRACK_DAEMON_STATE_DIR";

/// Environment variable that suppresses loading `.env`.
///
/// A non-blank value turns loading off, except `0`, `false`, `no`, and
/// `off`, which turn it back on; blank is treated as unset.
///
/// It has to come from the real environment: a value written inside
/// `.env` is only read once the file has been loaded, which is the
/// decision this variable makes.
pub const NO_DOTENV_ENV: &str = "BOOKRACK_NO_DOTENV";

/// Load `.env`, searching upward from the current working directory,
/// unless [`NO_DOTENV_ENV`] suppresses it. A missing file is normal and
/// not an error.
///
/// Call it from a binary's entry point, as that entry point's first
/// statement. Two properties depend on that placement. Anything read
/// before it sees an environment the file has not been applied to, so
/// one process could otherwise observe two different values for one
/// variable depending on which code path asked. And taking a file out
/// of the caller's working directory is a decision only a program can
/// make on its own behalf — a library that did it would hand its
/// embedder a configuration source the embedder never asked for.
/// Returns what the load did, so a later report can tell a value the
/// file supplied from one the real environment carried. `None` when the
/// file was suppressed, absent, or unreadable. The result is also
/// recorded process-wide for [`dotenv_load`] to answer without the
/// caller threading it through.
pub fn load_dotenv() -> Option<DotenvLoad> {
    if !should_load_dotenv(|key| std::env::var(key).ok()) {
        return None;
    }
    let before: BTreeSet<String> = std::env::vars_os()
        .filter_map(|(key, _)| key.into_string().ok())
        .collect();
    let path = find_dotenv(&std::env::current_dir().ok()?)?;
    let entries: Vec<(String, String)> = dotenvy::from_path_iter(&path)
        .ok()?
        .filter_map(Result::ok)
        .collect();

    let load = sort_dotenv_entries(path, entries, &before, &mut |key, value| {
        // SAFETY: this runs as the entry point's first statement,
        // before the program spawns a thread or a task and before
        // anything reads a variable. That placement is the whole
        // contract of this function and is why it may not be
        // called from a library.
        unsafe { std::env::set_var(key, value) };
    });
    let _ = DOTENV_LOAD.set(load.clone());
    Some(load)
}

/// Sort the lines of a `.env` into supplied, eclipsed, and rejected,
/// calling `install` for each one supplied and for no other: `before`
/// is the set of names the environment already carried. Factored out of
/// [`load_dotenv`] so the one place a variable is written can be
/// watched without mutating the process environment.
fn sort_dotenv_entries(
    path: PathBuf,
    entries: Vec<(String, String)>,
    before: &BTreeSet<String>,
    install: &mut dyn FnMut(&str, &str),
) -> DotenvLoad {
    let mut supplied: BTreeSet<String> = BTreeSet::new();
    let mut rejected: BTreeSet<String> = BTreeSet::new();
    let mut eclipsed: Vec<(String, String)> = Vec::new();
    for (key, value) in entries {
        if !admits(&key) {
            rejected.insert(key);
            continue;
        }
        if before.contains(&key) {
            eclipsed.push((key, value));
            continue;
        }
        // A repeated key keeps its first line: by the time the second
        // is seen the environment already holds the first, which is
        // the same rule a gap-filling load follows anywhere else.
        if supplied.insert(key.clone()) {
            install(&key, &value);
        }
    }
    eclipsed.sort();
    eclipsed.dedup_by(|a, b| a.0 == b.0);

    DotenvLoad {
        path,
        supplied: supplied.into_iter().collect(),
        eclipsed,
        rejected: rejected.into_iter().collect(),
    }
}

/// The nearest `.env` at or above `from`, as `dotenvy` would find it.
///
/// The search is here rather than in the library because admission
/// happens per key: a loader that let `dotenvy` apply the file first
/// would have to take variables back out of the environment, and a
/// variable briefly set is one another thread can read.
fn find_dotenv(from: &Path) -> Option<PathBuf> {
    from.ancestors()
        .map(|dir| dir.join(".env"))
        .find(|candidate| candidate.is_file())
}

/// Whether `key` may be written into the process environment.
///
/// [`ENV_PREFIX`] is this workspace's own surface, and
/// [`ADMITTED_FOREIGN_ENV`] is the short list of variables that belong
/// to somebody else and are still worth setting here. Everything else
/// is read and dropped: `.env` is found by searching upward from the
/// working directory, so admitting every name means any directory a
/// command is run from can rewrite `HOME`, `TMPDIR`, or `CI` for the
/// process — none of which anyone sets on purpose in a project's
/// configuration file, and each of which changes an answer somewhere
/// far from configuration.
fn admits(key: &str) -> bool {
    key.starts_with(ENV_PREFIX) || ADMITTED_FOREIGN_ENV.contains(&key)
}

/// What a dotenv load did: which file, and which keys it supplied
/// because the real environment carried none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DotenvLoad {
    /// The file that was read.
    pub path: PathBuf,
    /// The keys this load supplied, sorted and without repeats. A key
    /// the real environment already carried is absent: `dotenvy` only
    /// fills gaps.
    pub supplied: Vec<String>,
    /// The keys the file declares that the real environment already
    /// carried, with the value the file would have given, sorted by
    /// key.
    ///
    /// These were read and discarded. Without them a knob the operator
    /// set in both places reports only the winner, and the file's line
    /// looks like it was never written rather than like it lost.
    pub eclipsed: Vec<(String, String)>,
    /// The keys the file declares that [`admits`] refused, sorted and
    /// without repeats.
    ///
    /// The value is not kept: it was never applied to anything, and a
    /// refused line is as likely to be a mistyped variable name as a
    /// deliberate one. What the operator needs is that the line had no
    /// effect, which the name alone says.
    pub rejected: Vec<String>,
}

/// The prefix every variable this workspace defines carries.
///
/// A key without it is one `.env` reaches but no knob row accounts
/// for — see [`DotenvLoad::foreign`].
pub const ENV_PREFIX: &str = "BOOKRACK_";

/// The variables outside [`ENV_PREFIX`] that `.env` may still set.
///
/// Each is one this program's own behaviour depends on, and each has a
/// surface where the shell is not available to set it: a daemon
/// started by a service manager inherits no `export`, and `.env` is then
/// the only place a proxy or a certificate bundle can be named at all.
///
/// The proxy and certificate names are read by the HTTP stack rather
/// than by this workspace, and both spellings are listed because the
/// matcher underneath `reqwest` reads both. `NO_COLOR` is read by the
/// CLI's own renderer, and `RUST_BACKTRACE` by the panic hook the CLI
/// installs — which prints its name as the remedy, so a file that
/// dropped it would contradict the program's own advice.
///
/// The list is deliberately short and deliberately not open-ended:
/// growing it is a decision, and the cost of leaving a name off it is
/// a line in `config effective`, not a silent failure.
pub const ADMITTED_FOREIGN_ENV: &[&str] = &[
    "ALL_PROXY",
    "HTTPS_PROXY",
    "HTTP_PROXY",
    "NO_COLOR",
    "NO_PROXY",
    "RUST_BACKTRACE",
    "SSL_CERT_DIR",
    "SSL_CERT_FILE",
    "all_proxy",
    "http_proxy",
    "https_proxy",
    "no_proxy",
];

/// What a dotenv load did to one variable outside [`ENV_PREFIX`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForeignStatus {
    /// The load put it in the process environment.
    Set,
    /// The real environment already carried one, so the file's line was
    /// read and discarded.
    Eclipsed,
    /// The name is not one `.env` may set, so the line was read and
    /// dropped without ever reaching the environment.
    Rejected,
}

impl ForeignStatus {
    /// The token this status goes on the wire as.
    pub fn as_str(self) -> &'static str {
        match self {
            ForeignStatus::Set => "set",
            ForeignStatus::Eclipsed => "eclipsed",
            ForeignStatus::Rejected => "rejected",
        }
    }
}

/// Serialized as the token, so a front end cannot ship a spelling that
/// disagrees with [`ForeignStatus::as_str`].
impl serde::Serialize for ForeignStatus {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

/// A variable a dotenv load names that lies outside [`ENV_PREFIX`].
///
/// The value is deliberately absent. A foreign variable is as likely to
/// be a proxy URL carrying credentials as it is to be `NO_COLOR`, and a
/// report that prints one is a report an operator cannot paste. The
/// name is what answers the question the section exists for — which of
/// this process's variables came out of a file rather than the shell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ForeignVar<'a> {
    /// The variable's name.
    pub key: &'a str,
    /// What the load did with it.
    pub status: ForeignStatus,
}

impl DotenvLoad {
    /// Every variable this load names that lies outside [`ENV_PREFIX`],
    /// sorted by name.
    ///
    /// `.env` names variables this workspace does not define — a proxy
    /// it is allowed to set, a `HOME` it is not — and no knob row can
    /// report one, because no knob owns the name. This is the list that
    /// says what the file did with each.
    pub fn foreign(&self) -> Vec<ForeignVar<'_>> {
        let mut out: Vec<ForeignVar<'_>> = self
            .supplied
            .iter()
            .map(|key| (key, ForeignStatus::Set))
            .chain(
                self.eclipsed
                    .iter()
                    .map(|(key, _)| (key, ForeignStatus::Eclipsed)),
            )
            .chain(
                self.rejected
                    .iter()
                    .map(|key| (key, ForeignStatus::Rejected)),
            )
            .filter(|(key, _)| !key.starts_with(ENV_PREFIX))
            .map(|(key, status)| ForeignVar {
                key: key.as_str(),
                status,
            })
            .collect();
        out.sort_by_key(|var| var.key);
        out
    }

    /// This load in the borrowed form a knob row consults.
    pub fn supply(&self) -> bookrack_core::knob::DotenvSupply<'_> {
        bookrack_core::knob::DotenvSupply {
            path: self.path_str(),
            supplied: &self.supplied,
            eclipsed: &self.eclipsed,
        }
    }

    /// The file's path as the row reports it.
    fn path_str(&self) -> &str {
        self.path.to_str().unwrap_or("<non-utf8 path>")
    }
}

/// The dotenv load this process performed, if any.
///
/// Empty in a process that never called [`load_dotenv`] — a library
/// embedding this crate rather than a binary entry point. That is
/// reported as "no dotenv layer", which is not the same claim as "the
/// file supplied nothing", and the knob rows keep them apart by
/// offering no `Dotenv` candidate at all.
pub fn dotenv_load() -> Option<&'static DotenvLoad> {
    DOTENV_LOAD.get()
}

static DOTENV_LOAD: OnceLock<DotenvLoad> = OnceLock::new();

/// The pure core of [`load_dotenv`]: whether the file should be read.
fn should_load_dotenv(get: impl Fn(&str) -> Option<String>) -> bool {
    match no_dotenv_knob(get(NO_DOTENV_ENV)).value {
        Some(value) => matches!(
            value.to_ascii_lowercase().as_str(),
            "0" | "false" | "no" | "off"
        ),
        None => true,
    }
}

/// Resolved configuration. Construct with [`Config::resolve`] (a
/// registered library, by name) or [`Config::new`] (an explicit data
/// root, taken as given).
#[derive(Debug, Clone)]
pub struct Config {
    data_dir: PathBuf,
    library: Option<String>,
    source: ResolutionSource,
    root_config: RootConfig,
    config_notices: Vec<ConfigNotice>,
    backup_dir: KnobOrigin,
}

/// How the data root in a resolved [`Config`] was selected.
///
/// Surfaced to operators by `bookrack doctor` and `config effective`,
/// so a wrong root is diagnosed by reading the source, not by guessing.
/// A library is selected by its registry name and nothing else; a root
/// is never selected by its path, and the registry names no default.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolutionSource {
    /// Won by `--library <name>`, with the path looked up in the
    /// registry — the [`REGISTRY_ENV`] one when set, else the
    /// platform-default one.
    LibraryFlag,
    /// Constructed directly via [`Config::new`], bypassing resolution.
    Explicit,
}

impl ResolutionSource {
    /// The ladder in descending priority, as `Config::resolve` walks
    /// it.
    ///
    /// [`ResolutionSource::Explicit`] is deliberately absent: it is not
    /// a rung that can win, it is the mark of a [`Config::new`] that
    /// never climbed. A row for such a config reports that one source
    /// alone, because no other could have applied.
    pub(crate) const LADDER: [ResolutionSource; 1] = [ResolutionSource::LibraryFlag];

    /// The knob layer this rung stands for, and the site within it.
    pub(crate) fn as_layer(self) -> (Layer, &'static str) {
        match self {
            ResolutionSource::LibraryFlag => (Layer::Flag, "--library"),
            ResolutionSource::Explicit => (Layer::Flag, "constructed directly"),
        }
    }
}

/// How the library to operate on was selected on the command line.
/// With no name, a command that acts on one library has nothing to act
/// on and refuses before it resolves anything.
#[derive(Debug, Default, Clone)]
pub struct LibrarySelection {
    /// A registry library name, from `--library`.
    pub library: Option<String>,
}

/// Why configuration resolution failed.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    /// The selected data root is not an existing directory — usually a
    /// registry entry whose root was moved or is on a volume that is
    /// not mounted.
    #[error("the data root {} is not an existing directory", .0.display())]
    DataDirNotFound(PathBuf),
    /// `--library` names a library the registry does not define.
    /// `available` lists the names the registry does carry, so the
    /// operator can pick the right one without a separate
    /// `libraries list` call.
    #[error(
        "no library named {name:?} in the registry (available: {})",
        if available.is_empty() { "<none>".to_string() } else { available.join(", ") }
    )]
    UnknownLibrary {
        /// The name passed to `--library`.
        name: String,
        /// Library names the registry currently carries, sorted.
        available: Vec<String>,
    },
    /// `--library` was given but no registry exists — neither the
    /// [`REGISTRY_ENV`] file nor the platform-default registry.
    #[error(
        "--library needs a registry; set {REGISTRY_ENV} to a TOML file, or create the \
         platform-default registry with `bookrack libraries add`"
    )]
    RegistryNotConfigured,
    /// The registry file could not be read.
    #[error("cannot read the registry at {}", .path.display())]
    RegistryUnreadable {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    /// The registry file is not valid TOML or has the wrong shape.
    #[error("the registry at {} is malformed", .path.display())]
    RegistryMalformed {
        path: PathBuf,
        #[source]
        source: toml::de::Error,
    },
    /// The registry file parses as TOML but a key the writer needs to
    /// edit is the wrong type — e.g. `libraries` is a string rather
    /// than a table. The writer refuses to overwrite a file it does
    /// not understand; the operator fixes it (or removes it) by hand.
    #[error("the registry at {} cannot be merged: {reason}", .path.display())]
    RegistryShape { path: PathBuf, reason: String },
    /// A writer handed the registry a data root that is not absolute.
    /// Entries record absolute roots, so the entry is refused before
    /// anything is written; a caller resolves an operator-typed path
    /// against the working directory first.
    #[error(
        "cannot record library {name:?}: the data root {} is not an absolute path",
        .data_dir.display()
    )]
    RelativeDataRoot {
        /// The registry key the entry would have been written under.
        name: String,
        /// The relative path the writer was given.
        data_dir: PathBuf,
    },
    /// `<data_root>/config.toml` exists but could not be read.
    #[error("cannot read the root config at {}", .path.display())]
    RootConfigUnreadable {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    /// `<data_root>/config.toml` is not valid TOML or has the wrong shape.
    #[error("the root config at {} is malformed", .path.display())]
    RootConfigMalformed {
        path: PathBuf,
        #[source]
        source: toml::de::Error,
    },
    /// The daemon state directory could not be resolved: the override
    /// is unset and the platform reports no per-user data directory.
    #[error(
        "no daemon state directory: set {DAEMON_STATE_DIR_ENV} to a writable \
         directory"
    )]
    DaemonStateDirUnavailable,
}

impl Config {
    /// Resolve the library registered as `name`: its data root, its
    /// `config.toml`, and the values derived from both.
    ///
    /// The registry is the one [`REGISTRY_ENV`] names when it carries a
    /// non-blank value, and the platform-default one otherwise; the
    /// other is then not read. The backup directory is settled here,
    /// from the environment `daemon` was resolved from, so the value a
    /// write uses and the row a report shows come from one reading.
    ///
    /// Only the process environment is read. `.env` is loaded by the
    /// binaries, at their entry points — see [`load_dotenv`] — so a
    /// caller that embeds this crate as a library gets exactly the
    /// environment it set.
    pub fn resolve(name: &str, daemon: &DaemonConfig) -> Result<Config, ConfigError> {
        let registries = load_registries(std::env::var(REGISTRY_ENV).ok(), load_default_registry);
        let selected = select_root(
            name,
            registries.env.as_ref(),
            registries.platform_default.as_ref(),
        );
        let env = daemon.env();
        finish(
            raise_deferred_registry_failure(selected, registries.failure)?,
            |data_dir| backup_dir_knob(data_dir, env.get(BACKUP_DIR_ENV), env.dotenv()),
        )
    }

    /// A configuration for `data_dir` taken as given: no registry is
    /// consulted, no `config.toml` is read, and no environment either —
    /// backups go to `<data_dir>/backup`.
    pub fn new(data_dir: PathBuf) -> Config {
        let backup_dir = backup_dir_knob(&data_dir, None, NO_DOTENV_RECORD);
        Config {
            data_dir,
            library: None,
            source: ResolutionSource::Explicit,
            root_config: RootConfig::default(),
            config_notices: Vec::new(),
            backup_dir,
        }
    }

    /// Per-data-root configuration loaded from `<data_root>/config.toml`,
    /// or the default (every field `None`) when the file was absent.
    pub fn root_config(&self) -> &RootConfig {
        &self.root_config
    }

    /// The keys `<data_root>/config.toml` carries that this build does
    /// not resolve, sorted by key.
    pub fn config_notices(&self) -> &[ConfigNotice] {
        &self.config_notices
    }

    /// The data root that every other path is derived from.
    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// The registry library name the data root was selected from.
    /// `None` only for a [`Config::new`], which names no library.
    pub fn library(&self) -> Option<&str> {
        self.library.as_deref()
    }

    /// How the data root was selected. Surfaced by `bookrack doctor` so
    /// operators can see which precedence rung of [`Config::resolve`]
    /// won, instead of guessing.
    pub fn source(&self) -> ResolutionSource {
        self.source
    }

    /// Directory of user-provided original book files awaiting intake.
    pub fn sources_dir(&self) -> PathBuf {
        self.data_dir.join("sources")
    }

    /// Opaque intake store; each ingested file lives under
    /// `books/<intake_id>/`.
    pub fn books_dir(&self) -> PathBuf {
        self.data_dir.join("books")
    }

    /// SQLite database for the node tree and body text (rebuildable).
    pub fn corpus_db(&self) -> PathBuf {
        self.data_dir.join("corpus.db")
    }

    /// SQLite database for intake, metadata and audit (source of truth).
    pub fn catalog_db(&self) -> PathBuf {
        self.data_dir.join("catalog.db")
    }

    /// SQLite database for translation units, segments, glossary and
    /// audit (source of truth for translation work; never rebuilt from
    /// other stores).
    pub fn translate_db(&self) -> PathBuf {
        translate_db_in(&self.data_dir)
    }

    /// SQLite database for the distilled reference store, opened by
    /// the `refs` crate on the MCP `reference.*` and CLI `distill`
    /// surfaces.
    pub fn reference_db(&self) -> PathBuf {
        reference_db_in(&self.data_dir)
    }

    /// LanceDB directory for the vector store.
    pub fn lancedb_dir(&self) -> PathBuf {
        self.data_dir.join("lancedb")
    }

    /// Opaque intake store; each gleaned paper lives under
    /// `papers/<intake_id>/`.
    pub fn papers_dir(&self) -> PathBuf {
        self.data_dir.join("papers")
    }

    /// SQLite database for the papers node tree and body text
    /// (rebuildable). Parallel to [`Config::corpus_db`], opened by the
    /// glean pipeline rather than ingest.
    pub fn papers_corpus_db(&self) -> PathBuf {
        self.data_dir.join("papers_corpus.db")
    }

    /// SQLite database for paper intake, metadata and audit. Parallel
    /// to [`Config::catalog_db`]; both files share [`Config::backup_dir`]
    /// but are clustered separately by file stem during pruning.
    pub fn papers_catalog_db(&self) -> PathBuf {
        self.data_dir.join("papers_catalog.db")
    }

    /// LanceDB directory for the paper vector store. Parallel to
    /// [`Config::lancedb_dir`]; opened with its own pipeline stamps.
    pub fn papers_lancedb_dir(&self) -> PathBuf {
        self.data_dir.join("lancedb_papers")
    }

    /// LanceDB directory for the translation memory: one row per
    /// sealed translation segment, derived from [`Config::translate_db`]
    /// and rebuilt from it. Its build stamps live in that database.
    pub fn translate_lancedb_dir(&self) -> PathBuf {
        translate_lancedb_in(&self.data_dir)
    }

    /// Per-root directory of log files and crash reports. The daemon
    /// writes its log stream under the daemon state directory (see
    /// [`daemon_state_dir`]); this location holds what earlier
    /// binaries wrote, and support bundles still collect it.
    pub fn logs_dir(&self) -> PathBuf {
        self.data_dir.join("logs")
    }

    /// Directory holding the audit's runtime-loaded rule files
    /// (`publishers.toml`, `watermarks.toml`). Missing files yield
    /// empty rules; the engine treats every value as neutral.
    pub fn audit_rules_dir(&self) -> PathBuf {
        self.data_dir.join("audit-rules")
    }

    /// Directory database backups are written to before a schema
    /// migration: the [`BACKUP_DIR_ENV`] override when the resolution
    /// saw one, otherwise `<data_dir>/backup`, beside the database files
    /// it snapshots. Settled when the configuration was resolved; a
    /// later change to the environment does not move it.
    pub fn backup_dir(&self) -> PathBuf {
        PathBuf::from(knob_value(&self.backup_dir, String::new()))
    }

    /// How [`Config::backup_dir`] was settled, as the row a report
    /// shows for it.
    pub fn backup_dir_origin(&self) -> &KnobOrigin {
        &self.backup_dir
    }
}

/// The reference-store database under `data_dir`. The single
/// definition of that file's name and location: [`Config::reference_db`]
/// and callers that hold a data root without a `Config` both route
/// through it.
pub fn reference_db_in(data_dir: &Path) -> PathBuf {
    data_dir.join("reference.db")
}

/// The translation store under `data_dir`. The single definition of
/// that file's name and location: [`Config::translate_db`] and callers
/// that hold a data root without a `Config` both route through it.
pub fn translate_db_in(data_dir: &Path) -> PathBuf {
    data_dir.join("translate.db")
}

/// The translation-memory directory under `data_dir`; see
/// [`Config::translate_lancedb_dir`].
pub fn translate_lancedb_in(data_dir: &Path) -> PathBuf {
    data_dir.join("lancedb_translate")
}

/// Directory for daemon-scoped state that spans libraries: the ingest
/// queue snapshot, and daemon-process assets that must not live under
/// any single library's data root. Unlike the [`Config`] path accessors
/// it is not derived from a data root — one daemon process owns exactly
/// one of these regardless of how many libraries it serves.
///
/// The [`DAEMON_STATE_DIR_ENV`] override wins when set and non-blank;
/// otherwise the per-user platform data directory is used
/// (`<data_dir>/bookrack/daemon`, the same base the managed PDFium and
/// reranker installs live under). The directory is not created here;
/// callers create it before first use.
pub fn daemon_state_dir() -> Result<PathBuf, ConfigError> {
    daemon_state_dir_from(std::env::var(DAEMON_STATE_DIR_ENV).ok())
}

/// The pure layer of [`daemon_state_dir`], factored out so it can be
/// tested without mutating process-global environment variables.
fn daemon_state_dir_from(override_dir: Option<String>) -> Result<PathBuf, ConfigError> {
    daemon_state_dir_knob(override_dir, NO_DOTENV_RECORD)
        .value
        .map(PathBuf::from)
        .ok_or(ConfigError::DaemonStateDirUnavailable)
}

/// One entry in the library registry: a name, its data root, and the
/// metadata the registry caches for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibraryEntry {
    /// Short symbolic name a caller passes to `--library`.
    pub name: String,
    /// Absolute data root the registry maps the name to.
    pub data_dir: PathBuf,
    /// Library kind. A legacy bare-path entry reports the default
    /// [`LibraryKind::Prod`].
    pub kind: LibraryKind,
    /// Free-form description, when the entry carries one.
    pub description: Option<String>,
    /// Index-profile name the entry records, when set. A cache of the
    /// manifest's `index_profile`, like the identity fields below it:
    /// [`effective_profile_reference`] prefers the manifest, and
    /// `libraries scan` refreshes a stale copy.
    pub index_profile: Option<String>,
    /// Cached RFC 3339 creation timestamp, when set.
    pub created_at: Option<String>,
    /// Cached library uuid, when set.
    pub uuid: Option<String>,
    /// Whether a daemon mounts the library when it starts; `true` when
    /// the entry does not say.
    pub mount_at_start: bool,
}

/// Read the library registry and return every entry, sorted by name.
///
/// Resolves the registry file the same way the write verbs do (see
/// [`registry_target_path`]): [`REGISTRY_ENV`] wins when set;
/// otherwise the platform-default registry is read when it exists.
/// Returns `Ok(None)` when neither names a registry — a host where
/// nothing has been registered yet has no registry to list. A registry
/// named by [`REGISTRY_ENV`] that
/// is missing, malformed, or unreadable surfaces as the matching
/// error; a missing platform-default file is simply `Ok(None)`.
pub fn list_libraries() -> Result<Option<Vec<LibraryEntry>>, ConfigError> {
    // root identity: registry
    Ok(list_libraries_with_notices()?.map(|loaded| loaded.entries))
}

/// [`list_libraries`] plus a notice for each key the registry carries
/// that this build reads and ignores. Both come from one read of the
/// file, so a registry rewritten between two reads cannot hand back the
/// entries of one version and the notices of another.
pub fn list_libraries_with_notices() -> Result<Option<LoadedRegistry>, ConfigError> {
    if let Some(loaded) = libraries_with_notices_from(std::env::var(REGISTRY_ENV).ok())? {
        return Ok(Some(loaded));
    }
    Ok(load_default_registry()?.map(|registry| LoadedRegistry::from(&registry)))
}

/// The [`REGISTRY_ENV`] layer of [`list_libraries_with_notices`], pure
/// so tests do not mutate the process environment. `Ok(None)` means the
/// env var is unset or blank; the caller falls through to the platform
/// default.
fn libraries_with_notices_from(env: Option<String>) -> Result<Option<LoadedRegistry>, ConfigError> {
    let Some(registry) = load_registry(env)? else {
        return Ok(None);
    };
    Ok(Some(LoadedRegistry::from(&registry)))
}

/// A registry read in full: its entries, sorted by name, and one notice
/// for each key it carries that this build reads and ignores.
#[derive(Debug, Clone, Default)]
pub struct LoadedRegistry {
    /// The entries, sorted by name.
    pub entries: Vec<LibraryEntry>,
    /// What the file carries that selects nothing, sorted by key.
    pub notices: Vec<ConfigNotice>,
}

impl From<&Registry> for LoadedRegistry {
    fn from(registry: &Registry) -> LoadedRegistry {
        LoadedRegistry {
            entries: library_entries(registry),
            notices: registry_notices(registry),
        }
    }
}

/// What [`ConfigNotice::help`] says about a registry's `default` key.
const RETIRED_REGISTRY_DEFAULT_HELP: &str = "a registry names no default library any more -- a command that acts on one library \
     names it with `--library <name>`, and an entry's `mount_at_start` decides what a \
     daemon mounts when it starts; the key is ignored, and kept so an older build sharing \
     the file still finds its default";

/// The notices a parsed registry draws: today one, for a `default` key.
fn registry_notices(registry: &Registry) -> Vec<ConfigNotice> {
    registry
        .default
        .iter()
        .map(|value| ConfigNotice::Retired {
            key: "default".to_string(),
            help: RETIRED_REGISTRY_DEFAULT_HELP,
            value: value.clone(),
        })
        .collect()
}

/// List the entries of the registry at an explicit `path`, bypassing
/// [`REGISTRY_ENV`] and the platform default. A missing file resolves
/// to an empty list, matching the write side, which creates the file
/// on first use. For callers that already hold a registry path and
/// must read the same file they are about to write.
pub fn list_libraries_at(path: &Path) -> Result<Vec<LibraryEntry>, ConfigError> {
    Ok(library_entries(&load_registry_at(path)?))
}

/// [`list_libraries_at`] for a reader that has to tell a registry that
/// is not there from one that lists nothing: `Ok(None)` when no file is
/// at `path`.
pub fn list_libraries_at_if_present(path: &Path) -> Result<Option<Vec<LibraryEntry>>, ConfigError> {
    Ok(read_registry_at(path)?.map(|registry| library_entries(&registry)))
}

/// [`list_libraries_at_if_present`] plus the notices the registry
/// draws, both from one read of the file.
pub fn list_libraries_with_notices_at_if_present(
    path: &Path,
) -> Result<Option<LoadedRegistry>, ConfigError> {
    Ok(read_registry_at(path)?.map(|registry| LoadedRegistry::from(&registry)))
}

/// Project a parsed [`Registry`] into a sorted entry list. Pure so the
/// projection can be tested without touching the filesystem.
fn library_entries(registry: &Registry) -> Vec<LibraryEntry> {
    let mut entries: Vec<LibraryEntry> = registry
        .libraries
        .iter()
        .map(|(name, raw)| LibraryEntry {
            name: name.clone(),
            data_dir: raw.data_dir().to_path_buf(),
            kind: raw.kind(),
            description: raw.description().map(str::to_string),
            index_profile: raw.index_profile().map(str::to_string),
            created_at: raw.created_at().map(str::to_string),
            uuid: raw.uuid().map(str::to_string),
            mount_at_start: raw.mount_at_start(),
        })
        .collect();
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    entries
}

/// Filename of the per-data-root configuration TOML, which sits next
/// to the catalog and corpus databases once `bookrack libraries config`
/// or a hand edit creates it. A library without one runs on the
/// defaults.
pub const ROOT_CONFIG_NAME: &str = "config.toml";

/// Per-data-root configuration loaded from `<data_root>/config.toml`:
/// the preferences that travel with a library. Each field is `None`
/// when the file does not set it, and the compiled-in default then
/// applies; nothing in the environment overrides this layer. Safe to
/// edit by hand.
///
/// Only the keys of [`ROOT_CONFIG_KEYS`] have a field. A document may
/// carry others — a retired key, or one another build wrote —
/// and [`load_root_config`] reports each as a [`ConfigNotice`] instead
/// of resolving it.
#[derive(Debug, Clone, Default, serde::Deserialize, serde::Serialize)]
#[serde(default)]
pub struct RootConfig {
    /// Retrieval knobs, under a `[search]` table.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub search: Option<RootSearchConfig>,
}

/// The `[search]` table of `<data_root>/config.toml`. Fields are
/// optional so a file can pin one knob without freezing the other.
#[derive(Debug, Clone, Default, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(default)]
pub struct RootSearchConfig {
    /// How many nearest passages a query returns.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_k: Option<usize>,
    /// Cosine-distance threshold at or above which a hit counts as weak.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub weak_threshold: Option<f32>,
}

/// Keys a `config.toml` may still carry from an older release but that
/// no longer resolve to anything, each paired with the way out. A
/// dotted key names a field of a table.
const RETIRED_ROOT_CONFIG_KEYS: &[(&str, &str)] = &[
    (
        "embed_model",
        "the embed model is declared by the index profile now -- run \
         `bookrack index-profile current --library <name>` to see what resolves, then drop \
         the line \
         (`bookrack libraries config <name> --unset embed_model`)",
    ),
    (
        "index_profile",
        "a library's profile reference lives in its manifest now -- declare it with \
         `bookrack libraries config <name> index_profile=<profile>`, then drop the line \
         (`bookrack libraries config <name> --unset index_profile`)",
    ),
    (
        "mcp_addr",
        "the MCP listen address is a process-level knob, resolved before any data root is \
         known -- set BOOKRACK_MCP_ADDR (or pass `bookrack run --mcp-addr`), then drop the line \
         (`bookrack libraries config <name> --unset mcp_addr`)",
    ),
    (
        "log_directive",
        "log verbosity is a process-level knob, resolved before any data root is known -- \
         set BOOKRACK_LOG (and BOOKRACK_LOG_CONSOLE for the stderr layer), then drop the \
         line (`bookrack libraries config <name> --unset log_directive`)",
    ),
    (
        "ollama_url",
        "the Ollama endpoint is a machine-level setting now -- set BOOKRACK_OLLAMA_URL for \
         the daemon, then drop the line (`bookrack libraries config <name> --unset ollama_url`)",
    ),
    (
        "reranker.url",
        "the rerank server address is a machine-level setting now -- set \
         BOOKRACK_RERANKER_URL for the daemon, then drop the line \
         (`bookrack libraries config <name> --unset reranker.url`)",
    ),
    (
        "reranker.ctx",
        "the supervised rerank server's context size is a process-level knob now -- set \
         BOOKRACK_RERANKER_CTX for the daemon, then drop the line \
         (`bookrack libraries config <name> --unset reranker.ctx`)",
    ),
    (
        "reranker.threads",
        "the supervised rerank server's thread count is a process-level knob now -- set \
         BOOKRACK_RERANKER_THREADS for the daemon, then drop the line \
         (`bookrack libraries config <name> --unset reranker.threads`)",
    ),
];

/// An environment variable an earlier release read and this one does
/// not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetiredVariable {
    /// The variable's full name.
    pub name: &'static str,
    /// What replaces it, or that nothing does.
    pub help: &'static str,
}

/// What every `BOOKRACK_VECTORS_*` entry says.
const RETIRED_VECTORS_HELP: &str = "the ANN search overrides are per-request only -- pass them      on the search request (`library.search` and the MCP search tools take them), then unset      the variable";

/// Every retired variable. One that is set is ignored, and reported by
/// name rather than left among the variables no knob reads. No entry
/// names a variable the knob inventory still carries.
pub const RETIRED_ENV_VARS: &[RetiredVariable] = &[
    RetiredVariable {
        name: "BOOKRACK_DATA_DIR",
        help: "a library is selected by its registry name -- pass `--library <name>`, \
               registering the root first with `bookrack libraries register <path>`, then \
               unset the variable",
    },
    RetiredVariable {
        name: "BOOKRACK_VECTORS_BYPASS_ANN",
        help: RETIRED_VECTORS_HELP,
    },
    RetiredVariable {
        name: "BOOKRACK_VECTORS_NPROBES",
        help: RETIRED_VECTORS_HELP,
    },
    RetiredVariable {
        name: "BOOKRACK_VECTORS_REFINE_FACTOR",
        help: RETIRED_VECTORS_HELP,
    },
    RetiredVariable {
        name: "BOOKRACK_SEARCH_TOP_K",
        help: "the result count is a library's own preference -- set it per library with \
               `bookrack libraries config <name> search.top_k=<n>`, then unset the variable",
    },
    RetiredVariable {
        name: "BOOKRACK_SEARCH_WEAK_THRESHOLD",
        help: "the weak-match threshold is a library's own preference -- set it per library \
               with `bookrack libraries config <name> search.weak_threshold=<x>`, then unset \
               the variable",
    },
    RetiredVariable {
        name: "BOOKRACK_PDFIUM_LIB",
        help: "no variable points at the PDFium library -- it is found beside the executable \
               or in this build's managed directory; run `bookrack setup pdfium` (`--from \
               <archive>` with no network), then unset the variable",
    },
    RetiredVariable {
        name: "BOOKRACK_LLAMA_SERVER_BIN",
        help: "no variable points at the llama-server executable -- it is found beside the \
               executable or in this build's managed directory; run `bookrack setup \
               reranker`, then unset the variable",
    },
    RetiredVariable {
        name: "BOOKRACK_RERANKER_MODEL",
        help: "no variable points at a reranker model file -- `bookrack setup reranker` \
               installs a pinned model, and any other is served by a rerank server of your \
               own named by BOOKRACK_RERANKER_URL; unset the variable",
    },
    RetiredVariable {
        name: "BOOKRACK_REQUIRE_PDFIUM",
        help: "only the test suite read it, and the suite now treats PDFium as mandatory \
               exactly when `CI` is set -- unset the variable",
    },
];

/// The retired variables among those `is_set` answers for, in table
/// order.
pub fn retired_seen(is_set: impl Fn(&str) -> bool) -> Vec<RetiredVariable> {
    RETIRED_ENV_VARS
        .iter()
        .filter(|var| is_set(var.name))
        .copied()
        .collect()
}

/// [`retired_seen`] over the process environment.
pub fn retired_seen_in_process() -> Vec<RetiredVariable> {
    retired_seen(|name| std::env::var_os(name).is_some())
}

/// Something a configuration file — a library's `config.toml`, or the
/// library registry — carries that this build does not resolve.
///
/// A notice never fails a load: both files are shared by every build
/// that opens them, so a key one build retired or another introduced
/// is reported and ignored. The serialized form is `kind`, `key`, and
/// `help`; a retired key's value stays in the process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigNotice {
    /// A key an older release resolved and this one does not.
    Retired {
        /// The dotted key.
        key: String,
        /// What replaces the key and how to get rid of the line.
        help: &'static str,
        /// What the file sets the key to: a string's content, any other
        /// value's TOML literal. Never serialized.
        value: String,
    },
    /// A key no table of this build names.
    Unknown {
        /// The dotted key, or the name of an empty table.
        key: String,
    },
}

/// What [`ConfigNotice::help`] says about a key this build does not know.
const UNKNOWN_ROOT_CONFIG_KEY_HELP: &str =
    "this build reads no such key and ignores it -- another build may have written it";

impl ConfigNotice {
    /// The dotted key the notice is about.
    pub fn key(&self) -> &str {
        match self {
            ConfigNotice::Retired { key, .. } | ConfigNotice::Unknown { key } => key,
        }
    }

    /// The token the serialized form carries as `kind`.
    pub fn kind(&self) -> &'static str {
        match self {
            ConfigNotice::Retired { .. } => "retired",
            ConfigNotice::Unknown { .. } => "unknown",
        }
    }

    /// What the operator can do about the key.
    pub fn help(&self) -> &'static str {
        match self {
            ConfigNotice::Retired { help, .. } => help,
            ConfigNotice::Unknown { .. } => UNKNOWN_ROOT_CONFIG_KEY_HELP,
        }
    }
}

impl serde::Serialize for ConfigNotice {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut out = serializer.serialize_struct("ConfigNotice", 3)?;
        out.serialize_field("kind", self.kind())?;
        out.serialize_field("key", self.key())?;
        out.serialize_field("help", self.help())?;
        out.end()
    }
}

/// A parsed `config.toml`: the keys this build resolves, and a notice
/// for every other key the document carries.
#[derive(Debug, Clone, Default)]
pub struct LoadedRootConfig {
    /// The resolved keys.
    pub config: RootConfig,
    /// One notice per retired or unknown key, sorted by key.
    pub notices: Vec<ConfigNotice>,
}

/// Read `<data_root>/config.toml`. A missing file resolves to the
/// default (every field `None`) so a fresh data root is no error. A
/// document that is not TOML, or that gives a known key the wrong type,
/// surfaces as [`ConfigError::RootConfigMalformed`]; a retired or
/// unknown key is a [`ConfigNotice`] beside the loaded config.
pub fn load_root_config(data_dir: &Path) -> Result<LoadedRootConfig, ConfigError> {
    let path = data_dir.join(ROOT_CONFIG_NAME);
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(LoadedRootConfig::default());
        }
        Err(source) => {
            return Err(ConfigError::RootConfigUnreadable { path, source });
        }
    };
    parse_root_config(&text).map_err(|source| ConfigError::RootConfigMalformed { path, source })
}

/// Parse the text of a `config.toml`, sorting its keys into the ones
/// [`RootConfig`] resolves and the ones reported as notices.
///
/// Keys are addressed by dotted path. A table that prefixes a key of
/// [`ROOT_CONFIG_KEYS`] is known: empty, it draws no notice, and a
/// non-table in its place fails the parse. Every other leaf is a
/// notice under its full path, and an empty table outside the known
/// ones is named once.
pub fn parse_root_config(text: &str) -> Result<LoadedRootConfig, toml::de::Error> {
    let document: toml::Table = toml::from_str(text)?;
    let mut known = toml::Table::new();
    let mut notices = Vec::new();
    sort_root_config_keys(&document, "", &mut known, &mut notices);
    let config: RootConfig = toml::Value::Table(known).try_into()?;
    notices.sort_by(|a, b| a.key().cmp(b.key()));
    Ok(LoadedRootConfig { config, notices })
}

/// Walk `table`, whose dotted path is `prefix`, copying the keys
/// [`RootConfig`] resolves into `known` and recording a notice for each
/// of the others.
fn sort_root_config_keys(
    table: &toml::Table,
    prefix: &str,
    known: &mut toml::Table,
    notices: &mut Vec<ConfigNotice>,
) {
    for (name, value) in table {
        let path = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}.{name}")
        };
        let known_table = ROOT_CONFIG_KEYS.iter().any(|key| {
            key.strip_prefix(path.as_str())
                .is_some_and(|rest| rest.starts_with('.'))
        });
        if ROOT_CONFIG_KEYS.contains(&path.as_str()) {
            known.insert(name.clone(), value.clone());
        } else if let Some((_, help)) = RETIRED_ROOT_CONFIG_KEYS
            .iter()
            .find(|(key, _)| *key == path)
        {
            let value = match value {
                toml::Value::String(content) => content.clone(),
                other => other.to_string(),
            };
            notices.push(ConfigNotice::Retired {
                key: path,
                help,
                value,
            });
        } else if known_table {
            match value {
                toml::Value::Table(inner) => {
                    let mut kept = toml::Table::new();
                    sort_root_config_keys(inner, &path, &mut kept, notices);
                    known.insert(name.clone(), toml::Value::Table(kept));
                }
                // Left in place so the typed parse refuses it.
                other => {
                    known.insert(name.clone(), other.clone());
                }
            }
        } else {
            match value {
                toml::Value::Table(inner) if !inner.is_empty() => {
                    sort_root_config_keys(inner, &path, &mut toml::Table::new(), notices);
                }
                _ => notices.push(ConfigNotice::Unknown { key: path }),
            }
        }
    }
}

/// The keys `bookrack libraries config` accepts, mirroring the fields of
/// [`RootConfig`]. A `set` of any other key is refused, so a typo is
/// caught when it is written instead of being ignored on the next load.
/// A test asserts this list stays in lockstep with the
/// struct's serialized field names. A dotted key addresses a field in a
/// nested table (`search.top_k` edits `top_k` under `[search]`).
pub const ROOT_CONFIG_KEYS: &[&str] = &["search.top_k", "search.weak_threshold"];

/// Read `<data_root>/config.toml` verbatim, preserving comments and
/// layout for a human-readable dump. A missing file resolves to an empty
/// string so a caller can present "no config yet" without a separate
/// branch; an unreadable file surfaces as
/// [`ConfigError::RootConfigUnreadable`].
pub fn read_root_config_text(data_dir: &Path) -> Result<String, ConfigError> {
    let path = data_dir.join(ROOT_CONFIG_NAME);
    match std::fs::read_to_string(&path) {
        Ok(text) => Ok(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(source) => Err(ConfigError::RootConfigUnreadable { path, source }),
    }
}

/// Why an edit of `<data_root>/config.toml` could not proceed. Split from
/// [`ConfigError`] so the CLI maps an operator-input fault (an unknown
/// key, an unparseable value, a hand-corrupted file) to its user-error
/// exit code, while a genuine I/O failure keeps the internal-error one.
#[derive(Debug, thiserror::Error)]
pub enum RootConfigSetError {
    /// A `key=value` set (or an `unset`) named a key outside
    /// [`ROOT_CONFIG_KEYS`].
    #[error("unknown key '{key}'; accepted keys are {}", ROOT_CONFIG_KEYS.join(", "))]
    UnknownKey {
        /// The rejected key.
        key: String,
    },
    /// A value failed the light shape check for its key.
    #[error("invalid value for '{key}': {reason}")]
    InvalidValue {
        /// The key whose value was rejected.
        key: String,
        /// A short account of what the value should look like.
        reason: String,
    },
    /// The existing file is not parseable as TOML, so an edit that would
    /// preserve its comments cannot begin.
    #[error("the root config at {} is malformed: {reason}", .path.display())]
    Malformed {
        /// The config file path.
        path: PathBuf,
        /// The parse failure, formatted.
        reason: String,
    },
    /// Reading the existing file failed.
    #[error(transparent)]
    Io(#[from] ConfigError),
    /// Writing the edited file back failed.
    #[error("cannot write the root config at {}", .path.display())]
    Write {
        /// The config file path.
        path: PathBuf,
        /// The write failure.
        #[source]
        source: std::io::Error,
    },
}

/// Apply `sets` and `unsets` to `<data_root>/config.toml`, editing the
/// document in place so hand-written comments and key ordering survive.
///
/// Every key is checked against [`ROOT_CONFIG_KEYS`] and every set value
/// against a light per-key shape check before anything is written, so a
/// rejected batch leaves the file untouched. A missing file starts from
/// an empty document, so a data root that predates `config.toml` can
/// still be configured. The write is atomic.
pub fn set_root_config_values(
    data_dir: &Path,
    sets: &[(String, String)],
    unsets: &[String],
) -> Result<(), RootConfigSetError> {
    for (key, value) in sets {
        validate_root_config_key(key)?;
        validate_root_config_value(key, value)?;
    }
    for key in unsets {
        validate_root_config_unset_key(key)?;
    }

    let path = data_dir.join(ROOT_CONFIG_NAME);
    let text = read_root_config_text(data_dir)?;
    let mut doc =
        text.parse::<toml_edit::DocumentMut>()
            .map_err(|source| RootConfigSetError::Malformed {
                path: path.clone(),
                reason: source.to_string(),
            })?;

    /// Render a validated value as the TOML type its key requires, so a
    /// numeric knob round-trips as a number rather than a quoted string.
    fn root_config_value_item(key: &str, value: &str) -> toml_edit::Item {
        match key {
            "search.top_k" => toml_edit::value(value.parse::<i64>().expect("validated integer")),
            "search.weak_threshold" => {
                toml_edit::value(value.parse::<f64>().expect("validated number"))
            }
            _ => toml_edit::value(value),
        }
    }

    for (key, value) in sets {
        let item = root_config_value_item(key, value);
        match key.split_once('.') {
            Some((table, field)) => {
                let entry = doc.entry(table).or_insert(toml_edit::table());
                if entry.as_table_like().is_none() {
                    *entry = toml_edit::table();
                }
                entry[field] = item;
            }
            None => doc[key.as_str()] = item,
        }
    }
    for key in unsets {
        match key.split_once('.') {
            Some((table, field)) => {
                if let Some(t) = doc
                    .get_mut(table)
                    .and_then(toml_edit::Item::as_table_like_mut)
                {
                    t.remove(field);
                    if t.is_empty() {
                        doc.remove(table);
                    }
                }
            }
            None => {
                doc.remove(key.as_str());
            }
        }
    }

    write_atomically(&path, &doc.to_string())
        .map_err(|source| RootConfigSetError::Write { path, source })
}

/// Reject a key that cannot be set: anything outside
/// [`ROOT_CONFIG_KEYS`], which no longer lists the retired keys.
fn validate_root_config_key(key: &str) -> Result<(), RootConfigSetError> {
    if ROOT_CONFIG_KEYS.contains(&key) {
        Ok(())
    } else {
        Err(RootConfigSetError::UnknownKey {
            key: key.to_string(),
        })
    }
}

/// Reject a key that cannot be unset. Wider than
/// [`validate_root_config_key`] by the retired keys: deleting the line
/// is what a [`ConfigNotice::Retired`] tells the operator to do.
fn validate_root_config_unset_key(key: &str) -> Result<(), RootConfigSetError> {
    if RETIRED_ROOT_CONFIG_KEYS.iter().any(|(k, _)| *k == key) {
        return Ok(());
    }
    validate_root_config_key(key)
}

/// Light per-key value check: `search.top_k` must be a positive integer
/// and `search.weak_threshold` a finite number.
fn validate_root_config_value(key: &str, value: &str) -> Result<(), RootConfigSetError> {
    let invalid = |reason: &str| {
        Err(RootConfigSetError::InvalidValue {
            key: key.to_string(),
            reason: reason.to_string(),
        })
    };
    match key {
        "search.top_k" => match value.parse::<i64>() {
            Ok(n) if n > 0 => Ok(()),
            _ => invalid("expected a positive integer"),
        },
        "search.weak_threshold" => match value.parse::<f32>() {
            Ok(v) if v.is_finite() => Ok(()),
            _ => invalid("expected a finite number"),
        },
        _ => Ok(()),
    }
}

/// Embedding model served by the local Ollama daemon, used when
/// [`EmbedConfig`] is left at its default.
pub const DEFAULT_EMBED_MODEL: &str = "qwen3-embedding:0.6b";

/// Environment variable overriding the target batch size, in characters.
pub const EMBED_BATCH_CHAR_BUDGET_ENV: &str = "BOOKRACK_EMBED_BATCH_CHAR_BUDGET";

/// Environment variable overriding the hard per-request chunk cap.
pub const EMBED_BATCH_MAX_CHUNKS_ENV: &str = "BOOKRACK_EMBED_BATCH_MAX_CHUNKS";

/// Environment variable overriding the OOM-shrink char-budget floor.
pub const EMBED_BATCH_MIN_CHAR_BUDGET_ENV: &str = "BOOKRACK_EMBED_BATCH_MIN_CHAR_BUDGET";

/// Default interval, in seconds, between EMBED-progress heartbeats on
/// stderr. Calibrated to be visible on a tiny book («47 s» small EPUB)
/// without spamming the log on a fast embedder.
// setting: internal -- the Default rung of `embed.progress_interval_secs`, see `config knobs`
pub const DEFAULT_EMBED_PROGRESS_INTERVAL_SECS: u64 = 5;

/// Environment variable overriding the EMBED-progress heartbeat
/// interval, in seconds. A value of `0` emits a heartbeat after every
/// batch; any non-numeric value falls back to the default.
pub const EMBED_PROGRESS_INTERVAL_ENV: &str = "BOOKRACK_EMBED_PROGRESS_INTERVAL_SECS";

/// Environment variable overriding the log filter directive.
pub const LOG_ENV: &str = "BOOKRACK_LOG";

/// Environment variable overriding the human-readable console layer's
/// filter directive. Lets an operator dial up stderr verbosity for one
/// session without touching [`LOG_ENV`], which governs the structured
/// file layer that persists across runs.
pub const LOG_CONSOLE_ENV: &str = "BOOKRACK_LOG_CONSOLE";

/// Filter directive used when [`LOG_ENV`] is unset.
///
/// bookrack's own crates log at `info`; the vector-store dependencies
/// (`lance*`, `datafusion`) are pinned to `warn` because they emit a high
/// volume of `info` events — manifest loads, plan runs, file audits — that
/// would otherwise bury the pipeline's own diagnostics.
///
/// `lance_index::vector::kmeans` is pinned a step lower (`error`) because
/// its empty-cluster warnings are expected at small chunk counts with
/// `num_partitions > 1`; the misleading "duplicate vectors" hint they
/// carry is a known false positive for the IVF training step and not
/// actionable for an operator.
///
/// Override the whole directive with [`LOG_ENV`] to see the suppressed
/// events.
pub const DEFAULT_LOG: &str = "info,lance=warn,lance_namespace_impls=warn,lance_table=warn,\
     lance_index=error,datafusion=warn,rusqlite_migration=warn";

/// Default console-layer filter when [`LOG_CONSOLE_ENV`] is unset. The
/// stderr layer is silenced down to errors by default so the attached
/// terminal stays clear of daemon-internal telemetry; the file layer keeps
/// recording at [`DEFAULT_LOG`] verbosity for after-the-fact inspection.
/// Override with `BOOKRACK_LOG_CONSOLE=debug` (or any `EnvFilter`
/// directive) when you want full verbosity on screen for one run.
pub const DEFAULT_LOG_CONSOLE: &str = "error";

/// Number of nearest passages a query returns when [`SearchConfig`] is
/// left at its default.
// setting: internal -- the Default rung of `search.top_k`, reported by `config knobs`
pub const DEFAULT_SEARCH_TOP_K: usize = 5;

/// Cosine-distance threshold at or above which a hit is treated as a
/// weak match. Calibrated against the EMBED spike's real corpus: real
/// monolingual matches sit around 0.25, cross-language matches around
/// 0.45, and noise / prompt-only embeddings around 0.55 and above.
// setting: internal -- the Default rung of `search.weak_threshold`, reported by `config knobs`
pub const DEFAULT_SEARCH_WEAK_THRESHOLD: f32 = 0.5;

/// Listen address the MCP server binds when [`McpConfig`] is left at its
/// default. Loopback only: the server is a local query daemon, not a
/// network service.
pub const DEFAULT_MCP_ADDR: &str = "127.0.0.1:8765";

/// Environment variable overriding the MCP server listen address.
pub const MCP_ADDR_ENV: &str = "BOOKRACK_MCP_ADDR";

/// Name the MCP server publishes as `serverInfo.name` in its
/// `initialize` result.
///
/// Part of the wire surface: it is what an agent client lists the
/// server under, and what `bookrack doctor` matches to decide whether
/// the configured address is answered by this daemon or by a
/// stranger. It lives here, below both the server and the health
/// check, so the published name and the expected name cannot drift
/// apart.
pub const MCP_SERVER_NAME: &str = "bookrack";

/// The environment variables the five configuration resolvers read.
///
/// These are the knobs whose priority chain runs inside
/// [`EmbedConfig`], [`SearchConfig`], [`RerankerConfig`], [`McpConfig`],
/// and [`LogConfig`]; every one of them is a row in
/// [`knob_origins`](crate::knob_origins). The crate's remaining
/// variables are read at their own sites and reported separately.
/// The environment variables read at their own sites, outside the five
/// configuration resolvers.
///
/// Each is a row in [`knob_origins`](crate::knob_origins) too; they are
/// listed apart because their priority chains live with the code that
/// reads them rather than in a resolver.
pub const SITE_ENV_CONSTANTS: &[&str] = &[
    NO_DOTENV_ENV,
    REGISTRY_ENV,
    OLLAMA_URL_ENV,
    BACKUP_DIR_ENV,
    DAEMON_STATE_DIR_ENV,
];

pub const RESOLVER_ENV_CONSTANTS: &[&str] = &[
    EMBED_BATCH_CHAR_BUDGET_ENV,
    EMBED_BATCH_MAX_CHUNKS_ENV,
    EMBED_BATCH_MIN_CHAR_BUDGET_ENV,
    EMBED_PROGRESS_INTERVAL_ENV,
    RERANKER_URL_ENV,
    RERANKER_CTX_ENV,
    RERANKER_THREADS_ENV,
    MCP_ADDR_ENV,
    LOG_ENV,
    LOG_CONSOLE_ENV,
];

/// Tunable parameters for the embedding subsystem.
///
/// A single source of truth for the knobs the `embed` client and the
/// ingest-side batching read, rather than scattering them as literals.
/// The defaults are the values the EMBED spike calibrated against real
/// books: deliberately conservative, and meant to be retuned from real
/// run data rather than treated as fixed.
///
/// Scheduler-side knobs (throttle mode, sleep curve, AIMD coefficients)
/// join this struct when the ingest EMBED stage lands; for now it
/// carries the client and batching parameters, which are stable.
#[derive(Debug, Clone)]
pub struct EmbedConfig {
    /// Ollama HTTP endpoint to embed against.
    pub ollama_url: String,
    /// Ollama model tag to embed with.
    pub model: String,
    /// Per-request HTTP timeout.
    pub request_timeout: Duration,
    /// How many times a transient transport failure is retried.
    pub max_retries: u32,
    /// Base delay for exponential backoff between retries.
    pub backoff_base: Duration,
    /// Target batch size, in characters of chunk text — a proxy for
    /// token count that needs no client-side tokenizer.
    pub batch_char_budget: usize,
    /// Hard cap on chunks per embed request, regardless of the budget.
    pub batch_max_chunks: usize,
    /// Floor the char budget cannot shrink below under OOM feedback.
    pub batch_min_char_budget: usize,
    /// Capacity of the producer-to-consumer channel, in chunks.
    pub channel_capacity: usize,
    /// Lower bound on the gap between EMBED-progress heartbeats. The
    /// loop emits a heartbeat on the first batch and then at most once
    /// per `progress_interval`; `Duration::ZERO` opts into a heartbeat
    /// after every batch.
    pub progress_interval: Duration,
}

/// The endpoint [`EmbedConfig::default`] carries: a loopback port
/// nothing listens on.
pub const UNROUTED_OLLAMA_URL: &str = "http://127.0.0.1:1";

impl Default for EmbedConfig {
    /// The compiled-in pacing and model, with [`UNROUTED_OLLAMA_URL`]
    /// as the endpoint. The endpoint is a placeholder, not
    /// [`DEFAULT_OLLAMA_URL`]: a configuration that reaches a backend
    /// comes from [`DaemonConfig::embed_config`], which carries the
    /// resolved one.
    fn default() -> EmbedConfig {
        EmbedConfig {
            ollama_url: UNROUTED_OLLAMA_URL.to_string(),
            model: DEFAULT_EMBED_MODEL.to_string(),
            request_timeout: Duration::from_secs(120),
            max_retries: 4,
            backoff_base: Duration::from_secs(1),
            batch_char_budget: 8_000,
            batch_max_chunks: 64,
            batch_min_char_budget: 500,
            channel_capacity: 2_000,
            progress_interval: Duration::from_secs(DEFAULT_EMBED_PROGRESS_INTERVAL_SECS),
        }
    }
}

impl EmbedConfig {
    /// Pure resolution of the model and the pacing knobs, for tests
    /// that need the values alone.
    #[cfg(test)]
    fn resolve_from(
        get: impl Fn(&str) -> Option<String>,
        profile_model: Option<&str>,
    ) -> EmbedConfig {
        EmbedConfig::resolve_with_origins_from(get, NO_DOTENV_RECORD, profile_model).0
    }

    /// Resolve the model and the pacing knobs, reporting where each
    /// value came from. The struct's fields are read off the rows, so
    /// the two cannot disagree; the endpoint is left at the placeholder
    /// for the caller to fill.
    ///
    /// The model is a library-level fact — the semantic identity of the
    /// library's vectors — so its only layers are the index profile
    /// that declares it (`profile_model`) and the compiled-in default.
    /// The batching budgets are the opposite kind of knob and are
    /// env-only: they shape how a run is paced, not what it produces.
    /// A malformed or empty env value falls back to the default.
    /// Pure resolution that also reports where each value came from.
    /// The struct's fields are read off the rows, so the two cannot
    /// disagree.
    pub(crate) fn resolve_with_origins_from(
        get: impl Fn(&str) -> Option<String>,
        dotenv: Option<DotenvSupply<'_>>,
        profile_model: Option<&str>,
    ) -> (EmbedConfig, Vec<KnobOrigin>) {
        let d = EmbedConfig::default();

        let model = resolve_knob(
            "embed.model",
            KnobReach::Library,
            ReadAt::AfterResolution,
            vec![
                Candidate::of(
                    Layer::Manifest,
                    "index profile",
                    profile_model
                        .map(str::to_string)
                        .filter(|m| !m.trim().is_empty()),
                ),
                Candidate::of(Layer::Default, BUILT_IN_SITE, Some(d.model.clone())),
            ],
        );
        let batch_char_budget = embed_usize_knob(
            "embed.batch_char_budget",
            EMBED_BATCH_CHAR_BUDGET_ENV,
            &get,
            dotenv,
            d.batch_char_budget,
        );
        let batch_max_chunks = embed_usize_knob(
            "embed.batch_max_chunks",
            EMBED_BATCH_MAX_CHUNKS_ENV,
            &get,
            dotenv,
            d.batch_max_chunks,
        );
        let batch_min_char_budget = embed_usize_knob(
            "embed.batch_min_char_budget",
            EMBED_BATCH_MIN_CHAR_BUDGET_ENV,
            &get,
            dotenv,
            d.batch_min_char_budget,
        );
        let progress_interval = embed_usize_knob(
            "embed.progress_interval_secs",
            EMBED_PROGRESS_INTERVAL_ENV,
            &get,
            dotenv,
            DEFAULT_EMBED_PROGRESS_INTERVAL_SECS as usize,
        );

        let cfg = EmbedConfig {
            ollama_url: d.ollama_url,
            model: knob_value(&model, d.model),
            request_timeout: d.request_timeout,
            max_retries: d.max_retries,
            backoff_base: d.backoff_base,
            batch_char_budget: knob_value(&batch_char_budget, d.batch_char_budget),
            batch_max_chunks: knob_value(&batch_max_chunks, d.batch_max_chunks),
            batch_min_char_budget: knob_value(&batch_min_char_budget, d.batch_min_char_budget),
            channel_capacity: d.channel_capacity,
            progress_interval: Duration::from_secs(knob_value(
                &progress_interval,
                DEFAULT_EMBED_PROGRESS_INTERVAL_SECS as usize,
            ) as u64),
        };
        (
            cfg,
            vec![
                model,
                batch_char_budget,
                batch_max_chunks,
                batch_min_char_budget,
                progress_interval,
            ],
        )
    }
}

/// One of the embed batching knobs: an environment override over a
/// compiled-in default, with no file layer between them.
fn embed_usize_knob(
    key: &str,
    env_name: &'static str,
    get: impl Fn(&str) -> Option<String>,
    dotenv: Option<DotenvSupply<'_>>,
    default: usize,
) -> KnobOrigin {
    resolve_knob(
        key,
        KnobReach::Process,
        ReadAt::BeforeResolution,
        env_over(
            dotenv,
            env_name,
            env_parsed::<usize>(get(env_name)).map(|v| v.to_string()),
            vec![Candidate::of(
                Layer::Default,
                BUILT_IN_SITE,
                Some(default.to_string()),
            )],
        ),
    )
}

/// Retrieval knobs. Separate from [`EmbedConfig`] so the query side reads
/// only what it needs. Both are a library's preferences: each resolves
/// its `config.toml` key over the built-in default, and no environment
/// variable reaches either.
#[derive(Debug, Clone)]
pub struct SearchConfig {
    /// How many nearest passages a query returns.
    pub top_k: usize,
    /// Cosine-distance threshold at or above which a hit counts as a
    /// weak match. Nothing grades an individual hit: when every
    /// recorded hit of a call lands at or above this value,
    /// `bookrack retrieval show` prints an advisory line naming the
    /// threshold, so the operator knows the recall set is probably
    /// noise. A call with no hits draws no line.
    pub weak_distance_threshold: f32,
}

impl Default for SearchConfig {
    fn default() -> SearchConfig {
        SearchConfig {
            top_k: DEFAULT_SEARCH_TOP_K,
            weak_distance_threshold: DEFAULT_SEARCH_WEAK_THRESHOLD,
        }
    }
}

/// Reranker backend deployment knobs, resolved from the environment.
/// `url` decides the backend mode: `Some` means an operator-run server
/// is probed, `None` means the daemon supervises its own. `ctx` and
/// `threads` only apply to the supervised mode; `ctx` falls to
/// [`DEFAULT_RERANKER_CTX`] when unset, and `threads` stays `None` so
/// the server makes its own choice.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RerankerConfig {
    /// Operator-run rerank server URL, when one is configured.
    pub url: Option<String>,
    /// `-c` context size for the supervised server.
    pub ctx: Option<u32>,
    /// `--threads` for the supervised server.
    pub threads: Option<u32>,
}

impl RerankerConfig {
    /// Pure resolution, for tests that need the values alone.
    #[cfg(test)]
    fn resolve_from(get: impl Fn(&str) -> Option<String>) -> RerankerConfig {
        RerankerConfig::resolve_with_origins_from(get, NO_DOTENV_RECORD).0
    }

    /// Resolve the three knobs, reporting where each value came from.
    /// The struct's fields are read off the rows, so the two cannot
    /// disagree.
    ///
    /// Each is read from its variable alone; a blank or, for the two
    /// numbers, non-positive value reads as unset. `url` and `threads`
    /// have no compiled-in default: unset is a value for them, meaning
    /// "supervise our own server" and "let the server choose". `ctx`
    /// does have one — the supervisor sizes the context to the rerank
    /// working set — so its row reports [`DEFAULT_RERANKER_CTX`].
    pub(crate) fn resolve_with_origins_from(
        get: impl Fn(&str) -> Option<String>,
        dotenv: Option<DotenvSupply<'_>>,
    ) -> (RerankerConfig, Vec<KnobOrigin>) {
        let positive = |name: &str| {
            env_parsed::<u32>(get(name))
                .filter(|n| *n > 0)
                .map(|n| n.to_string())
        };
        let url = resolve_knob(
            "reranker.url",
            KnobReach::Machine,
            ReadAt::BeforeResolution,
            env_over(
                dotenv,
                RERANKER_URL_ENV,
                env_trimmed(get(RERANKER_URL_ENV)),
                Vec::new(),
            ),
        );
        let ctx = resolve_knob(
            "reranker.ctx",
            KnobReach::Process,
            ReadAt::BeforeResolution,
            env_over(
                dotenv,
                RERANKER_CTX_ENV,
                positive(RERANKER_CTX_ENV),
                vec![Candidate::of(
                    Layer::Default,
                    BUILT_IN_SITE,
                    Some(DEFAULT_RERANKER_CTX.to_string()),
                )],
            ),
        );
        let threads = resolve_knob(
            "reranker.threads",
            KnobReach::Process,
            ReadAt::BeforeResolution,
            env_over(
                dotenv,
                RERANKER_THREADS_ENV,
                positive(RERANKER_THREADS_ENV),
                Vec::new(),
            ),
        );

        let cfg = RerankerConfig {
            url: url.value.clone(),
            ctx: ctx.value.as_deref().and_then(|s| s.parse().ok()),
            threads: threads.value.as_deref().and_then(|s| s.parse().ok()),
        };
        (cfg, vec![url, ctx, threads])
    }
}

impl SearchConfig {
    /// Resolve each knob by precedence `config.toml [search] >
    /// hardcoded default`, reporting where each value came from. The
    /// struct's fields are read off the rows, so the two cannot
    /// disagree. No environment layer exists: the values are the
    /// library's own.
    pub(crate) fn resolve_with_origins_from(root: &RootConfig) -> (SearchConfig, Vec<KnobOrigin>) {
        let file = root.search.clone().unwrap_or_default();

        let top_k = resolve_knob(
            "search.top_k",
            KnobReach::Library,
            ReadAt::AfterResolution,
            vec![
                Candidate::of(
                    Layer::File,
                    "search.top_k",
                    file.top_k.map(|v| v.to_string()),
                ),
                Candidate::of(
                    Layer::Default,
                    BUILT_IN_SITE,
                    Some(DEFAULT_SEARCH_TOP_K.to_string()),
                ),
            ],
        );
        let weak_threshold = resolve_knob(
            "search.weak_threshold",
            KnobReach::Library,
            ReadAt::AfterResolution,
            vec![
                Candidate::of(
                    Layer::File,
                    "search.weak_threshold",
                    file.weak_threshold.map(|v| v.to_string()),
                ),
                Candidate::of(
                    Layer::Default,
                    BUILT_IN_SITE,
                    Some(DEFAULT_SEARCH_WEAK_THRESHOLD.to_string()),
                ),
            ],
        );

        let cfg = SearchConfig {
            top_k: knob_value(&top_k, DEFAULT_SEARCH_TOP_K),
            weak_distance_threshold: knob_value(&weak_threshold, DEFAULT_SEARCH_WEAK_THRESHOLD),
        };
        (cfg, vec![top_k, weak_threshold])
    }
}

/// MCP server knobs. Separate from the data-path config so the daemon
/// entry point reads only what it needs.
#[derive(Debug, Clone)]
pub struct McpConfig {
    /// Address the streamable-HTTP server binds, e.g. `127.0.0.1:8765`.
    pub addr: String,
}

impl Default for McpConfig {
    fn default() -> McpConfig {
        McpConfig {
            addr: DEFAULT_MCP_ADDR.to_string(),
        }
    }
}

impl McpConfig {
    /// Pure resolution, for tests that need the value alone.
    #[cfg(test)]
    fn resolve_from(get: impl Fn(&str) -> Option<String>) -> McpConfig {
        McpConfig::resolve_with_origins_from(get, NO_DOTENV_RECORD).0
    }

    /// Pure resolution that also reports where the value came from. The
    /// struct's field is read off the row, so the two cannot disagree.
    ///
    /// Describes an invocation that carries no flag: the flag rung is
    /// drawn, because the row's chain answers where the knob *can* be
    /// set and the flag outranks the variable, and offers nothing.
    pub(crate) fn resolve_with_origins_from(
        get: impl Fn(&str) -> Option<String>,
        dotenv: Option<DotenvSupply<'_>>,
    ) -> (McpConfig, Vec<KnobOrigin>) {
        McpConfig::resolve_with_flags_from(get, dotenv, None)
    }

    /// [`resolve_with_origins_from`](Self::resolve_with_origins_from)
    /// with the command line as the top rung. `--mcp-addr` outranks the
    /// variable. `--no-mcp` is the whole chain: no listener, so the row
    /// carries no value and names that flag as the reason.
    pub(crate) fn resolve_with_flags_from(
        get: impl Fn(&str) -> Option<String>,
        dotenv: Option<DotenvSupply<'_>>,
        flags: Option<&DaemonFlags>,
    ) -> (McpConfig, Vec<KnobOrigin>) {
        let candidates = match flags {
            Some(flags) if flags.no_mcp => {
                vec![Candidate::of(Layer::Flag, "run --no-mcp", None)]
            }
            _ => {
                let flag = match flags {
                    Some(flags) => Candidate::of(
                        Layer::Flag,
                        "run --mcp-addr",
                        bookrack_core::knob::trimmed(flags.mcp_addr.clone()),
                    ),
                    None => {
                        Candidate::of(Layer::Flag, "run --mcp-addr (not this invocation)", None)
                    }
                };
                let mut candidates = vec![flag];
                candidates.extend(env_over(
                    dotenv,
                    MCP_ADDR_ENV,
                    env_trimmed(get(MCP_ADDR_ENV)),
                    vec![Candidate::of(
                        Layer::Default,
                        BUILT_IN_SITE,
                        Some(DEFAULT_MCP_ADDR.to_string()),
                    )],
                ));
                candidates
            }
        };
        let addr = resolve_knob(
            "mcp.addr",
            KnobReach::Process,
            ReadAt::BeforeResolution,
            candidates,
        );

        let cfg = McpConfig {
            addr: knob_value(&addr, DEFAULT_MCP_ADDR.to_string()),
        };
        (cfg, vec![addr])
    }
}

/// Logging verbosity, resolved separately from the data-path config so an
/// entry point can install its subscriber before touching anything else.
///
/// The two filter directives drive independent layers in the subscriber:
/// [`directive`](Self::directive) governs the structured JSON file layer
/// (the persistent operational log), while
/// [`console_level`](Self::console_level) governs the human-readable
/// stderr layer (the attached terminal). Splitting
/// them lets a daemon run silently on screen while still recording at
/// full verbosity on disk.
#[derive(Debug, Clone)]
pub struct LogConfig {
    /// Filter directive for the file layer's `EnvFilter`, e.g. `info`,
    /// `debug`, or `bookrack_ops=debug,info`. Overridden by
    /// [`LOG_ENV`].
    pub directive: String,
    /// Filter directive for the stderr console layer's `EnvFilter`.
    /// Defaults to [`DEFAULT_LOG_CONSOLE`] (`error`) so a foreground
    /// daemon's terminal stays free of daemon-internal telemetry; overridden by
    /// [`LOG_CONSOLE_ENV`].
    pub console_level: String,
}

impl Default for LogConfig {
    fn default() -> LogConfig {
        LogConfig {
            directive: DEFAULT_LOG.to_string(),
            console_level: DEFAULT_LOG_CONSOLE.to_string(),
        }
    }
}

impl LogConfig {
    /// Pure resolution with the quiet console default, for tests that
    /// need the values alone.
    #[cfg(test)]
    fn resolve_from(get: impl Fn(&str) -> Option<String>) -> LogConfig {
        LogConfig::resolve_with_origins_from(get, NO_DOTENV_RECORD, ConsoleDefault::Quiet).0
    }

    /// [`resolve_from`](Self::resolve_from) with the console layer
    /// mirroring the file directive.
    #[cfg(test)]
    fn resolve_headless_from(get: impl Fn(&str) -> Option<String>) -> LogConfig {
        LogConfig::resolve_with_origins_from(get, NO_DOTENV_RECORD, ConsoleDefault::MirrorFile).0
    }

    /// Pure resolution that also reports where each value came from.
    /// The struct's fields are read off the rows, so the two cannot
    /// disagree.
    ///
    /// With [`ConsoleDefault::MirrorFile`] the console layer's lowest
    /// rung holds the resolved file directive instead of
    /// [`DEFAULT_LOG_CONSOLE`], and says so in its site.
    pub(crate) fn resolve_with_origins_from(
        get: impl Fn(&str) -> Option<String>,
        dotenv: Option<DotenvSupply<'_>>,
        console: ConsoleDefault,
    ) -> (LogConfig, Vec<KnobOrigin>) {
        let directive = log_knob(
            "log.directive",
            LOG_ENV,
            &get,
            dotenv,
            BUILT_IN_SITE,
            DEFAULT_LOG,
        );
        let file_directive = knob_value(&directive, DEFAULT_LOG.to_string());
        let (console_site, console_default) = match console {
            ConsoleDefault::Quiet => (BUILT_IN_SITE, DEFAULT_LOG_CONSOLE),
            ConsoleDefault::MirrorFile => ("mirrors log.directive", file_directive.as_str()),
        };
        let console_level = log_knob(
            "log.console_level",
            LOG_CONSOLE_ENV,
            &get,
            dotenv,
            console_site,
            console_default,
        );

        let cfg = LogConfig {
            console_level: knob_value(&console_level, console_default.to_string()),
            directive: file_directive,
        };
        (cfg, vec![directive, console_level])
    }
}

/// The `site` a compiled-in default is held at.
const BUILT_IN_SITE: &str = "built-in";

/// The `site` the backup directory's default is held at.
///
/// Named once because the rooted and unrooted forms of the row must
/// spell it identically: a reader comparing the two has no other way to
/// tell they describe one knob.
const BACKUP_DIR_DERIVED_SITE: &str = "beside the data root";

/// This process's dotenv record, in the borrowed form a knob row
/// consults. Owns no copy: the record lives in the process-wide slot
/// [`load_dotenv`] filled.
fn dotenv_supply() -> Option<bookrack_core::knob::DotenvSupply<'static>> {
    dotenv_load().map(|load| load.supply())
}

/// The record a caller passes when it reads a knob for its value alone.
///
/// The record decides which layer is *credited* for a value, never what
/// the value is. Both halves of a load hold to that. A key the file
/// supplied was written into the environment, so it is already visible
/// to the environment getter and only the attribution moves. A key the
/// file names that the real environment already carried was thrown away
/// by the loader, so it is offered as
/// [`Standing::Discarded`](bookrack_core::knob::Standing::Discarded) and
/// cannot be taken however unusable the text the environment carried
/// turns out to be.
///
/// A caller that takes
/// [`KnobOrigin::value`](bookrack_core::knob::KnobOrigin::value) and
/// discards the row therefore cannot observe the difference, and naming
/// that here is cheaper than threading a parameter no result depends on.
/// `the_dotenv_record_never_changes_a_value_only_its_attribution` holds
/// every knob this crate resolves to it.
const NO_DOTENV_RECORD: Option<DotenvSupply<'static>> = None;

/// An environment variable's layers followed by the layers below it,
/// against the caller's dotenv record.
fn env_over(
    dotenv: Option<DotenvSupply<'_>>,
    name: &str,
    raw: Option<String>,
    lower: Vec<Candidate>,
) -> Vec<Candidate> {
    bookrack_core::knob::env_over(dotenv, name, raw, lower)
}

/// The Ollama endpoint, by precedence `env var > default`.
pub(crate) fn ollama_url_knob(env: Option<String>, dotenv: Option<DotenvSupply<'_>>) -> KnobOrigin {
    resolve_knob(
        "ollama_url",
        KnobReach::Machine,
        ReadAt::BeforeResolution,
        env_over(
            dotenv,
            OLLAMA_URL_ENV,
            env_trimmed(env),
            vec![Candidate::of(
                Layer::Default,
                BUILT_IN_SITE,
                Some(DEFAULT_OLLAMA_URL.to_string()),
            )],
        ),
    )
}

/// The backup directory, by precedence `env var > beside the data root`.
/// Settled once per resolution: [`Config::backup_dir`] reads the row
/// this returns.
pub(crate) fn backup_dir_knob(
    data_dir: &Path,
    env: Option<String>,
    dotenv: Option<DotenvSupply<'_>>,
) -> KnobOrigin {
    resolve_knob(
        "backup_dir",
        KnobReach::Machine,
        ReadAt::DuringResolution,
        env_over(
            dotenv,
            BACKUP_DIR_ENV,
            env_trimmed(env),
            vec![Candidate::of(
                Layer::Default,
                BACKUP_DIR_DERIVED_SITE,
                Some(data_dir.join("backup").display().to_string()),
            )],
        ),
    )
}

/// The daemon state directory, by precedence
/// `env var > platform data directory`.
pub(crate) fn daemon_state_dir_knob(
    env: Option<String>,
    dotenv: Option<DotenvSupply<'_>>,
) -> KnobOrigin {
    resolve_knob(
        "daemon_state_dir",
        KnobReach::Machine,
        ReadAt::BeforeResolution,
        env_over(
            dotenv,
            DAEMON_STATE_DIR_ENV,
            env_trimmed(env),
            vec![Candidate::of(
                Layer::Platform,
                "platform data directory",
                dirs::data_dir().map(|d| d.join("bookrack").join("daemon").display().to_string()),
            )],
        ),
    )
}

/// Whether the dotenv file is read at all.
///
/// Has no [`Layer::Dotenv`] candidate and cannot acquire one: this is
/// the knob that decides whether that layer exists, and it is read
/// before the file is.
pub(crate) fn no_dotenv_knob(env: Option<String>) -> KnobOrigin {
    resolve_knob(
        "no_dotenv",
        KnobReach::Process,
        ReadAt::BeforeResolution,
        vec![
            Candidate::of(Layer::Environment, NO_DOTENV_ENV, env_trimmed(env)),
            Candidate::of(Layer::Default, BUILT_IN_SITE, Some("0".to_string())),
        ],
    )
}

/// The library registry file, by precedence
/// `env var > platform config directory`.
pub(crate) fn registry_knob(env: Option<String>, dotenv: Option<DotenvSupply<'_>>) -> KnobOrigin {
    resolve_knob(
        "registry",
        KnobReach::Machine,
        ReadAt::DuringResolution,
        env_over(
            dotenv,
            REGISTRY_ENV,
            env_trimmed(env),
            vec![Candidate::of(
                Layer::Platform,
                "platform config directory",
                default_registry_path().map(|p| p.display().to_string()),
            )],
        ),
    )
}

/// The backup directory with no data root resolved: the lower layer is
/// still named, but has no value to offer.
///
/// Only the value is derived from the root; where the knob falls back to
/// is a fact about the resolver, and dropping the rung would report a
/// knob that has a default as one that has none.
pub(crate) fn unrooted_backup_dir_knob(
    env: Option<String>,
    dotenv: Option<DotenvSupply<'_>>,
) -> KnobOrigin {
    resolve_knob(
        "backup_dir",
        KnobReach::Machine,
        ReadAt::DuringResolution,
        env_over(
            dotenv,
            BACKUP_DIR_ENV,
            env_trimmed(env),
            vec![Candidate::of(Layer::Default, BACKUP_DIR_DERIVED_SITE, None)],
        ),
    )
}

/// The resolved data root, reported through the layer its existing
/// [`ResolutionSource`] stands for.
///
/// Derived from the source the resolution already recorded rather than
/// re-walking the ladder, so this row and `library.info` cannot
/// disagree about which rung won.
pub(crate) fn data_dir_knob(data_dir: &Path, source: ResolutionSource) -> KnobOrigin {
    resolve_knob(
        "data_dir",
        KnobReach::Process,
        ReadAt::DuringResolution,
        data_dir_candidates(Some((data_dir, source))),
    )
}

/// The data root when resolution did not reach one: the same ladder,
/// with no rung holding a value. Whether the resolution failed or named
/// nothing is a separate question, answered by the caller rather than
/// by this row.
pub(crate) fn unresolved_data_dir_knob() -> KnobOrigin {
    resolve_knob(
        "data_dir",
        KnobReach::Process,
        ReadAt::DuringResolution,
        data_dir_candidates(None),
    )
}

/// Every place a data root can be selected from, with the resolved
/// value on the one that won: the row names it whether or not a root
/// was selected.
fn data_dir_candidates(resolved: Option<(&Path, ResolutionSource)>) -> Vec<Candidate> {
    let winner = resolved.map(|(_, source)| source);
    let value = resolved.map(|(dir, _)| dir.display().to_string());

    if winner == Some(ResolutionSource::Explicit) {
        let (layer, site) = ResolutionSource::Explicit.as_layer();
        return vec![Candidate::of(layer, site, value)];
    }

    ResolutionSource::LADDER
        .iter()
        .map(|source| {
            let (layer, site) = source.as_layer();
            let held = (Some(*source) == winner).then(|| value.clone()).flatten();
            Candidate::of(layer, site, held)
        })
        .collect()
}

/// One of the two log filter directives: an environment override over a
/// default held at `default_site`, read before any data root is known.
fn log_knob(
    key: &str,
    env_name: &'static str,
    get: impl Fn(&str) -> Option<String>,
    dotenv: Option<DotenvSupply<'_>>,
    default_site: &str,
    default: &str,
) -> KnobOrigin {
    resolve_knob(
        key,
        KnobReach::Process,
        ReadAt::BeforeResolution,
        env_over(
            dotenv,
            env_name,
            env_trimmed(get(env_name)),
            vec![Candidate::of(
                Layer::Default,
                default_site,
                Some(default.to_string()),
            )],
        ),
    )
}

/// Parse an environment value, treating blank and unparseable text as
/// unset — the same judgement [`env_usize`] makes, expressed as the
/// absence of an offer so the layer is not recorded as a losing one.
fn env_parsed<T: std::str::FromStr>(value: Option<String>) -> Option<T> {
    bookrack_core::knob::parsed(value)
}

/// The value a resolved row settled on, parsed back to the knob's own
/// type.
///
/// `fallback` covers only the case of a row whose every layer abstained;
/// a row that has a winner always round-trips, because each layer's
/// offer was rendered from a value of this type.
fn knob_value<T: std::str::FromStr>(origin: &KnobOrigin, fallback: T) -> T {
    origin
        .value
        .as_deref()
        .and_then(|s| s.parse().ok())
        .unwrap_or(fallback)
}

/// Trim an environment value, treating whitespace-only as unset.
fn env_trimmed(value: Option<String>) -> Option<String> {
    bookrack_core::knob::trimmed(value)
}

/// Outcome of [`select_root`]: the chosen data root paired with the
/// metadata `library.info` needs to explain how it was chosen.
#[cfg_attr(test, derive(Debug))]
struct Resolved {
    data_dir: PathBuf,
    source: ResolutionSource,
    library: Option<String>,
}

/// Look up the data root of the library registered as `name`, without
/// checking that the path exists. Pure over its inputs so the lookup
/// can be tested without mutating the environment or writing registry
/// files.
///
/// The name is looked up in the [`REGISTRY_ENV`] registry, then in the
/// platform-default one. Both are parameters because the function is
/// pure, not because both are ever populated at once:
/// [`Config::resolve`] passes at most one of them, so the fallback to
/// the second table runs only in tests that construct one directly. A
/// registry's `default` key selects nothing.
fn select_root(
    name: &str,
    registry: Option<&Registry>,
    default_registry: Option<&Registry>,
) -> Result<Resolved, ConfigError> {
    let data_dir = lookup_library_either(registry, default_registry, name)?;
    Ok(Resolved {
        data_dir,
        source: ResolutionSource::LibraryFlag,
        library: Some(name.to_string()),
    })
}

/// Look up a named library across both registries, the [`REGISTRY_ENV`]
/// one before the platform-default one, so a name carried by both
/// resolves to the env registry's entry. With neither registry present the error is
/// [`ConfigError::RegistryNotConfigured`]; with a name neither carries,
/// [`ConfigError::UnknownLibrary`] lists the sorted union of both
/// registries' names.
fn lookup_library_either(
    registry: Option<&Registry>,
    default_registry: Option<&Registry>,
    name: &str,
) -> Result<PathBuf, ConfigError> {
    if registry.is_none() && default_registry.is_none() {
        return Err(ConfigError::RegistryNotConfigured);
    }
    let registries = [registry, default_registry];
    if let Some(entry) = registries
        .iter()
        .flatten()
        .find_map(|reg| reg.libraries.get(name))
    {
        return Ok(entry.data_dir().to_path_buf());
    }
    let mut available: Vec<String> = registries
        .iter()
        .flatten()
        .flat_map(|reg| reg.libraries.keys().cloned())
        .collect();
    available.sort();
    available.dedup();
    Err(ConfigError::UnknownLibrary {
        name: name.to_string(),
        available,
    })
}

/// Whether two paths name the same root, comparing canonicalized forms
/// and falling back to a raw comparison when canonicalization fails.
/// The one comparison every registry-aware check uses, so a symlink or
/// mount alias matches the same way everywhere.
// Parallel implementation: same-root.
pub fn same_root(a: &Path, b: &Path) -> bool {
    let ca = a.canonicalize();
    let cb = b.canonicalize();
    match (ca, cb) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => a == b,
    }
}

/// Validate the chosen root and build a [`Config`]. The root must be an
/// existing directory; a relative one is joined to the working
/// directory first, so the lock file, the registry, and every reported
/// path carry the same absolute form. `backup_dir` settles the backup
/// directory against that absolute root.
fn finish(
    resolved: Resolved,
    backup_dir: impl FnOnce(&Path) -> KnobOrigin,
) -> Result<Config, ConfigError> {
    let Resolved {
        data_dir,
        source,
        library,
    } = resolved;
    // `absolute` keeps the operator's spelling where `canonicalize`
    // would rewrite a symlink; comparisons canonicalize at their own
    // call sites. It fails only on an empty path or an unreadable
    // working directory, neither of which names a directory.
    let data_dir = match std::path::absolute(&data_dir) {
        Ok(path) => path,
        Err(_) => return Err(ConfigError::DataDirNotFound(data_dir)),
    };
    if !data_dir.is_dir() {
        return Err(ConfigError::DataDirNotFound(data_dir));
    }
    let LoadedRootConfig {
        config: root_config,
        notices: config_notices,
    } = load_root_config(&data_dir)?;
    let backup_dir = backup_dir(&data_dir);
    Ok(Config {
        data_dir,
        library,
        source,
        root_config,
        config_notices,
        backup_dir,
    })
}

/// Remove the library named `name` from the registry, discarding the
/// [`RemoveReport`]. The unit-returning form of [`remove_library`] for
/// callers that need only the side effect.
pub fn remove_library_from_registry(path: &Path, name: &str) -> Result<(), ConfigError> {
    remove_library(path, name).map(|_| ())
}

/// Insert or replace a full registry entry, writing every metadata
/// field the caller sets, and creating the file (with its parent
/// directories) when absent. Refuses a relative root before taking the
/// lock, then writes the entry — over an existing table by
/// [`LibraryEntryFields::update_toml_table`], so keys this build does
/// not know stay. Every other top-level key, a retired `default`
/// included, is kept as written. This is the write-side counterpart of
/// the read-side entry table.
///
/// Entries record absolute roots: a relative `data_dir` is refused
/// with [`ConfigError::RelativeDataRoot`] before the file is touched.
/// Resolving an operator-typed path against the working directory is
/// the caller's job, done once where the path enters.
pub fn upsert_library_entry(
    path: &Path,
    name: &str,
    entry: &LibraryEntryFields,
) -> Result<(), ConfigError> {
    if !entry.data_dir.is_absolute() {
        return Err(ConfigError::RelativeDataRoot {
            name: name.to_string(),
            data_dir: entry.data_dir.clone(),
        });
    }
    update_registry_table(path, |doc| {
        let libraries = doc
            .get_mut("libraries")
            .expect("normalize_registry_entries inserts the libraries table")
            .as_table_mut()
            .expect("normalize_registry_entries guarantees a table");
        match libraries.get_mut(name).and_then(toml::Value::as_table_mut) {
            Some(existing) => entry.update_toml_table(existing),
            None => {
                libraries.insert(name.to_string(), toml::Value::Table(entry.to_toml_table()));
            }
        }
        Ok(())
    })
}

/// The metadata a full registry entry can carry, for the write side of
/// the registry. `data_dir` is required; every other field is written
/// only when set. Mirrors the read-side registry entry table.
#[derive(Debug, Clone)]
pub struct LibraryEntryFields {
    /// Absolute data root the name maps to.
    pub data_dir: PathBuf,
    /// Library kind.
    pub kind: LibraryKind,
    /// Free-form description.
    pub description: Option<String>,
    /// Index-profile name the library is built under.
    pub index_profile: Option<String>,
    /// RFC 3339 creation timestamp.
    pub created_at: Option<String>,
    /// Stable library uuid.
    pub uuid: Option<String>,
    /// Whether a daemon mounts the library when it starts. `None` leaves
    /// the entry's existing value as it is, so a write that is not about
    /// starting never resets an operator's choice; `Some(false)` records
    /// `false`, and `Some(true)` removes the key, since an absent key
    /// already means `true` to this build and to an older one.
    pub mount_at_start: Option<bool>,
}

impl LibraryEntryFields {
    /// Render the entry into a TOML table, emitting only the fields
    /// that are set. `data_dir` and `kind` are always present.
    fn to_toml_table(&self) -> toml::Table {
        let mut table = toml::Table::new();
        self.update_toml_table(&mut table);
        table
    }

    /// Write the entry's fields into `table`: `data_dir` and `kind`
    /// always, each optional field when set, and removed when not;
    /// `mount_at_start` as its own field says. Any other key of `table`
    /// is left alone.
    fn update_toml_table(&self, table: &mut toml::Table) {
        table.insert(
            "data_dir".to_string(),
            toml::Value::String(self.data_dir.display().to_string()),
        );
        table.insert(
            "kind".to_string(),
            toml::Value::String(self.kind.as_str().to_string()),
        );
        for (key, value) in [
            ("description", self.description.as_ref()),
            ("index_profile", self.index_profile.as_ref()),
            ("created_at", self.created_at.as_ref()),
            ("uuid", self.uuid.as_ref()),
        ] {
            match value {
                Some(v) => {
                    table.insert(key.to_string(), toml::Value::String(v.clone()));
                }
                None => {
                    table.remove(key);
                }
            }
        }
        write_mount_at_start(table, self.mount_at_start);
    }
}

/// Write an entry's `mount_at_start` as [`LibraryEntryFields`] takes
/// it: `None` leaves the key as it is, `Some(true)` removes it, and
/// `Some(false)` records `false`.
fn write_mount_at_start(table: &mut toml::Table, mount_at_start: Option<bool>) {
    match mount_at_start {
        None => {}
        Some(true) => {
            table.remove("mount_at_start");
        }
        Some(false) => {
            table.insert("mount_at_start".to_string(), toml::Value::Boolean(false));
        }
    }
}

/// Why a high-level registration operation ([`add_library`]) could not
/// proceed. Kept distinct from [`ConfigError`] so the CLI maps an
/// operator-input fault (a bad target, an unreadable identity) to its
/// user-error exit code while a genuine registry or manifest I/O failure
/// keeps the internal-error one.
#[derive(Debug, thiserror::Error)]
pub enum LibraryOpError {
    /// The target path does not exist or is not a directory.
    #[error("{0}")]
    BadTarget(String),
    /// The target directory carries an identity manifest that cannot be
    /// read (foreign magic or a future schema version). Registration
    /// refuses to guess; the operator repairs the manifest or re-mints
    /// it with `--new-uuid`.
    #[error("{path} has an unreadable identity manifest: {reason}", path = .path.display())]
    UnreadableTarget {
        /// The target data root.
        path: PathBuf,
        /// The manifest read failure, formatted.
        reason: String,
    },
    /// The key the entry would be recorded under breaks
    /// [`LIBRARY_NAME_RULE`]. `derived` says it was taken from the
    /// root's manifest or directory name rather than given.
    #[error("cannot name a library \"{name}\": {reason}")]
    InvalidName {
        /// The key.
        name: String,
        /// Which part of the rule it breaks.
        reason: LibraryNameError,
        /// Whether the key was derived rather than given.
        derived: bool,
    },
    /// Reading the manifest-write confirmation response failed.
    #[error("failed to read confirmation: {0}")]
    Confirm(#[source] std::io::Error),
    /// [`repoint_registered_library`] found the entry and the new root
    /// not to be one library.
    #[error(transparent)]
    Repoint(#[from] RepointRefusal),
    /// A registry read or write failed.
    #[error(transparent)]
    Registry(#[from] ConfigError),
    /// Writing or re-minting the target's identity manifest failed for a
    /// reason other than a read-only volume.
    #[error(transparent)]
    Manifest(#[from] ManifestError),
}

/// Why [`repoint_registered_library`] refuses to move an entry: the
/// condition that does not hold, so the operator can tell a root that
/// is another library from an entry with nothing to compare.
#[derive(Debug, thiserror::Error)]
pub enum RepointRefusal {
    /// The registry has no entry under the name.
    #[error("cannot repoint library {name:?}: the registry has no such entry")]
    UnknownLibrary {
        /// The name given.
        name: String,
        /// The root it was to point at.
        root: PathBuf,
        /// The names the registry does carry, sorted.
        available: Vec<String>,
    },
    /// The entry caches no uuid, so there is nothing to match the new
    /// root's manifest against.
    #[error("cannot repoint library {name:?}: its entry caches no uuid")]
    NoCachedUuid {
        /// The entry's name.
        name: String,
        /// The root it was to point at.
        root: PathBuf,
    },
    /// The new root carries no identity manifest.
    #[error(
        "cannot repoint library {name:?}: {} carries no identity manifest",
        .root.display()
    )]
    NoManifest {
        /// The entry's name.
        name: String,
        /// The root it was to point at.
        root: PathBuf,
    },
    /// The new root's identity manifest cannot be read.
    #[error(
        "cannot repoint library {name:?}: the identity manifest at {} cannot be read",
        .root.display()
    )]
    UnreadableManifest {
        /// The entry's name.
        name: String,
        /// The root it was to point at.
        root: PathBuf,
        /// The manifest read failure, formatted.
        reason: String,
    },
    /// The new root's manifest records a uuid other than the one the
    /// entry caches.
    #[error(
        "cannot repoint library {name:?}: the manifest at {} records another uuid",
        .root.display()
    )]
    UuidDiffers {
        /// The entry's name.
        name: String,
        /// The root it was to point at.
        root: PathBuf,
        /// The uuid the entry caches.
        cached: String,
        /// The uuid the manifest records.
        found: String,
        /// The name the manifest records.
        found_name: String,
    },
}

/// What [`repoint_registered_library`] did, for the CLI to render.
#[derive(Debug)]
pub struct RepointReport {
    /// The entry's name.
    pub name: String,
    /// The data root the entry recorded before the move.
    pub previous: PathBuf,
    /// The data root it records now.
    pub data_dir: PathBuf,
    /// The uuid the entry caches and the root's manifest records.
    pub uuid: String,
    /// The entry's `mount_at_start` after the move.
    pub mount_at_start: bool,
}

/// Options for [`add_library`] beyond the entry fields.
#[derive(Debug, Default, Clone, Copy)]
pub struct AddOptions {
    /// Re-mint a fresh uuid for the target root before registering,
    /// rewriting its identity manifest. Resolves a uuid clash by turning
    /// the new root into a genuine copy with its own identity.
    pub new_uuid: bool,
    /// The entry's `mount_at_start`, as [`LibraryEntryFields`] takes it:
    /// `None` keeps what an existing entry records.
    pub mount_at_start: Option<bool>,
}

/// The result of an [`add_library`] call: either a completed
/// registration, or the ambiguity the CLI must resolve interactively
/// before anything is written.
#[derive(Debug)]
pub enum AddOutcome {
    /// The library was registered.
    Registered(AddReport),
    /// The manifest-write confirmation was declined; nothing was written.
    Aborted,
    /// The key, given or derived, already names an entry at another
    /// root, and the two are not shown to be one library: the uuids
    /// differ, either side has none, or the root's is about to be
    /// re-minted. The operator picks another name.
    KeyTaken {
        /// The contested key.
        key: String,
        /// The data root the key already maps to.
        existing_path: PathBuf,
    },
    /// Another entry already registers the target root: it is that
    /// library, under the name the entry gives it. Neither a move nor a
    /// copy applies — re-minting its uuid would leave that entry caching
    /// an identity the root no longer carries — so the operator names it
    /// by that name, or removes that entry first.
    RootRegistered {
        /// The name of the entry that registers the root.
        existing_key: String,
        /// The data root as that entry records it.
        existing_path: PathBuf,
    },
    /// The target root's identity uuid already belongs to a registered
    /// library — under another name, or under this key at another root.
    /// The operator chooses between repointing the existing entry (a
    /// move) and re-minting the uuid (a copy, `--new-uuid`).
    UuidClash {
        /// The shared uuid.
        uuid: String,
        /// The name of the entry that already carries it.
        existing_key: String,
        /// The data root that entry maps to.
        existing_path: PathBuf,
    },
}

/// What [`add_library`] did, for the CLI to render.
#[derive(Debug)]
pub struct AddReport {
    /// The key the entry was recorded under.
    pub key: String,
    /// The data root registered.
    pub data_dir: PathBuf,
    /// The uuid cached into the entry, or `None` when the manifest could
    /// not be written (a read-only root).
    pub uuid: Option<String>,
    /// True when a fresh identity manifest was written to the root.
    pub wrote_manifest: bool,
    /// True when the manifest write was skipped because the root is
    /// read-only, so the entry carries no uuid cache.
    pub read_only_degraded: bool,
    /// The entry's `mount_at_start` after the write.
    pub mount_at_start: bool,
}

/// Register a data root under the registry at `registry_path`, writing an
/// identity manifest to the root first when it has none.
///
/// `key` is the explicit registry name (`add <name>`, or `register
/// --name <alias>`); `None` derives the key from the root's manifest
/// birth name, or its directory basename when there is no manifest.
///
/// Roots are compared by [`same_root`]. A key that already names an
/// entry at this root is that library, registered again in place: the
/// entry keeps the root spelling it records, and its fields are
/// refreshed. A root another entry registers is
/// [`AddOutcome::RootRegistered`], with or without `--new-uuid`, before
/// any other conflict is judged. A key that names an entry at another
/// root is never rewritten in place, whether it was given or derived:
/// the root carrying the uuid the entry caches is [`AddOutcome::UuidClash`],
/// unless `--new-uuid` is about to re-mint it, and every other case —
/// another uuid, or no uuid on either side to compare — is
/// [`AddOutcome::KeyTaken`]. Both are answered before a manifest is
/// written or re-minted. A manifest uuid registered under another name
/// is [`AddOutcome::UuidClash`] too. When the root has no manifest,
/// `confirm_manifest` is called with the manifest that would be
/// written; returning `Ok(false)` yields [`AddOutcome::Aborted`]. A
/// manifest write that fails because the root is read-only degrades to
/// a uuid-less registration rather than an error, so a snapshot or
/// optical volume can still be registered.
///
/// A key that breaks [`LIBRARY_NAME_RULE`], given or derived, is
/// refused with [`LibraryOpError::InvalidName`] before anything is
/// written, unless it already names an entry at this root: such an
/// entry, written by an earlier build, is updated in place rather than
/// stranded.
///
/// A relative `data_dir` is joined to the working directory before
/// anything is detected, compared, or written, so the entry records the
/// absolute root and the key collision check compares like with like.
pub fn add_library<C>(
    registry_path: &Path,
    key: Option<&str>,
    data_dir: &Path,
    kind: Option<LibraryKind>,
    description: Option<String>,
    opts: AddOptions,
    confirm_manifest: C,
) -> Result<AddOutcome, LibraryOpError>
where
    C: FnOnce(&LibraryManifest) -> std::io::Result<bool>,
{
    let data_dir = std::path::absolute(data_dir).map_err(|e| {
        LibraryOpError::BadTarget(format!("cannot resolve {}: {e}", data_dir.display()))
    })?;
    let data_dir = data_dir.as_path();
    let verdict = detect_library(data_dir).map_err(|e| LibraryOpError::BadTarget(e.to_string()))?;
    let existing = match verdict {
        DetectVerdict::Confirmed(manifest) => Some(manifest),
        DetectVerdict::Probable { .. } | DetectVerdict::NotALibrary { .. } => None,
        DetectVerdict::Unreadable { reason } => {
            return Err(LibraryOpError::UnreadableTarget {
                path: data_dir.to_path_buf(),
                reason,
            });
        }
    };

    let explicit_key = key.is_some();
    let key = resolve_add_key(key, existing.as_ref(), data_dir);
    let registry = load_registry_at(registry_path)?;
    let entries = library_entries(&registry);
    let same_key = entries.iter().find(|e| e.name == key);
    // The entry this key already records at this root, if any: the
    // library registered again in place.
    let own_entry = same_key.filter(|e| same_root(&e.data_dir, data_dir));

    if own_entry.is_none() {
        validate_library_name(&key).map_err(|reason| LibraryOpError::InvalidName {
            name: key.clone(),
            reason,
            derived: !explicit_key,
        })?;
    }

    // Another entry registers this root: the root is that library, and
    // a second name for it — or a re-minted uuid — would strand the
    // identity that entry caches.
    if own_entry.is_none()
        && let Some(registered) = entries
            .iter()
            .find(|e| e.name != key && same_root(&e.data_dir, data_dir))
    {
        return Ok(AddOutcome::RootRegistered {
            existing_key: registered.name.clone(),
            existing_path: registered.data_dir.clone(),
        });
    }

    // The key names an entry at another root. The same identity there
    // is the library copied or moved; anything else is another library
    // holding the name. Either way the entry is not rewritten, and the
    // root is left untouched.
    if let Some(other) = same_key.filter(|_| own_entry.is_none()) {
        let one_identity = match (other.uuid.as_deref(), existing.as_ref()) {
            (Some(cached), Some(manifest)) => cached == manifest.uuid,
            _ => false,
        };
        if one_identity && !opts.new_uuid {
            return Ok(AddOutcome::UuidClash {
                uuid: other.uuid.clone().unwrap_or_default(),
                existing_key: key,
                existing_path: other.data_dir.clone(),
            });
        }
        return Ok(AddOutcome::KeyTaken {
            key,
            existing_path: other.data_dir.clone(),
        });
    }
    // A root registered again in place keeps the spelling its entry
    // records, so another path to the same directory does not churn it.
    let data_dir = own_entry.map_or(data_dir, |entry| entry.data_dir.as_path());

    // Entry kind and description: an explicit flag wins over the manifest.
    let kind = kind
        .or_else(|| existing.as_ref().map(|m| m.kind.clone()))
        .unwrap_or_default();
    let description = description.or_else(|| existing.as_ref().and_then(|m| m.description.clone()));

    let mut wrote_manifest = false;
    let mut read_only_degraded = false;
    let (uuid, created_at) = if let Some(manifest) = &existing {
        if opts.new_uuid {
            let fresh = regenerate_manifest_uuid(data_dir)?;
            wrote_manifest = true;
            (Some(fresh.uuid), fresh.created_at)
        } else {
            if let Some(clash) =
                find_library_by_uuid(&registry, &manifest.uuid).filter(|e| e.name != key)
            {
                return Ok(AddOutcome::UuidClash {
                    uuid: manifest.uuid.clone(),
                    existing_key: clash.name.clone(),
                    existing_path: clash.data_dir.clone(),
                });
            }
            (Some(manifest.uuid.clone()), manifest.created_at.clone())
        }
    } else {
        let manifest = new_manifest(key.clone(), kind.clone(), description.clone());
        match confirm_manifest(&manifest) {
            Ok(true) => {}
            Ok(false) => return Ok(AddOutcome::Aborted),
            Err(e) => return Err(LibraryOpError::Confirm(e)),
        }
        match write_manifest(data_dir, &manifest) {
            Ok(()) => {
                wrote_manifest = true;
                (Some(manifest.uuid), manifest.created_at)
            }
            Err(ManifestError::Io { error, .. }) if is_read_only(&error) => {
                read_only_degraded = true;
                (None, None)
            }
            Err(e) => return Err(LibraryOpError::Manifest(e)),
        }
    };

    // The entry's profile reference is a cache of the manifest's, so a
    // root that carries one restores it here: registering a rsynced
    // library, or rescanning after a lost registry, recovers the data
    // contract along with the identity. A manifestless root has no
    // reference to restore.
    let index_profile = existing.as_ref().and_then(|m| m.index_profile.clone());

    let fields = LibraryEntryFields {
        data_dir: data_dir.to_path_buf(),
        kind,
        description,
        index_profile,
        created_at,
        uuid: uuid.clone(),
        mount_at_start: opts.mount_at_start,
    };
    upsert_library_entry(registry_path, &key, &fields)?;

    Ok(AddOutcome::Registered(AddReport {
        key,
        data_dir: data_dir.to_path_buf(),
        uuid,
        wrote_manifest,
        read_only_degraded,
        mount_at_start: opts
            .mount_at_start
            .unwrap_or(own_entry.is_none_or(|entry| entry.mount_at_start)),
    }))
}

/// The registry key an [`add_library`] call records under: an explicit
/// name wins, else the manifest birth name, else the directory basename.
fn resolve_add_key(
    explicit: Option<&str>,
    manifest: Option<&LibraryManifest>,
    data_dir: &Path,
) -> String {
    if let Some(key) = explicit {
        return key.to_string();
    }
    if let Some(manifest) = manifest {
        return manifest.name.clone();
    }
    data_dir
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "library".to_string())
}

/// Whether an I/O error means the target filesystem rejects writes —
/// a read-only volume or a directory the caller cannot write to. Such a
/// manifest write degrades to a uuid-less registration instead of
/// failing outright.
fn is_read_only(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem
    )
}

/// Regenerate the identity uuid of the manifest at `data_dir`, writing
/// the manifest back atomically and returning it. The root must
/// already carry a readable manifest; only the `uuid` key is edited, so
/// every other key, comment, and the key order stay as written.
pub fn regenerate_manifest_uuid(data_dir: &Path) -> Result<LibraryManifest, ManifestError> {
    let mut manifest = load_manifest(data_dir)?.ok_or_else(|| ManifestError::NotALibrary {
        path: data_dir.join(MANIFEST_FILENAME),
    })?;
    manifest.uuid = uuid::Uuid::now_v7().to_string();
    manifest::edit_manifest_key(data_dir, "uuid", Some(&manifest.uuid))?;
    Ok(manifest)
}

/// Move the entry `name` to `new_root` when the two are one library:
/// the entry exists, caches a uuid, and the root's identity manifest
/// records that uuid. The move branch of a uuid clash, and `libraries
/// add --repoint`: a library that reappeared at a new path keeps its
/// single entry, which follows it, rather than gaining a duplicate.
///
/// Only `data_dir` is rewritten, and `mount_at_start` as
/// [`LibraryEntryFields`] takes it; every other field and every key
/// this build does not know stay. A relative `new_root` is joined to
/// the working directory first. Each condition that does not hold is
/// its own [`RepointRefusal`], judged before anything is written; the
/// name is not held to [`LIBRARY_NAME_RULE`], since it is one the
/// registry already carries.
pub fn repoint_registered_library(
    registry_path: &Path,
    name: &str,
    new_root: &Path,
    mount_at_start: Option<bool>,
) -> Result<RepointReport, LibraryOpError> {
    let root = std::path::absolute(new_root).map_err(|e| {
        LibraryOpError::BadTarget(format!("cannot resolve {}: {e}", new_root.display()))
    })?;
    let verdict = detect_library(&root).map_err(|e| LibraryOpError::BadTarget(e.to_string()))?;
    let registry = load_registry_at(registry_path)?;
    let entries = library_entries(&registry);
    let Some(entry) = entries.iter().find(|e| e.name == name) else {
        return Err(RepointRefusal::UnknownLibrary {
            name: name.to_string(),
            root,
            available: entries.iter().map(|e| e.name.clone()).collect(),
        }
        .into());
    };
    let Some(cached) = entry.uuid.clone() else {
        return Err(RepointRefusal::NoCachedUuid {
            name: name.to_string(),
            root,
        }
        .into());
    };
    let manifest = match verdict {
        DetectVerdict::Confirmed(manifest) => manifest,
        DetectVerdict::Probable { .. } | DetectVerdict::NotALibrary { .. } => {
            return Err(RepointRefusal::NoManifest {
                name: name.to_string(),
                root,
            }
            .into());
        }
        DetectVerdict::Unreadable { reason } => {
            return Err(RepointRefusal::UnreadableManifest {
                name: name.to_string(),
                root,
                reason,
            }
            .into());
        }
    };
    if manifest.uuid != cached {
        return Err(RepointRefusal::UuidDiffers {
            name: name.to_string(),
            root,
            cached,
            found: manifest.uuid,
            found_name: manifest.name,
        }
        .into());
    }
    repoint_library(registry_path, name, &root, mount_at_start)?;
    Ok(RepointReport {
        name: name.to_string(),
        previous: entry.data_dir.clone(),
        data_dir: root,
        uuid: cached,
        mount_at_start: mount_at_start.unwrap_or(entry.mount_at_start),
    })
}

/// Point an existing registry entry at a new data root, writing
/// `mount_at_start` as [`LibraryEntryFields`] takes it and leaving its
/// other metadata untouched. Judges nothing about the root: a caller
/// moving an entry an operator named goes through
/// [`repoint_registered_library`]. Refuses a relative root with
/// [`ConfigError::RelativeDataRoot`] before the file is touched.
pub fn repoint_library(
    registry_path: &Path,
    name: &str,
    new_data_dir: &Path,
    mount_at_start: Option<bool>,
) -> Result<(), ConfigError> {
    if !new_data_dir.is_absolute() {
        return Err(ConfigError::RelativeDataRoot {
            name: name.to_string(),
            data_dir: new_data_dir.to_path_buf(),
        });
    }
    update_registry_table(registry_path, |doc| {
        if !registry_has_library(doc, name) {
            return Err(ConfigError::UnknownLibrary {
                name: name.to_string(),
                available: registry_library_names(doc),
            });
        }
        let entry = doc
            .get_mut("libraries")
            .and_then(toml::Value::as_table_mut)
            .and_then(|libraries| libraries.get_mut(name))
            .and_then(toml::Value::as_table_mut)
            .expect("registry_has_library confirmed a table entry");
        entry.insert(
            "data_dir".to_string(),
            toml::Value::String(new_data_dir.display().to_string()),
        );
        write_mount_at_start(entry, mount_at_start);
        Ok(())
    })
}

/// What [`remove_library`] removed, for the CLI to act on.
#[derive(Debug)]
pub struct RemoveReport {
    /// The data root the forgotten entry mapped to. `--purge` deletes it
    /// after the entry is dropped.
    pub data_dir: PathBuf,
}

/// Remove the library named `name` from the registry, returning the data
/// root it mapped to. The data root itself is never touched. A retired
/// `default` key naming the removed entry goes with it: the name it
/// points at is gone, and an older build sharing the file would
/// otherwise resolve it to nothing. Errors with
/// [`ConfigError::UnknownLibrary`] when no such entry exists.
pub fn remove_library(registry_path: &Path, name: &str) -> Result<RemoveReport, ConfigError> {
    update_registry_table(registry_path, |doc| {
        let removed = doc
            .get_mut("libraries")
            .and_then(toml::Value::as_table_mut)
            .and_then(|libraries| libraries.remove(name));
        let Some(removed) = removed else {
            return Err(ConfigError::UnknownLibrary {
                name: name.to_string(),
                available: registry_library_names(doc),
            });
        };
        let data_dir = removed
            .as_table()
            .and_then(|entry| entry.get("data_dir"))
            .and_then(toml::Value::as_str)
            .map(PathBuf::from)
            .unwrap_or_default();
        if doc.get("default").and_then(toml::Value::as_str) == Some(name) {
            doc.remove("default");
        }
        Ok(RemoveReport { data_dir })
    })
}

/// Look up one registry entry by name at `path`, returning `None` when
/// the registry defines no such entry (or no registry file exists). The
/// read-side counterpart the CLI uses to inspect an entry — its data
/// root, its detect verdict — before a destructive `remove --purge`.
pub fn find_library(path: &Path, name: &str) -> Result<Option<LibraryEntry>, ConfigError> {
    let registry = load_registry_at(path)?;
    Ok(library_entries(&registry)
        .into_iter()
        .find(|entry| entry.name == name))
}

/// Look up one registry entry by manifest uuid, returning `None` when no
/// entry carries a matching uuid. The uuid-keyed counterpart to
/// [`find_library`]: [`add_library`] uses it to detect a uuid already
/// registered under another name.
pub fn find_library_by_uuid(registry: &Registry, uuid: &str) -> Option<LibraryEntry> {
    library_entries(registry)
        .into_iter()
        .find(|entry| entry.uuid.as_deref() == Some(uuid))
}

/// Load the registry at `path` as a strongly typed [`Registry`]. A
/// missing file resolves to an empty registry so the caller can check a
/// fresh location without a separate branch.
fn load_registry_at(path: &Path) -> Result<Registry, ConfigError> {
    Ok(read_registry_at(path)?.unwrap_or_else(|| Registry {
        default: None,
        libraries: std::collections::HashMap::new(),
    }))
}

/// Read and parse the registry at `path`; `Ok(None)` when no file is
/// there. A file that is there but cannot be read or parsed is the
/// matching error.
fn read_registry_at(path: &Path) -> Result<Option<Registry>, ConfigError> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(ConfigError::RegistryUnreadable {
                path: path.to_path_buf(),
                source,
            });
        }
    };
    parse_registry(&text)
        .map(Some)
        .map_err(|source| ConfigError::RegistryMalformed {
            path: path.to_path_buf(),
            source,
        })
}

/// Path of the sibling lock file guarding a registry's write window:
/// the registry path with a `.lock` suffix, e.g. `registry.toml.lock`
/// beside `registry.toml`. The lock lives in a separate file rather
/// than on the registry inode because [`write_atomically`] replaces the
/// registry by renaming a fresh file over it — a lock bound to the old
/// inode would not cover its successor.
fn registry_lock_path(registry: &Path) -> PathBuf {
    let mut name = registry.as_os_str().to_os_string();
    name.push(".lock");
    PathBuf::from(name)
}

/// Exclusive advisory lock over a registry's read-modify-write window.
///
/// Held for a single read-modify-write cycle and released when the
/// guard drops — or when the process exits, so a crashed writer leaves
/// no stale lock to reap. Readers take no lock: the atomic rename hands
/// them the old file or the new one, never a torn one.
struct RegistryWriteLock {
    _file: std::fs::File,
}

impl RegistryWriteLock {
    /// Create the sibling lock file (and any missing parent directory)
    /// and block until the exclusive lock is held. The wait spans a
    /// single read plus a single write — milliseconds — so a blocking
    /// acquire is preferred over surfacing a spurious try-lock failure
    /// to the operator.
    fn acquire(registry: &Path) -> Result<Self, ConfigError> {
        let lock_path = registry_lock_path(registry);
        if let Some(parent) = lock_path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).map_err(|source| ConfigError::RegistryUnreadable {
                path: lock_path.clone(),
                source,
            })?;
        }
        let file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|source| ConfigError::RegistryUnreadable {
                path: lock_path.clone(),
                source,
            })?;
        file.lock()
            .map_err(|source| ConfigError::RegistryUnreadable {
                path: lock_path,
                source,
            })?;
        Ok(Self { _file: file })
    }
}

/// Run `mutate` over the registry table at `path` under the registry
/// write lock, then persist the result atomically.
///
/// The choke point every registry write verb funnels through: acquire
/// the sibling lock, read the table, upgrade any legacy bare-string
/// entries, apply the caller's mutation, and write the whole file back.
/// The read-modify-write window is the only region that needs mutual
/// exclusion, so the lock is released before the one-time upgrade notice
/// is emitted. Readers stay lock-free.
fn update_registry_table<T>(
    path: &Path,
    mutate: impl FnOnce(&mut toml::Table) -> Result<T, ConfigError>,
) -> Result<T, ConfigError> {
    let lock = RegistryWriteLock::acquire(path)?;
    let mut doc = read_registry_table(path)?;
    let upgraded = normalize_registry_entries(&mut doc, path)?;
    let value = mutate(&mut doc)?;
    write_registry_table(path, &doc)?;
    drop(lock);
    if upgraded {
        emit_registry_upgrade_notice();
    }
    Ok(value)
}

/// Read the registry at `path` as a free-form TOML table. A missing
/// file resolves to an empty table so a writer can create a fresh file
/// without a separate branch.
fn read_registry_table(path: &Path) -> Result<toml::Table, ConfigError> {
    let text = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(toml::Table::new()),
        Err(source) => {
            return Err(ConfigError::RegistryUnreadable {
                path: path.to_path_buf(),
                source,
            });
        }
    };
    text.parse::<toml::Table>()
        .map_err(|source| ConfigError::RegistryMalformed {
            path: path.to_path_buf(),
            source,
        })
}

/// Validate the registry's top-level shape and upgrade any legacy
/// bare-string entries to table form in place, ensuring a `libraries`
/// table exists. Returns true when at least one legacy entry was
/// upgraded. Errors when an existing `libraries` or `default` key has
/// the wrong type — the writer refuses to clobber a file it does not
/// understand.
fn normalize_registry_entries(doc: &mut toml::Table, path: &Path) -> Result<bool, ConfigError> {
    if let Some(existing) = doc.get("libraries")
        && !existing.is_table()
    {
        return Err(ConfigError::RegistryShape {
            path: path.to_path_buf(),
            reason: "`libraries` is not a table".to_string(),
        });
    }
    if let Some(existing) = doc.get("default")
        && !existing.is_str()
    {
        return Err(ConfigError::RegistryShape {
            path: path.to_path_buf(),
            reason: "`default` is not a string".to_string(),
        });
    }
    let libraries = doc
        .entry("libraries".to_string())
        .or_insert_with(|| toml::Value::Table(toml::Table::new()))
        .as_table_mut()
        .expect("ensured to be a table by the check above");
    Ok(upgrade_legacy_entries(libraries))
}

/// Rewrite every bare-string entry in a `libraries` table into the
/// table form `{ data_dir = "<path>" }`, leaving existing table
/// entries untouched. Returns true when at least one entry changed.
fn upgrade_legacy_entries(libraries: &mut toml::Table) -> bool {
    let legacy: Vec<String> = libraries
        .iter()
        .filter_map(|(name, value)| value.as_str().map(|_| name.clone()))
        .collect();
    for name in &legacy {
        let Some(path) = libraries.get(name).and_then(toml::Value::as_str) else {
            continue;
        };
        let mut table = toml::Table::new();
        table.insert(
            "data_dir".to_string(),
            toml::Value::String(path.to_string()),
        );
        libraries.insert(name.clone(), toml::Value::Table(table));
    }
    !legacy.is_empty()
}

/// Whether the registry table defines a library named `name`.
fn registry_has_library(doc: &toml::Table, name: &str) -> bool {
    doc.get("libraries")
        .and_then(toml::Value::as_table)
        .map(|libraries| libraries.contains_key(name))
        .unwrap_or(false)
}

/// The sorted library names the registry table carries, for the
/// "available: ..." hint on an unknown-library error.
fn registry_library_names(doc: &toml::Table) -> Vec<String> {
    let mut names: Vec<String> = doc
        .get("libraries")
        .and_then(toml::Value::as_table)
        .map(|libraries| libraries.keys().cloned().collect())
        .unwrap_or_default();
    names.sort();
    names
}

/// Print the one-time notice that a legacy registry file was rewritten
/// into the entry-table format. Emitted on stderr so it never pollutes
/// a `--json` stdout stream.
fn emit_registry_upgrade_notice() {
    eprintln!("info: registry upgraded to entry-table format");
}

/// Serialize `doc` and write it to `path` atomically, creating the
/// parent directory as needed.
fn write_registry_table(path: &Path, doc: &toml::Table) -> Result<(), ConfigError> {
    let serialised = toml::to_string_pretty(doc).expect("toml::Table is always serialisable");
    write_atomically(path, &serialised).map_err(|source| ConfigError::RegistryUnreadable {
        path: path.to_path_buf(),
        source,
    })
}

/// Write `contents` to `path` atomically: stage a temporary file in the
/// same directory, flush it, then rename it over the target. A reader
/// racing the write sees either the old file or the new one, never a
/// truncated one. The single I/O error is returned raw so each caller
/// wraps it in its own error type.
// Parallel implementation: atomic-write.
pub(crate) fn write_atomically(path: &Path, contents: &str) -> std::io::Result<()> {
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    };
    std::fs::create_dir_all(&parent)?;
    let mut tmp = tempfile::NamedTempFile::new_in(&parent)?;
    tmp.write_all(contents.as_bytes())?;
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|e| e.error)?;
    Ok(())
}

/// The registries available to one resolution, plus the read failure of
/// whichever one was attempted.
///
/// At most one of the two is ever `Some`, by construction: see
/// [`load_registries`].
struct LoadedRegistries {
    /// The registry named by [`REGISTRY_ENV`].
    env: Option<Registry>,
    /// The registry at the platform config-directory path, loaded only
    /// when [`REGISTRY_ENV`] names none.
    platform_default: Option<Registry>,
    /// Why the attempted registry could not be read.
    failure: Option<ConfigError>,
}

/// Load the registries for one resolution.
///
/// A non-blank [`REGISTRY_ENV`] value makes that file the only registry
/// consulted: `load_default` is never called, so the platform
/// config-directory file is not even opened. This is not a new rule but
/// the removal of an exception — [`list_libraries`] and
/// [`registry_target_path_from`] have always been env-wins, and
/// [`Config::resolve`] was the one reader that fell through to the
/// platform default anyway. A blank value is treated as unset, matching
/// [`env_trimmed`] and the write side.
///
/// `load_default` is taken as a closure for two reasons: laziness, so a
/// pinned registry never touches the platform config directory; and
/// testability, so a test can pass `|| panic!(...)` and let the panic
/// message state the defect being guarded against.
///
/// A read failure is returned rather than raised, so the caller decides
/// whether this resolution needed the registry at all.
fn load_registries(
    env: Option<String>,
    load_default: impl FnOnce() -> Result<Option<Registry>, ConfigError>,
) -> LoadedRegistries {
    if env_trimmed(env.clone()).is_some() {
        return match load_registry(env) {
            Ok(registry) => LoadedRegistries {
                env: registry,
                platform_default: None,
                failure: None,
            },
            Err(failure) => LoadedRegistries {
                env: None,
                platform_default: None,
                failure: Some(failure),
            },
        };
    }
    match load_default() {
        Ok(platform_default) => LoadedRegistries {
            env: None,
            platform_default,
            failure: None,
        },
        Err(failure) => LoadedRegistries {
            env: None,
            platform_default: None,
            failure: Some(failure),
        },
    }
}

/// Decide what a deferred registry read failure means for the lookup's
/// verdict.
///
/// [`load_registries`] fills at most one registry, so a deferred
/// failure always means *both* are `None` — the failure belongs to the
/// one that was attempted, and nothing else was. That narrows the
/// verdict [`select_root`] can reach to
/// [`ConfigError::RegistryNotConfigured`], from a name that had no
/// table to look in. It is a symptom of the read failure, and is
/// replaced by it, so the caller is told the registry could not be read
/// rather than that none exists. [`ConfigError::UnknownLibrary`] cannot
/// occur: naming it requires a table that parsed.
fn raise_deferred_registry_failure(
    selected: Result<Resolved, ConfigError>,
    deferred: Option<ConfigError>,
) -> Result<Resolved, ConfigError> {
    match selected {
        Err(symptom @ ConfigError::RegistryNotConfigured) => Err(deferred.unwrap_or(symptom)),
        other => other,
    }
}

/// Load the registry from the file named by [`REGISTRY_ENV`]. Returns
/// `Ok(None)` when the variable is unset or blank — the registry is
/// optional, and only `--library` selection requires it.
fn load_registry(path: Option<String>) -> Result<Option<Registry>, ConfigError> {
    let Some(path) = env_trimmed(path) else {
        return Ok(None);
    };
    let path = PathBuf::from(path);
    let text =
        std::fs::read_to_string(&path).map_err(|source| ConfigError::RegistryUnreadable {
            path: path.clone(),
            source,
        })?;
    let registry =
        parse_registry(&text).map_err(|source| ConfigError::RegistryMalformed { path, source })?;
    Ok(Some(registry))
}

/// Directory name the setup wizard probes beside the running binary.
/// A self-contained tarball may ship with a `bookrack-data/`
/// subdirectory next to the binary; the wizard offers it as the data
/// root to create, or, when it already carries an identity manifest,
/// offers to register it. It is never selected by resolution: a library
/// is reached by its registry name.
pub const PORTABLE_DATA_NAME: &str = "bookrack-data";

/// Probe for a `bookrack-data` directory beside the running binary.
///
/// Returns `Some(<exe_dir>/bookrack-data)` when that directory exists,
/// and `None` otherwise. A failure to locate the executable returns
/// `None` too: the wizard then has nothing to offer from beside it.
pub fn portable_data_dir() -> Option<PathBuf> {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf));
    portable_data_dir_from(exe_dir)
}

/// Pure resolution logic for [`portable_data_dir`], factored out so it
/// can be tested without locating the running executable.
fn portable_data_dir_from(exe_dir: Option<PathBuf>) -> Option<PathBuf> {
    let candidate = exe_dir?.join(PORTABLE_DATA_NAME);
    candidate.is_dir().then_some(candidate)
}

/// Directory name the suggested data root carries under the platform
/// data directory.
pub const DEFAULT_LIBRARY_DIR: &str = "library";

/// Data root to suggest when no portable layout exists: a `library`
/// directory under the platform data directory, beside the daemon state
/// and the managed PDFium copy.
///
/// This is a suggestion the wizard offers, not a resolution rung —
/// [`Config::resolve`] never consults it, so an operator who declines
/// the offer is not silently given it later. `None` when the platform
/// data directory cannot be located.
pub fn default_data_root() -> Option<PathBuf> {
    default_data_root_from(dirs::data_dir())
}

/// Pure form of [`default_data_root`], factored out so the join shape
/// can be tested without depending on the host's data directory.
fn default_data_root_from(data_dir: Option<PathBuf>) -> Option<PathBuf> {
    Some(data_dir?.join("bookrack").join(DEFAULT_LIBRARY_DIR))
}

/// Filename of the platform-default registry written by `bookrack init`.
pub const DEFAULT_REGISTRY_NAME: &str = "registry.toml";

/// Path of the platform-default registry: the file `bookrack init`
/// writes so a freshly installed binary can find its data root without
/// an exported environment variable.
///
/// Returns `None` only when the platform config directory itself cannot
/// be located, which is unusual.
pub fn default_registry_path() -> Option<PathBuf> {
    default_registry_path_from(dirs::config_dir())
}

/// Pure form of [`default_registry_path`], factored out so the join
/// shape can be tested without depending on the host's HOME.
fn default_registry_path_from(config_dir: Option<PathBuf>) -> Option<PathBuf> {
    config_dir.map(|d| d.join("bookrack").join(DEFAULT_REGISTRY_NAME))
}

/// Resolve the registry file the write-side commands edit.
///
/// [`REGISTRY_ENV`] wins when set; otherwise the platform-default
/// registry path. Returns `None` when neither is available — the
/// caller then has no registry to record the change in. Used by both
/// the offline CLI write verbs and the daemon's `fork` helper so the
/// two agree on which file is the registry.
pub fn registry_target_path() -> Option<PathBuf> {
    registry_target_path_from(std::env::var(REGISTRY_ENV).ok(), default_registry_path())
}

/// Pure resolution for [`registry_target_path`], factored out so the
/// precedence can be tested without touching the process environment.
/// A blank [`REGISTRY_ENV`] value is ignored and falls through to
/// `default`, matching the read side ([`load_registry`]) so the two
/// agree on which file is the registry rather than one resolving to an
/// empty path.
fn registry_target_path_from(env: Option<String>, default: Option<PathBuf>) -> Option<PathBuf> {
    match env_trimmed(env) {
        Some(path) => Some(PathBuf::from(path)),
        None => default,
    }
}

/// Load the platform-default registry, if present. A missing file is
/// not an error: a name looked up with no registry anywhere is
/// [`ConfigError::RegistryNotConfigured`].
///
/// [`Config::resolve`] reaches this only when [`REGISTRY_ENV`] names no
/// registry; see [`load_registries`].
fn load_default_registry() -> Result<Option<Registry>, ConfigError> {
    let Some(path) = default_registry_path() else {
        return Ok(None);
    };
    read_registry_at(&path)
}

/// Filename of the PDFium dynamic library on this platform.
pub fn pdfium_library_filename() -> &'static str {
    if cfg!(target_os = "windows") {
        "pdfium.dll"
    } else if cfg!(target_os = "macos") {
        "libpdfium.dylib"
    } else {
        "libpdfium.so"
    }
}

/// Per-user directory where an operator-initiated install places the
/// PDFium library of the build `tag` names; the last stop in the
/// [`locate_pdfium`] search chain.
///
/// `tag` is the upstream release tag (`chromium/7881`). Its segments
/// are path segments, so each pinned build has a directory of its own
/// under `<platform data dir>/bookrack/pdfium/`. `None` when the
/// platform data directory cannot be located, or when `tag` is empty
/// or has a segment that is not one plain path component — such a tag
/// would resolve to a directory another build shares, or outside the
/// managed tree.
pub fn pdfium_managed_dir(tag: &str) -> Option<PathBuf> {
    pdfium_managed_dir_from(dirs::data_dir(), tag)
}

/// The directory every build's [`pdfium_managed_dir`] sits under:
/// `<platform data dir>/bookrack/pdfium`. `None` when the platform data
/// directory cannot be located.
pub fn pdfium_managed_root() -> Option<PathBuf> {
    dirs::data_dir().map(|dir| dir.join("bookrack").join("pdfium"))
}

/// Pure form of [`pdfium_managed_dir`], factored out so the join shape
/// can be tested without depending on the host's data directory.
fn pdfium_managed_dir_from(data_dir: Option<PathBuf>, tag: &str) -> Option<PathBuf> {
    let plain_segment = |segment: &str| {
        let mut components = Path::new(segment).components();
        matches!(components.next(), Some(Component::Normal(_))) && components.next().is_none()
    };
    if !tag.split('/').all(plain_segment) {
        return None;
    }
    let mut dir = data_dir?.join("bookrack").join("pdfium");
    dir.extend(tag.split('/'));
    Some(dir)
}

/// Outcome of the PDFium library search.
#[derive(Debug)]
pub struct PdfiumLocation {
    /// First searched directory holding the platform library, if any.
    pub dir: Option<PathBuf>,
    /// Every directory that was checked, in search order.
    pub probed: Vec<PathBuf>,
}

/// Locate the directory to load the PDFium dynamic library from.
///
/// The running executable's own directory (the release-archive layout)
/// is checked first, then the managed directory of the build `tag`
/// names (see [`pdfium_managed_dir`]); a tag with no managed directory
/// leaves the executable's directory as the only stop. Nothing in the
/// environment moves the search: both stops hold the build this binary
/// pins, which a path an operator names cannot promise.
///
/// This is a free function, not a [`Config`] method: the PDF adapter
/// needs the directory but takes no `Config`, and threading one through
/// only to reach this would widen its signature for nothing.
pub fn locate_pdfium(tag: &str) -> PdfiumLocation {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf));
    locate_pdfium_from(exe_dir, pdfium_managed_dir(tag), &|dir| {
        dir.join(pdfium_library_filename()).is_file()
    })
}

/// Pure search logic for [`locate_pdfium`], factored out so the chain
/// can be tested without touching the filesystem.
// Parallel implementation: managed-lookup-chain.
fn locate_pdfium_from(
    exe_dir: Option<PathBuf>,
    managed_dir: Option<PathBuf>,
    has_library: &dyn Fn(&Path) -> bool,
) -> PdfiumLocation {
    let candidates: Vec<PathBuf> = [exe_dir, managed_dir].into_iter().flatten().collect();
    let dir = candidates.iter().find(|d| has_library(d)).cloned();
    PdfiumLocation {
        dir,
        probed: candidates,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::RawRegistryEntry;

    /// Resolve `--library <name>` against a registry that maps `name`
    /// to `root`, exercising [`select_root`] + [`finish`] without
    /// touching the process environment.
    fn resolve_named(name: &str, root: &str) -> Result<Config, ConfigError> {
        let mut table = toml::map::Map::new();
        table.insert(name.to_string(), toml::Value::String(root.to_string()));
        let mut top = toml::map::Map::new();
        top.insert("libraries".to_string(), toml::Value::Table(table));
        let registry =
            parse_registry(&toml::to_string(&toml::Value::Table(top)).expect("serialize"))
                .expect("the registry parses");
        finish(select_root(name, Some(&registry), None)?, |data_dir| {
            backup_dir_knob(data_dir, None, NO_DOTENV_RECORD)
        })
    }

    /// A two-entry registry whose retired `default` names `prod`, for
    /// selection tests: the key must select nothing.
    fn sample_registry() -> Registry {
        parse_registry(
            "default = \"prod\"\n\
             [libraries]\n\
             prod = \"/roots/prod\"\n\
             test = \"/roots/test\"\n",
        )
        .expect("sample registry parses")
    }

    #[test]
    fn nonexistent_data_dir_is_an_error() {
        assert!(matches!(
            resolve_named("ghost", "this_path_does_not_exist_zzz/bookrack"),
            Err(ConfigError::DataDirNotFound(_))
        ));
    }

    /// A registry entry recorded relative is joined to the working
    /// directory, so every path reported downstream is absolute.
    #[test]
    fn a_relative_data_root_resolves_against_the_working_directory() {
        // `.` is the one relative path guaranteed to exist from any
        // working directory, and it exercises the same join as `./lib`.
        let cfg = resolve_named("here", ".").expect("resolves");
        let cwd = std::env::current_dir().expect("cwd");
        assert_eq!(cfg.data_dir(), cwd.as_path());
        assert_eq!(cfg.source(), ResolutionSource::LibraryFlag);
    }

    #[test]
    fn library_flag_looks_up_the_registry() {
        // The registry's retired `default` names `prod` and selects
        // nothing.
        let resolved =
            select_root("test", Some(&sample_registry()), None).expect("the library resolves");
        assert_eq!(resolved.data_dir, PathBuf::from("/roots/test"));
        assert_eq!(resolved.source, ResolutionSource::LibraryFlag);
        assert_eq!(resolved.library.as_deref(), Some("test"));
    }

    #[test]
    fn unknown_library_is_an_error() {
        match select_root("staging", Some(&sample_registry()), None) {
            Err(ConfigError::UnknownLibrary { name, available }) => {
                assert_eq!(name, "staging");
                // sample_registry holds `prod` and `test`, sorted.
                assert_eq!(available, vec!["prod".to_string(), "test".to_string()]);
            }
            other => panic!("expected UnknownLibrary, got {other:?}"),
        }
    }

    #[test]
    fn unknown_library_error_message_lists_available_names() {
        let err = ConfigError::UnknownLibrary {
            name: "ghost".to_string(),
            available: vec!["alpha".to_string(), "beta".to_string()],
        };
        let rendered = format!("{err}");
        assert!(
            rendered.contains("no library named \"ghost\""),
            "missing name: {rendered}"
        );
        assert!(
            rendered.contains("available: alpha, beta"),
            "missing available list: {rendered}"
        );
    }

    #[test]
    fn unknown_library_error_renders_none_marker_when_registry_is_empty() {
        let err = ConfigError::UnknownLibrary {
            name: "ghost".to_string(),
            available: Vec::new(),
        };
        let rendered = format!("{err}");
        assert!(
            rendered.contains("available: <none>"),
            "expected <none> marker: {rendered}"
        );
    }

    #[test]
    fn library_without_a_registry_is_an_error() {
        assert!(matches!(
            select_root("prod", None, None),
            Err(ConfigError::RegistryNotConfigured)
        ));
    }

    #[test]
    fn library_flag_falls_back_to_the_default_registry() {
        // No BOOKRACK_REGISTRY file: the platform-default registry
        // serves the `--library` lookup.
        let resolved = select_root("prod", None, Some(&sample_registry()))
            .expect("the default registry serves --library");
        assert_eq!(resolved.data_dir, PathBuf::from("/roots/prod"));
        assert_eq!(resolved.source, ResolutionSource::LibraryFlag);
        assert_eq!(resolved.library.as_deref(), Some("prod"));
    }

    #[test]
    fn library_flag_prefers_the_env_registry_for_a_name_both_registries_carry() {
        let env_registry = parse_registry(
            "[libraries]\n\
             prod = \"/env-roots/prod\"\n",
        )
        .expect("env registry parses");
        let resolved = select_root("prod", Some(&env_registry), Some(&sample_registry()))
            .expect("the env registry wins");
        assert_eq!(resolved.data_dir, PathBuf::from("/env-roots/prod"));
    }

    #[test]
    fn library_flag_reaches_the_default_registry_past_an_env_registry_without_the_name() {
        let env_registry = parse_registry(
            "[libraries]\n\
             other = \"/env-roots/other\"\n",
        )
        .expect("env registry parses");
        let resolved = select_root("prod", Some(&env_registry), Some(&sample_registry()))
            .expect("the default registry serves the name the env registry lacks");
        assert_eq!(resolved.data_dir, PathBuf::from("/roots/prod"));
    }

    #[test]
    fn unknown_library_lists_the_union_of_both_registries() {
        let env_registry = parse_registry(
            "[libraries]\n\
             alpha = \"/env-roots/alpha\"\n\
             prod = \"/env-roots/prod\"\n",
        )
        .expect("env registry parses");
        match select_root("ghost", Some(&env_registry), Some(&sample_registry())) {
            Err(ConfigError::UnknownLibrary { name, available }) => {
                assert_eq!(name, "ghost");
                // Sorted union: `prod` appears in both registries once.
                assert_eq!(
                    available,
                    vec!["alpha".to_string(), "prod".to_string(), "test".to_string()]
                );
            }
            other => panic!("expected UnknownLibrary, got {other:?}"),
        }
    }

    /// A retired `default` selects nothing: it is a notice beside the
    /// entries, carrying the name it held, and no entry is marked by it.
    #[test]
    fn a_registry_default_is_a_notice_and_selects_nothing() {
        let loaded = LoadedRegistry::from(&sample_registry());
        let names: Vec<&str> = loaded.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["prod", "test"]);
        let [ConfigNotice::Retired { key, value, help }] = loaded.notices.as_slice() else {
            panic!("expected one retired-key notice, got {:?}", loaded.notices);
        };
        assert_eq!(key, "default");
        assert_eq!(value, "prod");
        assert!(help.contains("--library"), "{help}");
        assert!(help.contains("mount_at_start"), "{help}");
    }

    #[test]
    fn find_library_by_uuid_matches_the_entry_carrying_the_uuid() {
        let registry = parse_registry(
            "[libraries.a]\ndata_dir = \"/roots/a\"\nuuid = \"uuid-a\"\n\
             [libraries.b]\ndata_dir = \"/roots/b\"\nuuid = \"uuid-b\"\n",
        )
        .expect("registry parses");
        assert_eq!(
            find_library_by_uuid(&registry, "uuid-b").map(|e| e.name),
            Some("b".to_string())
        );
        assert_eq!(find_library_by_uuid(&registry, "uuid-z"), None);
    }

    #[test]
    fn a_registry_without_a_default_draws_no_notice() {
        let registry = parse_registry("[libraries]\nprod = \"/roots/prod\"\n")
            .expect("registry without a default parses");
        assert!(LoadedRegistry::from(&registry).notices.is_empty());
    }

    #[test]
    fn malformed_registry_is_rejected() {
        assert!(parse_registry("this is not = valid = toml").is_err());
    }

    #[test]
    fn ollama_url_defaults_when_unset() {
        let row = ollama_url_knob(None, NO_DOTENV_RECORD);
        assert_eq!(row.value.as_deref(), Some(DEFAULT_OLLAMA_URL));
        assert_eq!(row.layer, Layer::Default);
    }

    #[test]
    fn ollama_url_is_taken_when_set() {
        let row = ollama_url_knob(Some("http://host:9999".to_string()), NO_DOTENV_RECORD);
        assert_eq!(row.value.as_deref(), Some("http://host:9999"));
        assert_eq!(row.layer, Layer::Environment);
        // Only the environment and the default can speak for it: no
        // library file is among its layers.
        let layers: Vec<Layer> = row.chain.iter().map(|site| site.layer).collect();
        assert_eq!(layers, [Layer::Environment, Layer::Default]);
    }

    #[test]
    fn explicit_construction_reports_no_library_and_explicit_source() {
        let cfg = Config::new(PathBuf::from("root"));
        assert_eq!(cfg.library(), None);
        assert_eq!(cfg.source(), ResolutionSource::Explicit);
    }

    #[test]
    fn paths_derive_from_the_data_root() {
        let root = PathBuf::from("root");
        let cfg = Config::new(root.clone());
        assert_eq!(cfg.sources_dir(), root.join("sources"));
        assert_eq!(cfg.books_dir(), root.join("books"));
        assert_eq!(cfg.corpus_db(), root.join("corpus.db"));
        assert_eq!(cfg.catalog_db(), root.join("catalog.db"));
        assert_eq!(cfg.lancedb_dir(), root.join("lancedb"));
        assert_eq!(cfg.papers_dir(), root.join("papers"));
        assert_eq!(cfg.papers_corpus_db(), root.join("papers_corpus.db"));
        assert_eq!(cfg.papers_catalog_db(), root.join("papers_catalog.db"));
        assert_eq!(cfg.papers_lancedb_dir(), root.join("lancedb_papers"));
        assert_eq!(cfg.translate_db(), root.join("translate.db"));
        assert_eq!(cfg.translate_lancedb_dir(), root.join("lancedb_translate"));
        assert_eq!(cfg.logs_dir(), root.join("logs"));
    }

    #[test]
    fn daemon_state_dir_honours_the_override_and_falls_back_to_the_platform_dir() {
        // A set value wins, taken verbatim.
        assert_eq!(
            daemon_state_dir_from(Some("/elsewhere/daemon-state".to_string())).unwrap(),
            PathBuf::from("/elsewhere/daemon-state")
        );
        // Whitespace-only counts as unset and falls through to the
        // platform directory (present on every platform CI runs on).
        let fallback = daemon_state_dir_from(Some("   ".to_string())).unwrap();
        assert!(fallback.ends_with(Path::new("bookrack").join("daemon")));
        assert_eq!(daemon_state_dir_from(None).unwrap(), fallback);
    }

    /// The backup directory is the one the resolution settled, from the
    /// environment it was handed: unset and blank fall back to
    /// `backup/` under the root, a set value wins as written, and the
    /// row a report shows is that same reading. A configuration built
    /// directly reads no environment.
    #[test]
    fn backup_dir_is_settled_from_the_environment_the_resolution_was_handed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let settle = |env: Option<&str>| {
            let resolved = Resolved {
                data_dir: dir.path().to_path_buf(),
                source: ResolutionSource::LibraryFlag,
                library: Some("x".to_string()),
            };
            finish(resolved, |data_dir| {
                backup_dir_knob(data_dir, env.map(str::to_string), NO_DOTENV_RECORD)
            })
            .expect("an existing root resolves")
        };
        let root = std::path::absolute(dir.path()).expect("absolute");
        assert_eq!(settle(None).backup_dir(), root.join("backup"));
        assert_eq!(settle(Some("   ")).backup_dir(), root.join("backup"));
        let set = settle(Some("/elsewhere/backups"));
        assert_eq!(set.backup_dir(), PathBuf::from("/elsewhere/backups"));
        let row = set.backup_dir_origin();
        assert_eq!(row.value.as_deref(), Some("/elsewhere/backups"));
        assert_eq!(row.read_at, ReadAt::DuringResolution);
        assert_eq!(
            Config::new(PathBuf::from("root")).backup_dir(),
            PathBuf::from("root").join("backup")
        );
    }

    #[test]
    fn embed_config_default_carries_the_calibrated_budget() {
        let cfg = EmbedConfig::default();
        assert_eq!(cfg.model, DEFAULT_EMBED_MODEL);
        // The spike's calibration knee.
        assert_eq!(cfg.batch_char_budget, 8_000);
        // The OOM-shrink floor must sit below the steady-state budget.
        assert!(cfg.batch_min_char_budget < cfg.batch_char_budget);
    }

    #[test]
    fn embed_config_reads_each_env_knob_from_its_own_variable() {
        let cfg = EmbedConfig::resolve_from(
            |key| match key {
                EMBED_BATCH_CHAR_BUDGET_ENV => Some("4000".to_string()),
                EMBED_BATCH_MAX_CHUNKS_ENV => Some("32".to_string()),
                EMBED_BATCH_MIN_CHAR_BUDGET_ENV => Some("250".to_string()),
                EMBED_PROGRESS_INTERVAL_ENV => Some("11".to_string()),
                _ => None,
            },
            Some("profile-model"),
        );
        assert_eq!(cfg.model, "profile-model");
        assert_eq!(cfg.batch_char_budget, 4_000);
        assert_eq!(cfg.batch_max_chunks, 32);
        assert_eq!(cfg.batch_min_char_budget, 250);
        assert_eq!(cfg.progress_interval, Duration::from_secs(11));
        // Untouched fields keep their calibrated defaults.
        let d = EmbedConfig::default();
        assert_eq!(cfg.request_timeout, d.request_timeout);
        assert_eq!(cfg.max_retries, d.max_retries);
        assert_eq!(cfg.channel_capacity, d.channel_capacity);
    }

    #[test]
    fn no_embed_field_outside_the_four_env_knobs_answers_to_the_environment() {
        // The reader answers *every* variable, so a field wired to the
        // environment moves off its default whatever key it reads. The
        // untouched assertions below are therefore falsifiable: they
        // fail the moment a fifth knob is added, which is what keeps
        // the content-identity fields (and the retry posture) frozen.
        let d = EmbedConfig::default();
        let cfg = EmbedConfig::resolve_from(|_| Some("7".to_string()), Some("profile-model"));

        assert_eq!(
            cfg.model, "profile-model",
            "the model comes from the profile"
        );
        assert_eq!(cfg.request_timeout, d.request_timeout);
        assert_eq!(cfg.max_retries, d.max_retries);
        assert_eq!(cfg.backoff_base, d.backoff_base);
        assert_eq!(cfg.channel_capacity, d.channel_capacity);
        // The endpoint is the caller's to fill, from the machine's
        // configuration; this resolution leaves the placeholder.
        assert_eq!(cfg.ollama_url, d.ollama_url);

        // The four that do read the environment took the answer, so the
        // reader above is proven to have been consulted at all.
        assert_eq!(cfg.batch_char_budget, 7);
        assert_eq!(cfg.batch_max_chunks, 7);
        assert_eq!(cfg.batch_min_char_budget, 7);
        assert_eq!(cfg.progress_interval, Duration::from_secs(7));
    }

    #[test]
    fn the_default_embed_endpoint_is_a_placeholder_nothing_listens_on() {
        let d = EmbedConfig::default();
        assert_eq!(d.ollama_url, UNROUTED_OLLAMA_URL);
        assert_ne!(d.ollama_url, DEFAULT_OLLAMA_URL);
    }

    #[test]
    fn embed_model_resolves_from_the_profile_or_the_default() {
        // The profile declares the model; nothing sits above it.
        let profile = EmbedConfig::resolve_from(|_| None, Some("profile-model"));
        assert_eq!(profile.model, "profile-model");

        // No profile in effect: the hardcoded default.
        let bare = EmbedConfig::resolve_from(|_| None, None);
        assert_eq!(bare.model, DEFAULT_EMBED_MODEL);

        // A blank declaration is not a declaration.
        let blank = EmbedConfig::resolve_from(|_| None, Some("   "));
        assert_eq!(blank.model, DEFAULT_EMBED_MODEL);
    }

    #[test]
    fn retired_root_config_keys_are_named_with_a_way_out() {
        for (key, value) in [
            ("embed_model", "some-model"),
            ("index_profile", "some-profile"),
        ] {
            let dir = tempfile::tempdir().expect("tempdir");
            std::fs::write(
                dir.path().join(ROOT_CONFIG_NAME),
                format!("{key} = \"{value}\"\n\n[search]\ntop_k = 9\n"),
            )
            .expect("write config");

            let loaded = load_root_config(dir.path()).expect("a retired key does not fail a load");
            // The rest of the document still resolves.
            assert_eq!(loaded.config.search.as_ref().and_then(|s| s.top_k), Some(9));
            let [notice] = loaded.notices.as_slice() else {
                panic!("expected one notice, got {:?}", loaded.notices);
            };
            assert_eq!(notice.kind(), "retired");
            assert_eq!(notice.key(), key);
            // The notice carries the way out, so it is actionable
            // without reaching for the docs.
            assert!(notice.help().contains("--unset"), "{}", notice.help());
        }
    }

    #[test]
    fn a_root_config_without_retired_keys_still_loads() {
        let dir = root_with_config("[search]\ntop_k = 9\n");
        let loaded = load_root_config(dir.path()).expect("clean config loads");
        assert_eq!(loaded.config.search.and_then(|s| s.top_k), Some(9));
        assert!(loaded.notices.is_empty(), "{:?}", loaded.notices);
    }

    #[test]
    fn retired_keys_cannot_be_set_but_can_still_be_unset() {
        for key in ["embed_model", "index_profile"] {
            let dir = tempfile::tempdir().expect("tempdir");
            std::fs::write(
                dir.path().join(ROOT_CONFIG_NAME),
                format!("{key} = \"stale\"\n\n# operator note: keep me\n[search]\ntop_k = 9\n"),
            )
            .expect("write config");

            // Setting is refused: the key resolves to nothing.
            let err = set_root_config_values(
                dir.path(),
                &[(key.to_string(), "whatever".to_string())],
                &[],
            )
            .expect_err("a retired key cannot be set");
            assert!(
                matches!(err, RootConfigSetError::UnknownKey { .. }),
                "{err:?}"
            );

            // Unsetting is the cure the retired-key notice prescribes, so
            // it must work while the stale line is still there.
            set_root_config_values(dir.path(), &[], &[key.to_string()])
                .expect("a retired key can be unset");

            let text = std::fs::read_to_string(dir.path().join(ROOT_CONFIG_NAME)).expect("read");
            assert!(!text.contains(key), "{text}");
            // Only the retired line goes: the rest of the document, and
            // the comments decorating it, are untouched.
            assert!(text.contains("operator note"), "{text}");
            assert!(text.contains("top_k = 9"), "{text}");

            // And the notice goes with the line.
            let loaded = load_root_config(dir.path()).expect("load after unset");
            assert_eq!(loaded.config.search.and_then(|s| s.top_k), Some(9));
            assert!(loaded.notices.is_empty(), "{:?}", loaded.notices);
        }
    }

    #[test]
    fn the_retired_process_level_keys_name_where_the_knob_lives_now() {
        for (key, value, home) in [
            ("mcp_addr", "127.0.0.1:9999", MCP_ADDR_ENV),
            ("log_directive", "debug", LOG_ENV),
            ("ollama_url", "http://h:1", OLLAMA_URL_ENV),
        ] {
            let dir = root_with_config(&format!("{key} = \"{value}\"\n"));
            let loaded = load_root_config(dir.path()).expect("a retired key does not fail a load");
            let [notice] = loaded.notices.as_slice() else {
                panic!("expected one notice, got {:?}", loaded.notices);
            };
            assert_eq!(notice.key(), key);
            // The way out names the knob's actual home and the command
            // that deletes the dead line.
            assert!(notice.help().contains(home), "{}", notice.help());
            assert!(
                notice.help().contains(&format!("--unset {key}")),
                "{}",
                notice.help()
            );
        }
    }

    #[test]
    fn the_retired_process_level_keys_cannot_be_set_but_can_be_unset() {
        for (key, value) in [("mcp_addr", "127.0.0.1:1"), ("log_directive", "debug")] {
            let dir = tempfile::tempdir().expect("tempdir");

            // A process-level knob has no per-library file to write to.
            let err =
                set_root_config_values(dir.path(), &[(key.to_string(), value.to_string())], &[])
                    .expect_err("a retired key cannot be set");
            assert!(
                matches!(err, RootConfigSetError::UnknownKey { .. }),
                "{err:?}"
            );

            // Deleting the line is the cure the notice prescribes, so it
            // stays available against a file that still carries it.
            std::fs::write(
                dir.path().join(ROOT_CONFIG_NAME),
                format!("{key} = \"{value}\"\n\n# operator note: keep me\n[search]\ntop_k = 9\n"),
            )
            .expect("write config");
            set_root_config_values(dir.path(), &[], &[key.to_string()])
                .expect("a retired key can be unset");

            let text = std::fs::read_to_string(dir.path().join(ROOT_CONFIG_NAME)).expect("read");
            assert!(!text.contains(key), "{text}");
            assert!(text.contains("operator note"), "{text}");
            assert!(text.contains("top_k = 9"), "{text}");
            let loaded = load_root_config(dir.path()).expect("load after unset");
            assert_eq!(loaded.config.search.and_then(|s| s.top_k), Some(9));
            assert!(loaded.notices.is_empty(), "{:?}", loaded.notices);
        }
    }

    #[test]
    fn search_config_resolves_the_file_over_the_default() {
        let file = RootConfig {
            search: Some(RootSearchConfig {
                top_k: Some(7),
                weak_threshold: Some(0.25),
            }),
        };
        let (from_file, rows) = SearchConfig::resolve_with_origins_from(&file);
        assert_eq!(from_file.top_k, 7);
        assert!((from_file.weak_distance_threshold - 0.25).abs() < 1e-6);
        // The file and the default are the only layers of either row.
        for row in &rows {
            let layers: Vec<Layer> = row.chain.iter().map(|site| site.layer).collect();
            assert_eq!(layers, [Layer::File, Layer::Default], "{}", row.key);
        }

        // A file that pins one knob leaves the other at its default.
        let partial = RootConfig {
            search: Some(RootSearchConfig {
                top_k: Some(9),
                weak_threshold: None,
            }),
        };
        let half = SearchConfig::resolve_with_origins_from(&partial).0;
        assert_eq!(half.top_k, 9);
        assert_eq!(half.weak_distance_threshold, DEFAULT_SEARCH_WEAK_THRESHOLD);
    }

    #[test]
    fn reranker_config_resolves_from_the_environment_alone() {
        let set = RerankerConfig::resolve_from(|key| match key {
            RERANKER_URL_ENV => Some(" http://env:2 ".to_string()),
            RERANKER_CTX_ENV => Some("4096".to_string()),
            RERANKER_THREADS_ENV => Some("4".to_string()),
            _ => None,
        });
        assert_eq!(
            set,
            RerankerConfig {
                url: Some("http://env:2".to_string()),
                ctx: Some(4096),
                threads: Some(4),
            }
        );

        // A blank, unparseable or non-positive value reads as unset.
        for bad in ["  ", "many", "0", "-1"] {
            let cfg = RerankerConfig::resolve_from(|key| match key {
                RERANKER_URL_ENV => Some("  ".to_string()),
                RERANKER_CTX_ENV | RERANKER_THREADS_ENV => Some(bad.to_string()),
                _ => None,
            });
            assert_eq!(cfg.url, None, "{bad:?}");
            assert_eq!(cfg.ctx, Some(DEFAULT_RERANKER_CTX), "{bad:?}");
            assert_eq!(cfg.threads, None, "{bad:?}");
        }

        // Nothing set anywhere: no URL means the supervised mode, no
        // thread count means the server chooses, and the context falls
        // to the compiled-in size of the rerank working set.
        let bare = RerankerConfig::resolve_from(|_| None);
        assert_eq!(
            bare,
            RerankerConfig {
                url: None,
                ctx: Some(DEFAULT_RERANKER_CTX),
                threads: None,
            }
        );
    }

    #[test]
    fn the_reranker_rows_are_the_machines_and_the_processs() {
        let (_, rows) = RerankerConfig::resolve_with_origins_from(|_| None, NO_DOTENV_RECORD);
        let reach: Vec<(&str, KnobReach, ReadAt)> = rows
            .iter()
            .map(|row| (row.key.as_str(), row.reach, row.read_at))
            .collect();
        assert_eq!(
            reach,
            [
                ("reranker.url", KnobReach::Machine, ReadAt::BeforeResolution),
                ("reranker.ctx", KnobReach::Process, ReadAt::BeforeResolution),
                (
                    "reranker.threads",
                    KnobReach::Process,
                    ReadAt::BeforeResolution
                ),
            ]
        );
        assert!(
            rows.iter()
                .all(|row| row.chain.iter().all(|site| site.layer != Layer::File)),
            "{rows:?}"
        );
    }

    #[test]
    fn the_retired_machine_keys_cannot_be_set_but_can_be_unset() {
        let dir = root_with_config(
            "ollama_url = \"http://h:1\"\n\n[reranker]\nurl = \"http://h:2\"\nctx = 8192\n\
             threads = 4\n",
        );
        let keys = [
            "ollama_url",
            "reranker.ctx",
            "reranker.threads",
            "reranker.url",
        ];
        let loaded = load_root_config(dir.path()).expect("load");
        let noticed: Vec<(&str, &str)> =
            loaded.notices.iter().map(|n| (n.kind(), n.key())).collect();
        assert_eq!(
            noticed,
            keys.map(|key| ("retired", key)),
            "each retired key is named"
        );

        for key in keys {
            let err =
                set_root_config_values(dir.path(), &[(key.to_string(), "1".to_string())], &[])
                    .expect_err("a retired key cannot be set");
            assert!(
                matches!(err, RootConfigSetError::UnknownKey { .. }),
                "{key}: {err:?}"
            );
        }
        let unsets: Vec<String> = keys.iter().map(|key| key.to_string()).collect();
        set_root_config_values(dir.path(), &[], &unsets).expect("retired keys can be unset");
        let loaded = load_root_config(dir.path()).expect("load after unset");
        assert!(loaded.notices.is_empty(), "{:?}", loaded.notices);
        assert_eq!(read_root_config_text(dir.path()).expect("read").trim(), "");
    }

    #[test]
    fn embed_config_progress_interval_default_and_override() {
        let d = EmbedConfig::default();
        assert_eq!(
            d.progress_interval,
            Duration::from_secs(DEFAULT_EMBED_PROGRESS_INTERVAL_SECS),
        );

        let cfg = EmbedConfig::resolve_from(
            |key| match key {
                EMBED_PROGRESS_INTERVAL_ENV => Some("12".to_string()),
                _ => None,
            },
            None,
        );
        assert_eq!(cfg.progress_interval, Duration::from_secs(12));

        // A zero-second override opts into a heartbeat after every
        // batch — that is the documented contract of the env var.
        let burst = EmbedConfig::resolve_from(
            |key| match key {
                EMBED_PROGRESS_INTERVAL_ENV => Some("0".to_string()),
                _ => None,
            },
            None,
        );
        assert_eq!(burst.progress_interval, Duration::ZERO);

        // Non-numeric falls back, never panics.
        let bad = EmbedConfig::resolve_from(
            |key| match key {
                EMBED_PROGRESS_INTERVAL_ENV => Some("not-a-number".to_string()),
                _ => None,
            },
            None,
        );
        assert_eq!(
            bad.progress_interval,
            Duration::from_secs(DEFAULT_EMBED_PROGRESS_INTERVAL_SECS),
        );
    }

    #[test]
    fn embed_config_env_knobs_fall_back_on_blank_or_malformed() {
        let d = EmbedConfig::default();
        let cfg = EmbedConfig::resolve_from(
            |key| match key {
                // Non-numeric falls back rather than failing.
                EMBED_BATCH_CHAR_BUDGET_ENV => Some("not-a-number".to_string()),
                // Blank counts as unset.
                EMBED_BATCH_MAX_CHUNKS_ENV => Some("   ".to_string()),
                _ => None,
            },
            None,
        );
        assert_eq!(cfg.batch_char_budget, d.batch_char_budget);
        assert_eq!(cfg.batch_max_chunks, d.batch_max_chunks);
    }

    #[test]
    fn search_config_defaults() {
        assert_eq!(SearchConfig::default().top_k, DEFAULT_SEARCH_TOP_K);
        assert_eq!(
            SearchConfig::default().weak_distance_threshold,
            DEFAULT_SEARCH_WEAK_THRESHOLD,
        );
        let resolved = SearchConfig::resolve_with_origins_from(&RootConfig::default()).0;
        assert_eq!(resolved.top_k, DEFAULT_SEARCH_TOP_K);
        assert_eq!(
            resolved.weak_distance_threshold,
            DEFAULT_SEARCH_WEAK_THRESHOLD
        );
    }

    #[test]
    fn mcp_config_default_and_env_override() {
        assert_eq!(McpConfig::default().addr, DEFAULT_MCP_ADDR);

        let cfg = McpConfig::resolve_from(|key| match key {
            MCP_ADDR_ENV => Some("0.0.0.0:9000".to_string()),
            _ => None,
        });
        assert_eq!(cfg.addr, "0.0.0.0:9000");

        // A blank value falls back to the default.
        let blank = McpConfig::resolve_from(|_| Some("  ".to_string()));
        assert_eq!(blank.addr, DEFAULT_MCP_ADDR);
    }

    #[test]
    fn log_config_default_and_env_override() {
        let defaults = LogConfig::default();
        assert_eq!(defaults.directive, DEFAULT_LOG);
        assert_eq!(defaults.console_level, DEFAULT_LOG_CONSOLE);

        // An unset variable falls back to the default for each field.
        let unset = LogConfig::resolve_from(|_| None);
        assert_eq!(unset.directive, DEFAULT_LOG);
        assert_eq!(unset.console_level, DEFAULT_LOG_CONSOLE);

        // A set directive is taken verbatim.
        let set = LogConfig::resolve_from(|key| match key {
            LOG_ENV => Some("bookrack_ingest=debug,info".to_string()),
            _ => None,
        });
        assert_eq!(set.directive, "bookrack_ingest=debug,info");
        assert_eq!(set.console_level, DEFAULT_LOG_CONSOLE);

        // A whitespace-only value counts as unset.
        let blank = LogConfig::resolve_from(|_| Some("   ".to_string()));
        assert_eq!(blank.directive, DEFAULT_LOG);
        assert_eq!(blank.console_level, DEFAULT_LOG_CONSOLE);
    }

    #[test]
    fn log_config_console_level_env_override() {
        // A set console directive is taken verbatim and leaves the file
        // directive untouched.
        let console = LogConfig::resolve_from(|key| match key {
            LOG_CONSOLE_ENV => Some("debug".to_string()),
            _ => None,
        });
        assert_eq!(console.console_level, "debug");
        assert_eq!(console.directive, DEFAULT_LOG);

        // Both overrides apply independently.
        let both = LogConfig::resolve_from(|key| match key {
            LOG_ENV => Some("bookrack_ingest=debug,info".to_string()),
            LOG_CONSOLE_ENV => Some("bookrack=trace".to_string()),
            _ => None,
        });
        assert_eq!(both.directive, "bookrack_ingest=debug,info");
        assert_eq!(both.console_level, "bookrack=trace");

        // Whitespace-only console value counts as unset.
        let blank = LogConfig::resolve_from(|key| match key {
            LOG_CONSOLE_ENV => Some("   ".to_string()),
            _ => None,
        });
        assert_eq!(blank.console_level, DEFAULT_LOG_CONSOLE);
    }

    #[test]
    fn log_config_headless_daemon_mirrors_file_directive() {
        // With both overrides unset, the console mirrors the file
        // default so journalctl gets full daemon telemetry.
        let unset = LogConfig::resolve_headless_from(|_| None);
        assert_eq!(unset.directive, DEFAULT_LOG);
        assert_eq!(unset.console_level, DEFAULT_LOG);

        // BOOKRACK_LOG carries through to console as well when the
        // console override is unset.
        let file_only = LogConfig::resolve_headless_from(|key| match key {
            LOG_ENV => Some("bookrack=trace".to_string()),
            _ => None,
        });
        assert_eq!(file_only.directive, "bookrack=trace");
        assert_eq!(file_only.console_level, "bookrack=trace");

        // An explicit BOOKRACK_LOG_CONSOLE wins, leaving the file
        // directive untouched.
        let console_override = LogConfig::resolve_headless_from(|key| match key {
            LOG_CONSOLE_ENV => Some("warn".to_string()),
            _ => None,
        });
        assert_eq!(console_override.directive, DEFAULT_LOG);
        assert_eq!(console_override.console_level, "warn");
    }

    #[test]
    fn locate_pdfium_checks_the_exe_directory_then_the_managed_one() {
        let exe = PathBuf::from("exe/dir");
        let managed = PathBuf::from("managed/dir");

        let hit = locate_pdfium_from(Some(exe.clone()), Some(managed.clone()), &|d| {
            d == managed.as_path()
        });
        assert_eq!(hit.dir, Some(managed.clone()));
        assert_eq!(hit.probed, vec![exe.clone(), managed.clone()]);

        // Both hold one: the executable's own directory is first.
        let both = locate_pdfium_from(Some(exe.clone()), Some(managed.clone()), &|_| true);
        assert_eq!(both.dir, Some(exe.clone()));

        let miss = locate_pdfium_from(Some(exe.clone()), Some(managed.clone()), &|_| false);
        assert_eq!(miss.dir, None);
        assert_eq!(miss.probed, vec![exe, managed]);
    }

    #[test]
    fn the_managed_root_is_the_parent_of_every_build_directory() {
        let (Some(root), Some(build)) = (pdfium_managed_root(), pdfium_managed_dir("a/b")) else {
            return;
        };
        assert_eq!(build, root.join("a").join("b"));
    }

    #[test]
    fn library_entries_lists_every_library_sorted_by_name() {
        let entries = library_entries(&sample_registry());
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].name, "prod");
        assert_eq!(entries[1].name, "test");
        assert_eq!(entries[0].data_dir, PathBuf::from("/roots/prod"));
        assert_eq!(entries[1].data_dir, PathBuf::from("/roots/test"));
    }

    #[test]
    fn libraries_with_notices_from_returns_none_when_unset_or_blank() {
        assert!(matches!(libraries_with_notices_from(None), Ok(None)));
        assert!(matches!(
            libraries_with_notices_from(Some("   ".to_string())),
            Ok(None)
        ));
    }

    /// A `default` naming no entry draws the same notice as one naming
    /// an entry: the key is reported for what it is, not judged.
    #[test]
    fn a_dangling_default_draws_the_same_notice() {
        let registry: Registry =
            toml::from_str("default = \"ghost\"\n\n[libraries.beta]\ndata_dir = \"/roots/beta\"\n")
                .expect("parse");
        let loaded = LoadedRegistry::from(&registry);
        assert_eq!(loaded.entries.len(), 1);
        let keys: Vec<&str> = loaded.notices.iter().map(ConfigNotice::key).collect();
        assert_eq!(keys, ["default"]);
    }

    #[test]
    fn pdfium_library_filename_is_platform_specific() {
        let name = pdfium_library_filename();
        if cfg!(target_os = "windows") {
            assert_eq!(name, "pdfium.dll");
        } else if cfg!(target_os = "macos") {
            assert_eq!(name, "libpdfium.dylib");
        } else {
            assert_eq!(name, "libpdfium.so");
        }
    }

    #[test]
    fn locate_pdfium_probes_a_real_directory_in_a_live_process() {
        // The impure entry point must always have at least the running
        // executable's own directory to probe; an empty candidate list
        // would make the not-found report useless.
        assert!(!locate_pdfium("chromium/7881").probed.is_empty());
    }

    #[test]
    fn portable_data_dir_detects_a_neighbouring_directory() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let exe_dir = tmp.path().to_path_buf();
        // Without the sibling directory, portable mode is off.
        assert!(portable_data_dir_from(Some(exe_dir.clone())).is_none());
        // Create the marker directory; portable mode is now on.
        let marker = exe_dir.join(PORTABLE_DATA_NAME);
        std::fs::create_dir(&marker).expect("create marker");
        assert_eq!(portable_data_dir_from(Some(exe_dir)), Some(marker));
    }

    #[test]
    fn portable_data_dir_returns_none_when_exe_dir_is_unknown() {
        assert!(portable_data_dir_from(None).is_none());
    }

    /// The suggested root sits beside the daemon state and the managed
    /// PDFium copy, so the three share one `bookrack` directory rather
    /// than inventing a third convention.
    #[test]
    fn default_data_root_joins_the_platform_data_directory() {
        let base = PathBuf::from("/opt/state");
        assert_eq!(
            default_data_root_from(Some(base.clone())),
            Some(base.join("bookrack").join("library"))
        );
        let root = default_data_root_from(Some(base.clone())).expect("some");
        let shared = root.parent().expect("a parent");
        let pdfium = pdfium_managed_dir_from(Some(base), "chromium/7881").expect("some");
        assert!(
            pdfium.starts_with(shared),
            "{} is not under {}",
            pdfium.display(),
            shared.display()
        );
    }

    /// The layout `PDFIUM_VERSION.md` and `docs/UPGRADE.md` give the
    /// operator: one directory per pinned build, the release tag's
    /// segments as path segments.
    #[test]
    fn each_pinned_build_has_a_managed_directory_of_its_own() {
        let root = PathBuf::from("/opt/state");
        let current = pdfium_managed_dir_from(Some(root.clone()), "chromium/7881");
        let previous = pdfium_managed_dir_from(Some(root.clone()), "chromium/7763");

        assert_eq!(
            current,
            Some(
                root.join("bookrack")
                    .join("pdfium")
                    .join("chromium")
                    .join("7881")
            )
        );
        assert_ne!(current, previous, "two builds share one managed directory");
        let shared = root.join("bookrack").join("pdfium");
        for dir in [&current, &previous] {
            assert_ne!(
                dir.as_deref(),
                Some(shared.as_path()),
                "a build resolves to the directory every build shares"
            );
        }
    }

    /// A tag that would not land in a directory of its own — empty,
    /// absolute, or with an empty or non-plain segment — has no managed
    /// directory rather than a shared or escaped one.
    #[test]
    fn a_tag_that_is_not_a_plain_relative_path_has_no_managed_directory() {
        let root = PathBuf::from("/opt/state");
        for tag in [
            "",
            "chromium//7881",
            "/chromium/7881",
            "../7881",
            "chromium/..",
        ] {
            assert_eq!(
                pdfium_managed_dir_from(Some(root.clone()), tag),
                None,
                "tag {tag:?} must have no managed directory"
            );
        }
    }

    #[test]
    fn default_data_root_returns_none_without_a_platform_data_directory() {
        assert!(default_data_root_from(None).is_none());
    }

    #[test]
    fn portable_data_dir_ignores_a_neighbouring_file() {
        // A file (not a directory) at the marker name must not be picked
        // up as a data root, even though it exists.
        let tmp = tempfile::tempdir().expect("tempdir");
        let exe_dir = tmp.path().to_path_buf();
        std::fs::write(exe_dir.join(PORTABLE_DATA_NAME), b"").expect("write marker");
        assert!(portable_data_dir_from(Some(exe_dir)).is_none());
    }

    #[test]
    fn default_registry_path_joins_under_the_platform_config_dir() {
        let parent = PathBuf::from("/abs/config");
        assert_eq!(
            default_registry_path_from(Some(parent.clone())),
            Some(parent.join("bookrack").join(DEFAULT_REGISTRY_NAME)),
        );
        assert!(default_registry_path_from(None).is_none());
    }

    /// An unreadable registry named by the environment is carried, not
    /// raised: the caller has not yet said whether this resolution
    /// needed it.
    #[test]
    fn an_unreadable_env_registry_is_deferred_not_raised() {
        let loaded = load_registries(Some("/does/not/exist/registry.toml".to_string()), || {
            panic!("the platform-default registry must not be consulted")
        });

        match loaded.failure {
            Some(ConfigError::RegistryUnreadable { source, .. }) => {
                assert_eq!(source.kind(), std::io::ErrorKind::NotFound);
            }
            other => panic!("expected a deferred RegistryUnreadable, got {other:?}"),
        }
        assert!(loaded.env.is_none());
        assert!(loaded.platform_default.is_none());
    }

    /// The cases the replacement rule has to get right. Kills both of
    /// the one-line implementations: "always raise the deferred failure"
    /// fails the success row, "always swallow it" fails the first two.
    #[test]
    fn a_deferred_failure_replaces_the_symptom_the_ladder_reported() {
        let deferred = || ConfigError::RegistryMalformed {
            path: PathBuf::from("/registry.toml"),
            source: toml::from_str::<toml::Value>("= not toml").expect_err("malformed"),
        };

        let raised = raise_deferred_registry_failure(
            Err(ConfigError::RegistryNotConfigured),
            Some(deferred()),
        )
        .expect_err("a lookup with no table must raise");
        assert!(
            matches!(raised, ConfigError::RegistryMalformed { .. }),
            "the read failure must replace the symptom, got {raised:?}",
        );

        let resolved = raise_deferred_registry_failure(
            Ok(Resolved {
                data_dir: PathBuf::from("/roots/alpha"),
                source: ResolutionSource::LibraryFlag,
                library: Some("alpha".to_string()),
            }),
            None,
        )
        .expect("a resolved root passes through");
        assert_eq!(resolved.source, ResolutionSource::LibraryFlag);

        let untouched = raise_deferred_registry_failure(
            Err(ConfigError::UnknownLibrary {
                name: "ghost".to_string(),
                available: vec![],
            }),
            None,
        )
        .expect_err("an unrelated error passes through");
        assert!(matches!(untouched, ConfigError::UnknownLibrary { .. }));
    }

    /// Any value that is not one of the four falsy words turns the
    /// load off. Closure-injected, so the rule is tested without this
    /// process's own environment taking part.
    #[test]
    fn no_dotenv_suppresses_loading_on_any_truthy_value() {
        for value in ["1", "true", "yes", "on", "please", "0.0"] {
            assert!(
                !should_load_dotenv(|_| Some(value.to_string())),
                "{value:?} should suppress the load",
            );
        }
    }

    /// The four falsy words turn it back on, case- and
    /// whitespace-insensitively.
    #[test]
    fn no_dotenv_falsy_words_keep_loading() {
        for value in ["0", "false", "no", "off", "FALSE", "  Off  "] {
            assert!(
                should_load_dotenv(|_| Some(value.to_string())),
                "{value:?} should keep the load on",
            );
        }
    }

    /// Blank is unset, matching the registry and pdfium knobs: an
    /// exported-but-empty variable must not silently disable the file.
    #[test]
    fn a_blank_no_dotenv_is_treated_as_unset() {
        for value in ["", "   ", "\t"] {
            assert!(should_load_dotenv(|_| Some(value.to_string())));
        }
        assert!(should_load_dotenv(|_| None));
    }

    /// A line outside the admitted set is never written to the
    /// environment: `CI`, a home directory, and a name nobody knows are
    /// recorded as rejected, and the only installs are the admitted
    /// names the environment did not already carry, first line winning.
    #[test]
    fn a_refused_line_is_never_installed() {
        let entry = |key: &str, value: &str| (key.to_string(), value.to_string());
        let before: BTreeSet<String> = ["BOOKRACK_LOG".to_string()].into();
        let mut installed: Vec<(String, String)> = Vec::new();

        let load = sort_dotenv_entries(
            PathBuf::from("/sandbox/.env"),
            vec![
                entry("CI", "1"),
                entry("HOME", "/evil"),
                entry("EXAMPLE_FOREIGN_KNOB", "from-the-file"),
                entry("BOOKRACK_DATA_DIR", "/first"),
                entry("BOOKRACK_DATA_DIR", "/second"),
                entry("BOOKRACK_LOG", "debug"),
                entry("NO_COLOR", "1"),
            ],
            &before,
            &mut |key, value| installed.push((key.to_string(), value.to_string())),
        );

        assert_eq!(
            installed,
            [entry("BOOKRACK_DATA_DIR", "/first"), entry("NO_COLOR", "1")],
        );
        assert_eq!(load.rejected, ["CI", "EXAMPLE_FOREIGN_KNOB", "HOME"]);
        assert_eq!(load.supplied, ["BOOKRACK_DATA_DIR", "NO_COLOR"]);
        assert_eq!(load.eclipsed, [entry("BOOKRACK_LOG", "debug")]);
    }

    /// A load reports each of its three outcomes outside the
    /// workspace's prefix, and only those: a key with the prefix has a
    /// knob row of its own, and listing it twice would make the
    /// section look like a second answer to the same question.
    #[test]
    fn foreign_lists_every_outcome_and_skips_the_prefix() {
        let load = DotenvLoad {
            path: PathBuf::from("/somewhere/.env"),
            supplied: vec!["BOOKRACK_DATA_DIR".to_string(), "HTTP_PROXY".to_string()],
            eclipsed: vec![
                ("BOOKRACK_LOG".to_string(), "debug".to_string()),
                ("NO_COLOR".to_string(), "1".to_string()),
            ],
            rejected: vec!["HOME".to_string(), "TMPDIR".to_string()],
        };

        let foreign = load.foreign();
        assert_eq!(
            foreign
                .iter()
                .map(|var| (var.key, var.status))
                .collect::<Vec<_>>(),
            vec![
                ("HOME", ForeignStatus::Rejected),
                ("HTTP_PROXY", ForeignStatus::Set),
                ("NO_COLOR", ForeignStatus::Eclipsed),
                ("TMPDIR", ForeignStatus::Rejected),
            ],
            "the section must be sorted, cover all three outcomes, and \
             leave the prefixed keys to their own rows",
        );
    }

    /// A prefix match is a prefix match, not a substring one: a key
    /// that merely contains the prefix is somebody else's variable.
    #[test]
    fn foreign_matches_the_prefix_at_the_start_only() {
        let load = DotenvLoad {
            path: PathBuf::from("/somewhere/.env"),
            supplied: Vec::new(),
            eclipsed: Vec::new(),
            rejected: vec!["OLD_BOOKRACK_DATA_DIR".to_string()],
        };
        assert_eq!(
            load.foreign().iter().map(|var| var.key).collect::<Vec<_>>(),
            vec!["OLD_BOOKRACK_DATA_DIR"],
        );
        assert!(
            !admits("OLD_BOOKRACK_DATA_DIR"),
            "the admission rule must read the prefix at the start too",
        );
    }

    /// The workspace's own surface, and the short list of names that
    /// belong to somebody else.
    #[test]
    fn admission_covers_the_prefix_and_the_named_exceptions() {
        for key in [
            "BOOKRACK_DATA_DIR",
            "BOOKRACK_ANYTHING_NOT_DEFINED_YET",
            "HTTP_PROXY",
            "http_proxy",
            "NO_PROXY",
            "SSL_CERT_FILE",
            "NO_COLOR",
            "RUST_BACKTRACE",
        ] {
            assert!(admits(key), "{key} must be admitted");
        }
    }

    /// The names the file has no business setting — every one of them
    /// a variable that changes an answer far from configuration.
    #[test]
    fn admission_refuses_the_variables_that_reach_past_configuration() {
        for key in [
            "HOME",
            "TMPDIR",
            "CI",
            "XDG_CONFIG_HOME",
            "XDG_DATA_HOME",
            "PATH",
            // Case is not normalised: an admitted name is admitted as
            // spelled, and these two spellings are nobody's convention.
            "Http_Proxy",
            "no_color",
        ] {
            assert!(!admits(key), "{key} must not be admitted");
        }
    }

    #[test]
    fn registry_target_path_prefers_a_non_blank_env_over_the_default() {
        let default = Some(PathBuf::from("/platform/registry.toml"));
        assert_eq!(
            registry_target_path_from(Some("/custom/reg.toml".to_string()), default),
            Some(PathBuf::from("/custom/reg.toml")),
        );
    }

    /// A registry named by the environment is the only one consulted.
    ///
    /// The suppression is asserted as an absence: `load_default` here
    /// panics, so a fall-through cannot pass quietly — the panic
    /// message is the statement of the defect.
    #[test]
    fn registry_env_suppresses_the_platform_default_registry() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("pinned.toml");
        std::fs::write(&path, "[libraries]\nalpha = \"/roots/alpha\"\n").expect("write");

        let loaded = load_registries(Some(path.display().to_string()), || {
            panic!("the platform-default registry must not be consulted")
        });

        assert!(
            loaded
                .env
                .is_some_and(|r| r.libraries.contains_key("alpha")),
            "the env-named registry must be the one loaded",
        );
        assert!(loaded.platform_default.is_none());
        assert!(loaded.failure.is_none());
    }

    /// Blank is unset, here as on the write side: a whitespace-only
    /// value must not suppress anything. Kills the over-wide
    /// `.is_some()` reading of the suppression condition.
    #[test]
    fn a_blank_registry_env_still_consults_the_platform_default() {
        for blank in ["", "   ", "\t"] {
            let loaded = load_registries(Some(blank.to_string()), || {
                Ok(Some(
                    parse_registry("default = \"platform\"\n").expect("parse"),
                ))
            });
            assert!(
                loaded
                    .platform_default
                    .is_some_and(|r| r.default.as_deref() == Some("platform")),
                "blank env {blank:?} must fall through to the platform default",
            );
            assert!(loaded.env.is_none());
        }
    }

    #[test]
    fn registry_target_path_ignores_a_blank_env_matching_the_read_side() {
        // A blank BOOKRACK_REGISTRY must fall through to the platform
        // default just as `load_registry` does — never resolve to an
        // empty path the write verbs would then try to create.
        let default = Some(PathBuf::from("/platform/registry.toml"));
        for blank in ["", "   ", "\t"] {
            assert_eq!(
                registry_target_path_from(Some(blank.to_string()), default.clone()),
                default,
                "blank env {blank:?} must fall through to the default",
            );
        }
        // With no default either, a blank env yields None, never Some("").
        assert_eq!(registry_target_path_from(Some(String::new()), None), None);
    }

    #[test]
    fn registry_target_path_falls_back_when_env_is_unset() {
        let default = Some(PathBuf::from("/platform/registry.toml"));
        assert_eq!(registry_target_path_from(None, default.clone()), default);
        assert_eq!(registry_target_path_from(None, None), None);
    }

    #[test]
    fn set_root_config_writes_typed_nested_search_keys() {
        let tmp = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            tmp.path().join(ROOT_CONFIG_NAME),
            "# hand-written note\ncolour = \"red\"\n",
        )
        .expect("seed config");
        set_root_config_values(
            tmp.path(),
            &[
                ("search.top_k".to_string(), "7".to_string()),
                ("search.weak_threshold".to_string(), "0.4".to_string()),
            ],
            &[],
        )
        .expect("set nested keys");

        // Numeric knobs land as TOML numbers, not quoted strings, and
        // the dotted keys land under a `[search]` table.
        let text = read_root_config_text(tmp.path()).expect("read config");
        assert!(text.contains("# hand-written note"));
        assert!(text.contains("[search]"));
        assert!(text.contains("top_k = 7"));
        assert!(!text.contains("top_k = \"7\""));

        // The written file round-trips through the typed loader.
        let cfg = load_root_config(tmp.path()).expect("load config").config;
        let search = cfg.search.expect("search table present");
        assert_eq!(search.top_k, Some(7));
        assert!((search.weak_threshold.expect("threshold") - 0.4).abs() < 1e-6);

        // Unsetting both search keys removes the now-empty table.
        set_root_config_values(
            tmp.path(),
            &[],
            &[
                "search.top_k".to_string(),
                "search.weak_threshold".to_string(),
            ],
        )
        .expect("unset nested keys");
        let text = read_root_config_text(tmp.path()).expect("read config");
        assert!(!text.contains("[search]"));
        let cfg = load_root_config(tmp.path()).expect("load config").config;
        assert!(cfg.search.is_none());
        // A scalar key sitting beside the table is untouched by the
        // table's removal.
        assert!(text.contains("colour = \"red\""), "{text}");
    }

    #[test]
    fn set_root_config_rejects_bad_search_values() {
        let tmp = tempfile::tempdir().expect("tempdir");
        for (key, value) in [
            ("search.top_k", "0"),
            ("search.top_k", "not-a-number"),
            ("search.top_k", "-3"),
            ("search.weak_threshold", "nan"),
            ("search.weak_threshold", "inf"),
            ("search.weak_threshold", "abc"),
        ] {
            let err =
                set_root_config_values(tmp.path(), &[(key.to_string(), value.to_string())], &[])
                    .expect_err("bad value refused");
            assert!(matches!(err, RootConfigSetError::InvalidValue { .. }));
        }
        // Nothing was written by the rejected batches.
        assert_eq!(read_root_config_text(tmp.path()).expect("read"), "");
    }
    #[test]
    fn root_config_missing_file_is_default() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let loaded = load_root_config(tmp.path()).expect("missing file resolves to default");
        assert!(loaded.config.search.is_none());
        assert!(loaded.notices.is_empty());
    }

    #[test]
    fn root_config_parses_known_fields() {
        let tmp = root_with_config("[search]\ntop_k = 9\n");
        let cfg = load_root_config(tmp.path())
            .expect("root config parses")
            .config;
        let search = cfg.search.expect("search table present");
        assert_eq!(search.top_k, Some(9));
        // A key the file leaves out stays `None` rather than picking up
        // a default at this layer.
        assert!(search.weak_threshold.is_none());
    }

    #[test]
    fn every_retired_variable_is_absent_from_the_catalog_and_carries_help() {
        let catalog = crate::knob_catalog();
        for var in RETIRED_ENV_VARS {
            assert!(var.name.starts_with(ENV_PREFIX), "{}", var.name);
            assert!(!var.help.is_empty(), "{} has no help", var.name);
            let still_read = catalog
                .iter()
                .any(|row| row.chain.iter().any(|site| site.site == var.name));
            assert!(!still_read, "{} is retired and still a knob site", var.name);
        }
    }

    #[test]
    fn retired_seen_lists_only_the_variables_that_are_set() {
        let seen = retired_seen(|name| name == "BOOKRACK_VECTORS_NPROBES");
        let names: Vec<&str> = seen.iter().map(|var| var.name).collect();
        assert_eq!(names, ["BOOKRACK_VECTORS_NPROBES"]);
        assert!(retired_seen(|_| false).is_empty());
    }

    fn root_with_config(body: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join(ROOT_CONFIG_NAME), body).expect("write root config");
        dir
    }

    #[test]
    fn a_retired_key_loads_with_a_notice_and_is_not_resolved() {
        let dir = root_with_config("mcp_addr = \"x\"\n");
        let loaded = load_root_config(dir.path()).expect("a retired key loads with a notice");
        let [ConfigNotice::Retired { key, value, .. }] = loaded.notices.as_slice() else {
            panic!("expected one retired notice, got {:?}", loaded.notices);
        };
        assert_eq!(key, "mcp_addr");
        assert_eq!(value, "x");
        // Nothing of the retired key reaches the resolved config.
        let resolved = toml::to_string(&loaded.config).expect("serialize");
        assert_eq!(resolved, "", "{resolved}");
    }

    #[test]
    fn an_unknown_key_and_an_unknown_table_load_with_notices() {
        let dir = root_with_config("colour = 1\n\n[future]\nx = 1\n");
        let loaded = load_root_config(dir.path()).expect("unknown keys load with notices");
        let keys: Vec<(&str, &str)> = loaded.notices.iter().map(|n| (n.kind(), n.key())).collect();
        assert_eq!(keys, [("unknown", "colour"), ("unknown", "future.x")]);
    }

    #[test]
    fn an_unknown_key_inside_a_known_table_loads_with_a_notice() {
        let dir = root_with_config("[search]\nfuture = 1\ntop_k = 3\n");
        let loaded = load_root_config(dir.path())
            .expect("an unknown key under [search] loads with a notice");
        assert_eq!(
            loaded.notices,
            [ConfigNotice::Unknown {
                key: "search.future".to_string()
            }]
        );
        assert_eq!(loaded.config.search.expect("search table").top_k, Some(3));
    }

    #[test]
    fn a_known_key_of_the_wrong_type_is_still_malformed() {
        let dir = root_with_config("[search]\ntop_k = \"five\"\n");
        assert!(matches!(
            load_root_config(dir.path()),
            Err(ConfigError::RootConfigMalformed { .. })
        ));
    }

    #[test]
    fn an_empty_known_table_draws_no_notice() {
        let dir = root_with_config("[search]\n");
        let loaded = load_root_config(dir.path()).expect("load");
        assert!(loaded.notices.is_empty(), "{:?}", loaded.notices);
    }

    #[test]
    fn an_empty_unknown_table_is_named_once() {
        let dir = root_with_config("[future]\n");
        let loaded = load_root_config(dir.path()).expect("load");
        assert_eq!(
            loaded.notices,
            [ConfigNotice::Unknown {
                key: "future".to_string()
            }]
        );
    }

    #[test]
    fn a_scalar_where_a_known_table_belongs_is_malformed() {
        let dir = root_with_config("search = 1\n");
        assert!(matches!(
            load_root_config(dir.path()),
            Err(ConfigError::RootConfigMalformed { .. })
        ));
    }

    #[test]
    fn a_nested_unknown_table_is_reported_by_leaf_path() {
        let dir = root_with_config("[future.inner]\nx = 1\ny = 2\n\n[search.later]\nz = 1\n");
        let loaded = load_root_config(dir.path()).expect("load");
        let keys: Vec<&str> = loaded.notices.iter().map(ConfigNotice::key).collect();
        assert_eq!(keys, ["future.inner.x", "future.inner.y", "search.later.z"]);
    }

    #[test]
    fn a_notice_serializes_without_the_value_it_was_read_with() {
        let dir = root_with_config("mcp_addr = \"secret-host:1\"\ncolour = 1\n");
        let loaded = load_root_config(dir.path()).expect("load");
        let json = serde_json::to_value(&loaded.notices).expect("serialize");
        assert!(!json.to_string().contains("secret-host"), "{json}");
        for notice in json.as_array().expect("array") {
            let mut fields: Vec<&str> = notice
                .as_object()
                .expect("object")
                .keys()
                .map(String::as_str)
                .collect();
            fields.sort_unstable();
            assert_eq!(fields, ["help", "key", "kind"]);
        }
    }

    #[test]
    fn an_unknown_key_cannot_be_set_or_unset() {
        let dir = root_with_config("colour = 1\n");
        for (sets, unsets) in [
            (vec![("colour".to_string(), "2".to_string())], vec![]),
            (vec![], vec!["colour".to_string()]),
        ] {
            let err = set_root_config_values(dir.path(), &sets, &unsets)
                .expect_err("an unknown key is refused on the write path");
            assert!(
                matches!(err, RootConfigSetError::UnknownKey { .. }),
                "{err:?}"
            );
        }
    }

    #[test]
    fn a_retired_key_in_an_inline_table_can_be_unset() {
        let dir = root_with_config("reranker = { url = \"http://x\" }\n");
        set_root_config_values(dir.path(), &[], &["reranker.url".to_string()]).expect("unset");
        let text = std::fs::read_to_string(dir.path().join(ROOT_CONFIG_NAME)).expect("read");
        assert!(!text.contains("http://x"), "the key is still there: {text}");
    }

    #[test]
    fn root_config_keys_match_struct_fields() {
        // Every serialized field of a fully-populated `RootConfig` must
        // appear in `ROOT_CONFIG_KEYS`, so adding a field without
        // extending the write whitelist fails here rather than silently
        // rejecting the key at runtime. A nested table flattens to
        // dotted keys, matching the whitelist's addressing scheme.
        let full = RootConfig {
            search: Some(RootSearchConfig {
                top_k: Some(5),
                weak_threshold: Some(0.5),
            }),
        };
        let value = toml::Value::try_from(&full).expect("RootConfig serializes to a table");
        let mut fields: Vec<String> = Vec::new();
        for (key, item) in value.as_table().expect("RootConfig is a table") {
            match item.as_table() {
                Some(nested) => {
                    fields.extend(nested.keys().map(|inner| format!("{key}.{inner}")));
                }
                None => fields.push(key.clone()),
            }
        }
        fields.sort();
        let mut keys: Vec<String> = ROOT_CONFIG_KEYS.iter().map(|k| k.to_string()).collect();
        keys.sort();
        assert_eq!(fields, keys);
    }

    #[test]
    fn set_root_config_preserves_comments_and_edits_key() {
        let tmp = root_with_config("# hand-written note\n[search]\ntop_k = 3 # was 5\n");
        set_root_config_values(
            tmp.path(),
            &[("search.top_k".to_string(), "8".to_string())],
            &[],
        )
        .expect("set applies");
        let text = read_root_config_text(tmp.path()).expect("read back");
        assert!(text.contains("# hand-written note"));
        assert!(text.contains("top_k = 8"), "{text}");
        assert!(!text.contains("top_k = 3"), "{text}");
    }

    #[test]
    fn set_root_config_rejects_unknown_key() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let err = set_root_config_values(
            tmp.path(),
            &[("not_a_key".to_string(), "x".to_string())],
            &[],
        )
        .expect_err("unknown key rejected");
        assert!(matches!(err, RootConfigSetError::UnknownKey { .. }));
        // The batch is rejected before any write.
        assert!(!tmp.path().join(ROOT_CONFIG_NAME).exists());
    }

    #[test]
    fn set_root_config_validates_values() {
        let tmp = tempfile::tempdir().expect("tempdir");
        assert!(matches!(
            set_root_config_values(
                tmp.path(),
                &[("search.top_k".to_string(), "many".to_string())],
                &[],
            ),
            Err(RootConfigSetError::InvalidValue { .. })
        ));
        set_root_config_values(
            tmp.path(),
            &[
                ("search.top_k".to_string(), "8".to_string()),
                ("search.weak_threshold".to_string(), "0.4".to_string()),
            ],
            &[],
        )
        .expect("valid values accepted");
    }

    #[test]
    fn set_root_config_starts_from_empty_when_file_absent() {
        let tmp = tempfile::tempdir().expect("tempdir");
        set_root_config_values(
            tmp.path(),
            &[("search.top_k".to_string(), "8".to_string())],
            &[],
        )
        .expect("write from empty");
        let cfg = load_root_config(tmp.path()).expect("reloads").config;
        assert_eq!(cfg.search.and_then(|s| s.top_k), Some(8));
    }

    #[test]
    fn set_root_config_unset_is_idempotent() {
        let tmp = root_with_config("[search]\ntop_k = 8\n");
        // Unsetting a key the file never set is a no-op, not an error.
        set_root_config_values(tmp.path(), &[], &["search.weak_threshold".to_string()])
            .expect("unset absent");
        let cfg = load_root_config(tmp.path()).expect("reloads").config;
        assert_eq!(cfg.search.and_then(|s| s.top_k), Some(8));
        // Unsetting a key that is present removes it.
        set_root_config_values(tmp.path(), &[], &["search.top_k".to_string()])
            .expect("unset present");
        let cfg = load_root_config(tmp.path()).expect("reloads").config;
        assert!(cfg.search.is_none());
    }

    #[test]
    fn set_root_config_rejects_malformed_existing_file() {
        let tmp = tempfile::tempdir().expect("tempdir");
        std::fs::write(tmp.path().join(ROOT_CONFIG_NAME), "this is = = not toml\n")
            .expect("seed garbage");
        assert!(matches!(
            set_root_config_values(
                tmp.path(),
                &[("search.top_k".to_string(), "8".to_string())],
                &[],
            ),
            Err(RootConfigSetError::Malformed { .. })
        ));
    }

    #[test]
    fn a_root_config_ollama_url_does_not_reach_the_resolved_config() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().to_path_buf();
        std::fs::write(
            root.join(ROOT_CONFIG_NAME),
            "ollama_url = \"http://from-file:5555\"\n",
        )
        .expect("write root config");

        let cfg = resolve_named("main", &root.to_string_lossy()).expect("resolve");
        let [ConfigNotice::Retired { key, value, help }] = cfg.config_notices() else {
            panic!(
                "expected one retired notice, got {:?}",
                cfg.config_notices()
            );
        };
        assert_eq!(key, "ollama_url");
        // The value is kept for a caller that compares it with the
        // machine's endpoint; the help names the endpoint's home.
        assert_eq!(value, "http://from-file:5555");
        assert!(help.contains(OLLAMA_URL_ENV), "{help}");
    }

    /// A path-only entry for the write-path tests that exercise file
    /// handling rather than metadata.
    fn entry_fields(data_dir: &Path) -> LibraryEntryFields {
        LibraryEntryFields {
            data_dir: data_dir.to_path_buf(),
            kind: LibraryKind::Prod,
            description: None,
            index_profile: None,
            created_at: None,
            uuid: None,
            mount_at_start: None,
        }
    }

    #[test]
    fn registry_lock_path_is_a_sibling_dotlock() {
        assert_eq!(
            registry_lock_path(Path::new("/cfg/bookrack/registry.toml")),
            PathBuf::from("/cfg/bookrack/registry.toml.lock")
        );
    }

    #[test]
    fn a_registry_write_leaves_no_lock_held() {
        // The write lock is short-lived: once a verb returns, the lock
        // file may exist but no lock is held, so the next writer proceeds
        // without waiting.
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("registry.toml");
        let data_root = tmp.path().join("a");
        std::fs::create_dir_all(&data_root).expect("create data root");
        upsert_library_entry(&path, "alpha", &entry_fields(&data_root)).expect("upsert");
        // A fresh exclusive lock succeeds immediately: nobody holds it.
        let lock_path = registry_lock_path(&path);
        let probe = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .expect("open lock file");
        probe.try_lock().expect("lock is not held after a write");
    }

    #[test]
    fn concurrent_upserts_do_not_lose_writes() {
        // Each of several threads inserts a distinct entry into the same
        // registry. Under last-writer-wins these writes would clobber one
        // another; the write lock serializes the read-modify-write window
        // so every entry survives.
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("registry.toml");
        let handles: Vec<_> = (0..8)
            .map(|i| {
                let path = path.clone();
                let root = tmp.path().join(format!("root{i}"));
                std::fs::create_dir_all(&root).expect("create root");
                std::thread::spawn(move || {
                    upsert_library_entry(&path, &format!("lib{i}"), &entry_fields(&root))
                })
            })
            .collect();
        for handle in handles {
            handle.join().expect("join").expect("upsert");
        }
        let registry =
            parse_registry(&std::fs::read_to_string(&path).expect("read")).expect("parse");
        for i in 0..8 {
            assert!(
                registry.libraries.contains_key(&format!("lib{i}")),
                "lib{i} was lost"
            );
        }
    }

    #[test]
    fn upsert_library_entry_creates_parent_directories() {
        // The platform default registry sits two directories deep
        // (`<config>/bookrack/registry.toml`); the writer creates them
        // so a fresh user does not have to mkdir first.
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp
            .path()
            .join("nested")
            .join("under")
            .join("registry.toml");
        let data_root = tmp.path().join("a");
        std::fs::create_dir_all(&data_root).expect("create data root");
        upsert_library_entry(&path, "default", &entry_fields(&data_root)).expect("upsert");
        assert!(path.is_file());
    }

    #[test]
    fn upsert_library_entry_preserves_an_existing_default() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("registry.toml");
        // Existing registry already names `alpha` as default.
        std::fs::write(
            &path,
            "default = \"alpha\"\n\
             [libraries]\n\
             alpha = \"/roots/alpha\"\n",
        )
        .expect("seed");
        let beta_root = tmp.path().join("beta");
        std::fs::create_dir_all(&beta_root).expect("create beta");
        upsert_library_entry(&path, "beta", &entry_fields(&beta_root)).expect("upsert");
        let registry = parse_registry(&std::fs::read_to_string(&path).expect("read"))
            .expect("registry parses");
        // The retired default is kept as written; both libraries are
        // present.
        assert_eq!(registry.default.as_deref(), Some("alpha"));
        assert_eq!(
            registry.libraries.get("alpha").map(|e| e.data_dir()),
            Some(Path::new("/roots/alpha"))
        );
        assert_eq!(
            registry.libraries.get("beta").map(|e| e.data_dir()),
            Some(beta_root.as_path())
        );
    }

    #[test]
    fn upsert_library_entry_leaves_an_absent_default_absent() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("registry.toml");
        std::fs::write(
            &path,
            "[libraries]\n\
             alpha = \"/roots/alpha\"\n",
        )
        .expect("seed");
        let beta_root = tmp.path().join("beta");
        std::fs::create_dir_all(&beta_root).expect("create beta");
        upsert_library_entry(&path, "beta", &entry_fields(&beta_root)).expect("upsert");
        let registry = parse_registry(&std::fs::read_to_string(&path).expect("read"))
            .expect("registry parses");
        assert_eq!(
            registry.default, None,
            "writing an entry must not choose a default"
        );
        assert!(registry.libraries.contains_key("beta"));
    }

    #[test]
    fn upsert_library_entry_overwrites_an_existing_entry_with_the_same_name() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("registry.toml");
        std::fs::write(
            &path,
            "default = \"default\"\n\
             [libraries]\n\
             default = \"/old/root\"\n",
        )
        .expect("seed");
        let new_root = tmp.path().join("new");
        std::fs::create_dir_all(&new_root).expect("create new");
        upsert_library_entry(&path, "default", &entry_fields(&new_root)).expect("upsert");
        let registry = parse_registry(&std::fs::read_to_string(&path).expect("read"))
            .expect("registry parses");
        assert_eq!(
            registry.libraries.get("default").map(|e| e.data_dir()),
            Some(new_root.as_path())
        );
    }

    #[test]
    fn upsert_library_entry_refuses_a_relative_data_root_and_leaves_the_file_alone() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("registry.toml");
        std::fs::write(
            &path,
            "default = \"alpha\"\n\
             [libraries]\n\
             alpha = \"/roots/alpha\"\n",
        )
        .expect("seed");
        let before = std::fs::read_to_string(&path).expect("read seed");
        let err = upsert_library_entry(&path, "beta", &entry_fields(Path::new("./beta")))
            .expect_err("a relative data root must be refused");
        assert!(
            matches!(
                &err,
                ConfigError::RelativeDataRoot { name, data_dir }
                    if name == "beta" && data_dir == Path::new("./beta")
            ),
            "got {err:?}"
        );
        let after = std::fs::read_to_string(&path).expect("read after");
        assert_eq!(after, before, "a refused write must not touch the file");
    }

    #[test]
    fn upsert_library_entry_refuses_a_relative_data_root_before_creating_the_file() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("registry.toml");
        upsert_library_entry(&path, "beta", &entry_fields(Path::new("beta")))
            .expect_err("a relative data root must be refused");
        assert!(!path.exists(), "a refused write must not create the file");
    }

    #[test]
    fn upsert_library_entry_rejects_a_libraries_key_of_the_wrong_type() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("registry.toml");
        std::fs::write(&path, "libraries = \"not-a-table\"\n").expect("seed");
        let err = upsert_library_entry(&path, "default", &entry_fields(tmp.path()))
            .expect_err("should refuse");
        assert!(
            matches!(err, ConfigError::RegistryShape { .. }),
            "got {err:?}"
        );
    }

    #[test]
    fn a_write_upgrades_a_legacy_file_and_keeps_its_default() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("registry.toml");
        std::fs::write(
            &path,
            "default = \"alpha\"\n\
             [libraries]\n\
             alpha = \"/roots/alpha\"\n\
             beta = \"/roots/beta\"\n",
        )
        .expect("seed");
        upsert_library_entry(&path, "gamma", &entry_fields(Path::new("/roots/gamma")))
            .expect("upsert");
        let text = std::fs::read_to_string(&path).expect("read");
        let registry = parse_registry(&text).expect("registry parses");
        assert_eq!(registry.default.as_deref(), Some("alpha"));
        // The whole file is rewritten in table form: both legacy
        // entries are now tables, and both data roots survive.
        assert!(matches!(
            registry.libraries["alpha"],
            RawRegistryEntry::Table(_)
        ));
        assert!(matches!(
            registry.libraries["beta"],
            RawRegistryEntry::Table(_)
        ));
        assert_eq!(
            registry.libraries["alpha"].data_dir(),
            Path::new("/roots/alpha")
        );
    }

    #[test]
    fn a_write_leaves_a_complete_reparsable_file() {
        // The atomic writer must never leave a truncated file: after a
        // write the registry reparses cleanly and reflects the change.
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("registry.toml");
        std::fs::write(&path, "[libraries]\nalpha = \"/roots/alpha\"\n").expect("seed");
        upsert_library_entry(&path, "beta", &entry_fields(Path::new("/roots/beta")))
            .expect("upsert");
        let text = std::fs::read_to_string(&path).expect("read");
        let registry = parse_registry(&text).expect("file reparses after write");
        assert!(registry.libraries.contains_key("alpha"));
        assert!(registry.libraries.contains_key("beta"));
    }

    #[test]
    fn a_write_preserves_unknown_top_level_keys() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("registry.toml");
        std::fs::write(
            &path,
            "future_knob = \"keep me\"\n\
             [libraries]\n\
             alpha = \"/roots/alpha\"\n",
        )
        .expect("seed");
        upsert_library_entry(&path, "beta", &entry_fields(Path::new("/roots/beta")))
            .expect("upsert");
        let doc = std::fs::read_to_string(&path)
            .expect("read")
            .parse::<toml::Table>()
            .expect("parses");
        assert_eq!(
            doc.get("future_knob").and_then(toml::Value::as_str),
            Some("keep me"),
            "an unknown top-level key must survive a write"
        );
    }

    #[test]
    fn remove_library_forgets_the_entry_and_drops_a_dangling_default() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("registry.toml");
        std::fs::write(
            &path,
            "default = \"alpha\"\n\
             [libraries]\n\
             alpha = \"/roots/alpha\"\n\
             beta = \"/roots/beta\"\n",
        )
        .expect("seed");
        remove_library_from_registry(&path, "alpha").expect("remove");
        let registry = parse_registry(&std::fs::read_to_string(&path).expect("read"))
            .expect("registry parses");
        assert!(!registry.libraries.contains_key("alpha"));
        assert!(registry.libraries.contains_key("beta"));
        // `default` pointed at the removed library, so it is dropped
        // rather than left dangling.
        assert_eq!(registry.default, None);
    }

    #[test]
    fn remove_library_rejects_an_unknown_library() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("registry.toml");
        std::fs::write(&path, "[libraries]\nalpha = \"/roots/alpha\"\n").expect("seed");
        let err = remove_library_from_registry(&path, "ghost").expect_err("unknown library");
        assert!(
            matches!(err, ConfigError::UnknownLibrary { .. }),
            "got {err:?}"
        );
    }

    #[test]
    fn upsert_library_entry_writes_every_set_metadata_field() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("registry.toml");
        let entry = LibraryEntryFields {
            data_dir: PathBuf::from("/roots/prod"),
            kind: LibraryKind::Test,
            description: Some("primary".to_string()),
            index_profile: Some("qwen3-0.6b-default".to_string()),
            created_at: Some("2026-06-30T12:00:00Z".to_string()),
            uuid: Some("01890a5d-0000-7000-8000-000000000000".to_string()),
            mount_at_start: None,
        };
        upsert_library_entry(&path, "prod", &entry).expect("upsert");
        let registry = parse_registry(&std::fs::read_to_string(&path).expect("read"))
            .expect("registry parses");
        // A first entry claims no default.
        assert_eq!(registry.default, None);
        let raw = &registry.libraries["prod"];
        assert_eq!(raw.data_dir(), Path::new("/roots/prod"));
        assert_eq!(raw.kind(), LibraryKind::Test);
        assert_eq!(raw.description(), Some("primary"));
        assert_eq!(raw.index_profile(), Some("qwen3-0.6b-default"));
        assert_eq!(raw.created_at(), Some("2026-06-30T12:00:00Z"));
        assert_eq!(raw.uuid(), Some("01890a5d-0000-7000-8000-000000000000"));
    }

    #[test]
    fn upsert_library_entry_rejects_a_malformed_existing_file() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("registry.toml");
        std::fs::write(&path, "this is not = valid = toml").expect("seed");
        let err = upsert_library_entry(&path, "default", &entry_fields(tmp.path()))
            .expect_err("should refuse");
        assert!(
            matches!(err, ConfigError::RegistryMalformed { .. }),
            "got {err:?}"
        );
    }

    #[test]
    fn add_library_registers_a_manifestless_root_and_claims_no_default() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let registry = tmp.path().join("registry.toml");
        let root = tmp.path().join("alpha");
        std::fs::create_dir_all(&root).expect("root");
        let outcome = add_library(
            &registry,
            Some("alpha"),
            &root,
            None,
            None,
            AddOptions::default(),
            |_m| Ok(true),
        )
        .expect("add");
        let report = match outcome {
            AddOutcome::Registered(report) => report,
            other => panic!("expected Registered, got {other:?}"),
        };
        assert!(report.wrote_manifest);
        assert!(report.uuid.is_some());
        // The identity manifest landed and the entry carries its uuid.
        assert!(load_manifest(&root).expect("load").is_some());
        let parsed =
            parse_registry(&std::fs::read_to_string(&registry).expect("read")).expect("reg");
        assert_eq!(parsed.default, None);
        assert_eq!(parsed.libraries["alpha"].uuid(), report.uuid.as_deref());
    }

    #[test]
    fn add_library_aborts_when_manifest_write_is_declined() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let registry = tmp.path().join("registry.toml");
        let root = tmp.path().join("alpha");
        std::fs::create_dir_all(&root).expect("root");
        let outcome = add_library(
            &registry,
            Some("alpha"),
            &root,
            None,
            None,
            AddOptions::default(),
            |_m| Ok(false),
        )
        .expect("add");
        assert!(matches!(outcome, AddOutcome::Aborted));
        assert!(load_manifest(&root).expect("load").is_none());
        assert!(!registry.exists(), "a declined add writes nothing");
    }

    /// A key that breaks the library-name rule is refused before the
    /// manifest or the entry is written, whether it was given or taken
    /// from the root's directory name or its manifest's birth name.
    #[test]
    fn add_library_refuses_a_name_that_breaks_the_rule_before_writing() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let registry = tmp.path().join("registry.toml");
        let add = |key: Option<&str>, root: &Path| {
            add_library(
                &registry,
                key,
                root,
                None,
                None,
                AddOptions::default(),
                |_m| Ok(true),
            )
        };

        let given = tmp.path().join("alpha");
        std::fs::create_dir_all(&given).expect("root");
        let err = add(Some("my lib"), &given).expect_err("a given name with a space");
        assert_eq!(
            err.to_string(),
            "cannot name a library \"my lib\": it contains ' '"
        );
        assert!(load_manifest(&given).expect("load").is_none());

        let hidden = tmp.path().join(".shelf");
        std::fs::create_dir_all(&hidden).expect("root");
        let err = add(None, &hidden).expect_err("a directory name with a leading dot");
        assert_eq!(
            err.to_string(),
            "cannot name a library \".shelf\": it starts with '.'"
        );
        assert!(load_manifest(&hidden).expect("load").is_none());

        let born = tmp.path().join("books");
        std::fs::create_dir_all(&born).expect("root");
        write_manifest(&born, &new_manifest("my books", LibraryKind::Prod, None))
            .expect("seed manifest");
        let err = add(None, &born).expect_err("a birth name with a space");
        assert_eq!(
            err.to_string(),
            "cannot name a library \"my books\": it contains ' '"
        );

        assert!(!registry.exists(), "a refused add writes no registry");
    }

    #[test]
    fn add_library_reports_key_taken_for_a_derived_name_collision() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let registry = tmp.path().join("registry.toml");
        let first = tmp.path().join("a").join("lib");
        let second = tmp.path().join("b").join("lib");
        std::fs::create_dir_all(&first).expect("first");
        std::fs::create_dir_all(&second).expect("second");
        add_library(
            &registry,
            None,
            &first,
            None,
            None,
            AddOptions::default(),
            |_m| Ok(true),
        )
        .expect("first");
        // The second root derives the same key at a different path.
        let outcome = add_library(
            &registry,
            None,
            &second,
            None,
            None,
            AddOptions::default(),
            |_m| Ok(true),
        )
        .expect("second");
        match outcome {
            AddOutcome::KeyTaken { key, existing_path } => {
                assert_eq!(key, "lib");
                assert_eq!(existing_path, first);
            }
            other => panic!("expected KeyTaken, got {other:?}"),
        }
    }

    /// `add_library` with every default, the manifest confirmation
    /// answered yes.
    fn add_at(
        registry: &Path,
        key: Option<&str>,
        root: &Path,
        opts: AddOptions,
    ) -> Result<AddOutcome, LibraryOpError> {
        add_library(registry, key, root, None, None, opts, |_m| Ok(true))
    }

    #[test]
    fn add_library_refuses_an_explicit_key_another_root_holds() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let registry = tmp.path().join("registry.toml");
        let first = tmp.path().join("first");
        let second = tmp.path().join("second");
        std::fs::create_dir_all(&first).expect("first");
        std::fs::create_dir_all(&second).expect("second");
        add_at(&registry, Some("lib"), &first, AddOptions::default()).expect("first");
        let before = std::fs::read_to_string(&registry).expect("read");

        let outcome =
            add_at(&registry, Some("lib"), &second, AddOptions::default()).expect("second");

        match outcome {
            AddOutcome::KeyTaken { key, existing_path } => {
                assert_eq!(key, "lib");
                assert_eq!(existing_path, first);
            }
            other => panic!("expected KeyTaken, got {other:?}"),
        }
        assert!(
            load_manifest(&second).expect("load").is_none(),
            "a manifest was written to a root the add refused"
        );
        assert_eq!(std::fs::read_to_string(&registry).expect("read"), before);
    }

    /// A name another root holds is a uuid clash only when the entry's
    /// cached uuid and the new root's manifest agree; an absent uuid on
    /// either side, or two that differ, is a name clash. Nothing is
    /// written either way.
    #[test]
    fn add_library_reports_a_name_clash_unless_both_sides_carry_one_uuid() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let first = tmp.path().join("first");
        std::fs::create_dir_all(&first).expect("first");
        let cached = "uuid = \"00000000-0000-7000-8000-000000000001\"\n";
        let other = tmp.path().join("other");
        std::fs::create_dir_all(&other).expect("other");
        write_manifest(&other, &new_manifest("lib", LibraryKind::Prod, None)).expect("manifest");
        let bare = tmp.path().join("bare");
        std::fs::create_dir_all(&bare).expect("bare");

        for (case, extra, root) in [
            ("cached uuid, no manifest", cached, &bare),
            ("no cached uuid, a manifest", "", &other),
            ("two uuids that differ", cached, &other),
        ] {
            let registry = registry_with_entry(tmp.path(), &first, extra);
            let before = std::fs::read_to_string(&registry).expect("read");
            let manifest_before = std::fs::read(other.join(MANIFEST_FILENAME)).expect("read");

            let outcome = add_at(&registry, Some("lib"), root, AddOptions::default()).expect("add");

            assert!(
                matches!(&outcome, AddOutcome::KeyTaken { key, .. } if key == "lib"),
                "{case}: expected KeyTaken, got {outcome:?}"
            );
            assert_eq!(
                std::fs::read_to_string(&registry).expect("read"),
                before,
                "{case}"
            );
            assert!(load_manifest(&bare).expect("load").is_none(), "{case}");
            assert_eq!(
                std::fs::read(other.join(MANIFEST_FILENAME)).expect("read"),
                manifest_before,
                "{case}"
            );
        }
    }

    /// A root carrying the identity an entry caches, at another path,
    /// under the entry's own name — given or derived — is the library
    /// copied or moved: a uuid clash naming that entry.
    #[test]
    fn add_library_reports_a_uuid_clash_for_the_name_a_copy_carries() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let registry = tmp.path().join("registry.toml");
        let orig = tmp.path().join("orig");
        std::fs::create_dir_all(&orig).expect("orig");
        let manifest = new_manifest("orig", LibraryKind::Prod, None);
        write_manifest(&orig, &manifest).expect("manifest");
        add_at(&registry, Some("orig"), &orig, AddOptions::default()).expect("register orig");
        let copy = tmp.path().join("copy");
        std::fs::create_dir_all(&copy).expect("copy");
        write_manifest(&copy, &manifest).expect("copy manifest");
        let before = std::fs::read_to_string(&registry).expect("read");

        for key in [Some("orig"), None] {
            let outcome = add_at(&registry, key, &copy, AddOptions::default()).expect("add copy");
            match outcome {
                AddOutcome::UuidClash {
                    uuid,
                    existing_key,
                    existing_path,
                } => {
                    assert_eq!(uuid, manifest.uuid, "{key:?}");
                    assert_eq!(existing_key, "orig", "{key:?}");
                    assert_eq!(existing_path, orig, "{key:?}");
                }
                other => panic!("{key:?}: expected UuidClash, got {other:?}"),
            }
            assert_eq!(std::fs::read_to_string(&registry).expect("read"), before);
        }
    }

    /// `--new-uuid` under a name another root holds is a name clash,
    /// answered before the root's manifest is re-minted.
    #[test]
    fn add_library_new_uuid_refuses_a_taken_name_before_reminting() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let registry = tmp.path().join("registry.toml");
        let orig = tmp.path().join("orig");
        std::fs::create_dir_all(&orig).expect("orig");
        let manifest = new_manifest("orig", LibraryKind::Prod, None);
        write_manifest(&orig, &manifest).expect("manifest");
        add_at(&registry, Some("orig"), &orig, AddOptions::default()).expect("register orig");
        let copy = tmp.path().join("copy");
        std::fs::create_dir_all(&copy).expect("copy");
        write_manifest(&copy, &manifest).expect("copy manifest");
        let manifest_before = std::fs::read(copy.join(MANIFEST_FILENAME)).expect("read");

        let outcome = add_at(
            &registry,
            Some("orig"),
            &copy,
            AddOptions {
                new_uuid: true,
                ..AddOptions::default()
            },
        )
        .expect("add copy");

        assert!(
            matches!(&outcome, AddOutcome::KeyTaken { key, .. } if key == "orig"),
            "expected KeyTaken, got {outcome:?}"
        );
        assert_eq!(
            std::fs::read(copy.join(MANIFEST_FILENAME)).expect("read"),
            manifest_before,
            "the manifest was re-minted before the name was judged"
        );
    }

    /// A second spelling of a registered root — a symlink to it — is
    /// that library, registered again in place: the entry keeps the
    /// spelling it records.
    #[cfg(unix)]
    #[test]
    fn add_library_counts_another_spelling_of_a_registered_root_as_that_library() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let registry = tmp.path().join("registry.toml");
        let root = tmp.path().join("lib");
        std::fs::create_dir_all(&root).expect("root");
        add_at(&registry, None, &root, AddOptions::default()).expect("register");
        let link = tmp.path().join("lib-link");
        std::os::unix::fs::symlink(&root, &link).expect("link");

        let outcome = add_at(&registry, None, &link, AddOptions::default()).expect("again");

        assert!(
            matches!(&outcome, AddOutcome::Registered(report) if report.key == "lib"),
            "expected Registered, got {outcome:?}"
        );
        let parsed =
            parse_registry(&std::fs::read_to_string(&registry).expect("read")).expect("reg");
        assert_eq!(parsed.libraries["lib"].data_dir(), root);
    }

    /// An entry whose name breaks the rule — one an earlier build wrote
    /// — is updated by an add at its own root; the same name at another
    /// root is still refused by the rule.
    #[test]
    fn add_library_updates_an_entry_named_outside_the_rule_at_its_own_root() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let registry = tmp.path().join("registry.toml");
        let root = tmp.path().join("shelf");
        std::fs::create_dir_all(&root).expect("root");
        let manifest = new_manifest("my lib", LibraryKind::Prod, None);
        write_manifest(&root, &manifest).expect("manifest");
        std::fs::write(
            &registry,
            format!(
                "[libraries.\"my lib\"]\ndata_dir = {:?}\nuuid = {:?}\n",
                root.display().to_string(),
                manifest.uuid
            ),
        )
        .expect("seed registry");

        let outcome = add_at(
            &registry,
            Some("my lib"),
            &root,
            AddOptions {
                mount_at_start: Some(false),
                ..AddOptions::default()
            },
        )
        .expect("re-add");

        assert!(
            matches!(&outcome, AddOutcome::Registered(_)),
            "expected Registered, got {outcome:?}"
        );
        let parsed =
            parse_registry(&std::fs::read_to_string(&registry).expect("read")).expect("reg");
        assert!(!parsed.libraries["my lib"].mount_at_start());

        let elsewhere = tmp.path().join("elsewhere");
        std::fs::create_dir_all(&elsewhere).expect("elsewhere");
        let err = add_at(&registry, Some("my lib"), &elsewhere, AddOptions::default())
            .expect_err("the rule holds at another root");
        assert!(
            matches!(err, LibraryOpError::InvalidName { .. }),
            "expected InvalidName, got {err:?}"
        );
    }

    #[test]
    fn add_library_reports_a_uuid_clash_against_a_registered_identity() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let registry = tmp.path().join("registry.toml");
        let orig = tmp.path().join("orig");
        std::fs::create_dir_all(&orig).expect("orig");
        let manifest = new_manifest("orig", LibraryKind::Prod, None);
        write_manifest(&orig, &manifest).expect("manifest");
        add_library(
            &registry,
            Some("orig"),
            &orig,
            None,
            None,
            AddOptions::default(),
            |_m| Ok(true),
        )
        .expect("register orig");
        // A second root carrying the very same manifest (same uuid).
        let copy = tmp.path().join("copy");
        std::fs::create_dir_all(&copy).expect("copy");
        write_manifest(&copy, &manifest).expect("copy manifest");
        let outcome = add_library(
            &registry,
            Some("copy"),
            &copy,
            None,
            None,
            AddOptions::default(),
            |_m| Ok(true),
        )
        .expect("add copy");
        match outcome {
            AddOutcome::UuidClash {
                uuid,
                existing_key,
                existing_path,
            } => {
                assert_eq!(uuid, manifest.uuid);
                assert_eq!(existing_key, "orig");
                assert_eq!(existing_path, orig);
            }
            other => panic!("expected UuidClash, got {other:?}"),
        }
    }

    /// A root another entry registers is that library under a second
    /// name, with or without a manifest to compare and with or without
    /// `--new-uuid`: the outcome names the entry, and neither the
    /// registry nor the root is written.
    #[test]
    fn add_library_reports_a_root_another_entry_registers() {
        for (with_manifest, new_uuid) in [(true, false), (true, true), (false, false)] {
            let case = format!("manifest {with_manifest}, --new-uuid {new_uuid}");
            let tmp = tempfile::tempdir().expect("tempdir");
            let registry = tmp.path().join("registry.toml");
            let root = tmp.path().join("shelf");
            std::fs::create_dir_all(&root).expect("root");
            if with_manifest {
                write_manifest(&root, &new_manifest("shelf", LibraryKind::Prod, None))
                    .expect("manifest");
            }
            upsert_library_entry(
                &registry,
                "orig",
                &LibraryEntryFields {
                    data_dir: root.clone(),
                    kind: LibraryKind::Prod,
                    description: None,
                    index_profile: None,
                    created_at: None,
                    uuid: None,
                    mount_at_start: None,
                },
            )
            .expect("register orig");
            let registry_before = std::fs::read(&registry).expect("read registry");
            let manifest_before = std::fs::read(root.join(MANIFEST_FILENAME)).ok();

            let outcome = add_library(
                &registry,
                Some("second"),
                &root,
                None,
                None,
                AddOptions {
                    new_uuid,
                    mount_at_start: None,
                },
                |_m| panic!("{case}: asked to write a manifest"),
            )
            .unwrap_or_else(|e| panic!("{case}: {e}"));

            match outcome {
                AddOutcome::RootRegistered {
                    existing_key,
                    existing_path,
                } => {
                    assert_eq!(existing_key, "orig", "{case}");
                    assert_eq!(existing_path, root, "{case}");
                }
                other => panic!("{case}: expected RootRegistered, got {other:?}"),
            }
            assert_eq!(
                std::fs::read(&registry).expect("read registry"),
                registry_before,
                "{case}"
            );
            assert_eq!(
                std::fs::read(root.join(MANIFEST_FILENAME)).ok(),
                manifest_before,
                "{case}"
            );
        }
    }

    #[test]
    fn add_library_new_uuid_remints_and_registers_the_copy() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let registry = tmp.path().join("registry.toml");
        let orig = tmp.path().join("orig");
        std::fs::create_dir_all(&orig).expect("orig");
        let manifest = new_manifest("orig", LibraryKind::Prod, None);
        write_manifest(&orig, &manifest).expect("manifest");
        add_library(
            &registry,
            Some("orig"),
            &orig,
            None,
            None,
            AddOptions::default(),
            |_m| Ok(true),
        )
        .expect("register orig");
        let copy = tmp.path().join("copy");
        std::fs::create_dir_all(&copy).expect("copy");
        write_manifest(&copy, &manifest).expect("copy manifest");
        let outcome = add_library(
            &registry,
            Some("copy"),
            &copy,
            None,
            None,
            AddOptions {
                new_uuid: true,
                ..AddOptions::default()
            },
            |_m| Ok(true),
        )
        .expect("add copy");
        let report = match outcome {
            AddOutcome::Registered(report) => report,
            other => panic!("expected Registered, got {other:?}"),
        };
        assert_ne!(report.uuid.as_deref(), Some(manifest.uuid.as_str()));
        // The copy's manifest on disk now carries the fresh uuid.
        let rewritten = load_manifest(&copy).expect("load").expect("present");
        assert_eq!(Some(rewritten.uuid.as_str()), report.uuid.as_deref());
        assert_ne!(rewritten.uuid, manifest.uuid);
    }

    #[cfg(unix)]
    #[test]
    fn add_library_degrades_on_a_read_only_root() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().expect("tempdir");
        let registry = tmp.path().join("registry.toml");
        let root = tmp.path().join("ro");
        std::fs::create_dir_all(&root).expect("root");
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o555)).expect("chmod");
        // If the effective user can write anyway (running as root), the
        // degrade branch is unreachable; skip rather than assert a false
        // state.
        if tempfile::NamedTempFile::new_in(&root).is_ok() {
            std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).ok();
            return;
        }
        let outcome = add_library(
            &registry,
            Some("ro"),
            &root,
            None,
            None,
            AddOptions::default(),
            |_m| Ok(true),
        )
        .expect("add");
        let report = match outcome {
            AddOutcome::Registered(report) => report,
            other => panic!("expected Registered, got {other:?}"),
        };
        assert!(report.read_only_degraded);
        assert!(report.uuid.is_none());
        assert!(!report.wrote_manifest);
        let parsed =
            parse_registry(&std::fs::read_to_string(&registry).expect("read")).expect("reg");
        assert_eq!(parsed.libraries["ro"].uuid(), None);
        // Restore perms so tempdir teardown can remove the directory.
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    }

    #[test]
    fn remove_library_returns_the_data_root_and_clears_a_dangling_default() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("registry.toml");
        std::fs::write(
            &path,
            "default = \"alpha\"\n\
             [libraries]\n\
             alpha = \"/roots/alpha\"\n\
             beta = \"/roots/beta\"\n",
        )
        .expect("seed");
        let report = remove_library(&path, "alpha").expect("remove");
        assert_eq!(report.data_dir, PathBuf::from("/roots/alpha"));
        let parsed = parse_registry(&std::fs::read_to_string(&path).expect("read")).expect("reg");
        assert_eq!(parsed.default, None);
        assert!(!parsed.libraries.contains_key("alpha"));
    }

    /// A registry whose one entry, `lib`, maps to `root` and carries
    /// `extra` lines.
    fn registry_with_entry(dir: &Path, root: &Path, extra: &str) -> PathBuf {
        let path = dir.join("registry.toml");
        std::fs::write(
            &path,
            format!(
                "[libraries.lib]\ndata_dir = {:?}\n{extra}",
                root.display().to_string()
            ),
        )
        .expect("seed registry");
        path
    }

    #[test]
    fn an_unknown_kind_survives_an_entry_rewrite() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = registry_with_entry(tmp.path(), tmp.path(), "kind = \"archive\"\n");
        let entry = find_library(&path, "lib")
            .expect("a kind another build wrote does not fail the registry")
            .expect("present");
        let fields = LibraryEntryFields {
            data_dir: entry.data_dir.clone(),
            kind: entry.kind.clone(),
            description: None,
            index_profile: Some("fast-local".to_string()),
            created_at: None,
            uuid: None,
            mount_at_start: None,
        };
        upsert_library_entry(&path, "lib", &fields).expect("upsert");
        let text = std::fs::read_to_string(&path).expect("read");
        assert!(text.contains("kind = \"archive\""), "{text}");
        assert!(text.contains("index_profile = \"fast-local\""), "{text}");
    }

    /// A missing file is `None`, an empty one lists nothing, and a file
    /// that does not parse is the registry error rather than either.
    #[test]
    fn listing_a_registry_if_present_tells_a_missing_file_from_an_empty_one() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("registry.toml");
        assert!(
            list_libraries_at_if_present(&path)
                .expect("a missing file is not an error")
                .is_none()
        );
        assert!(
            list_libraries_at(&path).expect("read").is_empty(),
            "the plain listing still reads a missing file as empty"
        );

        std::fs::write(&path, "").expect("write");
        assert_eq!(
            list_libraries_at_if_present(&path)
                .expect("read")
                .map(|e| e.len()),
            Some(0)
        );

        upsert_library_entry(&path, "lib", &entry_fields(tmp.path())).expect("upsert");
        let names: Vec<String> = list_libraries_at_if_present(&path)
            .expect("read")
            .expect("present")
            .into_iter()
            .map(|entry| entry.name)
            .collect();
        assert_eq!(names, ["lib"]);

        std::fs::write(&path, "libraries = [[[").expect("write");
        assert!(matches!(
            list_libraries_at_if_present(&path),
            Err(ConfigError::RegistryMalformed { .. })
        ));
    }

    /// The listing with its notices reads the same three states, and a
    /// `default` naming no entry draws its notice like any other.
    #[test]
    fn listing_a_registry_with_its_notices_if_present_reports_a_default_as_written() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("registry.toml");
        assert!(
            list_libraries_with_notices_at_if_present(&path)
                .expect("a missing file is not an error")
                .is_none()
        );

        let root = tmp.path().display().to_string().replace('\\', "\\\\");
        std::fs::write(
            &path,
            format!("default = \"ghost\"\n\n[libraries.lib]\ndata_dir = \"{root}\"\n"),
        )
        .expect("write");
        let loaded = list_libraries_with_notices_at_if_present(&path)
            .expect("read")
            .expect("present");
        let [ConfigNotice::Retired { key, value, .. }] = loaded.notices.as_slice() else {
            panic!("expected one notice, got {:?}", loaded.notices);
        };
        assert_eq!((key.as_str(), value.as_str()), ("default", "ghost"));
        assert_eq!(
            loaded
                .entries
                .iter()
                .map(|e| e.name.as_str())
                .collect::<Vec<_>>(),
            ["lib"]
        );

        std::fs::write(&path, "libraries = [[[").expect("write");
        assert!(matches!(
            list_libraries_with_notices_at_if_present(&path),
            Err(ConfigError::RegistryMalformed { .. })
        ));
    }

    /// The entry's `mount_at_start` on disk after each of the three
    /// writes, and what the read side makes of it: `false` is written as
    /// `false`, `true` as no key, and `None` leaves whatever the entry
    /// said — an operator's `false` survives a write that is not about
    /// starting.
    #[test]
    fn mount_at_start_is_written_only_as_false_and_kept_by_a_write_that_does_not_name_it() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("registry.toml");
        let read = |path: &Path| {
            list_libraries_at(path)
                .expect("read")
                .into_iter()
                .find(|entry| entry.name == "lib")
                .expect("the entry")
                .mount_at_start
        };
        let write = |value: Option<bool>| {
            let fields = LibraryEntryFields {
                mount_at_start: value,
                ..entry_fields(tmp.path())
            };
            upsert_library_entry(&path, "lib", &fields).expect("upsert");
            std::fs::read_to_string(&path).expect("read the file")
        };

        let text = write(None);
        assert!(!text.contains("mount_at_start"), "{text}");
        assert!(read(&path), "an entry without the key mounts at start");

        let text = write(Some(false));
        assert!(text.contains("mount_at_start = false"), "{text}");
        assert!(!read(&path));

        let text = write(None);
        assert!(
            text.contains("mount_at_start = false"),
            "a write that does not name the key reset it: {text}"
        );
        assert!(!read(&path));

        let text = write(Some(true));
        assert!(!text.contains("mount_at_start"), "{text}");
        assert!(read(&path));
    }

    /// A legacy bare-path entry carries no table to say otherwise, so it
    /// mounts at start like an entry without the key.
    #[test]
    fn a_bare_path_entry_mounts_at_start() {
        let registry = parse_registry("[libraries]\nlegacy = \"/roots/legacy\"\n").expect("parses");
        let entries = library_entries(&registry);
        assert!(entries[0].mount_at_start);
    }

    #[test]
    fn an_unknown_entry_key_survives_an_entry_rewrite() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = registry_with_entry(
            tmp.path(),
            tmp.path(),
            "kind = \"test\"\nretention = \"keep\"\n",
        );
        let fields = LibraryEntryFields {
            kind: LibraryKind::Test,
            index_profile: Some("fast-local".to_string()),
            ..entry_fields(tmp.path())
        };
        upsert_library_entry(&path, "lib", &fields).expect("upsert");
        let text = std::fs::read_to_string(&path).expect("read");
        assert!(
            text.contains("retention = \"keep\""),
            "the rewrite dropped a key it does not know: {text}"
        );
        assert!(text.contains("index_profile = \"fast-local\""), "{text}");
    }

    #[test]
    fn an_entry_rewrite_removes_a_known_field_it_is_given_none_for() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = registry_with_entry(
            tmp.path(),
            tmp.path(),
            "index_profile = \"fast-local\"\ndescription = \"old\"\n",
        );
        upsert_library_entry(&path, "lib", &entry_fields(tmp.path())).expect("upsert");
        let text = std::fs::read_to_string(&path).expect("read");
        assert!(!text.contains("index_profile"), "{text}");
        assert!(!text.contains("description"), "{text}");
    }

    #[test]
    fn re_adding_a_name_at_another_root_leaves_the_entry_as_it_was() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let first = tmp.path().join("first");
        let second = tmp.path().join("second");
        std::fs::create_dir_all(&first).expect("first");
        std::fs::create_dir_all(&second).expect("second");
        let registry = registry_with_entry(
            tmp.path(),
            &first,
            "uuid = \"00000000-0000-7000-8000-000000000001\"\ndescription = \"old root\"\n\
             retention = \"keep\"\n",
        );
        let before = std::fs::read_to_string(&registry).expect("read");
        let outcome = add_library(
            &registry,
            Some("lib"),
            &second,
            None,
            None,
            AddOptions::default(),
            |_m| Ok(true),
        )
        .expect("re-add");
        assert!(
            matches!(&outcome, AddOutcome::KeyTaken { .. }),
            "expected KeyTaken, got {outcome:?}"
        );
        assert_eq!(std::fs::read_to_string(&registry).expect("read"), before);
    }

    #[test]
    fn an_unknown_manifest_key_survives_regenerate_manifest_uuid() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let m = new_manifest("lib", LibraryKind::Test, None);
        write_manifest(tmp.path(), &m).expect("write");
        let path = tmp.path().join(MANIFEST_FILENAME);
        let mut text = std::fs::read_to_string(&path).expect("read");
        text.push_str("future_key = \"x\"\n");
        std::fs::write(&path, text).expect("append");

        let fresh = regenerate_manifest_uuid(tmp.path()).expect("regen");
        assert_ne!(fresh.uuid, m.uuid);
        let text = std::fs::read_to_string(&path).expect("read");
        assert!(
            text.contains("future_key = \"x\""),
            "the rewrite dropped a key it does not know: {text}"
        );
    }

    #[test]
    fn regenerate_manifest_uuid_changes_only_the_uuid() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let m = new_manifest("lib", LibraryKind::Test, Some("desc".to_string()));
        write_manifest(tmp.path(), &m).expect("write");
        let fresh = regenerate_manifest_uuid(tmp.path()).expect("regen");
        assert_ne!(fresh.uuid, m.uuid);
        assert_eq!(fresh.name, m.name);
        assert_eq!(fresh.kind, m.kind);
        assert_eq!(fresh.description, m.description);
        let reloaded = load_manifest(tmp.path()).expect("load").expect("present");
        assert_eq!(reloaded.uuid, fresh.uuid);
    }

    #[test]
    fn find_library_returns_the_entry_or_none() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("registry.toml");
        std::fs::write(&path, "[libraries]\nalpha = \"/roots/alpha\"\n").expect("seed");
        let found = find_library(&path, "alpha")
            .expect("find")
            .expect("present");
        assert_eq!(found.data_dir, PathBuf::from("/roots/alpha"));
        assert!(find_library(&path, "ghost").expect("find").is_none());
        // A missing registry file resolves to `None`, not an error.
        assert!(
            find_library(&tmp.path().join("absent.toml"), "alpha")
                .expect("find")
                .is_none()
        );
    }

    #[test]
    fn repoint_library_moves_an_entry_to_a_new_path() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("registry.toml");
        std::fs::write(&path, "[libraries]\nalpha = \"/roots/alpha\"\n").expect("seed");
        repoint_library(&path, "alpha", Path::new("/roots/moved"), None).expect("repoint");
        let parsed = parse_registry(&std::fs::read_to_string(&path).expect("read")).expect("reg");
        assert_eq!(
            parsed.libraries["alpha"].data_dir(),
            Path::new("/roots/moved")
        );
        assert!(matches!(
            repoint_library(&path, "ghost", Path::new("/x"), None),
            Err(ConfigError::UnknownLibrary { .. })
        ));
    }

    #[test]
    fn repoint_library_refuses_a_relative_root_and_leaves_the_file_alone() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("registry.toml");
        std::fs::write(&path, "[libraries]\nalpha = \"/roots/alpha\"\n").expect("seed");
        let err = repoint_library(&path, "alpha", Path::new("moved"), None)
            .expect_err("a relative root must be refused");
        assert!(
            matches!(err, ConfigError::RelativeDataRoot { .. }),
            "{err:?}"
        );
        assert_eq!(
            std::fs::read_to_string(&path).expect("read"),
            "[libraries]\nalpha = \"/roots/alpha\"\n"
        );
    }

    /// A registry with `lib` at `first`, caching `uuid`, plus an unknown
    /// key on the entry, and a root `second` carrying a manifest that
    /// records `manifest_uuid`.
    fn repoint_world(tmp: &Path, manifest_uuid: &str) -> (PathBuf, PathBuf, PathBuf) {
        let first = tmp.join("first");
        let second = tmp.join("second");
        std::fs::create_dir_all(&first).expect("first");
        std::fs::create_dir_all(&second).expect("second");
        let mut manifest = new_manifest("lib", LibraryKind::Prod, None);
        manifest.uuid = manifest_uuid.to_string();
        write_manifest(&second, &manifest).expect("manifest");
        let registry = registry_with_entry(
            tmp,
            &first,
            "uuid = \"00000000-0000-7000-8000-000000000001\"\ndescription = \"kept\"\n\
             retention = \"keep\"\n",
        );
        (registry, first, second)
    }

    #[test]
    fn repoint_registered_library_moves_only_the_root_and_keeps_unknown_keys() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (registry, first, second) =
            repoint_world(tmp.path(), "00000000-0000-7000-8000-000000000001");

        let report = repoint_registered_library(&registry, "lib", &second, Some(false))
            .expect("one library at two paths");

        assert_eq!(report.previous, first);
        assert_eq!(report.data_dir, second);
        let text = std::fs::read_to_string(&registry).expect("read");
        let parsed = parse_registry(&text).expect("reg");
        let entry = &parsed.libraries["lib"];
        assert_eq!(entry.data_dir(), second);
        assert_eq!(entry.uuid(), Some("00000000-0000-7000-8000-000000000001"));
        assert_eq!(entry.description(), Some("kept"));
        assert!(!entry.mount_at_start());
        assert!(
            text.contains("retention = \"keep\""),
            "the move dropped a key it does not know: {text}"
        );
    }

    #[test]
    fn repoint_registered_library_refuses_each_condition_that_does_not_hold() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (registry, _first, second) =
            repoint_world(tmp.path(), "00000000-0000-7000-8000-000000000002");
        let before = std::fs::read_to_string(&registry).expect("read");
        let bare = tmp.path().join("bare");
        std::fs::create_dir_all(&bare).expect("bare");

        let refusal =
            |name: &str, root: &Path| match repoint_registered_library(&registry, name, root, None)
            {
                Err(LibraryOpError::Repoint(refusal)) => refusal,
                other => panic!(
                    "{name} -> {}: expected a refusal, got {other:?}",
                    root.display()
                ),
            };
        assert!(matches!(
            refusal("lib", &second),
            RepointRefusal::UuidDiffers { found_name, .. } if found_name == "lib"
        ));
        assert!(matches!(
            refusal("lib", &bare),
            RepointRefusal::NoManifest { .. }
        ));
        assert!(matches!(
            refusal("ghost", &second),
            RepointRefusal::UnknownLibrary { available, .. } if available == ["lib"]
        ));
        assert_eq!(std::fs::read_to_string(&registry).expect("read"), before);

        let uncached = registry_with_entry(tmp.path(), &bare, "");
        assert!(matches!(
            repoint_registered_library(&uncached, "lib", &second, None),
            Err(LibraryOpError::Repoint(RepointRefusal::NoCachedUuid { .. }))
        ));
        assert!(matches!(
            repoint_registered_library(&uncached, "lib", &tmp.path().join("absent"), None),
            Err(LibraryOpError::BadTarget(_))
        ));
    }
}
