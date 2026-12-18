// SPDX-License-Identifier: Apache-2.0

//! `bookrack doctor`: one-screen health check of an install.
//!
//! Each environment expectation — which vantage point is answering, a
//! resolved data root, every store under it, free space to grow into, a
//! loadable PDFium library, a sufficient file-descriptor limit, the
//! daemon's own state directory and queue snapshot, the registry's
//! internal consistency, each library's index profile against its built
//! stamps, the reranker binary and model, the MCP endpoint, and a
//! reachable Ollama daemon carrying the configured embed model —
//! becomes one row in a fixed three-column table. A row is `OK`,
//! `WARN`, or `FAIL`; any FAIL exits the process with status 1 so a
//! script can branch on the result.
//!
//! **No row opens a store read-write.** A present store is opened
//! through its read-only door, which is a `query_only` connection or a
//! sidecar read: no write lock, no pending migration applied, no store
//! materialised. That is safe alongside a running daemon, and it is
//! what makes the schema check worth having here — the same verify each
//! door already performs on the way in. A read-only open of an existing
//! WAL database does create its `-shm`/`-wal` sidecars; what the rows
//! must never do is bring a `.db` into being.
//!
//! Depth stops there, with one exception. What a store *holds* —
//! intake counts, missing files, stamp drift against a rebuild — is
//! `bookrack verify`, and a running daemon reports it through
//! `library.info`, which `bookrack status` renders. Both of those need
//! a daemon; this command does not, which is why it stays the diagnosis
//! of last resort. The exception is derived data no intake row accounts
//! for: every store holding it opens, no listing shows it, and no
//! removal reaches it, so its row reads verify's lists here too.
//!
//! The report is about at most one library, named or selected; see
//! [`LibraryTarget`]. With none, it covers the process and the registry
//! alone, so an unconfigured install still produces a report — rather
//! than the resolver short-circuiting the very diagnosis the user needs.

use std::path::Path;
use std::sync::Arc;

use bookrack_config::{
    Config, ConfigError, ConfigNotice, DEFAULT_EMBED_MODEL, DaemonConfig, DaemonFlags, EnvSnapshot,
    LibraryEntry, LibrarySelection, MANIFEST_FILENAME, ManifestError, ProfileRefDrift,
    ProfileRefOrigin, ResolutionSource, default_registry_path, effective_profile_reference,
    list_libraries_with_notices, load_manifest, locate_pdfium, pdfium_library_filename,
    profile_reference_drift,
};
use bookrack_core::bytes_human;
use bookrack_embed::{DEFAULT_PROBE_TIMEOUT, pull_command};
use bookrack_index_profile::{ProfileOrigin, has_errors, resolve, validate};
use bookrack_ops::IndexStamps;
use bookrack_ops::reads::info::{StoreHealth, probe_library_stores};
use bookrack_ops::reads::verify::{VerifyReport, build_verify_report};
use eyre::{Context, Result};
use serde::Serialize;

use crate::backend_probe::{
    EmbedBackendState, EmbedDaemonState, check_embed_backend, check_embed_daemon,
};
use crate::identity_check::BareRoot;
use crate::library_create::enclosing_app_bundle;
use crate::mcp_endpoint::McpEndpointState;

/// One row of the health report.
#[derive(Debug, Clone, serde::Deserialize, Serialize)]
pub struct Row {
    /// Short label rendered in the first column.
    pub label: String,
    /// Observed value rendered in the second column.
    pub value: String,
    /// Status and optional explanatory note.
    #[serde(flatten)]
    pub status: Status,
}

/// Outcome of one check. `note` carries the actionable hint for the
/// non-OK paths so a user can pipe `bookrack doctor` to a bug report
/// without rerunning anything.
#[derive(Debug, Clone, serde::Deserialize, Serialize)]
#[serde(tag = "status", rename_all = "lowercase")]
pub enum Status {
    Ok {
        #[serde(skip_serializing_if = "Option::is_none", default)]
        note: Option<String>,
    },
    Warn {
        note: String,
    },
    Fail {
        note: String,
    },
}

impl Status {
    fn is_fail(&self) -> bool {
        matches!(self, Status::Fail { .. })
    }
}

/// Materialised report with a deterministic row order. Tests build one
/// of these directly against tempdirs so the renderer can stay pure.
#[derive(Debug, Clone, serde::Deserialize, Serialize)]
pub struct Report {
    pub rows: Vec<Row>,
}

impl Report {
    /// `true` iff at least one row failed.
    pub fn has_failures(&self) -> bool {
        self.rows.iter().any(|r| r.status.is_fail())
    }

    /// Number of failed rows.
    pub fn failure_count(&self) -> usize {
        self.rows.iter().filter(|r| r.status.is_fail()).count()
    }
}

/// CLI entry point. Resolves config without erroring on a missing one,
/// gathers every check, and renders the report. Returns `true` when
/// every check passes and `false` when at least one row is FAIL.
/// The boolean is returned, not bailed, so the call site can map an
/// expected "not ready" health outcome to a non-zero exit code
/// without adding an extra error line on top of the table the
/// renderer already wrote.
pub async fn run(
    selection: &LibrarySelection,
    json: bool,
    runtime_dir: Option<&Path>,
) -> Result<bool> {
    let report = gather(selection, runtime_dir).await;
    if json {
        render_json(&report);
    } else {
        render_text(&report);
    }
    Ok(!report.has_failures())
}

/// Render a [`Report`] previously returned by the control-plane
/// `doctor.gather` RPC. The CLI-side `bookrack doctor` client calls
/// this to keep the text/JSON output identical between the
/// daemon-running and daemon-not-running paths.
pub fn render_value(value: &serde_json::Value, json: bool) -> Result<bool> {
    let report: Report =
        serde_json::from_value(value.clone()).context("decode doctor.gather response")?;
    if json {
        render_json(&report);
    } else {
        render_text(&report);
    }
    Ok(!report.has_failures())
}

/// Who is producing a report, and what that vantage point can see.
///
/// The two differ in shape, not only in detail: a daemon reports on the
/// reranker backend it supervises and the MCP address it actually
/// bound, where the in-process path can only ask about the configured
/// one. The report says which one produced it, so two runs on one
/// machine that disagree are readable rather than mysterious.
pub enum Reporter<'a> {
    /// The daemon serving the library answered `doctor.gather`.
    Daemon {
        /// The reranker backends the daemon runs for its libraries.
        rerank_slots: Option<&'a crate::rerank_slots::RerankSlots>,
        /// The MCP address this daemon bound.
        mcp_addr: &'a str,
        /// The control socket a client reached it on.
        control_socket: Option<&'a Path>,
    },
    /// The binary gathered the report itself, no daemon answering.
    InProcess {
        /// Where to look for a session lock, so the row can tell "no
        /// daemon" from "a daemon is up but did not answer".
        runtime_dir: Option<&'a Path>,
    },
}

/// Which library a report covers.
///
/// The library-level rows — the data root, `config.toml`, the stores,
/// open runs, free disk, the embed model, the reranker artifacts — are
/// about one library, and a report that names none leaves them out
/// rather than failing them. The process rows and the registry's are
/// there in all three.
pub enum LibraryTarget {
    /// A library resolved; the library-level rows are about it.
    Resolved(Arc<Config>),
    /// A library was selected and did not resolve; the data-root row
    /// states why, and the library-level rows that need a root are
    /// left out.
    Failed(ConfigError),
    /// No library was named.
    Unnamed,
}

impl LibraryTarget {
    /// The target `selection` resolves to in this process, against the
    /// environment `daemon` was resolved from. A selection that names
    /// no library is [`LibraryTarget::Unnamed`]; a name that does not
    /// resolve is [`LibraryTarget::Failed`].
    pub fn resolve(selection: &LibrarySelection, daemon: &DaemonConfig) -> Self {
        let Some(name) = selection.library.as_deref() else {
            return Self::Unnamed;
        };
        // root identity: read-only; the report probes and writes nothing
        match Config::resolve(name, daemon) {
            Ok(cfg) => Self::Resolved(Arc::new(cfg)),
            Err(err) => Self::Failed(err),
        }
    }

    /// The resolved configuration, when there is one.
    pub fn config(&self) -> Option<&Config> {
        match self {
            Self::Resolved(cfg) => Some(cfg),
            Self::Failed(_) | Self::Unnamed => None,
        }
    }
}

/// Build a [`Report`] for the given selection, gathered in-process.
/// Pure over its inputs in the sense that every observation is fresh —
/// there is no in-process cache to invalidate between successive calls.
///
/// The process-level values — the backends, the MCP address, the state
/// directory — are the ones a daemon started from this environment
/// would resolve.
pub async fn gather(selection: &LibrarySelection, runtime_dir: Option<&Path>) -> Report {
    let daemon = DaemonConfig::resolve(&EnvSnapshot::capture(), &DaemonFlags::default());
    gather_with(
        LibraryTarget::resolve(selection, &daemon),
        &daemon,
        Reporter::InProcess { runtime_dir },
    )
    .await
}

/// [`gather`] over an already-resolved target, from a named vantage
/// point; see [`Reporter`]. The daemon passes the selected library
/// handle's own configuration, so the library-level rows are about that
/// library and not about whatever a fresh resolve would find; the
/// in-process path resolves the selection and passes the outcome,
/// failure included, so a broken configuration is a row. `daemon` is
/// the process-level configuration the report is about: a daemon passes
/// the one it was started with.
///
/// With [`LibraryTarget::Unnamed`] the embed backend is probed for
/// reachability alone, and a backend that does not answer is a warning:
/// no library has said which model it embeds with, and nothing embeds
/// until one is served.
pub async fn gather_with(
    target: LibraryTarget,
    daemon: &DaemonConfig,
    reporter: Reporter<'_>,
) -> Report {
    let mut rows = Vec::new();
    let (rerank_slots, served_mcp_addr) = match &reporter {
        Reporter::Daemon {
            rerank_slots,
            mcp_addr,
            ..
        } => (*rerank_slots, Some(*mcp_addr)),
        Reporter::InProcess { .. } => (None, None),
    };

    // One read feeds every registry-backed row, so they can never
    // disagree about what the registry says.
    // root identity: registry
    let listed = list_libraries_with_notices();
    let notices = match &listed {
        Ok(Some(loaded)) => loaded.notices.clone(),
        Ok(None) | Err(_) => Vec::new(),
    };
    let registry = probe_registry(listed.map(|loaded| loaded.map(|loaded| loaded.entries)));

    let unnamed = matches!(target, LibraryTarget::Unnamed);
    push_reporter_row(&mut rows, &reporter);
    let cfg = push_data_root_row(&mut rows, target);
    push_pdfium_row(&mut rows);
    push_fd_limit_row(&mut rows, &reporter);
    push_retired_variables_row(&mut rows, daemon.retired_seen());
    if let Some(cfg) = &cfg {
        push_identity_row(&mut rows, cfg, &registry);
        push_root_config_row(&mut rows, cfg.config_notices(), daemon);
        push_store_rows(&mut rows, cfg);
        push_orphan_row(&mut rows, cfg);
        push_open_runs_row(&mut rows, cfg);
        push_disk_free_row(&mut rows, cfg);
    }
    push_daemon_state_rows(&mut rows, daemon);
    push_registry_consistency_rows(&mut rows, &registry);
    push_registry_notice_row(&mut rows, &notices);
    push_index_profile_coherence_rows(&mut rows, &registry);
    if unnamed {
        push_ollama_reachability_row(&mut rows, &daemon.ollama_url).await;
    } else {
        let embed_model = embed_model_for_probe(cfg.as_deref());
        push_ollama_rows(&mut rows, &daemon.ollama_url, &embed_model).await;
    }
    match (&cfg, rerank_slots) {
        (Some(_), _) => {
            push_reranker_rows(&mut rows, cfg.as_deref(), daemon, rerank_slots).await;
        }
        (None, Some(slots)) if unnamed => rows.extend(backend_rows(&slots.backends().await)),
        (None, _) => {}
    }
    push_mcp_endpoint_row(&mut rows, served_mcp_addr, daemon).await;

    Report { rows }
}

/// Outcome of one envelope-rename run, surfaced verbatim through the
/// CLI text and JSON renderers so an operator can audit what moved.
#[derive(Debug, Clone, Default, Serialize)]
pub struct RenameReport {
    /// `true` when no rename was actually performed; the `renamed`
    /// list then carries the plan that a real run would have applied.
    pub dry_run: bool,
    /// Per-file plan or applied move, in scan order.
    pub renamed: Vec<RenameAction>,
    /// Number of files skipped because their basename already carried
    /// a `book-` or `paper-` prefix.
    pub already_prefixed: usize,
    /// Per-file failures, in scan order. A failure on one file does
    /// not stop the rest of the batch.
    pub failures: Vec<RenameFailure>,
    /// Per-file moves not carried out because a file already holds the
    /// kinded name, in scan order. Neither file is touched: a rename
    /// would replace the kinded file with the legacy one.
    pub target_exists: Vec<RenameAction>,
}

impl RenameReport {
    /// `true` iff any file failed to rename.
    pub fn has_failures(&self) -> bool {
        !self.failures.is_empty()
    }
}

/// One envelope to move from its legacy basename to its kinded one.
#[derive(Debug, Clone, Serialize)]
pub struct RenameAction {
    pub kind: String,
    pub from: String,
    pub to: String,
}

/// One envelope that could not be moved.
#[derive(Debug, Clone, Serialize)]
pub struct RenameFailure {
    pub path: String,
    pub error: String,
}

/// Walk the books and papers opaque stores, migrate legacy-named
/// envelopes (`{intake_id}.bookrack-extraction.v2.json`) to the
/// kinded form produced by `envelope_filename(kind, intake_id)`.
/// Files already carrying a `book-` or `paper-` prefix are skipped;
/// the operation is idempotent. A legacy file whose kinded name is
/// already taken is left in place beside it and listed under
/// [`RenameReport::target_exists`].
///
/// With `dry_run = true` the plan is computed and returned without
/// touching the disk. The caller judges `cfg`'s root before it calls.
pub fn rename_envelopes(cfg: &Config, dry_run: bool) -> RenameReport {
    rename_envelopes_in(&cfg.books_dir(), &cfg.papers_dir(), dry_run)
}

/// Pure, sync core of [`rename_envelopes`]: scans the two given
/// directories and returns the report. Exposed for tests that drive
/// the rename without going through config resolution.
pub fn rename_envelopes_in(
    books_dir: &std::path::Path,
    papers_dir: &std::path::Path,
    dry_run: bool,
) -> RenameReport {
    let mut report = RenameReport {
        dry_run,
        ..Default::default()
    };
    scan_envelopes(
        books_dir,
        bookrack_core::ItemKind::Book,
        dry_run,
        &mut report,
    );
    scan_envelopes(
        papers_dir,
        bookrack_core::ItemKind::Paper,
        dry_run,
        &mut report,
    );
    report
}

fn scan_envelopes(
    dir: &std::path::Path,
    kind: bookrack_core::ItemKind,
    dry_run: bool,
    report: &mut RenameReport,
) {
    let read = match std::fs::read_dir(dir) {
        Ok(r) => r,
        // A missing opaque store is a non-event: nothing to migrate.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        Err(e) => {
            report.failures.push(RenameFailure {
                path: dir.display().to_string(),
                error: format!("read dir: {e}"),
            });
            return;
        }
    };
    let mut entries: Vec<std::path::PathBuf> = read
        .filter_map(|r| r.ok())
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with(bookrack_ops::envelope::ENVELOPE_FILE_SUFFIX))
        })
        .collect();
    // Deterministic order so `--dry-run` and the real run agree.
    entries.sort();

    for from in entries {
        let basename = match from.file_name().and_then(|n| n.to_str()) {
            Some(s) => s,
            None => continue,
        };
        if basename.starts_with("book-") || basename.starts_with("paper-") {
            report.already_prefixed += 1;
            continue;
        }
        let intake_id = match bookrack_ops::envelope::parse_envelope_filename(basename) {
            Some(name) if name.kind.is_none() => name.intake_id,
            _ => continue,
        };
        let to_name = bookrack_ops::envelope::envelope_filename(kind, intake_id);
        let to = from.with_file_name(&to_name);
        let action = RenameAction {
            kind: kind.as_scope_str().to_string(),
            from: from.display().to_string(),
            to: to.display().to_string(),
        };
        // `rename` replaces an existing target. A taken name, a dangling
        // link included, is reported and both files are left as they are;
        // the check and the rename are two calls, not one atomic step.
        if std::fs::symlink_metadata(&to).is_ok() {
            report.target_exists.push(action);
            continue;
        }

        report.renamed.push(action);
        if !dry_run && let Err(e) = std::fs::rename(&from, &to) {
            let last = report.renamed.pop().expect("pushed above");
            report.failures.push(RenameFailure {
                path: last.from,
                error: format!("rename: {e}"),
            });
        }
    }
}

/// Render a [`RenameReport`] to the operator. The text view matches
/// the style of the other doctor outputs (label, value, status); the
/// JSON view emits the report verbatim.
pub fn render_rename_report(report: &RenameReport, json: bool) {
    if json {
        let v = serde_json::to_string_pretty(report).unwrap_or_else(|_| "{}".to_string());
        println!("{v}");
        return;
    }
    let mode = if report.dry_run { "(plan)" } else { "" };
    println!(
        "envelope rename {mode}: {} planned, {} already prefixed, {} skipped, {} failed",
        report.renamed.len(),
        report.already_prefixed,
        report.target_exists.len(),
        report.failures.len(),
    );
    for action in &report.renamed {
        let verb = if report.dry_run {
            "would rename"
        } else {
            "renamed"
        };
        println!(
            "  {verb} [{kind}] {from}  ->  {to}",
            kind = action.kind,
            from = action.from,
            to = action.to,
        );
    }
    for action in &report.target_exists {
        println!(
            "  SKIPPED [{kind}] {from}  ->  {to} (a file already has the new name)",
            kind = action.kind,
            from = action.from,
            to = action.to,
        );
    }
    for failure in &report.failures {
        println!("  FAILED {} ({})", failure.path, failure.error);
    }
}

/// The data-root row for `target`, and the configuration the
/// library-level rows read. An unnamed target has no root to report on
/// and adds no row.
fn push_data_root_row(rows: &mut Vec<Row>, target: LibraryTarget) -> Option<Arc<Config>> {
    match target {
        LibraryTarget::Unnamed => None,
        LibraryTarget::Resolved(cfg) => {
            let value = cfg.data_dir().display().to_string();
            let source = resolution_source_label(cfg.source());
            let status = data_root_status(source, enclosing_app_bundle(cfg.data_dir()).as_deref());
            rows.push(Row {
                label: "data root".to_string(),
                value,
                status,
            });
            Some(cfg)
        }
        LibraryTarget::Failed(e) => {
            rows.push(Row {
                label: "data root".to_string(),
                value: "(unresolved)".to_string(),
                status: Status::Fail {
                    note: format!("{e}"),
                },
            });
            None
        }
    }
}

/// Judge the resolved data root. `bundle` is the macOS application
/// bundle the root sits inside, if any; the wizard refuses such a path,
/// so this is the only surface that reaches a root established before
/// the guard existed: a bundled root loses the library outright on the
/// next upgrade.
fn data_root_status(source: &str, bundle: Option<&Path>) -> Status {
    match bundle {
        Some(bundle) => Status::Warn {
            note: format!(
                "the data root sits inside the application bundle {}; upgrading \
                 replaces the whole bundle, and every book, index, and log under \
                 it goes with it -- move the root outside the bundle, then point \
                 the library at it with `bookrack libraries add <name> <path> --repoint`",
                bundle.display(),
            ),
        },
        None => Status::Ok {
            note: Some(format!("resolved via {source}")),
        },
    }
}

fn push_pdfium_row(rows: &mut Vec<Row>) {
    let filename = pdfium_library_filename();
    let location = locate_pdfium(bookrack_ops::pdfium_pin::PDFIUM_RELEASE_TAG);
    let flat = bookrack_config::pdfium_managed_root()
        .map(|root| root.join(filename))
        .filter(|path| path.is_file());
    rows.push(pdfium_row(filename, location, flat));
}

/// The `PDFium library` row for the outcome of the search. `flat` is a
/// library file sitting directly under the managed root, where builds
/// before 0.14.0 installed it; the search never reads it, so the row
/// names it for what it is whichever way the search went.
fn pdfium_row(
    filename: &str,
    location: bookrack_config::PdfiumLocation,
    flat: Option<std::path::PathBuf>,
) -> Row {
    let flat_note = flat.map(|path| {
        format!(
            "{} is the copy builds before 0.14.0 installed; this build does not load it, \
             and once no such build is left it can be deleted -- the file alone, not the \
             directory",
            path.display()
        )
    });
    match location.dir {
        Some(dir) => Row {
            label: "PDFium library".to_string(),
            value: dir.join(filename).display().to_string(),
            status: Status::Ok { note: flat_note },
        },
        None => {
            let searched = location
                .probed
                .iter()
                .map(|d| d.display().to_string())
                .collect::<Vec<_>>()
                .join(", ");
            let install =
                format!("run `bookrack setup pdfium` to install the pinned build of {filename}");
            Row {
                label: "PDFium library".to_string(),
                value: format!("(missing) searched {searched}"),
                status: Status::Fail {
                    note: match flat_note {
                        Some(flat) => format!("{install}; {flat}"),
                        None => install,
                    },
                },
            }
        }
    }
}

/// Report the soft `RLIMIT_NOFILE` after attempting the same raise the
/// daemon performs at startup, so the row shows the limit a daemon
/// launched from this environment would actually run with. Gathered
/// inside the daemon, the row also counts the descriptors the daemon
/// holds; the in-process path has no daemon's descriptors to count.
fn push_fd_limit_row(rows: &mut Vec<Row>, reporter: &Reporter<'_>) {
    let usage = match reporter {
        Reporter::Daemon { .. } => Some(crate::rlimit::FdUsage::current()),
        Reporter::InProcess { .. } => None,
    };
    rows.push(fd_limit_row(crate::rlimit::raise_nofile(), usage));
}

/// The `fd limit` row for the outcome of the raise and, gathered inside
/// the daemon, the daemon's own descriptor count. High pressure outranks
/// a limit below target: it is the condition already reached, and the
/// one a restart clears.
fn fd_limit_row(
    raised: std::io::Result<Option<u64>>,
    usage: Option<crate::rlimit::FdUsage>,
) -> Row {
    use crate::rlimit::{FD_PRESSURE_PERCENT, FdPressure, NOFILE_TARGET};

    let limit = match &raised {
        Ok(None) => "unlimited".to_string(),
        Ok(Some(soft)) => soft.to_string(),
        Err(_) => "(unknown)".to_string(),
    };
    let value = match (usage.and_then(|u| u.open), &raised) {
        (Some(open), Ok(Some(soft))) => format!("{open} of {soft} open"),
        (Some(open), Ok(None)) => format!("{open} open, unlimited"),
        (Some(open), Err(_)) => format!("{open} open, limit (unknown)"),
        (None, _) => limit,
    };
    let status = match (&raised, usage) {
        (_, Some(u)) if u.pressure == FdPressure::High => Status::Warn {
            note: format!(
                "at or above {FD_PRESSURE_PERCENT}% of the soft limit; ingests into a library \
                 with a vector index accumulate descriptors -- restart the daemon \
                 (`bookrack quit`, then `bookrack run`) to release them"
            ),
        },
        (Err(e), _) => Status::Warn {
            note: format!("could not raise RLIMIT_NOFILE: {e}"),
        },
        (Ok(Some(soft)), _) if *soft < NOFILE_TARGET => Status::Warn {
            note: format!(
                "below {NOFILE_TARGET}; a large ingest batch may hit `Too many open files`"
            ),
        },
        (Ok(_), Some(u)) if u.pressure == FdPressure::Unknown => Status::Ok {
            note: Some("could not count the daemon's open descriptors".to_string()),
        },
        (Ok(_), _) => Status::Ok { note: None },
    };
    Row {
        label: "fd limit".to_string(),
        value,
        status,
    }
}

/// State which vantage point produced this report, and — from the
/// in-process one — whether a daemon is nonetheless holding the session
/// lock. That combination is the one an operator cannot otherwise see:
/// a daemon that is up but did not answer produces a report of a
/// different shape than the one that daemon would have written.
fn push_reporter_row(rows: &mut Vec<Row>, reporter: &Reporter<'_>) {
    let label = "report by".to_string();
    let runtime_dir = match reporter {
        Reporter::Daemon { control_socket, .. } => {
            rows.push(Row {
                label,
                value: "the running daemon".to_string(),
                status: Status::Ok {
                    note: control_socket.map(|s| format!("control socket {}", s.display())),
                },
            });
            return;
        }
        Reporter::InProcess { runtime_dir } => *runtime_dir,
    };
    let (value, status) = match session_lock_holder(runtime_dir) {
        Ok(Some(pid)) => (
            "this process".to_string(),
            Status::Warn {
                note: format!(
                    "a daemon holds the session lock (pid {pid}) but did not answer, so this \
                     report covers the configured MCP address rather than the one that daemon \
                     bound, and omits the reranker backend it supervises"
                ),
            },
        ),
        Ok(None) => (
            "this process".to_string(),
            Status::Ok {
                note: Some("no daemon is running".to_string()),
            },
        ),
        Err(reason) => (
            "this process".to_string(),
            Status::Ok {
                note: Some(format!(
                    "could not tell whether a daemon is running: {reason}"
                )),
            },
        ),
    };
    rows.push(Row {
        label,
        value,
        status,
    });
}

/// The pid recorded in a held session lock under `runtime_dir`, or
/// `None` when no lock is held. A lock left behind by a crashed daemon
/// is not held, so it reports as no daemon — the same reading
/// `bookrack status` takes.
fn session_lock_holder(runtime_dir: Option<&Path>) -> Result<Option<u32>, String> {
    let (_, info) =
        bookrack_session::inspect_session_lock(runtime_dir).map_err(|e| format!("{e}"))?;
    Ok(info.map(|i| i.pid))
}

/// The daemon's own state directory and the queue snapshot inside it.
/// Neither hangs off a data root — one daemon process owns one of each
/// however many libraries it serves — so nothing in the per-library
/// rows above covers them. A snapshot that cannot be parsed is a
/// failure the daemon would otherwise report only at its next start,
/// which is exactly when an operator is least equipped to read it.
fn push_daemon_state_rows(rows: &mut Vec<Row>, daemon: &DaemonConfig) {
    let dir = match daemon.require_daemon_state_dir() {
        Ok(dir) => dir,
        Err(e) => {
            rows.push(Row {
                label: "daemon state".to_string(),
                value: "(unresolved)".to_string(),
                status: Status::Fail {
                    note: format!(
                        "{e}; the daemon writes its queue snapshot and logs there and \
                         cannot start without it"
                    ),
                },
            });
            return;
        }
    };
    let queue_path = dir.join("queue.json");
    rows.push(Row {
        label: "daemon state".to_string(),
        value: dir.display().to_string(),
        status: if dir.exists() {
            Status::Ok { note: None }
        } else {
            Status::Ok {
                note: Some("not created yet; the first `bookrack run` creates it".to_string()),
            }
        },
    });
    rows.push(queue_snapshot_row(
        &queue_path,
        crate::queue::load(&queue_path),
    ));
}

/// Grade the queue snapshot from the same read the daemon performs at
/// start-up. A missing file is the normal state of a library nothing
/// has been queued on, and `load` reports it as an empty queue; an
/// unparseable one is what the daemon refuses to start on.
///
/// A document from a newer binary fails with its own repair rather than
/// the unparseable one's: the file is intact and the version that wrote
/// it still reads every job in it, so removing it is a loss and running
/// that version is not.
fn queue_snapshot_row(
    path: &std::path::Path,
    loaded: Result<crate::queue::QueueState, crate::queue::QueueLoadError>,
) -> Row {
    let label = "queue snapshot".to_string();
    match loaded {
        Ok(_) if !path.exists() => Row {
            label,
            value: "(absent)".to_string(),
            status: Status::Ok {
                note: Some("nothing has been queued yet".to_string()),
            },
        },
        Ok(state) => Row {
            label,
            value: format!("{} job(s)", state.jobs.len()),
            status: Status::Ok { note: None },
        },
        Err(crate::queue::QueueLoadError::SchemaTooNew {
            found, expected, ..
        }) => Row {
            label,
            value: format!("schema version {found}"),
            status: Status::Fail {
                note: format!(
                    "written by a newer version of bookrack; this binary reads version \
                     {expected} and the daemon will not come up against it. Run the newer \
                     version, or move the file aside to start with an empty queue"
                ),
            },
        },
        Err(reason) => Row {
            label,
            value: path.display().to_string(),
            status: Status::Fail {
                note: format!(
                    "{reason}; the daemon reads this at start-up and will not come up until \
                     the file is repaired or removed"
                ),
            },
        },
    }
}

/// Free space below which the row warns. Chosen against what an
/// install still has ahead of it: the reranker artifacts alone are
/// several hundred megabytes, and an index grows with every ingest.
// setting: doctor.disk_free_floor
pub const DISK_FREE_FLOOR: u64 = 2 * 1024 * 1024 * 1024;

/// Report free space on the filesystem holding the data root. A store
/// row says a database is there; nothing else says whether the next
/// ingest, index rebuild, or managed download has room to land.
fn push_disk_free_row(rows: &mut Vec<Row>, cfg: &Config) {
    let label = "disk free".to_string();
    match fs2::available_space(cfg.data_dir()) {
        Ok(free) if free >= DISK_FREE_FLOOR => rows.push(Row {
            label,
            value: bytes_human(free),
            status: Status::Ok { note: None },
        }),
        Ok(free) => rows.push(Row {
            label,
            value: bytes_human(free),
            status: Status::Warn {
                note: format!(
                    "below {} on the volume holding the data root; an ingest, an index \
                     rebuild, or `bookrack setup reranker` may run out of room",
                    bytes_human(DISK_FREE_FLOOR)
                ),
            },
        }),
        Err(e) => rows.push(Row {
            label,
            value: "(unknown)".to_string(),
            status: Status::Warn {
                note: format!("could not read free space on the data root: {e}"),
            },
        }),
    }
}

/// Report the registry's open runs, separating the ones still owned by
/// a live process from the ones whose owner died before the row could
/// be closed. An abandoned row is not damage — no data is wrong and no
/// command's exit code changed — but it reads in `bookrack runs list`
/// exactly like a run in flight, and nothing else ever revisits it.
fn push_open_runs_row(rows: &mut Vec<Row>, cfg: &Config) {
    rows.push(open_runs_row(&crate::open_runs::survey(cfg)));
}

/// Word one survey as a row. Pure, so the wording of each case is
/// tested without a data root behind it.
fn open_runs_row(survey: &crate::open_runs::OpenRunSurvey) -> Row {
    let label = "pipeline runs".to_string();
    let abandoned = survey.abandoned().count();
    let held = survey.held();
    let unjudged = survey.unjudged();
    let value = if survey.runs.is_empty() {
        "none open".to_string()
    } else {
        format!(
            "{} open ({held} running, {abandoned} abandoned)",
            survey.runs.len()
        )
    };
    let partial = (!survey.unreadable.is_empty()).then(|| {
        let names: Vec<String> = survey
            .unreadable
            .iter()
            .map(|(path, reason)| format!("{}: {reason}", path.display()))
            .collect();
        format!(
            "The count is partial; one catalog could not be read ({}). See its own row above.",
            names.join("; ")
        )
    });
    let unjudged_note = (unjudged > 0).then(|| {
        format!(
            "{unjudged} open run(s) kept no liveness record, so neither verdict applies to them; \
             runs opened before this version have none."
        )
    });
    let mut notes: Vec<String> = Vec::new();
    if abandoned > 0 {
        notes.push(format!(
            "{abandoned} run(s) are still marked running but no process owns them any more. \
             Close them with `bookrack doctor --close-abandoned-runs`."
        ));
    }
    notes.extend(unjudged_note);
    notes.extend(partial);
    let note = notes.join(" ");
    Row {
        label,
        value,
        status: if abandoned > 0 {
            Status::Warn { note }
        } else if note.is_empty() {
            Status::Ok { note: None }
        } else {
            Status::Ok { note: Some(note) }
        },
    }
}

/// What a retired endpoint key in a library's `config.toml` held,
/// against what the daemon resolved for the same endpoint.
///
/// `Some(true)` when the two agree, so deleting the line changes
/// nothing; `Some(false)` when the library used to name another
/// endpoint than the one now in use; `None` for every other notice.
pub(crate) fn retired_endpoint_agrees(
    notice: &ConfigNotice,
    daemon: &DaemonConfig,
) -> Option<bool> {
    let ConfigNotice::Retired { key, value, .. } = notice else {
        return None;
    };
    match key.as_str() {
        "ollama_url" => Some(value.trim() == daemon.ollama_url),
        "reranker.url" => Some(daemon.reranker.url.as_deref() == Some(value.trim())),
        _ => None,
    }
}

/// The endpoint the daemon resolved for a retired endpoint key, worded
/// for a sentence.
pub(crate) fn daemon_endpoint_for(key: &str, daemon: &DaemonConfig) -> String {
    match key {
        "reranker.url" => daemon
            .reranker
            .url
            .clone()
            .unwrap_or_else(|| "a server it supervises itself".to_string()),
        _ => daemon.ollama_url.clone(),
    }
}

/// The `config.toml` row: the keys the library's file carries that
/// this build does not resolve. Always present, so a clean file reads
/// as checked.
///
/// A retired endpoint key that names the endpoint `daemon` resolved
/// anyway is a line to delete and nothing more, so it alone leaves the
/// row at OK. One that names a different endpoint is a warning that
/// states both: the library used to reach another backend.
fn push_root_config_row(rows: &mut Vec<Row>, notices: &[ConfigNotice], daemon: &DaemonConfig) {
    let mut warns = false;
    let each: Vec<String> = notices
        .iter()
        .map(
            |notice| match (notice, retired_endpoint_agrees(notice, daemon)) {
                (ConfigNotice::Retired { key, help, .. }, Some(true)) => {
                    format!("`{key}` is retired and names the endpoint already in use: {help}")
                }
                (ConfigNotice::Retired { key, help, value }, Some(false)) => {
                    warns = true;
                    format!(
                        "`{key}` is retired: the file says {value}, the daemon uses {}; {help}",
                        daemon_endpoint_for(key, daemon)
                    )
                }
                (ConfigNotice::Retired { key, help, .. }, None) => {
                    warns = true;
                    format!("`{key}` is retired: {help}")
                }
                (ConfigNotice::Unknown { key }, _) => {
                    warns = true;
                    format!("`{key}` is not a key this build reads")
                }
            },
        )
        .collect();
    let status = if warns {
        Status::Warn {
            note: each.join("; "),
        }
    } else {
        Status::Ok {
            note: (!each.is_empty()).then(|| each.join("; ")),
        }
    };
    let value = match notices.len() {
        0 => "every key resolves".to_string(),
        1 => "1 key ignored".to_string(),
        n => format!("{n} keys ignored"),
    };
    rows.push(Row {
        label: "config.toml".to_string(),
        value,
        status,
    });
}

/// The retired variables this process carries, each ignored. The row
/// appears only when there is one to name.
fn push_retired_variables_row(rows: &mut Vec<Row>, seen: &[bookrack_config::RetiredVariable]) {
    if seen.is_empty() {
        return;
    }
    let names: Vec<&str> = seen.iter().map(|var| var.name).collect();
    let each: Vec<String> = seen
        .iter()
        .map(|var| format!("{} is ignored: {}", var.name, var.help))
        .collect();
    rows.push(Row {
        label: "retired variables".to_string(),
        value: names.join(", "),
        status: Status::Warn {
            note: each.join("; "),
        },
    });
}

/// What a missing store means for the library it belongs to.
enum Absent {
    /// The library is expected to carry it, so its absence is a
    /// warning: something the operator meant to have is not there.
    Expected(String),
    /// Normal for a library that does not use that pipeline. The row
    /// still appears, saying the store was looked for and found
    /// missing — "checked and legitimately absent" and "never checked"
    /// are different answers.
    Optional(String),
}

/// Every store under the resolved data root, in a fixed order: present
/// or not, and — when present — whether it opens through its read-only
/// door. See [`probe_library_stores`] for why opening one is safe
/// beside a daemon.
///
/// A vector store is expected exactly when its pipeline's corpus is
/// there: content that is ingested but not indexed is unsearchable,
/// while both absent is a library that pipeline was never used for.
fn push_store_rows(rows: &mut Vec<Row>, cfg: &Config) {
    const BOOKS_ABSENT: &str = "no books ingested yet; the first `bookrack ingest` creates it";
    const PAPERS_ABSENT: &str = "no papers ingested yet; the first `bookrack glean` creates it";
    let on = library_flag(cfg.library());
    let stores = probe_library_stores(cfg);

    let books_index = if stores.books.corpus.is_absent() {
        Absent::Optional("no vector index built yet; ingesting books builds one".to_string())
    } else {
        Absent::Expected(format!(
            "books are ingested but no vector index is built; run `bookrack vectors rebuild{on}`"
        ))
    };
    let papers_index = if stores.papers.corpus.is_absent() {
        Absent::Optional("no paper vector index built yet; ingesting papers builds one".to_string())
    } else {
        Absent::Expected(format!(
            "papers are ingested but no vector index is built; run \
             `bookrack papers vectors rebuild{on}`"
        ))
    };

    rows.push(store_row(
        "catalog.db",
        &cfg.catalog_db(),
        stores.books.catalog,
        Absent::Expected(BOOKS_ABSENT.to_string()),
    ));
    rows.push(store_row(
        "corpus.db",
        &cfg.corpus_db(),
        stores.books.corpus,
        Absent::Expected(BOOKS_ABSENT.to_string()),
    ));
    rows.push(store_row(
        "lancedb/",
        &cfg.lancedb_dir(),
        stores.books.vectors_meta,
        books_index,
    ));
    rows.push(store_row(
        "papers_catalog.db",
        &cfg.papers_catalog_db(),
        stores.papers.catalog,
        Absent::Optional(PAPERS_ABSENT.to_string()),
    ));
    rows.push(store_row(
        "papers_corpus.db",
        &cfg.papers_corpus_db(),
        stores.papers.corpus,
        Absent::Optional(PAPERS_ABSENT.to_string()),
    ));
    rows.push(store_row(
        "lancedb_papers/",
        &cfg.papers_lancedb_dir(),
        stores.papers.vectors_meta,
        papers_index,
    ));
    rows.push(store_row(
        "reference.db",
        &cfg.reference_db(),
        stores.reference,
        Absent::Optional(
            "no reference books distilled yet; `bookrack distill build` creates it".to_string(),
        ),
    ));
    rows.push(backup_dir_row(
        &cfg.backup_dir(),
        !same_path(&cfg.backup_dir(), &cfg.data_dir().join("backup")),
    ));
}

/// Derived data neither catalog accounts for: the corpus partitions,
/// pipeline-state rows, and envelopes whose intake row is gone, as
/// `bookrack verify` lists them. A removal interleaved with a write to
/// the same item leaves them behind; every store still opens, so no
/// store row shows them.
fn push_orphan_row(rows: &mut Vec<Row>, cfg: &Config) {
    rows.push(orphan_row(&build_verify_report(cfg)));
}

/// Word the orphan lists of one verify report as a row. Pure, so each
/// wording case is tested without a data root behind it.
fn orphan_row(report: &VerifyReport) -> Row {
    let mut items = 0;
    let mut found: Vec<String> = Vec::new();
    let mut unfinished: Vec<String> = Vec::new();
    let mut partial: Vec<&str> = Vec::new();
    for (side, findings) in [("books", &report.books), ("papers", &report.papers)] {
        let lists = [
            ("corpus partitions", &findings.orphan_corpus_partitions),
            ("state rows", &findings.orphan_item_states),
            ("envelopes", &findings.orphan_envelopes),
        ];
        let named: Vec<String> = lists
            .iter()
            .filter_map(|(what, ids)| match ids.as_deref() {
                Some(ids) if !ids.is_empty() => Some(format!("{what} {}", id_list(ids))),
                _ => None,
            })
            .collect();
        let distinct: std::collections::BTreeSet<i64> = lists
            .iter()
            .flat_map(|(_, ids)| ids.iter().flatten().copied())
            .collect();
        items += distinct.len();
        if !named.is_empty() {
            found.push(format!("{side}: {}", named.join("; ")));
        }
        if let Some(reason) = &findings.orphan_scan_error {
            unfinished.push(format!("The {side} check did not finish: {reason}."));
        } else if !report.not_initialised
            && !findings.absent()
            && lists.iter().any(|(_, ids)| ids.is_none())
        {
            partial.push(side);
        }
    }

    let mut notes: Vec<String> = Vec::new();
    if !found.is_empty() {
        notes.push(format!(
            "{}. No intake row names these, so `list` does not show them and `remove` \
             cannot reach them; no command removes them.",
            found.join(". ")
        ));
    }
    notes.extend(unfinished.iter().cloned());
    if !partial.is_empty() {
        notes.push(format!(
            "The {} check is partial: a store it compares is missing or did not open. \
             See its own row above.",
            partial.join(" and ")
        ));
    }
    let note = notes.join(" ");
    let value = if items > 0 {
        format!("{items} item(s) with no intake")
    } else if partial.is_empty() && unfinished.is_empty() {
        "none".to_string()
    } else {
        "none found".to_string()
    };
    Row {
        label: "orphaned data".to_string(),
        value,
        status: if items > 0 || !unfinished.is_empty() {
            Status::Warn { note }
        } else if note.is_empty() {
            Status::Ok { note: None }
        } else {
            Status::Ok { note: Some(note) }
        },
    }
}

/// Intake ids for a note, comma-separated.
fn id_list(ids: &[i64]) -> String {
    ids.iter()
        .map(i64::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

/// Whether two paths name one location: equal as written, or equal
/// once both resolve on disk, so a symlinked or differently spelled
/// default is not reported as an override.
// Parallel implementation: same-root.
fn same_path(a: &Path, b: &Path) -> bool {
    a == b
        || match (a.canonicalize(), b.canonicalize()) {
            (Ok(a), Ok(b)) => a == b,
            _ => false,
        }
}

/// One store's row: its path and the outcome of opening it when
/// present, with the flattened cause chain when it did not open, and
/// the reading of its absence when not. The chain is what an operator
/// needs to tell a newer schema from a corrupt file.
fn store_row<T, E: std::error::Error + 'static>(
    label: &str,
    path: &std::path::Path,
    health: StoreHealth<T, E>,
    absent: Absent,
) -> Row {
    let status = match health {
        StoreHealth::Healthy(_) => Status::Ok { note: None },
        StoreHealth::Unreadable(e) => Status::Fail {
            note: bookrack_core::error_chain(&e),
        },
        StoreHealth::Absent => {
            return match absent {
                Absent::Expected(note) => Row {
                    label: label.to_string(),
                    value: "(not initialised)".to_string(),
                    status: Status::Warn { note },
                },
                Absent::Optional(note) => Row {
                    label: label.to_string(),
                    value: "(absent)".to_string(),
                    status: Status::Ok { note: Some(note) },
                },
            };
        }
    };
    Row {
        label: label.to_string(),
        value: path.display().to_string(),
        status,
    }
}

/// The ` --library <name>` a runnable command in a note carries: the
/// library's own name when the report knows it, a placeholder when it
/// does not.
fn library_flag(library: Option<&str>) -> String {
    format!(" --library {}", library.unwrap_or("<name>"))
}

/// The directory a schema migration snapshots databases into before it
/// runs. It is created on demand, so its absence is not a fault — but a
/// destination whose parent does not exist is: the backup fails at the
/// moment a migration is about to rewrite a store, which is the worst
/// moment to discover it. `overridden` says the location came from
/// `BOOKRACK_BACKUP_DIR` rather than from the data root, the case that
/// can point somewhere unrelated to the library.
fn backup_dir_row(dir: &std::path::Path, overridden: bool) -> Row {
    let label = "backup dir".to_string();
    let source = if overridden {
        " (set by BOOKRACK_BACKUP_DIR)"
    } else {
        ""
    };
    if dir.exists() {
        return Row {
            label,
            value: dir.display().to_string(),
            status: Status::Ok {
                note: (!source.is_empty()).then(|| source.trim_start().to_string()),
            },
        };
    }
    match dir.parent() {
        Some(parent) if !parent.exists() => Row {
            label,
            value: dir.display().to_string(),
            status: Status::Warn {
                note: format!(
                    "neither the directory{source} nor its parent exists, so the backup taken \
                     before a schema migration would fail"
                ),
            },
        },
        _ => Row {
            label,
            value: dir.display().to_string(),
            status: Status::Ok {
                note: Some(format!(
                    "not created yet{source}; the backup before a schema migration creates it"
                )),
            },
        },
    }
}

/// What probing a registry entry's data root for its identity manifest
/// found. Kept as a value so the drift classification is a pure function
/// a test can drive without a filesystem.
#[derive(Debug, Clone)]
enum ManifestProbe {
    /// The data root does not exist on disk.
    Missing,
    /// The data root exists but carries no identity manifest.
    NoManifest,
    /// The data root exists but its manifest could not be read.
    Unreadable(String),
    /// The manifest loaded; the uuid it records.
    Loaded { uuid: String },
}

/// Compare one registry entry against its on-disk manifest, returning the
/// drift note when they disagree, or `None` when consistent. A name
/// alias and a kind override are legal (04's registration rules), so only
/// a stale uuid cache, a missing root, or an unreadable manifest is
/// flagged — the registry caches the uuid, so a mismatch there is the
/// signal that the cache is stale.
fn registry_entry_issue(entry: &LibraryEntry, probe: &ManifestProbe) -> Option<String> {
    let root = entry.data_dir.display();
    match probe {
        ManifestProbe::Missing => Some(format!(
            "'{}' data root {root} not found (moved, or an unmounted volume)",
            entry.name
        )),
        ManifestProbe::Unreadable(reason) => Some(format!(
            "'{}' identity manifest at {root} is unreadable (corrupt, or an unmounted volume): {reason}",
            entry.name
        )),
        ManifestProbe::NoManifest => match crate::identity_check::bare_root(&entry.data_dir) {
            BareRoot::Empty => Some(format!(
                "'{}' data root {root} carries neither an identity manifest nor library data \
                 (an unmounted volume?); reconnect the volume that holds it",
                entry.name
            )),
            BareRoot::Lost => Some(format!(
                "'{}' data root {root} holds library data but its identity manifest is missing; \
                 `bookrack libraries reissue {}` rewrites it from the registry",
                entry.name, entry.name
            )),
            // Served unverified: the library-level identity row says so.
            BareRoot::ReadOnly => None,
        },
        ManifestProbe::Loaded { uuid } => entry
            .uuid
            .as_deref()
            .filter(|cached| *cached != uuid)
            .map(|cached| {
                format!(
                    "'{}' registry uuid {} is stale; the manifest at {root} records {}. \
                     Re-register to refresh the cache",
                    entry.name,
                    short(cached),
                    short(uuid),
                )
            }),
    }
}

/// One warning row when the library `cfg` resolves is served from a
/// read-only root that carries no identity manifest: nothing checks it
/// is the library the registry names. No row otherwise — every other
/// identity fault is a registry row.
fn push_identity_row(rows: &mut Vec<Row>, cfg: &Config, registry: &RegistryProbe) {
    let RegistryProbe::Entries(entries) = registry else {
        return;
    };
    let Some(entry) = cfg
        .library()
        .and_then(|name| entries.iter().find(|entry| entry.name == name))
    else {
        return;
    };
    if crate::identity_check::passes_unverified(entry, cfg.data_dir()) {
        rows.push(Row {
            label: "identity".to_string(),
            value: "unverified".to_string(),
            status: Status::Warn {
                note: format!(
                    "the read-only data root carries no {MANIFEST_FILENAME}, so nothing checks \
                     it is the library the registry names \"{}\"",
                    entry.name
                ),
            },
        });
    }
}

/// Probe a data root for its manifest, mapping the filesystem outcomes to
/// a [`ManifestProbe`].
fn probe_manifest(data_dir: &Path) -> ManifestProbe {
    if !data_dir.exists() {
        return ManifestProbe::Missing;
    }
    match load_manifest(data_dir) {
        Ok(Some(manifest)) => ManifestProbe::Loaded {
            uuid: manifest.uuid,
        },
        Ok(None) => ManifestProbe::NoManifest,
        Err(e) => ManifestProbe::Unreadable(manifest_error_reason(&e)),
    }
}

/// A compact reason string for a manifest read failure.
fn manifest_error_reason(error: &ManifestError) -> String {
    match error {
        ManifestError::Io { .. } => "cannot read the file".to_string(),
        ManifestError::Parse { .. } => "does not parse".to_string(),
        ManifestError::SchemaVersion { found, .. } => {
            format!("schema version {found} is newer than this binary")
        }
        ManifestError::NotALibrary { .. } => "not a bookrack manifest".to_string(),
    }
}

/// What resolving the library registry found. Kept as a value so the
/// two registry-backed sections classify one observation rather than
/// reading the registry once each, and so a test drives them without
/// touching the process environment.
#[derive(Debug, Clone)]
enum RegistryProbe {
    /// No registry is configured, or the file it names does not exist.
    /// The registry is optional and the write verbs create it on first
    /// use, so its absence is a fresh install rather than a fault: the
    /// consistency section states it without a warning, and the
    /// index-profile section stays silent.
    Absent,
    /// The registry resolved; the entries it lists, sorted by name.
    Entries(Vec<LibraryEntry>),
    /// The registry file is present but could not be read: its path and
    /// the compact reason.
    Unreadable { path: String, reason: String },
}

/// Map a [`list_libraries`] outcome to a [`RegistryProbe`], keeping
/// "there is no registry" and "the registry cannot be read" apart. A
/// file that does not exist joins [`RegistryProbe::Absent`] whether the
/// environment named it or it resolved as the platform default, so the
/// two states the config layer distinguishes reach the report intact.
fn probe_registry(listed: Result<Option<Vec<LibraryEntry>>, ConfigError>) -> RegistryProbe {
    match listed {
        Ok(Some(entries)) => RegistryProbe::Entries(entries),
        Ok(None) => RegistryProbe::Absent,
        Err(ConfigError::RegistryUnreadable { source, .. })
            if source.kind() == std::io::ErrorKind::NotFound =>
        {
            RegistryProbe::Absent
        }
        Err(error) => RegistryProbe::Unreadable {
            path: registry_error_path(&error),
            reason: registry_error_reason(&error),
        },
    }
}

/// The registry path a read failure names, for the row's value column.
/// Falls back to the platform default so the row still points at a
/// file when the error carries no path of its own.
fn registry_error_path(error: &ConfigError) -> String {
    match error {
        ConfigError::RegistryUnreadable { path, .. }
        | ConfigError::RegistryMalformed { path, .. } => path.display().to_string(),
        _ => default_registry_path()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "(unknown)".to_string()),
    }
}

/// A compact reason for a registry read failure, in the shape
/// [`manifest_error_reason`] uses for an identity manifest.
fn registry_error_reason(error: &ConfigError) -> String {
    match error {
        ConfigError::RegistryUnreadable { source, .. } => format!("cannot be read: {source}"),
        ConfigError::RegistryMalformed { .. } => "does not parse".to_string(),
        other => other.to_string(),
    }
}

/// Emit the registry–manifest consistency check. One WARN row per
/// drifted entry, or a single OK summary when every entry agrees with its
/// manifest. A registry that is absent or lists nothing is one OK row
/// saying so, with the command that creates the first library; one that
/// exists but cannot be read is a WARN row.
fn push_registry_consistency_rows(rows: &mut Vec<Row>, probe: &RegistryProbe) {
    let entries = match probe {
        RegistryProbe::Absent => {
            rows.push(absent_registry_row(
                bookrack_config::registry_target_path().as_deref(),
            ));
            return;
        }
        RegistryProbe::Unreadable { path, reason } => {
            rows.push(Row {
                label: "registry".to_string(),
                value: path.clone(),
                status: Status::Warn {
                    note: format!(
                        "the registry {reason}; library names cannot be resolved until it is \
                         fixed or rebuilt with `bookrack libraries scan --register`"
                    ),
                },
            });
            return;
        }
        RegistryProbe::Entries(entries) => entries,
    };
    if entries.is_empty() {
        rows.push(Row {
            label: "registry".to_string(),
            value: "0 entries".to_string(),
            status: Status::Ok {
                note: Some("no library is registered; `bookrack init` creates one".to_string()),
            },
        });
        return;
    }
    let mut clean = true;
    for entry in entries {
        let probe = probe_manifest(&entry.data_dir);
        if let Some(note) = registry_entry_issue(entry, &probe) {
            clean = false;
            rows.push(Row {
                label: "registry".to_string(),
                value: entry.name.clone(),
                status: Status::Warn { note },
            });
        }
    }
    if clean {
        rows.push(Row {
            label: "registry".to_string(),
            value: format!("{} entries", entries.len()),
            status: Status::Ok {
                note: Some("consistent with their manifests".to_string()),
            },
        });
    }
}

/// One warning row naming every key the registry carries that this
/// build ignores, when it carries any.
fn push_registry_notice_row(rows: &mut Vec<Row>, notices: &[ConfigNotice]) {
    if notices.is_empty() {
        return;
    }
    let each: Vec<String> = notices
        .iter()
        .map(|notice| match notice {
            ConfigNotice::Retired { key, help, .. } => format!("`{key}` is retired: {help}"),
            ConfigNotice::Unknown { key } => format!("`{key}` is not a key this build reads"),
        })
        .collect();
    rows.push(Row {
        label: "registry".to_string(),
        value: match notices.len() {
            1 => "1 key ignored".to_string(),
            n => format!("{n} keys ignored"),
        },
        status: Status::Warn {
            note: each.join("; "),
        },
    });
}

/// The registry row when no registry file exists. `path` is where the
/// write verbs would create it; with no location at all, nothing can
/// register a library until one is named.
fn absent_registry_row(path: Option<&Path>) -> Row {
    match path {
        Some(path) => Row {
            label: "registry".to_string(),
            value: path.display().to_string(),
            status: Status::Ok {
                note: Some("not created yet; `bookrack init` creates it".to_string()),
            },
        },
        None => Row {
            label: "registry".to_string(),
            value: "(no location)".to_string(),
            status: Status::Warn {
                note: format!(
                    "the platform config directory cannot be located; set {} to the \
                     registry file",
                    bookrack_config::REGISTRY_ENV
                ),
            },
        },
    }
}

/// The per-user index-profile directory, beside `registry.toml`.
fn index_profile_dir() -> Option<std::path::PathBuf> {
    crate::profile::user_profile_dir()
}

/// Classify one entry's index-profile reference against its resolution
/// outcome, without looking at any built index. Pure, so a test drives
/// it without a filesystem. `resolved` is `Ok(Some(embed_model, dim,
/// has_errors))` for a profile that resolved, `Ok(None)` when the name
/// does not resolve, and `Err(reason)` when the file failed to load.
/// `None` means the reference itself is sound. The stamp comparison is
/// not gated on it: any profile that resolved is compared.
fn reference_issue(
    entry_name: &str,
    profile_name: &str,
    resolved: &Result<Option<(String, u32, bool, ProfileOrigin)>, String>,
) -> Option<String> {
    match resolved {
        Err(reason) => Some(format!(
            "'{entry_name}' references index profile '{profile_name}', which failed to load: {reason}"
        )),
        Ok(None) => Some(format!(
            "'{entry_name}' references index profile '{profile_name}', which is not defined"
        )),
        Ok(Some((_, _, true, origin))) => Some(format!(
            "'{entry_name}' references index profile {}, which has validation errors \
             (run `bookrack index-profile validate {profile_name}`)",
            profile_label(profile_name, *origin)
        )),
        Ok(Some((_, _, false, _))) => None,
    }
}

/// The profile as a row names it: the reference, qualified by the
/// definition that answered it. A user file and the built-in it shadows
/// carry the same name, and the remedy differs by which one is in force.
fn profile_label(name: &str, origin: ProfileOrigin) -> String {
    match origin {
        ProfileOrigin::User => format!("'{name}' (user file)"),
        ProfileOrigin::BuiltIn => format!("'{name}' (built-in)"),
    }
}

/// Compare one pipeline's built stamps against what a clean build under
/// `target` would record. Pure, so a test drives it without a
/// filesystem. `built` is `Ok(Some(stamps))` for a corpus that opened,
/// `Ok(None)` when no index has been built, and `Err(reason)` when the
/// corpus database exists but cannot be opened — the latter is reported
/// instead of being passed off as a clean skip. An unstamped corpus is
/// treated as unbuilt: there is nothing to compare against.
///
/// `vectors_built` gates the bring-up sentence. The daemon verifies the
/// stamps only when the pipeline's vector store holds rows, so a
/// divergence beside an absent store does not stop it from starting.
fn stamp_issue(
    entry_name: &str,
    profile_label: &str,
    pipeline: crate::profile::Pipeline,
    target: &IndexStamps,
    built: Result<Option<crate::profile::BuiltStamps>, String>,
    vectors_built: bool,
) -> Option<String> {
    let pipeline = pipeline.as_str();
    match built {
        Err(reason) => Some(format!(
            "the {pipeline} corpus of '{entry_name}' cannot be opened ({reason}); coherence with \
             index profile {profile_label} was not checked"
        )),
        Ok(None) => None,
        Ok(Some(built)) if built.is_unstamped() => None,
        Ok(Some(built)) => {
            let findings = crate::profile::profile_stamp_findings(target, &built);
            if findings.is_empty() {
                return None;
            }
            // Opening a non-empty index compares the served model and this
            // binary's algorithm versions with the stamps, and a missing
            // stamp fails that comparison. The width it compares is the
            // one the backend produces, not the profile's declaration, so
            // a declared-dimension divergence alone refuses nothing.
            let serving_refused = built.embed_model.as_deref() != Some(target.embed_model.as_str())
                || built.vector_dim.is_none()
                || built.chunk_version != Some(target.chunk_version)
                || built.normalize_version != Some(target.normalize_version);
            let consequence = if serving_refused && vectors_built {
                "; the daemon refuses to serve a non-empty index stamped differently"
            } else if built.vector_dim != Some(target.vector_dim) {
                "; a reset checks the declared dimension against the backend before it runs"
            } else {
                ""
            };
            Some(format!(
                "the {pipeline} index of '{entry_name}' disagrees with index profile \
                 {profile_label}: {}{consequence} (`bookrack index-profile current --library \
                 {entry_name}` compares every stamp)",
                summarise_findings(&findings)
            ))
        }
    }
}

/// Join stamp findings into one note-sized clause, keeping the first two
/// and counting the rest so a four-way divergence does not push the row
/// off the table.
fn summarise_findings(findings: &[String]) -> String {
    // setting: internal -- how much of a note one table row can carry
    const SHOWN: usize = 2;
    let head = findings
        .iter()
        .take(SHOWN)
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join("; ");
    match findings.len().saturating_sub(SHOWN) {
        0 => head,
        rest => format!("{head} (+{rest} more)"),
    }
}

/// The profile reference in effect for `entry`, and the sources that
/// disagree with it. Resolved by the same chain the daemon applies —
/// manifest, then `config.toml`, then the entry's own cached copy — so
/// doctor reports on the profile the library actually runs under rather
/// than on a stale cache. Unreadable sources count as absent, matching
/// resolution elsewhere.
fn entry_profile_reference(
    entry: &LibraryEntry,
) -> (Option<(String, ProfileRefOrigin)>, Vec<ProfileRefDrift>) {
    let manifest_ref = load_manifest(&entry.data_dir)
        .ok()
        .flatten()
        .and_then(|m| m.index_profile);
    let effective =
        effective_profile_reference(manifest_ref.as_deref(), entry.index_profile.as_deref());
    let drift = profile_reference_drift(manifest_ref.as_deref(), entry.index_profile.as_deref());
    (effective, drift)
}

/// The drift note for a library whose lower-priority sources still name
/// a profile other than the effective one: a stale copy left by an older
/// write path or a hand edit. Harmless to run under — the effective
/// reference is unambiguous — but worth repairing before the stale name
/// confuses the next reader. `None` when nothing drifted.
fn drift_issue(entry_name: &str, effective: &str, drift: &[ProfileRefDrift]) -> Option<String> {
    if drift.is_empty() {
        return None;
    }
    let stale = drift
        .iter()
        .map(|d| format!("{} names '{}'", d.source.as_str(), d.stale_value))
        .collect::<Vec<_>>()
        .join(", ");
    Some(format!(
        "'{entry_name}' runs under index profile '{effective}' but {stale}; \
         re-run `bookrack index-profile apply {effective} --library {entry_name}` to rewrite \
         the stale copies, \
         or `bookrack libraries config {entry_name} --unset index_profile` to clear a \
         stale config.toml declaration"
    ))
}

/// Emit the index-profile coherence check: for every library that
/// references a profile, resolve and validate the reference in effect,
/// compare it against the library's built index stamps, and report any
/// lower-priority source still naming a different profile. One WARN row
/// per problem, or a single OK summary when every referenced profile is
/// coherent. Skipped entirely when no library references a profile; a
/// registry that cannot be read leaves a row saying the check was
/// skipped, so an absent section is never read as a clean one.
fn push_index_profile_coherence_rows(rows: &mut Vec<Row>, probe: &RegistryProbe) {
    push_index_profile_coherence_rows_in(rows, probe, index_profile_dir().as_deref());
}

/// [`push_index_profile_coherence_rows`] with the user profile
/// directory supplied, so a test resolves references against a seeded
/// directory instead of the per-user one.
fn push_index_profile_coherence_rows_in(
    rows: &mut Vec<Row>,
    probe: &RegistryProbe,
    profile_dir: Option<&Path>,
) {
    let entries = match probe {
        RegistryProbe::Absent => return,
        RegistryProbe::Unreadable { .. } => {
            rows.push(Row {
                label: "index-profile".to_string(),
                value: "(skipped)".to_string(),
                status: Status::Warn {
                    note: "the registry could not be read, so profile coherence was not checked"
                        .to_string(),
                },
            });
            return;
        }
        RegistryProbe::Entries(entries) => entries,
    };
    let referencing: Vec<(&LibraryEntry, String, Vec<ProfileRefDrift>)> = entries
        .iter()
        .filter_map(|e| {
            let (effective, drift) = entry_profile_reference(e);
            effective.map(|(name, _)| (e, name, drift))
        })
        .collect();
    if referencing.is_empty() {
        return;
    }
    // The summary counts what the loop below checks — the effective
    // reference, manifest first — not the registry's cached copy, which
    // a manifest-only declaration leaves empty.
    let referenced = referencing.len();
    let mut clean = true;
    for (entry, profile_name, drift) in referencing {
        let profile_name = profile_name.as_str();
        let resolved = match profile_dir {
            Some(dir) => match resolve(Some(dir), profile_name) {
                Ok(Some((profile, source))) => Ok(Some((
                    profile.embed.model.clone(),
                    profile.embed.dim,
                    has_errors(&validate(&profile)),
                    source,
                ))),
                Ok(None) => Ok(None),
                Err(e) => Err(e.to_string()),
            },
            None => Ok(None),
        };
        if let Some(note) = reference_issue(&entry.name, profile_name, &resolved) {
            clean = false;
            rows.push(Row {
                label: "index-profile".to_string(),
                value: entry.name.clone(),
                status: Status::Warn { note },
            });
        }
        // Any profile that resolved has stamps to compare against,
        // validation errors or not: the two are separate facts, reported
        // on separate rows. One profile governs both pipelines, and each
        // keeps its own corpus and stamp record, so each is compared on
        // its own.
        if let Ok(Some((model, dim, _, source))) = &resolved {
            let label = profile_label(profile_name, *source);
            for pipeline in crate::profile::Pipeline::ALL {
                let note = stamp_issue(
                    &entry.name,
                    &label,
                    pipeline,
                    &pipeline.target_stamps(model, *dim),
                    crate::profile::built_stamps(&pipeline.corpus_db(&entry.data_dir)),
                    pipeline.lancedb_dir(&entry.data_dir).exists(),
                );
                if let Some(note) = note {
                    clean = false;
                    rows.push(Row {
                        label: "index-profile".to_string(),
                        value: entry.name.clone(),
                        status: Status::Warn { note },
                    });
                }
            }
        }
        if let Some(note) = drift_issue(&entry.name, profile_name, &drift) {
            clean = false;
            rows.push(Row {
                label: "index-profile".to_string(),
                value: entry.name.clone(),
                status: Status::Warn { note },
            });
        }
    }
    if clean {
        rows.push(Row {
            label: "index-profile".to_string(),
            value: format!("{referenced} referenced"),
            status: Status::Ok {
                note: Some("coherent with their built indexes".to_string()),
            },
        });
    }
}

/// The first dash-delimited segment of an identifier, for compact display.
fn short(id: &str) -> &str {
    id.split('-').next().unwrap_or(id)
}

/// The embed model the Ollama probe should look for, by the resolution
/// chain the daemon applies: the effective index profile, best-effort,
/// then the default. Profile resolution failures fall through silently —
/// the coherence rows report them; the probe only needs a model name to
/// ask about.
fn embed_model_for_probe(cfg: Option<&Config>) -> String {
    cfg.and_then(|c| crate::profile::effective_index_profile(c).ok())
        .flatten()
        .map(|p| p.profile.embed.model)
        .unwrap_or_else(|| DEFAULT_EMBED_MODEL.to_string())
}

/// The reranker section: the two artifact rows and the backend row.
/// Hidden entirely when the effective profile enables no reranker
/// stage — the section is a profile option, not a host capability, so
/// doctor does not warn about machinery the library never uses. With
/// an operator URL configured the artifact rows are skipped too: the
/// operator's server is the backend, and a missing managed binary
/// would be noise. Gathered inside the daemon, the backend row is the
/// supervised server serving the library's model.
async fn push_reranker_rows(
    rows: &mut Vec<Row>,
    cfg: Option<&Config>,
    daemon: &DaemonConfig,
    slots: Option<&crate::rerank_slots::RerankSlots>,
) {
    let Some(cfg) = cfg else {
        return;
    };
    let Ok(Some(effective)) = crate::profile::effective_index_profile(cfg) else {
        // Unresolvable profile states are the coherence rows' story.
        return;
    };
    let spec = effective.profile.reranker;
    if spec.kind == bookrack_index_profile::RerankerKind::None {
        return;
    }
    if let Some(url) = &daemon.reranker.url {
        let health = bookrack_rerank::probe_health(url).await;
        rows.push(url_backend_row(url, &health));
        return;
    }

    rows.push(reranker_binary_row(
        bookrack_config::llama_server_pin::locate_llama_server().path,
    ));
    let model_tag = spec.model.as_deref().unwrap_or_default();
    rows.push(reranker_model_row(
        model_tag,
        &crate::rerank_supervisor::reranker_model_state(
            model_tag,
            bookrack_config::reranker_model_pin::locate_reranker_model(model_tag),
        ),
    ));
    let running = match slots {
        Some(slots) => slots.supervised(model_tag).await,
        None => None,
    };
    rows.push(match running.and_then(|view| view.supervised) {
        Some((state, restarts)) => supervised_backend_row(&state, restarts),
        None => not_running_backend_row(),
    });
}

/// One row per reranker backend a daemon runs, for a report that names
/// no library: which model each serves, from where, in what state, and
/// for which libraries. None when no library holds a backend.
fn backend_rows(backends: &[crate::rerank_slots::BackendView]) -> Vec<Row> {
    backends
        .iter()
        .map(|backend| {
            let held = format!("held by {}", backend.holders.join(", "));
            let mut row = match (&backend.url, &backend.supervised) {
                (Some(url), _) => Row {
                    label: "reranker backend".to_string(),
                    value: url.clone(),
                    status: Status::Ok { note: None },
                },
                (None, Some((state, restarts))) => supervised_backend_row(state, *restarts),
                (None, None) => not_running_backend_row(),
            };
            row.value = format!("{} ({})", backend.model, row.value);
            row.status = match row.status {
                Status::Ok { note: Some(note) } => Status::Ok {
                    note: Some(format!("{note}; {held}")),
                },
                Status::Ok { note: None } => Status::Ok { note: Some(held) },
                Status::Warn { note } => Status::Warn {
                    note: format!("{note}; {held}"),
                },
                Status::Fail { note } => Status::Fail {
                    note: format!("{note}; {held}"),
                },
            };
            row
        })
        .collect()
}

fn reranker_binary_row(path: Option<std::path::PathBuf>) -> Row {
    match path {
        Some(path) => Row {
            label: "llama-server binary".to_string(),
            value: path.display().to_string(),
            status: Status::Ok { note: None },
        },
        None => Row {
            label: "llama-server binary".to_string(),
            value: "missing".to_string(),
            status: Status::Fail {
                note: "install with `bookrack setup reranker`".to_string(),
            },
        },
    }
}

fn reranker_model_row(
    model_tag: &str,
    state: &crate::rerank_supervisor::RerankerModelState,
) -> Row {
    use crate::rerank_supervisor::RerankerModelState;
    let missing = |note: String| Row {
        label: "reranker model".to_string(),
        value: format!("{model_tag} missing"),
        status: Status::Fail { note },
    };
    match state {
        RerankerModelState::Found(path) => Row {
            label: "reranker model".to_string(),
            value: format!("{model_tag} ({})", path.display()),
            status: Status::Ok { note: None },
        },
        // The size comes from the pin the installer downloads, so an
        // operator on a metered link or a full volume learns what the
        // command costs before running it.
        RerankerModelState::NotInstalled { .. } => missing(
            match bookrack_config::reranker_model_pin::reranker_model_pin(model_tag) {
                Some(pin) => format!(
                    "install with `bookrack setup reranker` ({} download)",
                    bytes_human(pin.bytes)
                ),
                None => "install with `bookrack setup reranker`".to_string(),
            },
        ),
        RerankerModelState::Unpinned { .. } => missing(format!(
            "no pinned download; serve it from a rerank server of your own and set {}",
            bookrack_config::RERANKER_URL_ENV
        )),
    }
}

/// The backend row when this process holds the supervisor — a running
/// daemon reporting on its own child.
fn supervised_backend_row(state: &crate::rerank_supervisor::SupervisorState, restarts: u32) -> Row {
    use crate::rerank_supervisor::SupervisorState;
    let (value, status) = match state {
        SupervisorState::Ready => (
            "supervised".to_string(),
            Status::Ok {
                note: (restarts > 0).then(|| format!("{restarts} restart(s)")),
            },
        ),
        SupervisorState::Starting => (
            "supervised".to_string(),
            Status::Warn {
                note: "starting".to_string(),
            },
        ),
        SupervisorState::Restarting { attempt, .. } => (
            "supervised".to_string(),
            Status::Warn {
                note: format!("restarting (attempt {attempt}); queries fail until ready"),
            },
        ),
    };
    Row {
        label: "reranker backend".to_string(),
        value,
        status,
    }
}

/// The backend row when no daemon supervises a server: nothing is
/// wrong, there is simply nothing to observe.
fn not_running_backend_row() -> Row {
    Row {
        label: "reranker backend".to_string(),
        value: "not running".to_string(),
        status: Status::Ok {
            note: Some("the daemon supervises llama-server when it runs".to_string()),
        },
    }
}

/// The backend row for the operator-URL mode: the named server is
/// probed directly, whether or not a daemon runs.
fn url_backend_row(url: &str, health: &bookrack_rerank::ServerHealth) -> Row {
    let status = match health {
        bookrack_rerank::ServerHealth::Ready => Status::Ok {
            note: Some(format!(
                "operator-run ({})",
                bookrack_config::RERANKER_URL_ENV
            )),
        },
        bookrack_rerank::ServerHealth::Starting => Status::Warn {
            note: "still loading its model".to_string(),
        },
        bookrack_rerank::ServerHealth::Unreachable(detail) => Status::Fail {
            note: format!(
                "{detail} -- fix the server behind {} or unset it",
                bookrack_config::RERANKER_URL_ENV
            ),
        },
    };
    Row {
        label: "reranker backend".to_string(),
        value: url.to_string(),
        status,
    }
}

/// Probe the MCP address and lay the answer out as one row.
///
/// `served` is the address the calling daemon bound, present only when
/// the report is gathered inside a running daemon. Absent, the row
/// reports on the *configured* address instead: with no daemon up, the
/// operator's question is whether the address a daemon would take is
/// free, and the answer is worth having before the start rather than
/// after it.
async fn push_mcp_endpoint_row(rows: &mut Vec<Row>, served: Option<&str>, daemon: &DaemonConfig) {
    let (addr, serving) = match served {
        Some(addr) => (addr.to_string(), true),
        None => (
            daemon
                .mcp
                .as_ref()
                .map_or_else(|| "disabled".to_string(), |mcp| mcp.addr.clone()),
            false,
        ),
    };
    // A session running without the surface has no address to probe,
    // and no failure to report either: `--no-mcp` asked for this.
    if addr == "disabled" {
        rows.push(Row {
            label: "MCP endpoint".to_string(),
            value: "disabled".to_string(),
            status: Status::Ok {
                note: Some("session started with --no-mcp".to_string()),
            },
        });
        return;
    }
    let state =
        crate::mcp_endpoint::probe_endpoint(&addr, crate::mcp_endpoint::PROBE_TIMEOUT).await;
    rows.push(mcp_endpoint_row(&addr, serving, state));
}

/// The pure layout half of [`push_mcp_endpoint_row`], separated so
/// every combination can be pinned without a server.
///
/// `serving` says whether a daemon claims to hold this address. It
/// decides the severity, not the facts: silence at an address nobody
/// serves is the ordinary state of a stopped daemon, while silence at
/// the address this daemon reports holding is a broken product
/// surface. A stranger answering is a failure either way — that is
/// the state in which a client following the documented URL reaches
/// somebody else.
fn mcp_endpoint_row(addr: &str, serving: bool, state: McpEndpointState) -> Row {
    let status = match (&state, serving) {
        (McpEndpointState::Serving { version }, _) => Status::Ok {
            note: Some(format!("bookrack {version}")),
        },
        (McpEndpointState::Foreign { .. }, _) => Status::Fail {
            note: "answered by another service -- an agent client here reaches it, not bookrack"
                .to_string(),
        },
        (McpEndpointState::Unreachable, true) => Status::Fail {
            note: format!(
                "no answer within {}s from the address this daemon reports serving",
                crate::mcp_endpoint::PROBE_TIMEOUT.as_secs()
            ),
        },
        (McpEndpointState::Unreachable, false) => Status::Ok {
            note: Some("free -- no daemon is serving it".to_string()),
        },
    };
    Row {
        label: "MCP endpoint".to_string(),
        value: addr.to_string(),
        status,
    }
}

/// Lay the embed-backend judgement out as the two rows the table has
/// always shown. The judgement itself lives in
/// [`crate::backend_probe`]; only the layout is here, so bring-up can
/// reach the same verdict without inheriting a table cell's phrasing.
async fn push_ollama_rows(rows: &mut Vec<Row>, base_url: &str, embed_model: &str) {
    let state = check_embed_backend(base_url, embed_model).await;
    rows.extend(ollama_rows(base_url, embed_model, state));
}

/// The embed backend with no library named: one row on whether the
/// address answers, with no model to ask about.
async fn push_ollama_reachability_row(rows: &mut Vec<Row>, base_url: &str) {
    let state = check_embed_daemon(base_url).await;
    rows.push(ollama_reachability_row(base_url, state));
}

/// The pure layout half of [`push_ollama_reachability_row`]. A backend
/// that does not answer warns rather than fails: nothing embeds until a
/// library is served, and that library's report judges its own model.
fn ollama_reachability_row(base_url: &str, state: EmbedDaemonState) -> Row {
    let status = match state {
        EmbedDaemonState::Reachable { models } => Status::Ok {
            note: Some(format!("{} model(s) pulled", models.len())),
        },
        EmbedDaemonState::Unreachable => Status::Warn {
            note: format!(
                "unreachable within {}s -- a library embeds through it once one is served; \
                 is Ollama running? install: https://ollama.com",
                DEFAULT_PROBE_TIMEOUT.as_secs(),
            ),
        },
        EmbedDaemonState::ProbeFailed { reason } => Status::Warn { note: reason },
    };
    Row {
        label: "Ollama daemon".to_string(),
        value: base_url.to_string(),
        status,
    }
}

/// The pure layout half of [`push_ollama_rows`], separated so the four
/// outcomes can be pinned without a network.
fn ollama_rows(base_url: &str, embed_model: &str, state: EmbedBackendState) -> [Row; 2] {
    let (daemon_status, model_status) = match state {
        EmbedBackendState::Ready { models } => (
            Status::Ok {
                note: Some(format!("{} model(s) pulled", models.len())),
            },
            Status::Ok { note: None },
        ),
        EmbedBackendState::ModelMissing { model, available } => (
            Status::Ok {
                note: Some(format!("{} model(s) pulled", available.len())),
            },
            Status::Fail {
                // The same fragment the bring-up hint wraps in a
                // sentence. Sharing the whole sentence instead
                // would force one of the two to change shape.
                note: format!("not pulled -- run `{}`", pull_command(&model)),
            },
        ),
        EmbedBackendState::Unreachable => (
            Status::Fail {
                note: format!(
                    "unreachable within {}s -- is Ollama running? install: https://ollama.com",
                    DEFAULT_PROBE_TIMEOUT.as_secs(),
                ),
            },
            Status::Fail {
                note: "skipped: Ollama unreachable".to_string(),
            },
        ),
        EmbedBackendState::ProbeFailed { reason } => (
            Status::Fail { note: reason },
            Status::Fail {
                note: "skipped: Ollama probe failed".to_string(),
            },
        ),
    };
    [
        Row {
            label: "Ollama daemon".to_string(),
            value: base_url.to_string(),
            status: daemon_status,
        },
        Row {
            label: "embed model".to_string(),
            value: embed_model.to_string(),
            status: model_status,
        },
    ]
}

fn resolution_source_label(source: ResolutionSource) -> &'static str {
    match source {
        ResolutionSource::LibraryFlag => "--library flag",
        ResolutionSource::Explicit => "explicit",
    }
}

fn render_text(report: &Report) {
    // Column widths chosen so a typical row fits in 100 columns. Long
    // values still wrap to a single line; the operator sees the noun
    // (the value) before the verdict.
    let label_w = report
        .rows
        .iter()
        .map(|r| r.label.len())
        .max()
        .unwrap_or(0)
        .max(12);
    let value_w = report
        .rows
        .iter()
        .map(|r| r.value.len())
        .max()
        .unwrap_or(0)
        .max(20);
    for row in &report.rows {
        let (tag, note) = render_status(&row.status);
        println!(
            "{label:<lw$}  {value:<vw$}  {tag:<5} {note}",
            label = row.label,
            lw = label_w,
            value = row.value,
            vw = value_w,
            tag = tag,
            note = note,
        );
    }
    println!();
    if report.has_failures() {
        println!(
            "bookrack is not ready. {} problem(s).",
            report.failure_count()
        );
    } else {
        println!("bookrack is ready.");
    }
}

/// Render one status as `(tag, note)` for the text formatter. The note
/// is empty when there is none to print rather than `None`, so the
/// caller can interpolate it unconditionally.
fn render_status(status: &Status) -> (&'static str, String) {
    match status {
        Status::Ok { note } => ("OK", note.clone().unwrap_or_default()),
        Status::Warn { note } => ("WARN", note.clone()),
        Status::Fail { note } => ("FAIL", note.clone()),
    }
}

fn render_json(report: &Report) {
    match serde_json::to_string_pretty(report) {
        Ok(s) => println!("{s}"),
        Err(e) => eprintln!("doctor: failed to serialise report: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use bookrack_core::Explain;

    use super::*;
    use crate::rlimit::{FdUsage, NOFILE_TARGET};

    fn pdfium_location(dir: Option<&str>) -> bookrack_config::PdfiumLocation {
        bookrack_config::PdfiumLocation {
            dir: dir.map(std::path::PathBuf::from),
            probed: vec![
                std::path::PathBuf::from("/opt/bookrack/bin"),
                std::path::PathBuf::from("/data/bookrack/pdfium/chromium/8125"),
            ],
        }
    }

    #[test]
    fn the_pdfium_row_names_a_flat_copy_an_earlier_build_left() {
        let flat = std::path::PathBuf::from("/data/bookrack/pdfium/libpdfium.dylib");
        let row = pdfium_row(
            "libpdfium.dylib",
            pdfium_location(Some("/data/bookrack/pdfium/chromium/8125")),
            Some(flat.clone()),
        );
        assert_eq!(
            row.value,
            "/data/bookrack/pdfium/chromium/8125/libpdfium.dylib"
        );
        let Status::Ok { note: Some(note) } = &row.status else {
            panic!("a found library with a flat copy beside it is OK with a note: {row:?}");
        };
        assert!(
            note.starts_with(
                "/data/bookrack/pdfium/libpdfium.dylib is the copy builds before 0.14.0 installed"
            ),
            "{note}"
        );
        assert!(note.contains("the file alone, not the directory"), "{note}");

        // Missing library: the install remedy stays first, the flat
        // copy follows it, so it is not mistaken for the library found.
        let row = pdfium_row("libpdfium.dylib", pdfium_location(None), Some(flat));
        let Status::Fail { note } = &row.status else {
            panic!("a missing library fails: {row:?}");
        };
        assert!(note.starts_with("run `bookrack setup pdfium`"), "{note}");
        assert!(
            note.contains("is the copy builds before 0.14.0 installed"),
            "{note}"
        );
    }

    #[test]
    fn the_pdfium_row_says_nothing_of_a_flat_copy_that_is_not_there() {
        let row = pdfium_row(
            "libpdfium.dylib",
            pdfium_location(Some("/data/bookrack/pdfium/chromium/8125")),
            None,
        );
        assert!(matches!(row.status, Status::Ok { note: None }), "{row:?}");
        let row = pdfium_row("libpdfium.dylib", pdfium_location(None), None);
        assert!(
            matches!(&row.status, Status::Fail { note } if note == "run `bookrack setup pdfium` to install the pinned build of libpdfium.dylib"),
            "{row:?}"
        );
    }

    #[test]
    fn the_fd_row_from_the_daemon_counts_its_open_descriptors() {
        let row = fd_limit_row(
            Ok(Some(NOFILE_TARGET)),
            Some(FdUsage::grade(Some(412), Some(NOFILE_TARGET))),
        );
        assert_eq!(row.label, "fd limit");
        assert_eq!(row.value, "412 of 8192 open");
        assert!(matches!(row.status, Status::Ok { note: None }), "{row:?}");

        let row = fd_limit_row(Ok(None), Some(FdUsage::grade(Some(412), None)));
        assert_eq!(row.value, "412 open, unlimited");
        assert!(matches!(row.status, Status::Ok { note: None }), "{row:?}");
    }

    #[test]
    fn the_fd_row_warns_with_a_restart_at_high_pressure() {
        let row = fd_limit_row(
            Ok(Some(NOFILE_TARGET)),
            Some(FdUsage::grade(Some(7000), Some(NOFILE_TARGET))),
        );
        assert_eq!(row.value, "7000 of 8192 open");
        let Status::Warn { note } = &row.status else {
            panic!("high pressure must warn: {row:?}");
        };
        assert!(
            note.starts_with("at or above 75% of the soft limit"),
            "{note}"
        );
        assert!(
            note.contains("restart the daemon (`bookrack quit`, then `bookrack run`)"),
            "{note}"
        );
        // A limit below target with the count at high pressure: the
        // pressure is what to act on, so its note is the one shown.
        let row = fd_limit_row(Ok(Some(256)), Some(FdUsage::grade(Some(250), Some(256))));
        assert_eq!(row.value, "250 of 256 open");
        let Status::Warn { note } = &row.status else {
            panic!("high pressure must warn: {row:?}");
        };
        assert!(note.contains("restart the daemon"), "{note}");
    }

    #[test]
    fn the_fd_row_from_the_daemon_says_when_it_could_not_count() {
        let row = fd_limit_row(
            Ok(Some(NOFILE_TARGET)),
            Some(FdUsage::grade(None, Some(NOFILE_TARGET))),
        );
        assert_eq!(row.value, "8192");
        assert!(
            matches!(&row.status, Status::Ok { note: Some(n) } if n == "could not count the daemon's open descriptors"),
            "{row:?}"
        );
    }

    #[test]
    fn the_fd_row_in_process_reports_the_limit_alone() {
        let row = fd_limit_row(Ok(Some(NOFILE_TARGET)), None);
        assert_eq!(row.value, "8192");
        assert!(matches!(row.status, Status::Ok { note: None }), "{row:?}");
        let row = fd_limit_row(Ok(Some(256)), None);
        assert_eq!(row.value, "256");
        assert!(
            matches!(&row.status, Status::Warn { note } if note.starts_with("below 8192")),
            "{row:?}"
        );
        let row = fd_limit_row(Ok(None), None);
        assert_eq!(row.value, "unlimited");
    }

    /// Every note the two Ollama rows can carry, transcribed from the
    /// table as it stood before the judgement moved out. Pinning the
    /// literals is the point: extracting the judgement must not shift
    /// a single character of what an operator reads.
    #[test]
    fn doctor_rows_are_unchanged_by_the_extraction() {
        let cases = [
            (
                EmbedBackendState::Ready {
                    models: vec!["m".into(), "n".into()],
                },
                Status::Ok {
                    note: Some("2 model(s) pulled".to_string()),
                },
                Status::Ok { note: None },
            ),
            (
                EmbedBackendState::ModelMissing {
                    model: "m".into(),
                    available: vec!["n".into()],
                },
                Status::Ok {
                    note: Some("1 model(s) pulled".to_string()),
                },
                Status::Fail {
                    note: "not pulled -- run `ollama pull m`".to_string(),
                },
            ),
            (
                EmbedBackendState::Unreachable,
                Status::Fail {
                    note: "unreachable within 2s -- is Ollama running? \
                           install: https://ollama.com"
                        .to_string(),
                },
                Status::Fail {
                    note: "skipped: Ollama unreachable".to_string(),
                },
            ),
            (
                EmbedBackendState::ProbeFailed {
                    reason: "Ollama returned a malformed /api/tags response: eof".to_string(),
                },
                Status::Fail {
                    note: "Ollama returned a malformed /api/tags response: eof".to_string(),
                },
                Status::Fail {
                    note: "skipped: Ollama probe failed".to_string(),
                },
            ),
        ];
        for (state, daemon, model) in cases {
            let label = format!("{state:?}");
            let [daemon_row, model_row] = ollama_rows("http://host:11434", "m", state);
            assert_eq!(daemon_row.label, "Ollama daemon", "{label}");
            assert_eq!(daemon_row.value, "http://host:11434", "{label}");
            assert_eq!(
                format!("{:?}", daemon_row.status),
                format!("{daemon:?}"),
                "{label}"
            );
            assert_eq!(model_row.label, "embed model", "{label}");
            assert_eq!(model_row.value, "m", "{label}");
            assert_eq!(
                format!("{:?}", model_row.status),
                format!("{model:?}"),
                "{label}"
            );
        }
    }

    /// A report naming no library lists every backend the daemon runs,
    /// each with the model it serves and the libraries holding it.
    #[test]
    fn the_backend_rows_name_each_model_and_its_holders() {
        use crate::rerank_slots::BackendView;
        use crate::rerank_supervisor::SupervisorState;
        let rows = backend_rows(&[
            BackendView {
                model: "m-a".to_string(),
                url: None,
                supervised: Some((SupervisorState::Ready, 0)),
                holders: vec!["alpha".to_string(), "beta".to_string()],
            },
            BackendView {
                model: "m-b".to_string(),
                url: Some("http://127.0.0.1:9000".to_string()),
                supervised: None,
                holders: vec!["gamma".to_string()],
            },
        ]);
        assert_eq!(rows.len(), 2, "{rows:?}");
        assert_eq!(rows[0].label, "reranker backend");
        assert_eq!(rows[0].value, "m-a (supervised)");
        assert!(
            matches!(&rows[0].status, Status::Ok { note: Some(n) } if n == "held by alpha, beta"),
            "{rows:?}"
        );
        assert_eq!(rows[1].value, "m-b (http://127.0.0.1:9000)");
        assert!(
            matches!(&rows[1].status, Status::Ok { note: Some(n) } if n == "held by gamma"),
            "{rows:?}"
        );
        assert!(backend_rows(&[]).is_empty());
    }

    /// With no library named the backend is judged for reachability
    /// alone, and one that does not answer warns: nothing embeds until
    /// a library is served.
    #[test]
    fn the_unnamed_ollama_row_warns_and_never_fails() {
        let row = ollama_reachability_row(
            "http://host:11434",
            EmbedDaemonState::Reachable {
                models: vec!["m".into(), "n".into()],
            },
        );
        assert_eq!(row.label, "Ollama daemon");
        assert_eq!(row.value, "http://host:11434");
        assert!(
            matches!(&row.status, Status::Ok { note: Some(n) } if n == "2 model(s) pulled"),
            "{row:?}"
        );

        let row = ollama_reachability_row("http://host:11434", EmbedDaemonState::Unreachable);
        assert!(
            matches!(&row.status, Status::Warn { note } if note.starts_with("unreachable within 2s")),
            "{row:?}"
        );

        let row = ollama_reachability_row(
            "http://host:11434",
            EmbedDaemonState::ProbeFailed {
                reason: "not Ollama".to_string(),
            },
        );
        assert!(
            matches!(&row.status, Status::Warn { note } if note == "not Ollama"),
            "{row:?}"
        );
    }

    /// Silence means opposite things on the two sides of the
    /// `serving` flag, and a stranger answering means the same thing
    /// on both. Every combination is pinned, because the whole point
    /// of the row is that it does not report a healthy endpoint when
    /// the endpoint is somebody else's.
    #[test]
    fn the_mcp_endpoint_row_grades_each_state_by_whether_a_daemon_claims_the_address() {
        let serving_ok = mcp_endpoint_row(
            "127.0.0.1:8765",
            true,
            McpEndpointState::Serving {
                version: "0.11.0-dev".to_string(),
            },
        );
        assert!(
            matches!(serving_ok.status, Status::Ok { .. }),
            "a served endpoint answering as bookrack is the healthy row: {:?}",
            serving_ok.status
        );
        assert_eq!(serving_ok.value, "127.0.0.1:8765");

        for serving in [true, false] {
            let foreign = mcp_endpoint_row(
                "127.0.0.1:8765",
                serving,
                McpEndpointState::Foreign {
                    evidence: "HTTP 200, body \"nope\"".to_string(),
                },
            );
            assert!(
                matches!(foreign.status, Status::Fail { .. }),
                "a stranger on the address is a failure whether or not a daemon claims it \
                 (serving={serving}): {:?}",
                foreign.status
            );
        }

        let silent_while_serving =
            mcp_endpoint_row("127.0.0.1:8765", true, McpEndpointState::Unreachable);
        assert!(
            matches!(silent_while_serving.status, Status::Fail { .. }),
            "an address this daemon reports serving must answer: {:?}",
            silent_while_serving.status
        );

        let silent_with_no_daemon =
            mcp_endpoint_row("127.0.0.1:8765", false, McpEndpointState::Unreachable);
        assert!(
            matches!(silent_with_no_daemon.status, Status::Ok { .. }),
            "a free address with no daemon running is not a fault: {:?}",
            silent_with_no_daemon.status
        );
    }

    /// The table cell and the bring-up hint share the repair command,
    /// not the sentence around it. Asserting on the shared fragment is
    /// what makes this a same-source check rather than two literals
    /// that happen to agree today.
    #[test]
    fn doctor_and_preflight_share_one_pull_command() {
        let state = EmbedBackendState::ModelMissing {
            model: "wanted-model".to_string(),
            available: Vec::new(),
        };
        let command = pull_command("wanted-model");
        let hint = state.explain().data.hint.expect("hint");
        let [_, model_row] = ollama_rows("http://host:11434", "wanted-model", state);
        let Status::Fail { note } = model_row.status else {
            panic!("a missing model is a FAIL row");
        };
        assert!(note.contains(&command), "{note}");
        assert!(hint.contains(&command), "{hint}");
    }

    #[test]
    fn the_config_toml_row_warns_and_names_every_ignored_key() {
        let daemon = crate::cmd::test_fixtures::test_daemon();
        let mut rows = Vec::new();
        push_root_config_row(&mut rows, &[], &daemon);
        assert_eq!(rows[0].label, "config.toml");
        assert!(matches!(rows[0].status, Status::Ok { .. }), "{:?}", rows[0]);

        let mut rows = Vec::new();
        push_root_config_row(
            &mut rows,
            &[
                ConfigNotice::Unknown {
                    key: "colour".to_string(),
                },
                ConfigNotice::Retired {
                    key: "log_directive".to_string(),
                    help: "set BOOKRACK_LOG",
                    value: "debug".to_string(),
                },
            ],
            &daemon,
        );
        assert_eq!(rows[0].value, "2 keys ignored");
        let Status::Warn { note } = &rows[0].status else {
            panic!("ignored keys are a warning: {:?}", rows[0]);
        };
        assert!(note.contains("`colour`"), "{note}");
        assert!(note.contains("`log_directive` is retired"), "{note}");
        assert!(note.contains("set BOOKRACK_LOG"), "{note}");
    }

    /// A retired endpoint key is weighed against what the daemon
    /// resolved: naming the same endpoint it is a line to delete, and
    /// naming another it is a warning that states both.
    #[test]
    fn a_retired_endpoint_key_warns_only_when_it_names_another_endpoint() {
        let daemon = crate::cmd::test_fixtures::daemon_at("http://in-use:1");
        let retired = |key: &str, value: &str| ConfigNotice::Retired {
            key: key.to_string(),
            help: "drop the line",
            value: value.to_string(),
        };

        let mut rows = Vec::new();
        push_root_config_row(
            &mut rows,
            &[retired("ollama_url", "http://in-use:1")],
            &daemon,
        );
        let Status::Ok { note: Some(note) } = &rows[0].status else {
            panic!("the same endpoint is not a warning: {:?}", rows[0]);
        };
        assert!(note.contains("already in use"), "{note}");
        assert_eq!(rows[0].value, "1 key ignored");

        let mut rows = Vec::new();
        push_root_config_row(
            &mut rows,
            &[retired("ollama_url", "http://elsewhere:2")],
            &daemon,
        );
        let Status::Warn { note } = &rows[0].status else {
            panic!("another endpoint is a warning: {:?}", rows[0]);
        };
        assert!(note.contains("http://elsewhere:2"), "{note}");
        assert!(note.contains("http://in-use:1"), "{note}");

        // The daemon supervises its own rerank server, and the file
        // named an operator-run one.
        let mut rows = Vec::new();
        push_root_config_row(
            &mut rows,
            &[retired("reranker.url", "http://rerank:3")],
            &daemon,
        );
        let Status::Warn { note } = &rows[0].status else {
            panic!(
                "a rerank server the daemon does not use is a warning: {:?}",
                rows[0]
            );
        };
        assert!(note.contains("http://rerank:3"), "{note}");
        assert!(note.contains("supervises itself"), "{note}");
    }

    #[test]
    fn the_retired_variables_row_appears_only_when_one_is_set() {
        let mut rows = Vec::new();
        push_retired_variables_row(&mut rows, &[]);
        assert!(rows.is_empty(), "{rows:?}");

        let seen = bookrack_config::retired_seen(|name| name == "BOOKRACK_VECTORS_NPROBES");
        push_retired_variables_row(&mut rows, &seen);
        let [row] = rows.as_slice() else {
            panic!("one row: {rows:?}");
        };
        assert_eq!(row.label, "retired variables");
        assert_eq!(row.value, "BOOKRACK_VECTORS_NPROBES");
        assert!(matches!(row.status, Status::Warn { .. }), "{row:?}");
    }

    fn row(label: &str, value: &str, status: Status) -> Row {
        Row {
            label: label.to_string(),
            value: value.to_string(),
            status,
        }
    }

    fn entry(name: &str, uuid: Option<&str>) -> LibraryEntry {
        LibraryEntry {
            name: name.to_string(),
            data_dir: std::path::PathBuf::from(format!("/roots/{name}")),
            kind: bookrack_config::LibraryKind::Prod,
            description: None,
            index_profile: None,
            created_at: None,
            uuid: uuid.map(str::to_string),
            mount_at_start: true,
        }
    }

    #[test]
    fn reranker_rows_cover_the_four_states() {
        // ok: both artifacts found, supervisor ready.
        let found = reranker_binary_row(Some(std::path::PathBuf::from("/managed/llama-server")));
        assert!(matches!(found.status, Status::Ok { .. }), "{found:?}");
        let model = reranker_model_row(
            "Qwen3-Reranker-0.6B",
            &crate::rerank_supervisor::RerankerModelState::Found(std::path::PathBuf::from(
                "/managed/m.gguf",
            )),
        );
        assert!(model.value.starts_with("Qwen3-Reranker-0.6B"), "{model:?}");
        let ready = supervised_backend_row(&crate::rerank_supervisor::SupervisorState::Ready, 2);
        assert!(
            matches!(&ready.status, Status::Ok { note: Some(n) } if n.contains("2 restart")),
            "{ready:?}"
        );

        // missing: both artifact rows fail with the install hint.
        for missing in [
            reranker_binary_row(None),
            reranker_model_row(
                "Qwen3-Reranker-0.6B",
                &crate::rerank_supervisor::RerankerModelState::NotInstalled {
                    tag: "Qwen3-Reranker-0.6B".to_string(),
                },
            ),
        ] {
            assert!(
                matches!(&missing.status, Status::Fail { note } if note.contains("setup reranker")),
                "{missing:?}"
            );
        }

        // not running: an offline doctor is not a failure.
        let offline = not_running_backend_row();
        assert_eq!(offline.value, "not running");
        assert!(matches!(offline.status, Status::Ok { .. }), "{offline:?}");

        // restarting: a crash window warns without failing the report.
        let restarting = supervised_backend_row(
            &crate::rerank_supervisor::SupervisorState::Restarting {
                attempt: 3,
                next_delay: std::time::Duration::from_secs(4),
            },
            3,
        );
        assert!(
            matches!(&restarting.status, Status::Warn { note } if note.contains("attempt 3")),
            "{restarting:?}"
        );
    }

    #[test]
    fn url_backend_row_maps_probe_outcomes() {
        use bookrack_rerank::ServerHealth;
        let ready = url_backend_row("http://h:1", &ServerHealth::Ready);
        assert!(
            matches!(&ready.status, Status::Ok { note: Some(n) } if n.contains("operator-run")),
            "{ready:?}"
        );
        let starting = url_backend_row("http://h:1", &ServerHealth::Starting);
        assert!(
            matches!(starting.status, Status::Warn { .. }),
            "{starting:?}"
        );
        let dead = url_backend_row(
            "http://h:1",
            &ServerHealth::Unreachable("connection refused".to_string()),
        );
        assert!(
            matches!(&dead.status, Status::Fail { note } if note.contains(bookrack_config::RERANKER_URL_ENV)),
            "{dead:?}"
        );
    }

    #[test]
    fn registry_entry_is_clean_when_uuid_matches() {
        let e = entry("alpha", Some("01890a5d-0000-7000-8000-000000000000"));
        let probe = ManifestProbe::Loaded {
            uuid: "01890a5d-0000-7000-8000-000000000000".to_string(),
        };
        assert!(registry_entry_issue(&e, &probe).is_none());
    }

    #[test]
    fn registry_entry_flags_a_stale_uuid_cache() {
        let e = entry("alpha", Some("01890a5d-0000-7000-8000-000000000000"));
        let probe = ManifestProbe::Loaded {
            uuid: "ffffffff-0000-7000-8000-000000000000".to_string(),
        };
        let note = registry_entry_issue(&e, &probe).expect("stale uuid is flagged");
        assert!(note.contains("stale"), "{note}");
    }

    #[test]
    fn registry_entry_name_alias_and_kind_override_are_not_drift() {
        // A name alias is legal: the manifest's birth name may differ
        // from the registry key. Only the uuid cache is compared.
        let e = entry("alias", Some("01890a5d-0000-7000-8000-000000000000"));
        let probe = ManifestProbe::Loaded {
            uuid: "01890a5d-0000-7000-8000-000000000000".to_string(),
        };
        assert!(registry_entry_issue(&e, &probe).is_none());
    }

    #[test]
    fn registry_entry_missing_root_and_unreadable_manifest_differ() {
        let e = entry("alpha", Some("u"));
        let missing = registry_entry_issue(&e, &ManifestProbe::Missing).expect("missing flagged");
        assert!(missing.contains("not found"), "{missing}");
        let unreadable =
            registry_entry_issue(&e, &ManifestProbe::Unreadable("does not parse".to_string()))
                .expect("unreadable flagged");
        assert!(unreadable.contains("unreadable"), "{unreadable}");
    }

    /// With no manifest, what else the root holds decides the note,
    /// whether or not the entry caches a uuid: an empty root is a volume
    /// to reconnect, a root holding library data has lost its manifest,
    /// and a read-only one is left to the library-level identity row.
    #[cfg(unix)]
    #[test]
    fn registry_entry_no_manifest_is_judged_by_what_the_root_holds() {
        use std::os::unix::fs::PermissionsExt;

        for uuid in [Some("u"), None] {
            let empty = tempfile::tempdir().expect("tempdir");
            let mut e = entry("alpha", uuid);
            e.data_dir = empty.path().to_path_buf();
            let note = registry_entry_issue(&e, &ManifestProbe::NoManifest)
                .expect("an empty root is flagged");
            assert!(note.contains("reconnect the volume"), "{uuid:?}: {note}");
            assert!(!note.contains("reissue"), "{uuid:?}: {note}");

            let lost = tempfile::tempdir().expect("tempdir");
            std::fs::write(lost.path().join("catalog.db"), b"").expect("seed a catalog");
            e.data_dir = lost.path().to_path_buf();
            let note = registry_entry_issue(&e, &ManifestProbe::NoManifest)
                .expect("a lost manifest is flagged");
            assert!(
                note.contains("`bookrack libraries reissue alpha`"),
                "{uuid:?}: {note}"
            );
            assert!(!note.contains("refuses"), "{uuid:?}: {note}");

            std::fs::set_permissions(lost.path(), std::fs::Permissions::from_mode(0o555))
                .expect("make the root read-only");
            let read_only = registry_entry_issue(&e, &ManifestProbe::NoManifest);
            std::fs::set_permissions(lost.path(), std::fs::Permissions::from_mode(0o755))
                .expect("make the root writable again");
            assert!(read_only.is_none(), "{uuid:?}: {read_only:?}");
        }
    }

    #[test]
    fn an_unreadable_registry_is_reported_by_both_registry_sections() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("registry.toml");
        std::fs::write(&path, "this is not = valid = toml").expect("seed a malformed registry");
        let error = bookrack_config::list_libraries_at(&path)
            .expect_err("a malformed registry must not parse");

        let probe = probe_registry(Err(error));
        let RegistryProbe::Unreadable {
            path: shown,
            reason,
        } = &probe
        else {
            panic!("a registry that exists but cannot be read must not probe as absent: {probe:?}");
        };
        assert_eq!(shown, &path.display().to_string());
        assert!(reason.contains("does not parse"), "{reason}");

        let mut rows = Vec::new();
        push_registry_consistency_rows(&mut rows, &probe);
        push_index_profile_coherence_rows(&mut rows, &probe);

        let labels: Vec<&str> = rows.iter().map(|r| r.label.as_str()).collect();
        assert_eq!(labels, vec!["registry", "index-profile"], "{rows:?}");
        for row in &rows {
            assert!(
                matches!(row.status, Status::Warn { .. }),
                "an unreadable registry is a warning, not a pass: {row:?}"
            );
        }
        assert!(rows[0].value.contains("registry.toml"), "{:?}", rows[0]);
        let Status::Warn { note } = &rows[1].status else {
            unreachable!()
        };
        assert!(note.contains("could not be read"), "{note}");
    }

    #[test]
    fn the_coherence_summary_counts_the_libraries_it_actually_checked() {
        // The manifest outranks the registry's cached copy, so a library
        // that declares its profile only in the manifest is checked by
        // the loop above. The summary must count the same set, or a
        // library it inspected goes unmentioned in the total.
        let root = tempfile::tempdir().expect("tempdir");
        bookrack_config::set_manifest_index_profile(
            root.path(),
            Some(bookrack_index_profile::PROFILE_QWEN3_06B_DEFAULT),
            bookrack_config::ManifestIdentitySeed {
                name: "declared",
                kind: &bookrack_config::LibraryKind::Test,
                description: None,
                registered_uuid: None,
            },
        )
        .expect("seed a manifest declaring a profile");

        let mut entry = entry("declared", None);
        entry.data_dir = root.path().to_path_buf();
        assert!(
            entry.index_profile.is_none(),
            "the registry cache is deliberately empty",
        );
        let profiles = tempfile::tempdir().expect("tempdir");

        let mut rows = Vec::new();
        push_index_profile_coherence_rows_in(
            &mut rows,
            &RegistryProbe::Entries(vec![entry]),
            Some(profiles.path()),
        );

        // No corpus.db, so the stamp comparison is skipped and the
        // section lands on its clean summary.
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert!(matches!(rows[0].status, Status::Ok { .. }), "{rows:?}");
        assert_eq!(rows[0].value, "1 referenced");
    }

    #[test]
    fn every_store_under_the_data_root_gets_a_row() {
        // A store with no row is indistinguishable from a store that
        // was checked and found healthy. The set is the config's path
        // accessors; nothing under the root may be silently skipped.
        let root = tempfile::tempdir().expect("tempdir");
        let cfg = Config::new(root.path().to_path_buf());
        let mut rows = Vec::new();
        push_store_rows(&mut rows, &cfg);

        let labels: Vec<&str> = rows.iter().map(|r| r.label.as_str()).collect();
        assert_eq!(
            labels,
            vec![
                "catalog.db",
                "corpus.db",
                "lancedb/",
                "papers_catalog.db",
                "papers_corpus.db",
                "lancedb_papers/",
                "reference.db",
                "backup dir",
            ],
            "{rows:?}"
        );
    }

    /// Derived data on both pipelines for intakes neither catalog
    /// holds: on the book side partition, state row and envelope 4
    /// beside a whole intake 1, on the paper side partition 3 alone.
    fn root_with_orphans(cfg: &Config) {
        use bookrack_catalog::{Catalog, NewIntake, NewItemState};
        use bookrack_core::{ItemKind, PartitionIdx};
        use bookrack_corpus::Corpus;

        let mut catalog = Catalog::open_for_write_unbacked(&cfg.catalog_db()).expect("catalog");
        let book = catalog
            .register_intake(ItemKind::Book, &NewIntake::new("sha-book"))
            .expect("register")
            .into_intake()
            .intake_id;
        let mut corpus = Corpus::open_for_write(&cfg.corpus_db()).expect("corpus");
        for id in [book, 4] {
            corpus.allocate_partition(id).expect("partition");
            catalog
                .upsert_book_state(&NewItemState::new(
                    PartitionIdx::new(id).root().get(),
                    id,
                    "embed",
                ))
                .expect("state row");
        }
        std::fs::create_dir_all(cfg.books_dir()).expect("books dir");
        for id in [book, 4] {
            std::fs::write(
                cfg.books_dir()
                    .join(bookrack_ops::envelope::envelope_filename(
                        ItemKind::Book,
                        id,
                    )),
                b"{}",
            )
            .expect("envelope");
        }
        drop(Catalog::open_for_write_unbacked(&cfg.papers_catalog_db()).expect("papers catalog"));
        let mut corpus = Corpus::open_for_write(&cfg.papers_corpus_db()).expect("papers corpus");
        corpus.allocate_partition(3).expect("paper partition");
    }

    #[test]
    fn derived_data_without_an_intake_is_a_warning_naming_side_kind_and_id() {
        // A removal that raced a write left a corpus partition, a state
        // row and an envelope whose intake row is gone; every store
        // opens and every row above read OK.
        let root = tempfile::tempdir().expect("tempdir");
        let cfg = Config::new(root.path().to_path_buf());
        root_with_orphans(&cfg);
        let mut rows = Vec::new();
        push_orphan_row(&mut rows, &cfg);

        let row = rows
            .iter()
            .find(|r| r.label == "orphaned data")
            .unwrap_or_else(|| panic!("no row reports orphaned data: {rows:?}"));
        let Status::Warn { note } = &row.status else {
            panic!("orphaned data is a warning: {row:?}");
        };
        assert_eq!(row.value, "2 item(s) with no intake", "{row:?}");
        for part in [
            "books: corpus partitions 4; state rows 4; envelopes 4",
            "papers: corpus partitions 3",
        ] {
            assert!(
                note.contains(part),
                "the note does not say `{part}`: {note}"
            );
        }
        assert!(
            !note.contains("partitions 1") && !note.contains("rows 1"),
            "the whole intake is listed as orphaned: {note}"
        );

        // A catalog with nothing derived from it reads clean.
        let clean = tempfile::tempdir().expect("tempdir");
        let cfg = Config::new(clean.path().to_path_buf());
        drop(
            bookrack_catalog::Catalog::open_for_write_unbacked(&cfg.catalog_db()).expect("catalog"),
        );
        let mut rows = Vec::new();
        push_orphan_row(&mut rows, &cfg);
        let row = rows
            .iter()
            .find(|r| r.label == "orphaned data")
            .unwrap_or_else(|| panic!("no row reports orphaned data: {rows:?}"));
        assert!(matches!(row.status, Status::Ok { note: None }), "{row:?}");
        assert_eq!(row.value, "none", "{row:?}");
    }

    #[test]
    fn an_orphan_check_that_did_not_run_is_not_reported_clean() {
        use bookrack_ops::reads::verify::PipelineFindings;

        let in_use = |orphans: Option<Vec<i64>>| PipelineFindings {
            catalog_schema_ok: true,
            corpus_schema_ok: true,
            orphan_corpus_partitions: orphans.clone(),
            orphan_item_states: orphans.clone(),
            orphan_envelopes: orphans,
            ..PipelineFindings::default()
        };
        let unused = || PipelineFindings {
            catalog_missing: true,
            corpus_missing: true,
            ..PipelineFindings::default()
        };

        // The scan itself failed: a warning carrying the reason, even
        // with nothing found.
        let row = orphan_row(&VerifyReport {
            books: PipelineFindings {
                orphan_envelopes: None,
                orphan_scan_error: Some("list envelopes under /data/books: denied".to_string()),
                ..in_use(Some(Vec::new()))
            },
            papers: unused(),
            ..VerifyReport::default()
        });
        let Status::Warn { note } = &row.status else {
            panic!("a check that failed is a warning: {row:?}");
        };
        assert!(note.contains("books check did not finish"), "{note}");
        assert!(note.contains("denied"), "{note}");
        assert_eq!(row.value, "none found", "{row:?}");

        // A store did not open, so its lists are absent: the row says
        // the check is partial instead of reading clean.
        let row = orphan_row(&VerifyReport {
            books: in_use(Some(Vec::new())),
            papers: PipelineFindings {
                catalog_schema_error: Some("catalog schema verification failed".to_string()),
                ..in_use(None)
            },
            ..VerifyReport::default()
        });
        let Status::Ok { note: Some(note) } = &row.status else {
            panic!("a partial check is noted: {row:?}");
        };
        assert!(note.contains("papers check is partial"), "{note}");
        assert_eq!(row.value, "none found", "{row:?}");

        // A pipeline never used and an uninitialised root have nothing
        // to check and nothing to say.
        for report in [
            VerifyReport {
                books: in_use(Some(Vec::new())),
                papers: unused(),
                ..VerifyReport::default()
            },
            VerifyReport {
                not_initialised: true,
                books: unused(),
                papers: unused(),
                ..VerifyReport::default()
            },
        ] {
            let row = orphan_row(&report);
            assert!(matches!(row.status, Status::Ok { note: None }), "{row:?}");
            assert_eq!(row.value, "none", "{row:?}");
        }
    }

    /// Build a survey without a data root behind it, so each wording
    /// case is exercised on its own.
    fn survey_of(livenesses: &[bookrack_catalog::RunLiveness]) -> crate::open_runs::OpenRunSurvey {
        crate::open_runs::OpenRunSurvey {
            runs: livenesses
                .iter()
                .enumerate()
                .map(|(i, liveness)| crate::open_runs::OpenRun {
                    pipeline_run_id: format!("ingest-2026-06-28T10:00:0{i}Z-deadbeef"),
                    command: "ingest".to_string(),
                    started_at: format!("2026-06-28T10:00:0{i}Z"),
                    liveness: liveness.clone(),
                    catalog_db: std::path::PathBuf::from("/data/library/catalog.db"),
                })
                .collect(),
            unreadable: Vec::new(),
        }
    }

    #[test]
    fn a_library_with_no_open_runs_passes_without_a_note() {
        let row = open_runs_row(&survey_of(&[]));
        assert_eq!(row.value, "none open");
        assert!(matches!(row.status, Status::Ok { note: None }), "{row:?}");
    }

    #[test]
    fn a_run_in_flight_is_not_reported_as_a_problem() {
        use bookrack_catalog::RunLiveness;
        let row = open_runs_row(&survey_of(&[RunLiveness::Held, RunLiveness::Held]));
        assert_eq!(row.value, "2 open (2 running, 0 abandoned)");
        assert!(matches!(row.status, Status::Ok { note: None }), "{row:?}");
    }

    #[test]
    fn an_abandoned_run_warns_and_names_the_repair() {
        use bookrack_catalog::RunLiveness;
        let row = open_runs_row(&survey_of(&[RunLiveness::Held, RunLiveness::Abandoned]));
        assert_eq!(row.value, "2 open (1 running, 1 abandoned)");
        let Status::Warn { note } = &row.status else {
            panic!("an abandoned run must warn, got {row:?}");
        };
        assert!(
            note.contains("--close-abandoned-runs"),
            "the note must name the repair, got {note:?}"
        );
    }

    #[test]
    fn a_run_without_a_record_is_reported_but_not_warned_about() {
        use bookrack_catalog::RunLiveness;
        // Nothing proves such a run died, so claiming it did would send
        // an operator to close a row that may be doing work.
        let row = open_runs_row(&survey_of(&[RunLiveness::NoRecord]));
        assert_eq!(row.value, "1 open (0 running, 0 abandoned)");
        let Status::Ok { note: Some(note) } = &row.status else {
            panic!("an unjudged run is reported, not warned about: {row:?}");
        };
        assert!(note.contains("no liveness record"), "{note:?}");
        assert!(
            !note.contains("--close-abandoned-runs"),
            "an unjudged run is not something the repair can act on: {note:?}"
        );
    }

    #[test]
    fn a_catalog_that_would_not_open_makes_the_count_partial() {
        let mut survey = survey_of(&[bookrack_catalog::RunLiveness::Held]);
        survey.unreadable.push((
            std::path::PathBuf::from("/data/library/papers_catalog.db"),
            "catalog database error: disk image is malformed".to_string(),
        ));
        let row = open_runs_row(&survey);
        let Status::Ok { note: Some(note) } = &row.status else {
            panic!("expected a note about the partial count, got {row:?}");
        };
        assert!(note.contains("partial"), "{note:?}");
        assert!(note.contains("papers_catalog.db"), "{note:?}");
    }

    #[test]
    fn an_unused_pipeline_is_reported_absent_rather_than_warned_about() {
        // A book-only library legitimately has no paper stores and no
        // reference store. Warning about them trains the operator to
        // ignore the section; omitting them loses the distinction
        // between "checked, absent" and "not checked".
        let root = tempfile::tempdir().expect("tempdir");
        let cfg = Config::new(root.path().to_path_buf());
        let mut rows = Vec::new();
        push_store_rows(&mut rows, &cfg);

        for label in [
            "papers_catalog.db",
            "papers_corpus.db",
            "lancedb_papers/",
            "reference.db",
        ] {
            let row = rows.iter().find(|r| r.label == label).expect("row present");
            let Status::Ok { note } = &row.status else {
                panic!("an unused pipeline's store is not a warning: {row:?}");
            };
            assert!(note.is_some(), "{row:?}");
            assert_eq!(row.value, "(absent)", "{row:?}");
        }
    }

    #[test]
    fn the_store_rows_materialise_nothing() {
        // The rows open what is there; they must never bring a store
        // into being. Sidecars of an existing WAL database are exempt
        // by the same reasoning `verify`'s pinning test records, so the
        // contract is about `.db` files.
        let root = tempfile::tempdir().expect("tempdir");
        let cfg = Config::new(root.path().to_path_buf());
        let mut rows = Vec::new();
        push_store_rows(&mut rows, &cfg);

        let created: Vec<String> = std::fs::read_dir(root.path())
            .expect("read data dir")
            .map(|e| e.expect("dir entry").file_name().display().to_string())
            .filter(|name| name.ends_with(".db"))
            .collect();
        assert!(created.is_empty(), "{created:?}");
    }

    #[test]
    fn a_store_this_binary_cannot_open_fails_instead_of_passing_on_presence() {
        // Presence was the whole check, so a corpus this binary cannot
        // open -- the state that stops the daemon coming up -- drew a
        // plain OK row naming its path.
        let root = tempfile::tempdir().expect("tempdir");
        let cfg = Config::new(root.path().to_path_buf());
        std::fs::write(cfg.corpus_db(), b"this is not a database").expect("write a broken store");

        let mut rows = Vec::new();
        push_store_rows(&mut rows, &cfg);

        let row = rows
            .iter()
            .find(|r| r.label == "corpus.db")
            .expect("row present");
        let Status::Fail { note } = &row.status else {
            panic!("a store that cannot be opened is a failure: {row:?}");
        };
        assert!(!note.is_empty(), "{row:?}");
    }

    #[test]
    fn an_ingested_pipeline_without_its_vector_index_is_a_warning() {
        // Content that is ingested but not indexed answers no search,
        // and nothing else in the report says so.
        let root = tempfile::tempdir().expect("tempdir");
        let cfg = Config::new(root.path().to_path_buf());
        drop(
            bookrack_corpus::Corpus::open_for_write(&cfg.corpus_db())
                .expect("create the book corpus"),
        );
        let mut rows = Vec::new();
        push_store_rows(&mut rows, &cfg);

        let books = rows
            .iter()
            .find(|r| r.label == "lancedb/")
            .expect("row present");
        assert!(
            matches!(books.status, Status::Warn { .. }),
            "an unindexed corpus is a warning: {books:?}"
        );
        // The paper side is untouched, so it stays a quiet absence.
        let papers = rows
            .iter()
            .find(|r| r.label == "lancedb_papers/")
            .expect("row present");
        assert!(matches!(papers.status, Status::Ok { .. }), "{papers:?}");
    }

    #[test]
    fn the_report_names_the_vantage_point_that_produced_it() {
        // Two runs on one machine produce reports of different shapes
        // depending on whether a daemon answered. Without this row an
        // operator comparing them has nothing to explain the difference.
        let socket = std::path::PathBuf::from("/run/bookrack/control.sock");
        let mut rows = Vec::new();
        push_reporter_row(
            &mut rows,
            &Reporter::Daemon {
                rerank_slots: None,
                mcp_addr: "127.0.0.1:8391",
                control_socket: Some(&socket),
            },
        );
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].label, "report by");
        let Status::Ok { note } = &rows[0].status else {
            panic!("a daemon-served report is not a fault: {rows:?}");
        };
        assert!(
            note.as_deref().is_some_and(|n| n.contains("control.sock")),
            "{rows:?}"
        );

        // An empty runtime directory holds no lock, so the in-process
        // row reports the plain "no daemon" reading.
        let runtime = tempfile::tempdir().expect("tempdir");
        let mut rows = Vec::new();
        push_reporter_row(
            &mut rows,
            &Reporter::InProcess {
                runtime_dir: Some(runtime.path()),
            },
        );
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].value, "this process");
        let Status::Ok { note } = &rows[0].status else {
            panic!("no daemon running is an answer, not a fault: {rows:?}");
        };
        assert_eq!(note.as_deref(), Some("no daemon is running"));
    }

    #[test]
    fn a_daemon_that_holds_the_lock_but_did_not_answer_is_flagged() {
        // The case the row exists for: a daemon is up, the client fell
        // back to gathering in-process, and the report that comes out
        // covers the configured MCP address rather than the bound one.
        let runtime = tempfile::tempdir().expect("tempdir");
        let lock_path = runtime.path().join(bookrack_session::tty_lock_name());
        let _held = bookrack_session::TtyLock::acquire(&lock_path, 4242, "127.0.0.1:8391", None)
            .expect("hold the session lock");

        let mut rows = Vec::new();
        push_reporter_row(
            &mut rows,
            &Reporter::InProcess {
                runtime_dir: Some(runtime.path()),
            },
        );

        assert_eq!(rows.len(), 1, "{rows:?}");
        let Status::Warn { note } = &rows[0].status else {
            panic!("a daemon that did not answer is a warning: {rows:?}");
        };
        assert!(note.contains("4242"), "{note}");
    }

    #[test]
    fn a_corrupt_queue_snapshot_is_a_failure_and_an_absent_one_is_not() {
        // The daemon reads this file at start-up and refuses to come up
        // on a parse error. Until doctor read it too, the first symptom
        // was a daemon that would not start and a report that was all
        // green.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("queue.json");

        let absent = queue_snapshot_row(&path, Ok(crate::queue::QueueState::default()));
        assert!(matches!(absent.status, Status::Ok { .. }), "{absent:?}");
        assert_eq!(absent.value, "(absent)");

        std::fs::write(&path, b"{ not json").expect("write a corrupt snapshot");
        let loaded = crate::queue::load(&path);
        assert!(loaded.is_err(), "the corrupt document must not parse");
        let row = queue_snapshot_row(&path, loaded);
        let Status::Fail { note } = &row.status else {
            panic!("an unparseable queue snapshot blocks start-up: {row:?}");
        };
        assert!(note.contains("will not come up"), "{note}");
    }

    #[test]
    fn a_queue_snapshot_from_a_newer_binary_fails_with_its_own_repair() {
        // Doctor is what an operator runs after a downgrade, so this is
        // the row that has to tell them what they are looking at. The
        // repair for a corrupt document — remove it — destroys a
        // newer-version document's jobs, which are still readable by
        // the version that wrote them.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("queue.json");
        let doc = format!(
            "{{\"schema_version\": {}, \"paused\": false, \"jobs\": []}}",
            crate::queue::QUEUE_SCHEMA_VERSION + 1
        );
        std::fs::write(&path, doc.as_bytes()).expect("write a newer snapshot");

        let row = queue_snapshot_row(&path, crate::queue::load(&path));
        let Status::Fail { note } = &row.status else {
            panic!("a queue document this binary refuses blocks start-up: {row:?}");
        };
        assert!(
            row.value
                .contains(&(crate::queue::QUEUE_SCHEMA_VERSION + 1).to_string()),
            "the value column reports the version on disk: {}",
            row.value
        );
        assert!(
            note.contains(&crate::queue::QUEUE_SCHEMA_VERSION.to_string()),
            "the note reports the version this binary reads: {note}"
        );
        assert!(
            !note.contains("removed"),
            "removing this document destroys jobs the newer version still reads: {note}"
        );
    }

    #[test]
    fn the_disk_row_reads_the_volume_holding_the_data_root() {
        // Nothing else in the report answers "is there room for the
        // next ingest": the store rows say a database is there, not
        // that it can grow.
        let root = tempfile::tempdir().expect("tempdir");
        let cfg = Config::new(root.path().to_path_buf());
        let mut rows = Vec::new();
        push_disk_free_row(&mut rows, &cfg);

        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].label, "disk free");
        // A test host with no room left is a real state, and the row is
        // then a warning; what must never happen is a silent pass with
        // no reading taken.
        assert_ne!(rows[0].value, "(unknown)", "{rows:?}");
        assert!(
            !matches!(rows[0].status, Status::Fail { .. }),
            "free space is a warning, not a hard failure: {rows:?}"
        );
    }

    #[test]
    fn the_reranker_model_hint_names_what_the_install_downloads() {
        // The install is several hundred megabytes; a hint that does not
        // say so is one an operator on a metered link or a nearly full
        // volume cannot act on.
        let pin = &bookrack_config::reranker_model_pin::RERANKER_MODEL_PINS[0];
        let row = reranker_model_row(
            pin.tag,
            &crate::rerank_supervisor::RerankerModelState::NotInstalled {
                tag: pin.tag.to_string(),
            },
        );
        let Status::Fail { note } = &row.status else {
            panic!("a missing model is a failure: {row:?}");
        };
        assert!(note.contains(&bytes_human(pin.bytes)), "{note}");
    }

    #[test]
    fn a_backup_directory_whose_parent_is_missing_is_a_warning() {
        // The directory is created on demand, so its absence is not a
        // fault -- but a destination that cannot be created fails at the
        // moment a migration is about to rewrite a store.
        let root = tempfile::tempdir().expect("tempdir");
        let ok = backup_dir_row(&root.path().join("backup"), false);
        assert!(matches!(ok.status, Status::Ok { .. }), "{ok:?}");

        let unreachable = backup_dir_row(&root.path().join("gone/backup"), true);
        let Status::Warn { note } = &unreachable.status else {
            panic!("an uncreatable backup destination is a warning: {unreachable:?}");
        };
        assert!(note.contains("BOOKRACK_BACKUP_DIR"), "{note}");
    }

    /// Seed a data root that declares the built-in profile in its
    /// manifest and carries `pipeline`'s corpus database stamped by
    /// `stamp`, and return the registry entry pointing at it. The
    /// built-in resolves without a profile file, so the caller can hand
    /// the coherence pass an empty profile directory.
    fn root_with_built_stamps(
        root: &Path,
        pipeline: crate::profile::Pipeline,
        stamp: impl FnOnce(&bookrack_corpus::Corpus, &bookrack_index_profile::IndexProfile),
    ) -> LibraryEntry {
        bookrack_config::set_manifest_index_profile(
            root,
            Some(bookrack_index_profile::PROFILE_QWEN3_06B_DEFAULT),
            bookrack_config::ManifestIdentitySeed {
                name: "stamped",
                kind: &bookrack_config::LibraryKind::Test,
                description: None,
                registered_uuid: None,
            },
        )
        .expect("seed a manifest declaring a profile");
        let (profile, _) = resolve(None, bookrack_index_profile::PROFILE_QWEN3_06B_DEFAULT)
            .expect("resolve the built-in profile")
            .expect("the built-in profile is defined");
        let corpus = bookrack_corpus::Corpus::open_for_write(&pipeline.corpus_db(root))
            .expect("create corpus");
        stamp(&corpus, &profile);
        drop(corpus);

        let mut entry = entry("stamped", None);
        entry.data_dir = root.to_path_buf();
        entry
    }

    /// Record `stamps` in `corpus` the way a completed build would.
    fn write_stamps(corpus: &bookrack_corpus::Corpus, stamps: &IndexStamps) {
        for (key, value) in [
            (bookrack_corpus::EMBED_MODEL_KEY, stamps.embed_model.clone()),
            (
                bookrack_corpus::VECTOR_DIM_KEY,
                stamps.vector_dim.to_string(),
            ),
            (
                bookrack_corpus::CHUNK_VERSION_KEY,
                stamps.chunk_version.to_string(),
            ),
            (
                bookrack_corpus::NORMALIZE_VERSION_KEY,
                stamps.normalize_version.to_string(),
            ),
        ] {
            corpus.meta_set(key, &value).expect("stamp the corpus");
        }
    }

    #[test]
    fn coherence_compares_every_stamp_not_only_the_embed_pair() {
        // The OK summary promises the referenced profiles are "coherent
        // with their built indexes". A corpus whose embed pair agrees but
        // whose chunk version does not is exactly what the daemon refuses
        // to bring up, so it must not land on that summary.
        let root = tempfile::tempdir().expect("tempdir");
        let pipeline = crate::profile::Pipeline::Books;
        let entry = root_with_built_stamps(root.path(), pipeline, |corpus, profile| {
            let mut built = pipeline.target_stamps(&profile.embed.model, profile.embed.dim);
            built.chunk_version += 1;
            write_stamps(corpus, &built);
        });
        let profiles = tempfile::tempdir().expect("tempdir");

        let mut rows = Vec::new();
        push_index_profile_coherence_rows_in(
            &mut rows,
            &RegistryProbe::Entries(vec![entry]),
            Some(profiles.path()),
        );

        assert_eq!(rows.len(), 1, "{rows:?}");
        let Status::Warn { note } = &rows[0].status else {
            panic!("a stamp divergence is a warning, not a pass: {rows:?}");
        };
        assert!(note.contains("chunk_version"), "{note}");
    }

    #[test]
    fn a_reranker_model_the_installer_cannot_provide_is_not_sent_to_it() {
        use crate::rerank_supervisor::RerankerModelState;
        let tag = "synthetic-reranker:unpinned";
        let state = RerankerModelState::Unpinned {
            tag: tag.to_string(),
        };
        let row = reranker_model_row(tag, &state);
        let Status::Fail { note } = &row.status else {
            panic!("a missing model fails the row: {row:?}");
        };
        assert!(
            !note.contains("--install-reranker") && !note.contains("setup reranker"),
            "the installer downloads only pinned models into the managed directory: {note}"
        );
        assert!(
            note.contains(bookrack_config::RERANKER_URL_ENV)
                && !note.contains("BOOKRACK_RERANKER_MODEL"),
            "{note}"
        );
        let row = reranker_model_row(
            "Qwen3-Reranker-0.6B",
            &RerankerModelState::NotInstalled {
                tag: "Qwen3-Reranker-0.6B".to_string(),
            },
        );
        let Status::Fail { note } = &row.status else {
            panic!("a missing model fails the row: {row:?}");
        };
        assert!(note.contains("setup reranker"), "{note}");
    }

    #[test]
    fn an_invalid_profile_still_gets_its_stamps_compared() {
        // Validation and stamp coherence are two facts about a library;
        // a profile that fails the first still has its index compared,
        // the way `index-profile current` compares it.
        let root = tempfile::tempdir().expect("tempdir");
        let pipeline = crate::profile::Pipeline::Books;
        let entry = root_with_built_stamps(root.path(), pipeline, |corpus, profile| {
            let mut built = pipeline.target_stamps(&profile.embed.model, profile.embed.dim);
            built.chunk_version += 1;
            write_stamps(corpus, &built);
        });
        let profiles = tempfile::tempdir().expect("tempdir");
        let name = bookrack_index_profile::PROFILE_QWEN3_06B_DEFAULT;
        let source = bookrack_index_profile::builtin_toml(name).expect("the built-in source");
        let broken = source.replace("backend = \"ollama\"", "backend = \"synthetic-backend\"");
        assert_ne!(broken, source, "the fixture must break the embed backend");
        std::fs::write(
            bookrack_index_profile::user_profile_path(profiles.path(), name),
            broken,
        )
        .expect("shadow the built-in with an invalid user profile");

        let mut rows = Vec::new();
        push_index_profile_coherence_rows_in(
            &mut rows,
            &RegistryProbe::Entries(vec![entry]),
            Some(profiles.path()),
        );

        let notes: Vec<&str> = rows
            .iter()
            .filter_map(|row| match &row.status {
                Status::Warn { note } => Some(note.as_str()),
                _ => None,
            })
            .collect();
        assert!(
            notes.iter().any(|n| n.contains("has validation errors")),
            "{rows:?}"
        );
        assert!(
            notes.iter().any(|n| n.contains("chunk_version")),
            "the stamps must still be compared: {rows:?}"
        );
    }

    #[test]
    fn a_coherence_row_names_the_definition_that_answered() {
        // A user file and the built-in it shadows carry the same name,
        // so a row naming the name alone leaves the operator without the
        // one thing they need to act: which of the two definitions the
        // library actually runs under.
        let root = tempfile::tempdir().expect("tempdir");
        let pipeline = crate::profile::Pipeline::Books;
        let entry = root_with_built_stamps(root.path(), pipeline, |corpus, profile| {
            let mut built = pipeline.target_stamps(&profile.embed.model, profile.embed.dim);
            built.chunk_version += 1;
            write_stamps(corpus, &built);
        });
        let profiles = tempfile::tempdir().expect("tempdir");
        let name = bookrack_index_profile::PROFILE_QWEN3_06B_DEFAULT;
        std::fs::write(
            bookrack_index_profile::user_profile_path(profiles.path(), name),
            bookrack_index_profile::builtin_toml(name).expect("the built-in source"),
        )
        .expect("shadow the built-in with a user profile");

        let mut rows = Vec::new();
        push_index_profile_coherence_rows_in(
            &mut rows,
            &RegistryProbe::Entries(vec![entry]),
            Some(profiles.path()),
        );

        assert_eq!(rows.len(), 1, "{rows:?}");
        let Status::Warn { note } = &rows[0].status else {
            panic!("a stamp divergence is a warning, not a pass: {rows:?}");
        };
        assert!(note.contains("user"), "{note}");
    }

    #[test]
    fn coherence_covers_the_paper_pipeline() {
        // One profile governs both pipelines and papers carry their own
        // chunking constant, so a paper index built under a different one
        // is the same bring-up failure as a book index -- checking the
        // book corpus alone reports a library the daemon will refuse as
        // coherent.
        let root = tempfile::tempdir().expect("tempdir");
        let pipeline = crate::profile::Pipeline::Papers;
        let entry = root_with_built_stamps(root.path(), pipeline, |corpus, profile| {
            let mut built = pipeline.target_stamps(&profile.embed.model, profile.embed.dim);
            built.chunk_version += 1;
            write_stamps(corpus, &built);
        });
        assert!(
            !crate::profile::Pipeline::Books
                .corpus_db(root.path())
                .exists(),
            "the scenario is a library indexed on the paper side only",
        );
        let profiles = tempfile::tempdir().expect("tempdir");

        let mut rows = Vec::new();
        push_index_profile_coherence_rows_in(
            &mut rows,
            &RegistryProbe::Entries(vec![entry]),
            Some(profiles.path()),
        );

        assert_eq!(rows.len(), 1, "{rows:?}");
        let Status::Warn { note } = &rows[0].status else {
            panic!("a stamp divergence is a warning, not a pass: {rows:?}");
        };
        assert!(note.contains("papers"), "{note}");
        assert!(note.contains("chunk_version"), "{note}");
    }

    #[test]
    fn coherence_does_not_promise_a_refused_start_without_a_vector_store() {
        // The daemon only verifies stamps when the vector store holds
        // rows, so a divergence under an unbuilt vector store does not
        // stop it from starting. Saying it does sends the operator after
        // a failure they will not see.
        let root = tempfile::tempdir().expect("tempdir");
        let pipeline = crate::profile::Pipeline::Books;
        let entry = root_with_built_stamps(root.path(), pipeline, |corpus, profile| {
            let mut built = pipeline.target_stamps(&profile.embed.model, profile.embed.dim);
            built.embed_model = "some-other-model".to_string();
            write_stamps(corpus, &built);
        });
        assert!(
            !crate::profile::Pipeline::Books
                .lancedb_dir(root.path())
                .exists(),
            "the scenario is a corpus stamped without a vector store",
        );
        let profiles = tempfile::tempdir().expect("tempdir");

        let mut rows = Vec::new();
        push_index_profile_coherence_rows_in(
            &mut rows,
            &RegistryProbe::Entries(vec![entry]),
            Some(profiles.path()),
        );

        assert_eq!(rows.len(), 1, "{rows:?}");
        let Status::Warn { note } = &rows[0].status else {
            panic!("a stamp divergence is a warning, not a pass: {rows:?}");
        };
        assert!(
            !note.contains("refuse to start"),
            "no vector store was built, so bring-up is not blocked: {note}"
        );
    }

    #[test]
    fn a_registry_that_is_absent_or_uncreated_is_one_row_and_no_fault() {
        // `Ok(None)` is "no registry is configured"; a `NotFound` read
        // failure is a configured path the write verbs have not created
        // yet. Neither is a fault, so neither may fail or warn — the
        // reporting above must not be bought by warning on fresh
        // installs — and the index-profile section has nothing to say.
        let listed: [Result<Option<Vec<LibraryEntry>>, ConfigError>; 2] = [
            Ok(None),
            Err(ConfigError::RegistryUnreadable {
                path: std::path::PathBuf::from("/roots/registry.toml"),
                source: std::io::Error::from(std::io::ErrorKind::NotFound),
            }),
        ];
        for outcome in listed {
            let probe = probe_registry(outcome);
            assert!(
                matches!(probe, RegistryProbe::Absent),
                "expected an absent registry, got {probe:?}"
            );
            let mut rows = Vec::new();
            push_registry_consistency_rows(&mut rows, &probe);
            push_index_profile_coherence_rows(&mut rows, &probe);
            assert_eq!(rows.len(), 1, "{rows:?}");
            assert_eq!(rows[0].label, "registry", "{rows:?}");
            assert!(!rows[0].status.is_fail(), "{rows:?}");
        }
    }

    #[test]
    fn an_absent_registry_names_where_init_creates_it() {
        let row = absent_registry_row(Some(Path::new("/config/bookrack/registry.toml")));
        assert_eq!(row.label, "registry");
        assert_eq!(row.value, "/config/bookrack/registry.toml");
        assert!(
            matches!(&row.status, Status::Ok { note: Some(n) } if n == "not created yet; `bookrack init` creates it"),
            "{row:?}"
        );

        // With no location, nothing can register a library until one
        // is named: a warning that names the variable.
        let row = absent_registry_row(None);
        assert_eq!(row.value, "(no location)");
        assert!(
            matches!(&row.status, Status::Warn { note } if note.contains(bookrack_config::REGISTRY_ENV)),
            "{row:?}"
        );
    }

    #[test]
    fn an_empty_registry_is_one_row_saying_how_to_create_a_library() {
        let probe = RegistryProbe::Entries(Vec::new());
        let mut rows = Vec::new();
        push_registry_consistency_rows(&mut rows, &probe);
        push_index_profile_coherence_rows(&mut rows, &probe);
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].label, "registry");
        assert_eq!(rows[0].value, "0 entries");
        assert!(
            matches!(&rows[0].status, Status::Ok { note: Some(n) } if n.contains("`bookrack init`")),
            "{rows:?}"
        );
    }

    /// Target stamps standing in for a clean build, and the record a
    /// matching build would leave behind.
    fn target_and_matching_built() -> (IndexStamps, crate::profile::BuiltStamps) {
        let target = crate::profile::Pipeline::Books.target_stamps("m", 8);
        let built = crate::profile::BuiltStamps {
            embed_model: Some(target.embed_model.clone()),
            vector_dim: Some(target.vector_dim),
            chunk_version: Some(target.chunk_version),
            normalize_version: Some(target.normalize_version),
        };
        (target, built)
    }

    #[test]
    fn an_unresolved_or_invalid_reference_is_flagged() {
        // Unresolved profile.
        assert!(reference_issue("lib", "p", &Ok(None)).is_some());
        // Failed to load.
        assert!(reference_issue("lib", "p", &Err("boom".to_string())).is_some());
        // Has validation errors, and the row says which definition to
        // go and fix.
        let note = reference_issue(
            "lib",
            "p",
            &Ok(Some(("m".to_string(), 8, true, ProfileOrigin::User))),
        )
        .expect("validation errors flagged");
        assert!(note.contains("user file"), "{note}");
        // A profile that resolved cleanly leaves the stamp comparison to
        // run; the reference itself is not a problem.
        assert!(
            reference_issue(
                "lib",
                "p",
                &Ok(Some(("m".to_string(), 8, false, ProfileOrigin::BuiltIn)))
            )
            .is_none()
        );
    }

    #[test]
    fn every_stamp_divergence_is_flagged_and_a_matching_index_is_not() {
        let (target, built) = target_and_matching_built();
        assert!(
            stamp_issue(
                "lib",
                "p",
                crate::profile::Pipeline::Books,
                &target,
                Ok(Some(built.clone())),
                true,
            )
            .is_none()
        );

        // One case per stamp: each of the four must be able to raise the
        // row on its own, which the embed-pair comparison this replaced
        // could not do for the latter two.
        let cases: [(&str, crate::profile::BuiltStamps); 4] = [
            (
                "embed.model",
                crate::profile::BuiltStamps {
                    embed_model: Some("other".to_string()),
                    ..built.clone()
                },
            ),
            (
                "embed.dim",
                crate::profile::BuiltStamps {
                    vector_dim: Some(target.vector_dim + 1),
                    ..built.clone()
                },
            ),
            (
                "chunk_version",
                crate::profile::BuiltStamps {
                    chunk_version: Some(target.chunk_version + 1),
                    ..built.clone()
                },
            ),
            (
                "normalize_version",
                crate::profile::BuiltStamps {
                    normalize_version: Some(target.normalize_version + 1),
                    ..built.clone()
                },
            ),
        ];
        for (field, drifted) in cases {
            let note = stamp_issue(
                "lib",
                "p",
                crate::profile::Pipeline::Books,
                &target,
                Ok(Some(drifted)),
                true,
            )
            .unwrap_or_else(|| panic!("a divergent {field} must be flagged"));
            assert!(note.contains(field), "{field}: {note}");
            if field == "embed.dim" {
                // Opening a library compares the width the backend
                // produces with the stamp, never the profile's
                // declaration, so a declared-dimension divergence
                // predicts no refusal.
                assert!(!note.contains("refuse"), "{field}: {note}");
                assert!(
                    note.contains("checks the declared dimension"),
                    "{field}: {note}"
                );
            } else {
                assert!(
                    note.contains("refuses to serve a non-empty index"),
                    "{field}: {note}"
                );
            }
        }
    }

    #[test]
    fn a_note_keeps_two_findings_and_counts_the_rest() {
        // Four simultaneous divergences must not run the row off the
        // table; the count stands in for what is elided.
        let (target, _) = target_and_matching_built();
        let note = stamp_issue(
            "lib",
            "p",
            crate::profile::Pipeline::Books,
            &target,
            Ok(Some(crate::profile::BuiltStamps {
                embed_model: Some("other".to_string()),
                vector_dim: Some(target.vector_dim + 1),
                chunk_version: Some(target.chunk_version + 1),
                normalize_version: Some(target.normalize_version + 1),
            })),
            true,
        )
        .expect("four divergences flagged");
        assert!(note.contains("(+2 more)"), "{note}");
        assert!(!note.contains("normalize_version"), "{note}");
    }

    #[test]
    fn the_stamp_check_is_skipped_when_the_index_is_unbuilt_or_unstamped() {
        let (target, _) = target_and_matching_built();
        // Corpus missing, so no index has been built yet.
        assert!(
            stamp_issue(
                "lib",
                "p",
                crate::profile::Pipeline::Books,
                &target,
                Ok(None),
                false
            )
            .is_none()
        );
        // A corpus that opened but carries no stamps has nothing to
        // compare either; reporting four missing stamps on a library
        // that was never indexed is noise, not a finding.
        assert!(
            stamp_issue(
                "lib",
                "p",
                crate::profile::Pipeline::Books,
                &target,
                Ok(Some(crate::profile::BuiltStamps::default())),
                false,
            )
            .is_none()
        );
    }

    #[test]
    fn an_unreadable_corpus_is_flagged_instead_of_skipped() {
        // An existing corpus that cannot be opened is a distinct state
        // from "unbuilt": the check must surface it, not report clean.
        let (target, _) = target_and_matching_built();
        let note = stamp_issue(
            "lib",
            "p",
            crate::profile::Pipeline::Books,
            &target,
            Err("schema version 99 is newer than this binary".to_string()),
            false,
        )
        .expect("unreadable corpus flagged");
        assert!(note.contains("cannot be opened"), "{note}");
        assert!(note.contains("was not checked"), "{note}");
    }

    #[test]
    fn report_failure_summary_counts_only_fail_rows() {
        let report = Report {
            rows: vec![
                row("a", "x", Status::Ok { note: None }),
                row(
                    "b",
                    "y",
                    Status::Warn {
                        note: "soft".to_string(),
                    },
                ),
                row(
                    "c",
                    "z",
                    Status::Fail {
                        note: "hard".to_string(),
                    },
                ),
                row(
                    "d",
                    "w",
                    Status::Fail {
                        note: "hard".to_string(),
                    },
                ),
            ],
        };
        assert!(report.has_failures());
        assert_eq!(report.failure_count(), 2);
    }

    #[test]
    fn report_with_only_ok_rows_passes() {
        let report = Report {
            rows: vec![
                row("a", "x", Status::Ok { note: None }),
                row(
                    "b",
                    "y",
                    Status::Ok {
                        note: Some("hint".to_string()),
                    },
                ),
            ],
        };
        assert!(!report.has_failures());
        assert_eq!(report.failure_count(), 0);
    }

    #[test]
    fn json_serialisation_flattens_status_field() {
        let report = Report {
            rows: vec![row(
                "data root",
                "/abs",
                Status::Ok {
                    note: Some("via flag".to_string()),
                },
            )],
        };
        let serialised = serde_json::to_string(&report).expect("serialises");
        assert!(serialised.contains(r#""label":"data root""#));
        assert!(serialised.contains(r#""status":"ok""#));
        assert!(serialised.contains(r#""note":"via flag""#));
    }

    #[test]
    fn data_root_status_is_ok_outside_a_bundle() {
        let status = data_root_status("--library flag", None);
        match status {
            Status::Ok { note } => {
                assert_eq!(note.as_deref(), Some("resolved via --library flag"));
            }
            other => panic!("expected Ok, got {other:?}"),
        }
    }

    #[test]
    fn data_root_status_warns_when_the_root_is_inside_a_bundle() {
        let bundle = std::path::PathBuf::from("/Applications/Bookrack.app");
        let status = data_root_status("--library flag", Some(&bundle));
        let Status::Warn { note } = status else {
            panic!("a root inside a bundle must warn");
        };
        assert!(
            note.contains("/Applications/Bookrack.app"),
            "missing the bundle: {note}"
        );
        assert!(
            note.contains("bookrack libraries add <name> <path> --repoint"),
            "missing the way out: {note}"
        );
    }

    #[test]
    fn json_serialisation_omits_note_when_ok_without_note() {
        let report = Report {
            rows: vec![row("a", "x", Status::Ok { note: None })],
        };
        let serialised = serde_json::to_string(&report).expect("serialises");
        assert!(serialised.contains(r#""status":"ok""#));
        assert!(
            !serialised.contains(r#""note""#),
            "note should be elided: {serialised}"
        );
    }

    fn write_legacy_envelope(dir: &std::path::Path, intake_id: i64) -> std::path::PathBuf {
        let path = dir.join(bookrack_extract::envelope_filename_legacy(intake_id));
        std::fs::write(&path, b"{\"schema_version\":2}").expect("seed envelope");
        path
    }

    #[test]
    fn rename_envelopes_dry_run_plan_matches_a_real_run() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let books = tmp.path().join("books");
        let papers = tmp.path().join("papers");
        std::fs::create_dir_all(&books).unwrap();
        std::fs::create_dir_all(&papers).unwrap();
        write_legacy_envelope(&books, 1);
        write_legacy_envelope(&books, 2);
        write_legacy_envelope(&papers, 1);

        let plan = rename_envelopes_in(&books, &papers, true);
        assert_eq!(plan.renamed.len(), 3);
        assert!(plan.failures.is_empty());

        let applied = rename_envelopes_in(&books, &papers, false);
        let plan_pairs: Vec<_> = plan.renamed.iter().map(|a| (&a.from, &a.to)).collect();
        let applied_pairs: Vec<_> = applied.renamed.iter().map(|a| (&a.from, &a.to)).collect();
        assert_eq!(plan_pairs, applied_pairs);
        assert!(applied.failures.is_empty());

        assert!(
            books
                .join(bookrack_extract::envelope_filename(
                    bookrack_core::ItemKind::Book,
                    1
                ))
                .exists(),
            "book-1 envelope should now exist with the kinded prefix"
        );
        assert!(
            papers
                .join(bookrack_extract::envelope_filename(
                    bookrack_core::ItemKind::Paper,
                    1
                ))
                .exists(),
            "paper-1 envelope should now exist with the kinded prefix"
        );
    }

    #[test]
    fn rename_envelopes_is_idempotent() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let books = tmp.path().join("books");
        let papers = tmp.path().join("papers");
        std::fs::create_dir_all(&books).unwrap();
        std::fs::create_dir_all(&papers).unwrap();
        write_legacy_envelope(&books, 7);

        let first = rename_envelopes_in(&books, &papers, false);
        assert_eq!(first.renamed.len(), 1);

        let second = rename_envelopes_in(&books, &papers, false);
        assert!(
            second.renamed.is_empty(),
            "second pass should find nothing to rename"
        );
        assert_eq!(second.already_prefixed, 1);
    }

    #[test]
    fn rename_envelopes_moves_only_unprefixed_names() {
        // A name carrying any kind's prefix already records its kind,
        // the reference one included, which the book and paper check
        // before the parse does not cover; only the unprefixed form is
        // moved.
        let tmp = tempfile::tempdir().expect("tempdir");
        let books = tmp.path().join("books");
        let papers = tmp.path().join("papers");
        std::fs::create_dir_all(&books).unwrap();
        std::fs::create_dir_all(&papers).unwrap();
        let kinded = books.join(bookrack_extract::envelope_filename(
            bookrack_core::ItemKind::Reference,
            7,
        ));
        std::fs::write(&kinded, b"{}").expect("seed a kinded envelope");
        write_legacy_envelope(&books, 8);

        let report = rename_envelopes_in(&books, &papers, false);

        let moved: Vec<&str> = report.renamed.iter().map(|a| a.from.as_str()).collect();
        assert_eq!(
            moved,
            [books
                .join(bookrack_extract::envelope_filename_legacy(8))
                .display()
                .to_string()],
            "{report:?}"
        );
        assert!(kinded.exists(), "a kinded name was moved: {report:?}");
    }

    #[test]
    fn rename_envelopes_leaves_a_taken_kinded_name_alone() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let books = tmp.path().join("books");
        let papers = tmp.path().join("papers");
        std::fs::create_dir_all(&books).unwrap();
        std::fs::create_dir_all(&papers).unwrap();
        let legacy = write_legacy_envelope(&books, 3);
        let kinded = books.join(bookrack_extract::envelope_filename(
            bookrack_core::ItemKind::Book,
            3,
        ));
        std::fs::write(&kinded, b"{\"schema_version\":3}").unwrap();

        let applied = rename_envelopes_in(&books, &papers, false);
        assert_eq!(
            std::fs::read(&kinded).unwrap(),
            b"{\"schema_version\":3}",
            "the kinded envelope was overwritten by the legacy one"
        );
        assert!(legacy.exists(), "the legacy envelope was moved");
        assert!(applied.renamed.is_empty(), "{applied:?}");
        assert!(applied.failures.is_empty(), "{applied:?}");
        let skipped: Vec<_> = applied
            .target_exists
            .iter()
            .map(|a| (a.from.as_str(), a.to.as_str()))
            .collect();
        let (from, to) = (legacy.display().to_string(), kinded.display().to_string());
        assert_eq!(skipped, [(from.as_str(), to.as_str())]);

        // The plan says the same before anything is touched.
        let plan = rename_envelopes_in(&books, &papers, true);
        assert!(plan.renamed.is_empty(), "{plan:?}");
        assert_eq!(plan.target_exists.len(), 1, "{plan:?}");
    }

    #[test]
    fn rename_envelopes_tolerates_missing_opaque_stores() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let books = tmp.path().join("books");
        let papers = tmp.path().join("papers");
        // Neither directory exists.
        let report = rename_envelopes_in(&books, &papers, false);
        assert!(report.renamed.is_empty());
        assert!(report.failures.is_empty());
    }
}
