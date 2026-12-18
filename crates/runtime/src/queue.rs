// SPDX-License-Identifier: Apache-2.0

//! Persistent state file for the daemon's ingest queue, plus the
//! single-puller worker that drains it.
//!
//! The queue lives in a single JSON document in the daemon state
//! directory — it spans libraries, so it belongs to the daemon process
//! rather than to any one data root. The document is serialised through
//! serde and rewritten atomically through a sibling temp file +
//! `rename`, and is read through a version gate that refuses a document
//! a later binary wrote. The worker is one async task that polls the
//! file under a shared `Mutex`, pulls the next pending job, runs an
//! injected per-job `runner` future, and writes the outcome back. The
//! control-plane handlers reuse the same primitives to enqueue, cancel,
//! fail, and retry jobs.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::Utc;
use eyre::{Context, Result, eyre};
use serde::Serialize;
use tempfile::NamedTempFile;
use tokio::sync::broadcast;
use uuid::Uuid;

use bookrack_core::queue::{
    FragmentMiss, QueueReadError, document_version, match_id_fragment, read_document,
};
pub use bookrack_core::queue::{
    IngestJob, JobInput, JobOp, JobState, Priority, QUEUE_SCHEMA_VERSION, QueueJob, QueueState,
};
use bookrack_core::{Explain, ItemKind, Problem};

use crate::control::events::{
    DegradedCause, Event, EventStreamHandle, JobOutcomeSummary, QueueTick,
};

/// Why a persisted queue document could not be turned into a
/// [`QueueState`].
///
/// Every variant names the document, because the daemon reads it before
/// anything else it does is visible and the path is not one an operator
/// passed in. `Display` stays a self-sufficient single line for the log;
/// the three-part wording is assembled in the [`Explain`] impl.
#[derive(Debug, thiserror::Error)]
pub enum QueueLoadError {
    /// The document exists but could not be read.
    #[error("cannot read the queue document at {path}: {source}")]
    Read {
        /// The document that could not be read.
        path: PathBuf,
        /// The failing read.
        #[source]
        source: std::io::Error,
    },

    /// The document is not the JSON this binary's schema describes.
    #[error("cannot parse the queue document at {path}: {source}")]
    Parse {
        /// The document that could not be parsed.
        path: PathBuf,
        /// The failing deserialization.
        #[source]
        source: serde_json::Error,
    },

    /// The document records a schema version above this binary's, so it
    /// carries fields this binary has no field for.
    #[error("queue document at {path} records schema version {found}, newer than {expected}")]
    SchemaTooNew {
        /// The document that was left untouched.
        path: PathBuf,
        /// The version the document records.
        found: u32,
        /// The version this binary reads, [`QUEUE_SCHEMA_VERSION`].
        expected: u32,
    },
}

impl Explain for QueueLoadError {
    fn explain(&self) -> Problem {
        match self {
            // Past tense: a directory made readable again clears this
            // without the document changing.
            QueueLoadError::Read { path, source } => {
                Problem::new("could not read the queue document")
                    .detail(format!("Reading {} failed: {source}.", path.display()))
                    .hint("Check that the daemon state directory is readable by this user.")
            }

            QueueLoadError::Parse { path, source } => {
                Problem::new("cannot parse the queue document")
                    .detail(format!(
                        "{} is not readable as JSON: {source}.",
                        path.display()
                    ))
                    .hint(
                        "Move the file aside to start with an empty queue. Jobs it held \
                         are not lost work — queue their sources again.",
                    )
            }

            QueueLoadError::SchemaTooNew {
                path,
                found,
                expected,
            } => {
                Problem::new("cannot read a queue document written by a newer version of bookrack")
                    .detail(format!(
                        "{} records schema version {found}; this binary reads version {expected}.",
                        path.display()
                    ))
                    .hint(
                        "Run the newer version of bookrack, or move the file aside to start \
                     with an empty queue. The document is left unchanged either way, so \
                     the newer version still finds its jobs.",
                    )
            }
        }
    }
}

/// Read the queue state at `path`. A missing file deserialises to the
/// default state so a freshly initialised daemon state directory just
/// works.
///
/// The version is read before the document is parsed in full. A schema
/// bump covers new enum variants as well as new fields, and a variant
/// this binary has no match for fails the full parse — reported as a
/// malformed document, which is the wrong thing to tell an operator
/// holding a document from a newer version.
///
/// A document above [`QUEUE_SCHEMA_VERSION`] is refused rather than
/// loaded, and a refused load writes nothing: loading it would drop the
/// keys this binary has no field for, and the next
/// [`save_atomic`] would persist the truncated document over the
/// original.
pub fn load(path: &Path) -> std::result::Result<QueueState, QueueLoadError> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(QueueState::default()),
        Err(source) => {
            return Err(QueueLoadError::Read {
                path: path.to_path_buf(),
                source,
            });
        }
    };
    let malformed = |source| QueueLoadError::Parse {
        path: path.to_path_buf(),
        source,
    };
    let found =
        document_version(&mut serde_json::Deserializer::from_slice(&bytes)).map_err(malformed)?;
    let mut document = serde_json::Deserializer::from_slice(&bytes);
    let state = match read_document(found, &mut document) {
        Ok(state) => state,
        Err(QueueReadError::TooNew) => {
            return Err(QueueLoadError::SchemaTooNew {
                path: path.to_path_buf(),
                found,
                expected: QUEUE_SCHEMA_VERSION,
            });
        }
        Err(QueueReadError::Malformed(source)) => return Err(malformed(source)),
    };
    document.end().map_err(malformed)?;
    Ok(state)
}

/// Write `state` to `path` atomically: a sibling temp file is written
/// and fsynced, then renamed over the destination. A crash mid-write
/// leaves either the previous document or no document at all, never a
/// truncated one.
///
/// The document is written at this binary's schema version. A document
/// an earlier binary wrote keeps its own version through [`load`] and
/// is relabelled by the first write that follows, so a binary older
/// than this one refuses it from then on instead of loading it and
/// dropping the fields it has no field for. A failed write undoes the
/// relabel, so the version `state` reports stays the one on disk.
pub fn save_atomic(state: &mut QueueState, path: &Path) -> Result<()> {
    let loaded = state.schema_version;
    state.schema_version = QUEUE_SCHEMA_VERSION;
    let written = write_atomic(state, path);
    if written.is_err() {
        state.schema_version = loaded;
    }
    written
}

// Parallel implementation: atomic-write.
fn write_atomic(state: &QueueState, path: &Path) -> Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("create parent directory {}", parent.display()))?;
    }
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let mut tmp = NamedTempFile::new_in(parent)
        .with_context(|| format!("open temp file under {}", parent.display()))?;
    serde_json::to_writer_pretty(tmp.as_file_mut(), state)
        .with_context(|| format!("serialise queue state for {}", path.display()))?;
    tmp.as_file()
        .sync_all()
        .with_context(|| format!("fsync queue state temp under {}", parent.display()))?;
    tmp.persist(path)
        .map_err(|e| eyre::eyre!(e.error))
        .with_context(|| format!("persist queue state to {}", path.display()))?;
    Ok(())
}

/// File-extension allowlist for the `queue add <dir>` walk and the
/// pre-enqueue check on explicit paths. The extractor's own list,
/// reached through ops, so the queue cannot accept a format the
/// extractor has no adapter for.
pub use bookrack_ops::SUPPORTED_EXTENSIONS;

/// Check an explicitly submitted path against [`SUPPORTED_EXTENSIONS`]
/// before it is enqueued, so a file the extractor cannot handle is
/// rejected up front instead of becoming a job that fails at EXTRACT.
/// The error is the operator-facing message; mobi and azw3 get a
/// conversion hint because they are common e-book formats.
pub fn check_extension_supported(path: &Path) -> Result<(), String> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some(ext) if SUPPORTED_EXTENSIONS.contains(&ext) => Ok(()),
        Some("mobi" | "azw3") => Err(format!(
            "{}: mobi/azw3 are not supported; convert to EPUB first (e.g. Calibre's ebook-convert)",
            path.display()
        )),
        Some(ext) => Err(format!(
            "{}: .{ext} is not a supported format (supported: {})",
            path.display(),
            SUPPORTED_EXTENSIONS.join(", ")
        )),
        None => Err(format!(
            "{}: file has no extension (supported: {})",
            path.display(),
            SUPPORTED_EXTENSIONS.join(", ")
        )),
    }
}

/// Walk `dir` depth-first and collect every regular file whose extension
/// is in [`SUPPORTED_EXTENSIONS`]. Hidden files (those whose name starts
/// with `.`) are skipped. The returned list is sorted by path so
/// re-enqueueing the same directory yields a stable order.
// Parallel implementation: recursive-walk.
pub fn collect_supported_files(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        let entries = std::fs::read_dir(&current)
            .with_context(|| format!("read_dir {}", current.display()))?;
        for entry in entries {
            let entry = entry.with_context(|| format!("entry of {}", current.display()))?;
            let file_name = entry.file_name();
            let name = file_name.to_string_lossy();
            if name.starts_with('.') {
                continue;
            }
            let path = entry.path();
            let metadata = entry
                .metadata()
                .with_context(|| format!("metadata of {}", path.display()))?;
            if metadata.is_dir() {
                stack.push(path);
                continue;
            }
            if !metadata.is_file() {
                continue;
            }
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .map(str::to_ascii_lowercase);
            if let Some(ext) = ext
                && SUPPORTED_EXTENSIONS.contains(&ext.as_str())
            {
                out.push(path);
            }
        }
    }
    out.sort();
    Ok(out)
}

/// Settle every job a stopped session left `Running`. There is no
/// concurrency ambiguity to worry about: only one worker pulls per
/// session, so a row left in `Running` always belongs to a session that
/// did not complete.
///
/// An ingest goes back to `Pending`, so the worker picks it up again;
/// the pipeline's noop-if-up-to-date check makes the rerun cheap when
/// the previous attempt finished its writes. A maintenance job is
/// failed through [`apply_outcome`] with [`interrupted_maintenance`]:
/// it may have stopped halfway through dropping or rewriting a store,
/// and running it again unattended could repeat a destructive step
/// against what is left, so the recovery is left to an operator.
pub fn crash_recovery_reset(state: &mut QueueState) {
    let mut interrupted = Vec::new();
    for job in state.jobs.iter_mut() {
        if job.state != JobState::Running {
            continue;
        }
        if job.op.is_maintenance() {
            interrupted.push((job.id.clone(), interrupted_maintenance(job)));
        } else {
            job.state = JobState::Pending;
            job.started_at = None;
        }
    }
    for (id, failure) in interrupted {
        apply_outcome(state, &id, JobOutcome::Failed(failure));
    }
}

/// The summary and flattened text recorded on a maintenance job the
/// daemon stopped while running.
pub const MAINTENANCE_INTERRUPTED: &str =
    "could not finish the maintenance job: the daemon stopped while it ran";

/// The failure recorded on a maintenance job `job` that the daemon
/// stopped while running, with the step that finishes the work.
///
/// A reset is finished by a fresh reset, which clears and rebuilds the
/// whole store whatever the interrupted one left; a library the
/// interrupted reset left unable to mount never reaches this, since
/// bring-up fails its jobs with the reason it was not mounted before
/// the worker starts. A removal is finished by a fresh removal: the
/// confirmed plan pinned a fingerprint of the item's derived state,
/// which the interrupted run has already changed, so the job itself
/// would only be refused. Every other maintenance operation writes the
/// same result however often it runs, so the job is retried as it
/// stands.
pub fn interrupted_maintenance(job: &QueueJob) -> JobFailure {
    let command = |verb: &str| {
        let side = if job.kind == ItemKind::Paper {
            "papers "
        } else {
            ""
        };
        format!("`bookrack {side}{verb} --library {}`", job.library)
    };
    let hint = match &job.op {
        JobOp::VectorsReset(_) => format!(
            "Run {} to rebuild the vector store from scratch.",
            command("vectors reset")
        ),
        JobOp::Remove(remove) => format!(
            "Run {} to remove what is left of the item.",
            command(&format!("remove {}", remove.intake_id))
        ),
        _ => format!(
            "Run `bookrack queue retry --job {}` to run the job again.",
            job.id
        ),
    };
    let problem = Problem::new(MAINTENANCE_INTERRUPTED)
        .detail(format!(
            "The daemon stopped while job {} was running {} on library \"{}\".",
            job.id,
            job.display_target(),
            job.library
        ))
        .hint(hint);
    JobFailure {
        message: MAINTENANCE_INTERRUPTED.to_string(),
        problem: Some(problem),
        code: None,
    }
}

/// What a job that names no library is failed with: it cannot be
/// routed, and resubmitting it names one.
pub const UNNAMED_JOB_FAILURE: &str =
    "this job names no library; submit it again with --library <name>";

/// Fail every pending or running job that names no library with
/// [`UNNAMED_JOB_FAILURE`], and return how many were failed. A row with
/// an empty `library` predates the field; bring-up fails it rather than
/// guessing a library, and a finished row keeps its history.
pub fn fail_unnamed_jobs(state: &mut QueueState) -> usize {
    fail_jobs_against(state, "", |_| JobFailure::text(UNNAMED_JOB_FAILURE))
}

/// Fail every pending or running job against `library` with what
/// `failure` gives for it, through [`apply_outcome`], and return how
/// many were failed. Bring-up calls this for a library it did not
/// mount, so the rows read as failed with the reason instead of burning
/// on the worker's next pull.
pub fn fail_jobs_against(
    state: &mut QueueState,
    library: &str,
    failure: impl Fn(&QueueJob) -> JobFailure,
) -> usize {
    let failed: Vec<(String, JobFailure)> = state
        .jobs
        .iter()
        .filter(|job| {
            job.library == library && matches!(job.state, JobState::Pending | JobState::Running)
        })
        .map(|job| (job.id.clone(), failure(job)))
        .collect();
    let count = failed.len();
    for (id, failure) in failed {
        apply_outcome(state, &id, JobOutcome::Failed(failure));
    }
    count
}

/// Return a terminal row to `Pending` as a fresh submission: the state
/// flips and the seven fields a run writes — `started_at`,
/// `finished_at`, `error`, `problem`, `error_code`, `merged_into`,
/// `result` — are cleared. The id, position, `queued_at`, and every submit-time flag
/// stay.
fn reset_for_retry(job: &mut QueueJob) {
    job.state = JobState::Pending;
    job.started_at = None;
    job.finished_at = None;
    job.error = None;
    job.problem = None;
    job.error_code = None;
    job.merged_into = None;
    job.result = None;
}

/// Pick the next runnable job. Highest priority first; within the same
/// priority, insertion order. Marks the chosen job `Running` and
/// stamps `started_at`, then returns a clone of the new row so the
/// caller can drive the actual ingest without holding the lock.
///
/// Returns `None` when the queue is paused or no pending job exists.
pub fn pull_pending(state: &mut QueueState) -> Option<QueueJob> {
    if state.paused {
        return None;
    }
    for priority in [Priority::High, Priority::Normal, Priority::Low] {
        for i in 0..state.jobs.len() {
            if state.jobs[i].state == JobState::Pending && state.jobs[i].priority == priority {
                state.jobs[i].state = JobState::Running;
                state.jobs[i].started_at = Some(Utc::now());
                return Some(state.jobs[i].clone());
            }
        }
    }
    None
}

/// Success payload an ingest run returns.
///
/// [`JobSuccess::into_outcome`] collapses this into a [`JobOutcome`].
/// `needs_ocr == true` means the source has no usable text layer and
/// was registered as a `needs_ocr` intake anchor; it maps to
/// [`JobOutcome::NeedsOcr`]. Otherwise `no_op == true` means the ingest
/// short-circuited on an
/// already-registered source with up-to-date stamps «catalog unchanged»
/// and maps to [`JobOutcome::SkippedDuplicate`]; a plain success maps to
/// [`JobOutcome::Done`]. `intake_id` is the catalog row the source
/// resolved to — the existing entry on the skip branch, the anchor on
/// the needs-OCR branch — forwarded onto `QueueJob::merged_into` so
/// `queue list` can point the operator at the intake. Paper and
/// reference pipelines that do not surface an intake id set it to
/// `None`; the skip and needs-OCR branches are book-only in practice.
#[derive(Debug, Clone, Copy, Default)]
pub struct JobSuccess {
    pub no_op: bool,
    pub needs_ocr: bool,
    pub intake_id: Option<i64>,
}

impl JobSuccess {
    pub fn done() -> Self {
        Self {
            no_op: false,
            needs_ocr: false,
            intake_id: None,
        }
    }

    /// The outcome an ingest run that returned `self` records. A
    /// needs-OCR or no-op success that carries no intake id records a
    /// plain `Done`, so no terminal points at an intake it does not name.
    pub fn into_outcome(self) -> JobOutcome {
        match self {
            JobSuccess {
                needs_ocr: true,
                intake_id: Some(intake_id),
                ..
            } => JobOutcome::NeedsOcr { intake_id },
            JobSuccess {
                needs_ocr: false,
                no_op: true,
                intake_id: Some(intake_id),
            } => JobOutcome::SkippedDuplicate { intake_id },
            JobSuccess { .. } => JobOutcome::Done { result: None },
        }
    }
}

/// Outcome of one job run, applied by [`apply_outcome`].
#[derive(Debug, Clone)]
pub enum JobOutcome {
    /// The run returned `Ok` and wrote what it was asked to: an ingest
    /// that wrote to the catalog, or a maintenance job, whose report
    /// rides in `result` onto [`QueueJob::result`].
    Done { result: Option<serde_json::Value> },
    /// The ingest call returned `Ok` from the noop-if-up-to-date fast
    /// path: the source was already on file and every stamp matched,
    /// so no catalog write happened. The wrapped intake id points at
    /// the existing catalog row.
    SkippedDuplicate { intake_id: i64 },
    /// The ingest rejected the source as image-only and registered a
    /// `needs_ocr` intake anchor until its text is ingested. The wrapped
    /// intake id points at that anchor. A non-failure terminal: no book
    /// content was written, but the job did what it could.
    NeedsOcr { intake_id: i64 },
    /// The ingest call returned an error; the failure's text is folded
    /// into `QueueJob::error` and its diagnostic, when it has one, into
    /// `QueueJob::problem`.
    Failed(JobFailure),
}

/// What a failed run records: the flattened text every failure has,
/// and the classified diagnostic the failures the control plane
/// recognises also have.
#[derive(Debug, Clone)]
pub struct JobFailure {
    /// The flattened cause chain, framed by the pipeline that ran.
    pub message: String,
    /// The diagnostic the control plane's classifier renders for the
    /// same error, when it knows the error's type.
    pub problem: Option<Problem>,
    /// The control-plane error code the classifier gives the same
    /// error, when it knows the error's type.
    pub code: Option<i32>,
}

impl JobFailure {
    /// A failure written by hand, with no typed error behind it.
    pub fn text(message: impl Into<String>) -> Self {
        JobFailure {
            message: message.into(),
            problem: None,
            code: None,
        }
    }

    /// The failure `err` records under `message`: with the code and
    /// diagnostic the control plane's classifier gives it, when the
    /// chain carries a type the classifier knows
    /// ([`crate::control::error_map::job_failure_envelope`]).
    pub fn classified(message: String, err: &eyre::Report) -> Self {
        let (code, problem) = crate::control::error_map::job_failure_envelope(err).unzip();
        JobFailure {
            message,
            problem,
            code,
        }
    }
}

/// Error returned by the worker's injected runner, classified by
/// blast radius.
#[derive(Debug, Clone)]
pub enum JobError {
    /// The book itself failed; the worker records the failure and
    /// moves on to the next pending job.
    Book(JobFailure),
    /// The daemon process cannot currently serve any job (e.g. its
    /// file descriptors are exhausted); the worker records the
    /// failure and pauses the queue instead of burning the remaining
    /// pending jobs against a store that fails every open.
    Process(JobFailure),
}

impl JobError {
    fn into_failure(self) -> JobFailure {
        match self {
            JobError::Book(failure) | JobError::Process(failure) => failure,
        }
    }
}

/// Classify a failed ingest into a [`JobError`]. File-descriptor
/// exhaustion anywhere in the chain is process-level: every later job
/// would fail the same way until the process gets descriptors back.
/// The failure records the control plane's diagnostic for the error
/// when the chain carries a type the control plane classifies
/// ([`JobFailure::classified`]); the blast
/// radius is judged independently of it.
pub fn classify_ingest_error(err: &eyre::Report) -> JobError {
    let failure = JobFailure::classified(format!("ingest: {err:#}"), err);
    if is_fd_exhaustion(err) {
        JobError::Process(failure)
    } else {
        JobError::Book(failure)
    }
}

/// Classify a failed maintenance job `job` into a [`JobError`], judged
/// as [`classify_ingest_error`] judges an ingest. The failure records
/// what the control plane answered with when the same write ran as a
/// call: the flattened text is the residual summary
/// `<method> failed: <chain>`, and the code and diagnostic are the
/// classified envelope's. A vector reset that stopped part way also
/// gains the rerun the stage it stopped in calls for
/// ([`bookrack_ops::error_class::reset_rerun_step`]), whether or not the
/// error's type is known, as the call's envelope did.
pub fn classify_maintenance_error(job: &QueueJob, err: &eyre::Report) -> JobError {
    let message = format!("{} failed: {err:#}", job.display_target());
    let mut failure = JobFailure::classified(message, err);
    if matches!(job.op, JobOp::VectorsReset(_))
        && let Some(step) = bookrack_ops::error_class::reset_rerun_step(err)
    {
        let summary = failure.message.clone();
        let problem = failure.problem.get_or_insert_with(|| Problem::new(summary));
        problem.data.hint = Some(match problem.data.hint.take() {
            Some(hint) if !hint.is_empty() => format!("{hint} {step}"),
            _ => step.to_string(),
        });
        failure
            .code
            .get_or_insert(crate::control::jsonrpc::INTERNAL_ERROR);
    }
    if is_fd_exhaustion(err) {
        JobError::Process(failure)
    } else {
        JobError::Book(failure)
    }
}

/// If `err` carries an [`IngestError::NeedsOcr`] anywhere in its chain,
/// return the registered anchor intake id. The ingest layer wraps its
/// typed error with `.context(...)` before it reaches the worker, so
/// the variant sits as a source on the chain rather than at the top;
/// walk the chain and downcast, exactly as the control-plane error map
/// does. `None` for every other error, which then flows through
/// [`classify_ingest_error`] as usual.
pub fn ingest_needs_ocr(err: &eyre::Report) -> Option<i64> {
    err.chain().find_map(|cause| {
        match cause.downcast_ref::<bookrack_ops::pipeline::book::IngestError>() {
            Some(bookrack_ops::pipeline::book::IngestError::NeedsOcr { intake_id, .. }) => {
                Some(*intake_id)
            }
            _ => None,
        }
    })
}

fn is_fd_exhaustion(err: &eyre::Report) -> bool {
    let errno_hit = err.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .and_then(std::io::Error::raw_os_error)
            .is_some_and(errno_is_fd_exhaustion)
    });
    // LanceDB flattens some OS errors into message strings before
    // they cross its API boundary; match the strerror text those
    // messages carry as a fallback.
    errno_hit
        || err
            .chain()
            .any(|cause| cause.to_string().contains("Too many open files"))
}

#[cfg(unix)]
fn errno_is_fd_exhaustion(code: i32) -> bool {
    code == rustix::io::Errno::MFILE.raw_os_error()
        || code == rustix::io::Errno::NFILE.raw_os_error()
}

#[cfg(not(unix))]
fn errno_is_fd_exhaustion(_code: i32) -> bool {
    false
}

/// Write `outcome` onto the job identified by `id`. If `id` is no
/// longer in the queue (cancelled and trimmed by a future command),
/// this is a silent no-op so a slow ingest does not crash the worker.
pub fn apply_outcome(state: &mut QueueState, id: &str, outcome: JobOutcome) {
    let Some(job) = state.jobs.iter_mut().find(|j| j.id == id) else {
        return;
    };
    job.finished_at = Some(Utc::now());
    job.result = None;
    job.error_code = None;
    match outcome {
        JobOutcome::Done { result } => {
            job.state = JobState::Done;
            job.error = None;
            job.problem = None;
            job.merged_into = None;
            job.result = result;
        }
        JobOutcome::SkippedDuplicate { intake_id } => {
            job.state = JobState::SkippedDuplicate;
            job.error = None;
            job.problem = None;
            job.merged_into = Some(intake_id);
        }
        JobOutcome::NeedsOcr { intake_id } => {
            job.state = JobState::NeedsOcr;
            job.error = None;
            job.problem = None;
            job.merged_into = Some(intake_id);
        }
        JobOutcome::Failed(failure) => {
            job.state = JobState::Failed;
            job.error = Some(failure.message);
            job.problem = failure.problem;
            job.error_code = failure.code;
            job.merged_into = None;
        }
    }
}

/// Append one job per `path` to the queue, all sharing `library`,
/// `kind`, `priority`, `force`, and `book_audit_profile`. Returns the
/// ids of the appended jobs in the order they were inserted.
///
/// `book_audit_profile` overrides the book-side audit profile used by
/// the worker for the appended jobs. It is named for the book pipeline
/// because the paper pipeline (glean) consults its own paper audit
/// profile through `glean_params_template`; callers enqueueing
/// paper-kind jobs must pass `None` here, and any future paper-side
/// override needs a separate field on the job.
pub fn enqueue_files(
    state: &mut QueueState,
    paths: &[PathBuf],
    library: &str,
    kind: ItemKind,
    priority: Priority,
    force: bool,
    book_audit_profile: Option<String>,
) -> Vec<String> {
    let mut ids = Vec::with_capacity(paths.len());
    for path in paths {
        let id = Uuid::now_v7().to_string();
        state.jobs.push(QueueJob {
            id: id.clone(),
            library: library.to_string(),
            kind,
            priority,
            op: JobOp::Ingest(IngestJob {
                path: path.clone(),
                force,
                audit_profile: book_audit_profile.clone(),
                input: JobInput::File,
            }),
            state: JobState::Pending,
            queued_at: Utc::now(),
            started_at: None,
            finished_at: None,
            error: None,
            problem: None,
            error_code: None,
            merged_into: None,
            result: None,
        });
        ids.push(id);
    }
    ids
}

/// Append one book-pipeline job whose input is the rule file at
/// `rule`, and return its id. `source_pdf` and `allow_partial` ride on
/// the job's input for the worker to hand to the rule ingest.
// The argument list mirrors the shape of `QueueJob` itself; collapsing
// the scalars into an options struct would only add an intermediate
// type that callers immediately destructure.
#[allow(clippy::too_many_arguments)]
pub fn enqueue_rule(
    state: &mut QueueState,
    rule: PathBuf,
    source_pdf: Option<PathBuf>,
    allow_partial: bool,
    library: &str,
    priority: Priority,
    force: bool,
    book_audit_profile: Option<String>,
) -> String {
    let id = Uuid::now_v7().to_string();
    state.jobs.push(QueueJob {
        id: id.clone(),
        library: library.to_string(),
        kind: ItemKind::Book,
        priority,
        op: JobOp::Ingest(IngestJob {
            path: rule,
            force,
            audit_profile: book_audit_profile,
            input: JobInput::Rule {
                source_pdf,
                allow_partial,
            },
        }),
        state: JobState::Pending,
        queued_at: Utc::now(),
        started_at: None,
        finished_at: None,
        error: None,
        problem: None,
        error_code: None,
        merged_into: None,
        result: None,
    });
    id
}

/// Append one maintenance job running `op` on `kind`'s side of
/// `library`, at [`Priority::Normal`], and return its id.
pub fn enqueue_maintenance(
    state: &mut QueueState,
    library: &str,
    kind: ItemKind,
    op: JobOp,
) -> String {
    let id = Uuid::now_v7().to_string();
    state.jobs.push(QueueJob {
        id: id.clone(),
        library: library.to_string(),
        kind,
        priority: Priority::Normal,
        op,
        state: JobState::Pending,
        queued_at: Utc::now(),
        started_at: None,
        finished_at: None,
        error: None,
        problem: None,
        error_code: None,
        merged_into: None,
        result: None,
    });
    id
}

/// Cancel the unique pending or running job whose id contains
/// `fragment` anywhere: the full id or any part of it. A UUIDv7 leads
/// with its millisecond timestamp, so jobs queued within the same
/// minute share their leading characters and a fragment of the random
/// tail is what tells them apart. The matched job moves to
/// [`JobState::Cancelled`] and its `finished_at` is stamped.
///
/// Returns the cancelled job's full id on success, or an error if no
/// pending or running job (or more than one) contains the fragment. An
/// empty fragment is rejected so a typo does not cancel the
/// next-in-line by accident.
pub fn cancel_matching(state: &mut QueueState, fragment: &str) -> Result<String> {
    let live = |j: &QueueJob| matches!(j.state, JobState::Pending | JobState::Running);
    match match_id_fragment(&state.jobs, fragment, live) {
        Ok(idx) => {
            let job = &mut state.jobs[idx];
            job.state = JobState::Cancelled;
            job.finished_at = Some(Utc::now());
            Ok(job.id.clone())
        }
        Err(FragmentMiss::Empty) => Err(eyre!("queue cancel: id fragment must not be empty")),
        Err(FragmentMiss::NoMatch) => Err(eyre!(
            "queue cancel: no pending or running job matches {fragment:?}"
        )),
        Err(FragmentMiss::Ambiguous { count }) => Err(eyre!(
            "queue cancel: {fragment:?} is ambiguous, matches {count} jobs"
        )),
    }
}

/// Cancel every `Pending` job in one sweep. Running jobs are left
/// alone — they finish or fail naturally; aborting an in-flight
/// ingest mid-stage would risk an inconsistent catalog. Returns the
/// number of jobs cancelled.
pub fn cancel_all_pending(state: &mut QueueState) -> usize {
    let now = Utc::now();
    let mut count = 0usize;
    for job in state.jobs.iter_mut() {
        if matches!(job.state, JobState::Pending) {
            job.state = JobState::Cancelled;
            job.finished_at = Some(now);
            count += 1;
        }
    }
    count
}

/// The job states `queue.retry` flips back to `Pending`: the two
/// failure-class terminals and the no-text-layer terminal. `Done` and
/// `SkippedDuplicate` are not here — re-running a finished ingest is
/// `ingest --force`, not a retry.
pub const RETRYABLE_STATES: [JobState; 3] =
    [JobState::Failed, JobState::NeedsOcr, JobState::Cancelled];

/// Which rows a retry selects: every row in one retryable state, or
/// the one row whose id contains a fragment, located by
/// [`match_id_fragment`] over every row in the queue. [`cancel_matching`]
/// uses the same matcher over the pending and running rows only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RetrySelector {
    State(JobState),
    IdFragment(String),
}

/// Why a retry did nothing. Each variant is a distinct refusal the
/// handler maps to its own JSON-RPC code.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum RetryRefusal {
    #[error("state {} is not retryable; retryable states are failed, needs_ocr, cancelled", .0.as_wire_str())]
    StateNotRetryable(JobState),
    #[error("id fragment must not be empty")]
    EmptyFragment,
    #[error("no job matches {fragment:?}")]
    NoMatch { fragment: String },
    #[error("{fragment:?} is ambiguous, matches {count} jobs")]
    Ambiguous { fragment: String, count: usize },
    #[error("job {id} is {state}, not failed, needs_ocr, or cancelled")]
    NotRetryable { id: String, state: &'static str },
    #[error("job {id} is against library {library:?}, which is not mounted")]
    LibraryNotMounted { id: String, library: String },
}

/// A row a retry selected and left as it was, and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HeldJob {
    pub id: String,
    pub library: String,
    pub reason: HoldReason,
}

/// Why a state retry left a row it selected as it was.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HoldReason {
    /// The row is a maintenance job. A maintenance job reruns a
    /// confirmed, often destructive, operation, so it is retried only
    /// when named by its id.
    Maintenance,
    /// The library the row is against is not mounted.
    LibraryNotMounted,
}

/// What a retry did: the full ids flipped back to `Pending`, and the
/// rows it selected but held, each in queue order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RetryOutcome {
    pub retried: Vec<String>,
    pub held: Vec<HeldJob>,
}

/// Flip the selected terminal rows back to `Pending` in place. The row
/// keeps its id, position, `queued_at`, and every submit-time flag;
/// `started_at`, `finished_at`, `error`, and `merged_into` are cleared
/// so the row reads exactly as a fresh submission. A state selection
/// that matches no row returns an empty outcome, not an error.
///
/// A state selection leaves a maintenance job exactly as it was and
/// reports it in [`RetryOutcome::held`]; a fragment retries one like any
/// other row. `mounted` says whether a row's library is served. A state
/// selection holds a row whose library is not served the same way; a
/// fragment that lands on such a row is refused as `LibraryNotMounted`,
/// after the state check.
///
/// A fragment is matched against every row, whatever its state, before
/// the state check: a fragment that lands on one `done` row is refused
/// as `NotRetryable`, which is a different answer from `NoMatch`. An
/// ambiguous fragment changes nothing.
pub fn retry_terminal(
    state: &mut QueueState,
    selector: &RetrySelector,
    mut mounted: impl FnMut(&str) -> bool,
) -> std::result::Result<RetryOutcome, RetryRefusal> {
    match selector {
        RetrySelector::State(wanted) => {
            if !RETRYABLE_STATES.contains(wanted) {
                return Err(RetryRefusal::StateNotRetryable(*wanted));
            }
            let mut outcome = RetryOutcome::default();
            for job in state.jobs.iter_mut().filter(|job| job.state == *wanted) {
                let hold = if job.op.is_maintenance() {
                    Some(HoldReason::Maintenance)
                } else if !mounted(&job.library) {
                    Some(HoldReason::LibraryNotMounted)
                } else {
                    None
                };
                match hold {
                    None => {
                        reset_for_retry(job);
                        outcome.retried.push(job.id.clone());
                    }
                    Some(reason) => outcome.held.push(HeldJob {
                        id: job.id.clone(),
                        library: job.library.clone(),
                        reason,
                    }),
                }
            }
            Ok(outcome)
        }
        RetrySelector::IdFragment(fragment) => {
            match match_id_fragment(&state.jobs, fragment, |_| true) {
                Ok(idx) => {
                    let job = &mut state.jobs[idx];
                    if !RETRYABLE_STATES.contains(&job.state) {
                        return Err(RetryRefusal::NotRetryable {
                            id: job.id.clone(),
                            state: job.state.as_wire_str(),
                        });
                    }
                    if !mounted(&job.library) {
                        return Err(RetryRefusal::LibraryNotMounted {
                            id: job.id.clone(),
                            library: job.library.clone(),
                        });
                    }
                    reset_for_retry(job);
                    Ok(RetryOutcome {
                        retried: vec![job.id.clone()],
                        held: Vec::new(),
                    })
                }
                Err(FragmentMiss::Empty) => Err(RetryRefusal::EmptyFragment),
                Err(FragmentMiss::NoMatch) => Err(RetryRefusal::NoMatch {
                    fragment: fragment.clone(),
                }),
                Err(FragmentMiss::Ambiguous { count }) => Err(RetryRefusal::Ambiguous {
                    fragment: fragment.clone(),
                    count,
                }),
            }
        }
    }
}

pub async fn worker_loop<R, Fut>(
    state_path: PathBuf,
    state: Arc<Mutex<QueueState>>,
    mut shutdown_rx: broadcast::Receiver<()>,
    runner: R,
    events: EventStreamHandle,
    paused: Arc<AtomicBool>,
) -> Result<()>
where
    R: Fn(QueueJob) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = std::result::Result<JobOutcome, JobError>> + Send,
{
    // Crash recovery once at startup. A tick promises values
    // derivable from the on-disk document, so a failed persist
    // publishes nothing; the next successful save carries the full
    // state.
    {
        let mut guard = state.lock().expect("queue state mutex poisoned");
        crash_recovery_reset(&mut guard);
        match save_atomic(&mut guard, &state_path) {
            Ok(()) => {
                let tick = derive_tick(&guard, None);
                events.publish(Event::QueueTick(tick));
            }
            Err(err) => {
                tracing::error!(error = %err, "queue worker: persist after crash recovery");
            }
        }
    }

    loop {
        tokio::select! {
            _ = shutdown_rx.recv() => return Ok(()),
            _ = tokio::time::sleep(Duration::from_millis(200)) => {}
        }

        if paused.load(Ordering::Acquire) {
            continue;
        }

        let pulled = {
            let mut guard = state.lock().expect("queue state mutex poisoned");
            let job = pull_pending(&mut guard);
            if job.is_some() {
                match save_atomic(&mut guard, &state_path) {
                    Ok(()) => {
                        let tick = derive_tick(&guard, None);
                        events.publish(Event::QueueTick(tick));
                    }
                    Err(err) => {
                        tracing::error!(error = %err, "queue worker: persist after pull");
                    }
                }
            }
            job
        };
        let Some(job) = pulled else {
            continue;
        };

        // Hold the working guard across the runner so the daemon
        // state reads `working` for exactly the execution span; the
        // outcome-persist block below runs after the guard drops.
        let working = events.job_guard();
        let run_result = runner(job.clone()).await;
        drop(working);
        let (outcome, pause_queue) = match run_result {
            Ok(outcome) => (outcome, false),
            Err(err) => {
                let pause = matches!(err, JobError::Process(_));
                let failure = err.into_failure();
                if pause {
                    tracing::error!(
                        job = %job.id,
                        error = %failure.message,
                        "process-level failure; pausing ingest queue",
                    );
                }
                (JobOutcome::Failed(failure), pause)
            }
        };

        announce_outcome(&job, &outcome);

        // Announce the job's library once its run has returned, ahead of
        // the closing tick and whether or not the queue document saves.
        // A row naming no library was refused before it was routed.
        if !job.library.is_empty() {
            events.publish(Event::LibraryChanged {
                library: job.library.clone(),
            });
        }

        {
            let mut guard = state.lock().expect("queue state mutex poisoned");
            if pause_queue {
                guard.paused = true;
            }
            apply_outcome(&mut guard, &job.id, outcome);
            let save_result = save_atomic(&mut guard, &state_path);
            if let Err(err) = &save_result {
                tracing::error!(error = %err, "queue worker: persist after outcome");
            }
            if pause_queue {
                if save_result.is_ok() {
                    paused.store(true, Ordering::Release);
                    // The self-pause is a persistent condition an
                    // operator must acknowledge; `queue resume`
                    // clears the cause.
                    events.set_degraded(DegradedCause::QueueFailurePause, true);
                } else {
                    // Persist failed: keep the in-memory pause flag in
                    // sync with what is on disk so a restart and the
                    // running worker agree.
                    guard.paused = false;
                }
            }
            if save_result.is_ok() {
                let last_finished = guard
                    .jobs
                    .iter()
                    .find(|j| j.id == job.id)
                    .map(summarize_outcome);
                let tick = derive_tick(&guard, last_finished);
                events.publish(Event::QueueTick(tick));
            }
        }
    }
}

/// Build a [`QueueTick`] from the on-disk queue document.
///
/// The caller hands ownership of an optional [`JobOutcomeSummary`]
/// captured at the same `save_atomic` boundary so a tick that closes
/// out a job can carry the just-recorded outcome without a second
/// pass over the jobs vector.
pub fn derive_tick(state: &QueueState, last_finished: Option<JobOutcomeSummary>) -> QueueTick {
    let mut pending = 0u32;
    let mut running = 0u32;
    let mut current = None;
    for job in &state.jobs {
        match job.state {
            JobState::Pending => pending += 1,
            JobState::Running => {
                running += 1;
                if current.is_none() {
                    current = Some(job.id.clone());
                }
            }
            _ => {}
        }
    }
    QueueTick {
        current,
        pending,
        running,
        last_finished,
    }
}

fn summarize_outcome(job: &QueueJob) -> JobOutcomeSummary {
    JobOutcomeSummary {
        job_id: job.id.clone(),
        kind: job.kind,
        state: job.state,
        error: job.error.clone(),
        problem: job.problem.clone(),
        finished_at: job.finished_at.unwrap_or_else(Utc::now),
    }
}

/// Emit one terminating INFO event per job — a job-completion marker
/// that lands on its own line after the long tail of progress output
/// an ingest produces. On the daemon's stderr it gives the operator a
/// clean visual cue that the worker has finished; because it goes
/// through `tracing`, the same line also reaches the rolling log file
/// and the log broadcast channel, so remote observers (`logs --follow`,
/// the `log` event channel) see job outcomes directly instead of
/// inferring them from `queue.tick` summaries.
fn announce_outcome(job: &QueueJob, outcome: &JobOutcome) {
    let short: String = job.id.chars().take(8).collect();
    let name = job.display_target();
    match outcome {
        JobOutcome::Done { .. } => tracing::info!(job = %job.id, "queue: {short} {name} done"),
        JobOutcome::SkippedDuplicate { intake_id } => {
            tracing::info!(
                job = %job.id,
                "queue: {short} {name} skipped (already in catalog as intake {intake_id})"
            )
        }
        JobOutcome::NeedsOcr { intake_id } => {
            tracing::info!(
                job = %job.id,
                "queue: {short} {name} needs OCR (anchor intake {intake_id})"
            )
        }
        JobOutcome::Failed(failure) => {
            let msg = &failure.message;
            tracing::info!(job = %job.id, "queue: {short} {name} failed: {msg}")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::DateTime;
    use std::path::PathBuf;

    fn sample_job() -> QueueJob {
        QueueJob {
            id: "01900000-0000-7000-8000-000000000001".to_string(),
            library: "default".to_string(),
            kind: ItemKind::Book,
            priority: Priority::Normal,
            op: JobOp::Ingest(IngestJob::file("/tmp/example.epub")),
            state: JobState::Pending,
            queued_at: DateTime::parse_from_rfc3339("2026-01-02T03:04:05Z")
                .unwrap()
                .with_timezone(&Utc),
            started_at: None,
            finished_at: None,
            error: None,
            problem: None,
            error_code: None,
            merged_into: None,
            result: None,
        }
    }

    /// The live rows that name no library fail with the sentence, a
    /// finished one keeps its history, and a named row is left alone.
    #[test]
    fn fail_unnamed_jobs_fails_the_live_unnamed_rows_only() {
        let mut pending = sample_job();
        pending.id = "u1".to_string();
        pending.library = String::new();
        let mut running = sample_job();
        running.id = "u2".to_string();
        running.library = String::new();
        running.state = JobState::Running;
        let mut done = sample_job();
        done.id = "u3".to_string();
        done.library = String::new();
        done.state = JobState::Done;
        let named = sample_job();
        let mut queue = QueueState {
            jobs: vec![pending, running, done.clone(), named.clone()],
            ..QueueState::default()
        };
        assert_eq!(fail_unnamed_jobs(&mut queue), 2);
        for job in &queue.jobs[..2] {
            assert_eq!(job.state, JobState::Failed, "{job:?}");
            assert_eq!(job.library, "", "the row is routed nowhere: {job:?}");
            assert_eq!(job.error.as_deref(), Some(UNNAMED_JOB_FAILURE), "{job:?}");
        }
        assert_eq!(queue.jobs[2], done);
        assert_eq!(queue.jobs[3], named);
    }

    /// Only the pending and running rows of the named library fail;
    /// another library's rows and finished rows are untouched.
    #[test]
    fn fail_jobs_against_marks_the_librarys_live_rows_only() {
        let mut beta_pending = sample_job();
        beta_pending.id = "b1".to_string();
        beta_pending.library = "beta".to_string();
        let mut beta_running = sample_job();
        beta_running.id = "b2".to_string();
        beta_running.library = "beta".to_string();
        beta_running.state = JobState::Running;
        let mut beta_done = sample_job();
        beta_done.id = "b3".to_string();
        beta_done.library = "beta".to_string();
        beta_done.state = JobState::Done;
        let mut alpha_pending = sample_job();
        alpha_pending.id = "a1".to_string();
        alpha_pending.library = "alpha".to_string();
        let mut queue = QueueState {
            jobs: vec![beta_pending, beta_running, beta_done, alpha_pending],
            ..QueueState::default()
        };
        let failure = JobFailure::text("library \"beta\" was not mounted at bring-up");
        assert_eq!(
            fail_jobs_against(&mut queue, "beta", |_| failure.clone()),
            2
        );
        let by_id = |id: &str| queue.jobs.iter().find(|j| j.id == id).unwrap();
        for id in ["b1", "b2"] {
            let job = by_id(id);
            assert_eq!(job.state, JobState::Failed, "{id}");
            assert!(job.finished_at.is_some(), "{id}");
            assert_eq!(job.error.as_deref(), Some(failure.message.as_str()), "{id}");
        }
        assert_eq!(by_id("b3").state, JobState::Done);
        assert_eq!(by_id("a1").state, JobState::Pending);
        assert!(by_id("a1").error.is_none());
    }

    #[test]
    fn load_missing_returns_default() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue.json");
        let state = load(&path).unwrap();
        assert_eq!(state, QueueState::default());
        assert_eq!(state.schema_version, QUEUE_SCHEMA_VERSION);
    }

    #[test]
    fn save_then_load_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue.json");
        let mut state = QueueState::default();
        state.jobs.push(sample_job());
        save_atomic(&mut state, &path).unwrap();
        let loaded = load(&path).unwrap();
        assert_eq!(loaded, state);
    }

    #[test]
    fn save_atomic_does_not_leave_temp_on_failure() {
        // The parent directory does not exist and create_dir_all
        // cannot create it because a regular file sits in the path.
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("blocker");
        std::fs::write(&blocker, b"file-not-dir").unwrap();
        let path = blocker.join("nested").join("queue.json");
        let err = save_atomic(&mut QueueState::default(), &path);
        assert!(err.is_err());
        // The blocker file is still a regular file; the directory tree
        // never came into existence and no sibling temp was left.
        assert!(blocker.is_file());
        let stray: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.path() != blocker)
            .collect();
        assert!(stray.is_empty(), "stray entries: {stray:?}");
    }

    #[test]
    fn schema_version_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue.json");
        let mut state = QueueState {
            schema_version: QUEUE_SCHEMA_VERSION,
            paused: true,
            jobs: vec![sample_job()],
        };
        save_atomic(&mut state, &path).unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(
            raw.contains(&format!("\"schema_version\": {QUEUE_SCHEMA_VERSION}")),
            "schema_version missing from serialised form: {raw}"
        );
        let loaded = load(&path).unwrap();
        assert_eq!(loaded.schema_version, QUEUE_SCHEMA_VERSION);
        assert!(loaded.paused);
    }

    /// A document a later binary wrote carries fields this one has no
    /// field for. Loading it and writing it back drops them, so the
    /// promise is that such a document is refused and left alone: the
    /// bytes on disk after a refused load are the bytes that were there
    /// before it.
    #[test]
    fn a_document_from_a_newer_binary_is_refused_and_left_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue.json");
        let doc = format!(
            "{{\"schema_version\": {}, \"paused\": false, \"jobs\": [], \
             \"future_field\": \"keep me\"}}",
            QUEUE_SCHEMA_VERSION + 1
        );
        std::fs::write(&path, doc.as_bytes()).unwrap();

        let err = load(&path).expect_err("a newer document must not load");
        let QueueLoadError::SchemaTooNew {
            found, expected, ..
        } = &err
        else {
            panic!("a newer document is refused by version, not by shape: {err}");
        };
        assert_eq!(*found, QUEUE_SCHEMA_VERSION + 1);
        assert_eq!(*expected, QUEUE_SCHEMA_VERSION);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            doc,
            "a refused load must not rewrite the document"
        );

        // The operator-facing wording carries both versions, so the
        // report says which binary to reach for.
        let problem = err.explain();
        let detail = problem.data.detail.expect("detail names the two versions");
        assert!(
            detail.contains(&(QUEUE_SCHEMA_VERSION + 1).to_string())
                && detail.contains(&QUEUE_SCHEMA_VERSION.to_string()),
            "{detail}"
        );
        assert!(
            !problem.data.retryable,
            "resending the same read cannot make the document older"
        );
    }

    /// A schema bump covers new enum variants too, so the version check
    /// has to happen before the full parse: otherwise a document whose
    /// jobs carry a state this binary has no variant for fails as a
    /// parse error, and the operator reads "unknown variant" instead of
    /// "this document is from a newer version".
    #[test]
    fn a_newer_document_is_refused_by_version_before_its_unknown_variants_parse() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue.json");
        let doc = format!(
            "{{\"schema_version\": {}, \"paused\": false, \"jobs\": [{{\
             \"id\": \"0\", \"library\": \"default\", \"path\": \"/tmp/example.epub\", \
             \"priority\": \"normal\", \"force\": false, \"state\": \"quarantined\", \
             \"queued_at\": \"2026-01-02T03:04:05Z\", \"started_at\": null, \
             \"finished_at\": null, \"error\": null}}]}}",
            QUEUE_SCHEMA_VERSION + 1
        );
        std::fs::write(&path, doc.as_bytes()).unwrap();

        let err = load(&path).expect_err("a newer document must not load");
        assert!(
            matches!(
                err,
                QueueLoadError::SchemaTooNew { found, .. } if found == QUEUE_SCHEMA_VERSION + 1
            ),
            "the version check must run before the full parse: {err}"
        );
    }

    /// The other half of the same promise: a document an earlier binary
    /// wrote still loads, with every field added since defaulting to
    /// what that binary behaved as.
    #[test]
    fn a_document_from_an_earlier_binary_still_loads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue.json");
        std::fs::write(&path, V5_DOCUMENT).unwrap();

        let state = load(&path).expect("an earlier document must still load");
        assert_eq!(state.schema_version, 5);
        assert_eq!(state.jobs.len(), 1);
        assert!(state.jobs[0].merged_into.is_none());
    }

    /// A document an earlier binary wrote holds flat rows. A job it
    /// queued for the OCR intake path loads as a failure pointing at the
    /// rule path, a plain job loads unchanged, and the first write
    /// persists both in the current shape — which a reload reads back
    /// as the same state.
    #[test]
    fn an_earlier_document_loads_its_flat_rows_and_is_written_in_the_current_shape() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue.json");
        let row = |id: &str, file: &str, ocr: serde_json::Value| {
            serde_json::json!({
                "id": id, "library": "default", "path": file, "kind": "book",
                "priority": "normal", "force": false, "hold_for_metadata": false,
                "intake_ocr": ocr, "audit_profile": null, "state": "pending",
                "queued_at": "2026-01-02T03:04:05Z", "started_at": null,
                "finished_at": null, "error": null, "problem": null, "merged_into": null
            })
        };
        let document = serde_json::json!({
            "schema_version": 7, "paused": true,
            "jobs": [
                row("plain", "/tmp/example.epub", serde_json::Value::Null),
                row("ocr", "/tmp/example.md", serde_json::json!({ "from_pdf": "/tmp/scan.pdf" })),
            ]
        });
        std::fs::write(&path, document.to_string()).unwrap();

        let mut state = load(&path).expect("an earlier document loads");
        assert_eq!(state.schema_version, 7, "loading does not relabel");
        assert_eq!(state.jobs[0].state, JobState::Pending);
        assert_eq!(
            state.jobs[0].op,
            JobOp::Ingest(IngestJob::file("/tmp/example.epub"))
        );
        assert_eq!(state.jobs[1].state, JobState::Failed);
        let hint = state.jobs[1]
            .problem
            .as_ref()
            .and_then(|problem| problem.data.hint.as_deref())
            .expect("the failure carries a hint");
        assert!(hint.contains("`bookrack ingest --rule`"), "{hint}");
        let pending: Vec<&str> = state
            .jobs
            .iter()
            .filter(|job| job.state == JobState::Pending)
            .map(|job| job.id.as_str())
            .collect();
        assert_eq!(pending, ["plain"], "only the plain job is left to run");

        save_atomic(&mut state, &path).unwrap();
        let raw: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            raw["schema_version"],
            serde_json::json!(QUEUE_SCHEMA_VERSION)
        );
        assert_eq!(raw["jobs"][1]["state"], "failed", "{raw}");
        assert_eq!(raw["jobs"][1]["op"]["path"], "/tmp/example.md", "{raw}");
        assert_eq!(load(&path).expect("the written document loads"), state);
    }

    /// Bytes after the document are malformed at every version, as they
    /// are to a whole-document parse.
    #[test]
    fn trailing_bytes_after_the_document_are_malformed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue.json");
        for version in [7, 8, QUEUE_SCHEMA_VERSION] {
            std::fs::write(
                &path,
                format!(
                    "{{\"schema_version\": {version}, \"paused\": false, \"jobs\": []}} trailing"
                ),
            )
            .unwrap();
            assert!(
                matches!(load(&path), Err(QueueLoadError::Parse { .. })),
                "version {version}"
            );
        }
    }

    /// A document as a version-5 binary wrote it: one finished job,
    /// none of the fields added since.
    const V5_DOCUMENT: &str = r#"{"schema_version": 5, "paused": false, "jobs": [{
            "id": "0",
            "library": "default",
            "path": "/tmp/example.epub",
            "kind": "book",
            "priority": "normal",
            "force": false,
            "hold_for_metadata": false,
            "intake_ocr": null,
            "audit_profile": null,
            "state": "done",
            "queued_at": "2026-01-02T03:04:05Z",
            "started_at": null,
            "finished_at": null,
            "error": null
        }]}"#;

    /// Loading leaves the document's version as found; the first write
    /// relabels it as this binary's, on disk and in the loaded state
    /// alike, so a binary older than this one refuses the document
    /// instead of loading it and dropping the fields it has no field
    /// for.
    #[test]
    fn a_saved_document_carries_the_binarys_version() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue.json");
        std::fs::write(&path, V5_DOCUMENT).unwrap();
        let mut state = load(&path).unwrap();
        assert_eq!(state.schema_version, 5, "loading does not relabel");

        save_atomic(&mut state, &path).unwrap();

        let raw: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            raw["schema_version"],
            serde_json::json!(QUEUE_SCHEMA_VERSION),
            "the written document carries the writing binary's version"
        );
        assert_eq!(
            state.schema_version, QUEUE_SCHEMA_VERSION,
            "the state reports the version it was written at"
        );
    }

    /// A write that fails leaves the version as loaded, so the state
    /// keeps reporting what is actually on disk.
    #[test]
    fn a_failed_save_leaves_the_version_as_loaded() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue.json");
        std::fs::write(&path, V5_DOCUMENT).unwrap();
        let mut state = load(&path).unwrap();

        let blocker = dir.path().join("blocker");
        std::fs::write(&blocker, b"file-not-dir").unwrap();
        let unwritable = blocker.join("nested").join("queue.json");
        let _blocked =
            save_atomic(&mut state, &unwritable).expect_err("a regular file blocks the parent");

        assert_eq!(state.schema_version, 5);
    }

    fn job(id: &str, priority: Priority, state: JobState) -> QueueJob {
        QueueJob {
            id: id.to_string(),
            library: "default".to_string(),
            kind: ItemKind::Book,
            priority,
            op: JobOp::Ingest(IngestJob::file(format!("/tmp/{id}.epub"))),
            state,
            queued_at: DateTime::parse_from_rfc3339("2026-01-02T03:04:05Z")
                .unwrap()
                .with_timezone(&Utc),
            started_at: None,
            finished_at: None,
            error: None,
            problem: None,
            error_code: None,
            merged_into: None,
            result: None,
        }
    }

    #[test]
    fn crash_recovery_resets_running_to_pending() {
        let mut state = QueueState {
            schema_version: QUEUE_SCHEMA_VERSION,
            paused: false,
            jobs: vec![
                job("aaaaaaaa", Priority::Normal, JobState::Running),
                job("bbbbbbbb", Priority::Normal, JobState::Pending),
                job("cccccccc", Priority::Normal, JobState::Done),
                job("dddddddd", Priority::Normal, JobState::Failed),
            ],
        };
        // Stamp started_at on the running row so we can prove it is
        // cleared along with the state transition.
        state.jobs[0].started_at = Some(Utc::now());
        crash_recovery_reset(&mut state);
        assert_eq!(state.jobs[0].state, JobState::Pending);
        assert!(state.jobs[0].started_at.is_none());
        assert_eq!(state.jobs[1].state, JobState::Pending);
        assert_eq!(state.jobs[2].state, JobState::Done);
        assert_eq!(state.jobs[3].state, JobState::Failed);
    }

    /// A job of `kind` running `op` against library `alpha`.
    fn maintenance(id: &str, kind: ItemKind, op: JobOp, state: JobState) -> QueueJob {
        QueueJob {
            library: "alpha".to_string(),
            kind,
            op,
            ..job(id, Priority::Normal, state)
        }
    }

    /// A running maintenance job is failed at start-up, not requeued: a
    /// reset is finished by a fresh reset on its side, a removal by a
    /// fresh removal of the same item, and every other operation by
    /// retrying the job. The running ingest beside them still goes back
    /// to pending, and rows in other states are not touched.
    #[test]
    fn crash_recovery_fails_running_maintenance_jobs_and_requeues_ingests() {
        use bookrack_core::queue::{RemoveJob, VectorsReembedJob, VectorsResetJob};

        let reset = JobOp::VectorsReset(VectorsResetJob { resume: false });
        let remove = JobOp::Remove(RemoveJob {
            intake_id: 7,
            expected_fingerprint: "ab12".to_string(),
        });
        let reembed = JobOp::VectorsReembed(VectorsReembedJob {
            pinned_ids: vec![3],
        });
        let mut state = QueueState {
            schema_version: QUEUE_SCHEMA_VERSION,
            paused: false,
            jobs: vec![
                job("ingest01", Priority::Normal, JobState::Running),
                maintenance("bookrset", ItemKind::Book, reset.clone(), JobState::Running),
                maintenance("papreset", ItemKind::Paper, reset, JobState::Running),
                maintenance("papremov", ItemKind::Paper, remove, JobState::Running),
                maintenance("reembed1", ItemKind::Book, reembed, JobState::Running),
                maintenance(
                    "pending1",
                    ItemKind::Book,
                    JobOp::VectorsDrop,
                    JobState::Pending,
                ),
            ],
        };
        for job in &mut state.jobs {
            job.started_at = Some(Utc::now());
        }
        crash_recovery_reset(&mut state);

        assert_eq!(state.jobs[0].state, JobState::Pending);
        assert!(state.jobs[0].started_at.is_none());
        assert_eq!(state.jobs[5].state, JobState::Pending);
        assert!(state.jobs[5].problem.is_none());

        let hints = [
            (1, "`bookrack vectors reset --library alpha`"),
            (2, "`bookrack papers vectors reset --library alpha`"),
            (3, "`bookrack papers remove 7 --library alpha`"),
            (4, "`bookrack queue retry --job reembed1`"),
        ];
        for (index, command) in hints {
            let row = &state.jobs[index];
            assert_eq!(row.state, JobState::Failed, "{}", row.id);
            assert!(row.finished_at.is_some(), "{}", row.id);
            assert_eq!(row.error.as_deref(), Some(MAINTENANCE_INTERRUPTED));
            let problem = row.problem.as_ref().expect("a recorded problem");
            assert_eq!(problem.summary, MAINTENANCE_INTERRUPTED);
            let detail = problem.data.detail.as_deref().expect("a detail");
            assert!(
                detail.contains(&row.display_target()) && detail.contains("\"alpha\""),
                "{detail}"
            );
            let hint = problem.data.hint.as_deref().expect("a hint");
            assert!(hint.contains(command), "{}: {hint}", row.id);
        }
    }

    #[test]
    fn pull_pending_respects_priority_then_insertion_order() {
        let mut state = QueueState {
            schema_version: QUEUE_SCHEMA_VERSION,
            paused: false,
            jobs: vec![
                job("aaaa", Priority::Low, JobState::Pending),
                job("bbbb", Priority::Normal, JobState::Pending),
                job("cccc", Priority::High, JobState::Pending),
                job("dddd", Priority::High, JobState::Pending),
                job("eeee", Priority::Normal, JobState::Pending),
            ],
        };
        let first = pull_pending(&mut state).expect("first pull");
        assert_eq!(first.id, "cccc");
        assert_eq!(state.jobs[2].state, JobState::Running);
        let second = pull_pending(&mut state).expect("second pull");
        assert_eq!(second.id, "dddd");
        let third = pull_pending(&mut state).expect("third pull");
        // bbbb was inserted before eeee at the same priority.
        assert_eq!(third.id, "bbbb");
    }

    #[test]
    fn paused_state_blocks_pull() {
        let mut state = QueueState {
            schema_version: QUEUE_SCHEMA_VERSION,
            paused: true,
            jobs: vec![job("aaaa", Priority::High, JobState::Pending)],
        };
        assert!(pull_pending(&mut state).is_none());
        assert_eq!(state.jobs[0].state, JobState::Pending);
        state.paused = false;
        assert!(pull_pending(&mut state).is_some());
    }

    #[test]
    fn cancel_with_unique_prefix_marks_cancelled() {
        let mut state = QueueState {
            schema_version: QUEUE_SCHEMA_VERSION,
            paused: false,
            jobs: vec![
                job("aaaa1111", Priority::Normal, JobState::Pending),
                job("bbbb2222", Priority::Normal, JobState::Pending),
            ],
        };
        let id = cancel_matching(&mut state, "aaaa").unwrap();
        assert_eq!(id, "aaaa1111");
        assert_eq!(state.jobs[0].state, JobState::Cancelled);
        assert!(state.jobs[0].finished_at.is_some());
        assert_eq!(state.jobs[1].state, JobState::Pending);
    }

    #[test]
    fn cancel_with_ambiguous_prefix_errors_without_mutation() {
        let mut state = QueueState {
            schema_version: QUEUE_SCHEMA_VERSION,
            paused: false,
            jobs: vec![
                job("abcd1111", Priority::Normal, JobState::Pending),
                job("abcd2222", Priority::Normal, JobState::Pending),
            ],
        };
        let err = cancel_matching(&mut state, "abcd").unwrap_err();
        assert!(format!("{err}").contains("ambiguous"));
        assert_eq!(state.jobs[0].state, JobState::Pending);
        assert_eq!(state.jobs[1].state, JobState::Pending);
    }

    /// Two ids queued within the same minute share their leading
    /// timestamp characters and differ in the random tail. The shared
    /// head is ambiguous; a fragment of the tail locates one job.
    #[test]
    fn cancel_matches_a_fragment_anywhere_in_the_id() {
        let mut state = QueueState {
            schema_version: QUEUE_SCHEMA_VERSION,
            paused: false,
            jobs: vec![
                job(
                    "019a1b2c-3d4e-7f00-8a11-0000aaaa1111",
                    Priority::Normal,
                    JobState::Pending,
                ),
                job(
                    "019a1b2c-3d4e-7f00-8a11-0000bbbb2222",
                    Priority::Normal,
                    JobState::Pending,
                ),
            ],
        };
        let err = cancel_matching(&mut state, "019a1b2c").unwrap_err();
        assert!(format!("{err}").contains("ambiguous"), "{err}");

        let id = cancel_matching(&mut state, "bbbb2222").unwrap();
        assert_eq!(id, "019a1b2c-3d4e-7f00-8a11-0000bbbb2222");
        assert_eq!(state.jobs[1].state, JobState::Cancelled);
        assert_eq!(state.jobs[0].state, JobState::Pending);
    }

    #[test]
    fn cancel_skips_completed_states() {
        let mut state = QueueState {
            schema_version: QUEUE_SCHEMA_VERSION,
            paused: false,
            jobs: vec![
                job("aaaa1111", Priority::Normal, JobState::Done),
                job("aaaa2222", Priority::Normal, JobState::Pending),
            ],
        };
        let id = cancel_matching(&mut state, "aaaa").unwrap();
        assert_eq!(id, "aaaa2222");
    }

    #[test]
    fn cancel_all_pending_skips_running() {
        let mut state = QueueState {
            schema_version: QUEUE_SCHEMA_VERSION,
            paused: false,
            jobs: vec![
                job("aaaa", Priority::Normal, JobState::Pending),
                job("bbbb", Priority::Normal, JobState::Running),
                job("cccc", Priority::Normal, JobState::Pending),
            ],
        };
        let n = cancel_all_pending(&mut state);
        assert_eq!(n, 2);
        assert_eq!(state.jobs[0].state, JobState::Cancelled);
        assert_eq!(state.jobs[1].state, JobState::Running);
        assert_eq!(state.jobs[2].state, JobState::Cancelled);
    }

    /// Five rows, one per state the retry paths care about. The failed
    /// row carries an error and a finish stamp, the needs_ocr row an
    /// anchor pointer and a finish stamp, the running row a start stamp.
    fn retry_fixture() -> QueueState {
        let stamp = Some(Utc::now());
        let mut state = QueueState {
            schema_version: QUEUE_SCHEMA_VERSION,
            paused: false,
            jobs: vec![
                job("pending1", Priority::Normal, JobState::Pending),
                job("running1", Priority::Normal, JobState::Running),
                job("done0001", Priority::Normal, JobState::Done),
                job("failed01", Priority::Normal, JobState::Failed),
                job("needsocr", Priority::Normal, JobState::NeedsOcr),
            ],
        };
        state.jobs[1].started_at = stamp;
        state.jobs[2].finished_at = stamp;
        state.jobs[3].started_at = stamp;
        state.jobs[3].finished_at = stamp;
        state.jobs[3].error = Some("extract error: no body blocks".to_string());
        state.jobs[4].started_at = stamp;
        state.jobs[4].finished_at = stamp;
        state.jobs[4].merged_into = Some(42);
        state
    }

    /// [`retry_terminal`] with every library served: the ids flipped,
    /// and a failure if anything was held.
    fn retry_every_mounted(
        state: &mut QueueState,
        selector: &RetrySelector,
    ) -> std::result::Result<Vec<String>, RetryRefusal> {
        retry_terminal(state, selector, |_| true).map(|outcome| {
            assert_eq!(
                outcome.held,
                Vec::new(),
                "nothing is held when all is served"
            );
            outcome.retried
        })
    }

    /// Two failed rows against a served library around one against a
    /// library that is not.
    fn split_fixture() -> QueueState {
        let mut state = QueueState {
            schema_version: QUEUE_SCHEMA_VERSION,
            paused: false,
            jobs: vec![
                job("served01", Priority::Normal, JobState::Failed),
                job("absent01", Priority::Normal, JobState::Failed),
                job("served02", Priority::Normal, JobState::Failed),
            ],
        };
        state.jobs[1].library = "absent".to_string();
        for row in &mut state.jobs {
            row.error = Some("extract error: no body blocks".to_string());
            row.problem = Some(Problem::new("no body blocks"));
        }
        state
    }

    #[test]
    fn a_state_retry_holds_a_row_whose_library_is_not_mounted() {
        let mut state = split_fixture();
        let before = state.jobs.clone();

        let outcome = retry_terminal(
            &mut state,
            &RetrySelector::State(JobState::Failed),
            |library| library != "absent",
        )
        .unwrap();

        assert_eq!(outcome.retried, vec!["served01", "served02"]);
        assert_eq!(
            outcome.held,
            vec![HeldJob {
                id: "absent01".into(),
                library: "absent".into(),
                reason: HoldReason::LibraryNotMounted,
            }]
        );
        assert_eq!(state.jobs[1], before[1], "a held row is left as it was");
        assert_eq!(state.jobs[0].state, JobState::Pending);
        assert_eq!(state.jobs[2].state, JobState::Pending);
    }

    /// A state retry leaves a maintenance job as it was and reports it
    /// held, ahead of the library check, while the ingest beside it is
    /// retried; naming the job by its id retries it.
    #[test]
    fn a_state_retry_holds_maintenance_jobs_until_one_is_named() {
        let mut state = QueueState {
            schema_version: QUEUE_SCHEMA_VERSION,
            paused: false,
            jobs: vec![
                job("ingest01", Priority::Normal, JobState::Failed),
                maintenance(
                    "stamps01",
                    ItemKind::Book,
                    JobOp::StampsReconcile,
                    JobState::Failed,
                ),
                QueueJob {
                    library: "absent".to_string(),
                    ..maintenance(
                        "drop0001",
                        ItemKind::Paper,
                        JobOp::VectorsDrop,
                        JobState::Failed,
                    )
                },
            ],
        };
        for job in &mut state.jobs {
            job.error = Some("boom".to_string());
            job.finished_at = Some(Utc::now());
        }
        let before = state.clone();

        let outcome = retry_terminal(
            &mut state,
            &RetrySelector::State(JobState::Failed),
            |library| library != "absent",
        )
        .unwrap();
        assert_eq!(outcome.retried, vec!["ingest01"]);
        assert_eq!(
            outcome.held,
            vec![
                HeldJob {
                    id: "stamps01".into(),
                    library: "alpha".into(),
                    reason: HoldReason::Maintenance,
                },
                HeldJob {
                    id: "drop0001".into(),
                    library: "absent".into(),
                    reason: HoldReason::Maintenance,
                },
            ]
        );
        assert_eq!(
            state.jobs[1..],
            before.jobs[1..],
            "held rows are left as they were"
        );

        let named = retry_terminal(
            &mut state,
            &RetrySelector::IdFragment("stamps01".to_string()),
            |_| true,
        )
        .unwrap();
        assert_eq!(named.retried, vec!["stamps01"]);
        assert_eq!(state.jobs[1].state, JobState::Pending);
        assert!(state.jobs[1].error.is_none());
    }

    #[test]
    fn a_fragment_retry_refuses_a_row_whose_library_is_not_mounted() {
        let mut state = split_fixture();
        let before = state.jobs.clone();

        let err = retry_terminal(
            &mut state,
            &RetrySelector::IdFragment("absent".into()),
            |library| library != "absent",
        )
        .unwrap_err();

        assert_eq!(
            err,
            RetryRefusal::LibraryNotMounted {
                id: "absent01".into(),
                library: "absent".into()
            }
        );
        assert_eq!(state.jobs, before, "a refusal changes nothing");
    }

    /// The state check comes first: a fragment on a `done` row whose
    /// library is not served is refused for its state.
    #[test]
    fn a_fragment_retry_checks_the_state_before_the_library() {
        let mut state = split_fixture();
        state.jobs[1].state = JobState::Done;

        let err = retry_terminal(
            &mut state,
            &RetrySelector::IdFragment("absent".into()),
            |_| false,
        )
        .unwrap_err();

        assert!(
            matches!(err, RetryRefusal::NotRetryable { state: "done", .. }),
            "{err}"
        );
    }

    #[test]
    fn retry_by_state_flips_only_that_state_and_clears_the_run_fields() {
        let mut state = retry_fixture();
        let before = state.jobs.clone();

        let retried =
            retry_every_mounted(&mut state, &RetrySelector::State(JobState::Failed)).unwrap();

        assert_eq!(retried, vec!["failed01".to_string()]);
        let flipped = &state.jobs[3];
        assert_eq!(flipped.state, JobState::Pending);
        assert_eq!(flipped.started_at, None);
        assert_eq!(flipped.finished_at, None);
        assert_eq!(flipped.error, None);
        assert_eq!(flipped.merged_into, None);
        assert_eq!(flipped.id, before[3].id);
        assert_eq!(flipped.queued_at, before[3].queued_at);
        for i in [0usize, 1, 2, 4] {
            assert_eq!(state.jobs[i], before[i], "row {i} must not change");
        }
        assert_eq!(state.jobs[4].merged_into, Some(42));
    }

    #[test]
    fn retry_of_needs_ocr_clears_the_anchor_pointer() {
        let mut state = retry_fixture();

        let retried =
            retry_every_mounted(&mut state, &RetrySelector::State(JobState::NeedsOcr)).unwrap();

        assert_eq!(retried, vec!["needsocr".to_string()]);
        assert_eq!(state.jobs[4].state, JobState::Pending);
        assert_eq!(state.jobs[4].merged_into, None);
        assert_eq!(state.jobs[4].finished_at, None);
        assert_eq!(state.jobs[3].state, JobState::Failed);
        assert!(state.jobs[3].error.is_some());
    }

    #[test]
    fn retry_by_state_refuses_done_and_skipped() {
        let mut state = retry_fixture();
        let before = state.jobs.clone();

        let err =
            retry_every_mounted(&mut state, &RetrySelector::State(JobState::Done)).unwrap_err();
        assert_eq!(err, RetryRefusal::StateNotRetryable(JobState::Done));
        let err = retry_every_mounted(
            &mut state,
            &RetrySelector::State(JobState::SkippedDuplicate),
        )
        .unwrap_err();
        assert_eq!(
            err,
            RetryRefusal::StateNotRetryable(JobState::SkippedDuplicate)
        );
        assert!(format!("{err}").contains("skipped_duplicate is not retryable"));
        assert_eq!(state.jobs, before);
    }

    #[test]
    fn retry_by_state_with_no_match_returns_empty() {
        let mut state = retry_fixture();
        let before = state.jobs.clone();

        let retried =
            retry_every_mounted(&mut state, &RetrySelector::State(JobState::Cancelled)).unwrap();

        assert!(retried.is_empty());
        assert_eq!(state.jobs, before);
    }

    #[test]
    fn retry_by_fragment_distinguishes_no_match_ambiguous_and_not_retryable() {
        let mut state = QueueState {
            schema_version: QUEUE_SCHEMA_VERSION,
            paused: false,
            jobs: vec![
                job("aa111111", Priority::Normal, JobState::Failed),
                job("ab222222", Priority::Normal, JobState::Failed),
                job("ba333333", Priority::Normal, JobState::Done),
            ],
        };
        let before = state.jobs.clone();

        let err =
            retry_every_mounted(&mut state, &RetrySelector::IdFragment("zz".into())).unwrap_err();
        assert_eq!(
            err,
            RetryRefusal::NoMatch {
                fragment: "zz".into()
            }
        );
        let err =
            retry_every_mounted(&mut state, &RetrySelector::IdFragment("a".into())).unwrap_err();
        assert_eq!(
            err,
            RetryRefusal::Ambiguous {
                fragment: "a".into(),
                count: 3
            }
        );
        let err =
            retry_every_mounted(&mut state, &RetrySelector::IdFragment("ba".into())).unwrap_err();
        assert_eq!(
            err,
            RetryRefusal::NotRetryable {
                id: "ba333333".into(),
                state: "done"
            }
        );
        assert!(format!("{err}").contains("is done"));
        let err =
            retry_every_mounted(&mut state, &RetrySelector::IdFragment(String::new())).unwrap_err();
        assert_eq!(err, RetryRefusal::EmptyFragment);
        assert_eq!(state.jobs, before, "a refusal changes nothing");

        let retried =
            retry_every_mounted(&mut state, &RetrySelector::IdFragment("ab".into())).unwrap();
        assert_eq!(retried, vec!["ab222222".to_string()]);
        assert_eq!(state.jobs[1].state, JobState::Pending);
        assert_eq!(state.jobs[0].state, JobState::Failed);
    }

    /// The retry counterpart of `cancel_matches_a_fragment_anywhere_in_the_id`.
    #[test]
    fn retry_matches_a_fragment_anywhere_in_the_id() {
        let mut state = QueueState {
            schema_version: QUEUE_SCHEMA_VERSION,
            paused: false,
            jobs: vec![
                job(
                    "019a1b2c-3d4e-7f00-8a11-0000aaaa1111",
                    Priority::Normal,
                    JobState::Failed,
                ),
                job(
                    "019a1b2c-3d4e-7f00-8a11-0000bbbb2222",
                    Priority::Normal,
                    JobState::Failed,
                ),
            ],
        };
        let err = retry_every_mounted(&mut state, &RetrySelector::IdFragment("019a1b2c".into()))
            .unwrap_err();
        assert!(
            matches!(err, RetryRefusal::Ambiguous { count: 2, .. }),
            "{err}"
        );

        let retried =
            retry_every_mounted(&mut state, &RetrySelector::IdFragment("bbbb2222".into())).unwrap();
        assert_eq!(
            retried,
            vec!["019a1b2c-3d4e-7f00-8a11-0000bbbb2222".to_string()]
        );
        assert_eq!(state.jobs[1].state, JobState::Pending);
        assert_eq!(state.jobs[0].state, JobState::Failed);
    }

    #[test]
    fn a_retried_row_keeps_its_place_in_the_pull_order() {
        let mut state = QueueState {
            schema_version: QUEUE_SCHEMA_VERSION,
            paused: false,
            jobs: vec![
                job("first111", Priority::Normal, JobState::Pending),
                job("second22", Priority::Normal, JobState::Pending),
            ],
        };
        let pulled = pull_pending(&mut state).unwrap();
        assert_eq!(pulled.id, "first111");
        apply_outcome(
            &mut state,
            "first111",
            JobOutcome::Failed(JobFailure::text("extract error")),
        );

        let retried =
            retry_every_mounted(&mut state, &RetrySelector::IdFragment("first".into())).unwrap();
        assert_eq!(retried, vec!["first111".to_string()]);
        assert_eq!(state.jobs.len(), 2, "retry flips in place, never appends");

        let next = pull_pending(&mut state).unwrap();
        assert_eq!(
            next.id, "first111",
            "the retried row is ahead of the later submission"
        );
    }

    #[test]
    fn collect_supported_files_walks_subdirs_and_skips_hidden() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("a.epub"), b"e").unwrap();
        std::fs::write(root.join("b.pdf"), b"p").unwrap();
        std::fs::write(root.join("c.unsupported"), b"x").unwrap();
        std::fs::write(root.join(".hidden.epub"), b"h").unwrap();
        std::fs::write(root.join("sub/d.txt"), b"t").unwrap();
        std::fs::write(root.join("e.html"), b"<p>h</p>").unwrap();
        std::fs::write(root.join("f.mobi"), b"m").unwrap();
        let files = collect_supported_files(root).unwrap();
        let names: Vec<String> = files
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        // html is in the allowlist; mobi has no extraction adapter and
        // stays out of the walk.
        assert_eq!(names, vec!["a.epub", "b.pdf", "e.html", "d.txt"]);
    }

    #[test]
    fn check_extension_supported_accepts_allowlisted_case_insensitively() {
        assert!(check_extension_supported(&PathBuf::from("/tmp/a.epub")).is_ok());
        assert!(check_extension_supported(&PathBuf::from("/tmp/B.HTML")).is_ok());
    }

    #[test]
    fn check_extension_supported_hints_conversion_for_mobi_and_azw3() {
        for name in ["a.mobi", "b.azw3", "C.MOBI"] {
            let err = check_extension_supported(&PathBuf::from(name)).unwrap_err();
            assert!(err.contains("convert to EPUB"), "no hint in: {err}");
        }
    }

    #[test]
    fn check_extension_supported_lists_allowlist_for_other_extensions() {
        let err = check_extension_supported(&PathBuf::from("a.docx")).unwrap_err();
        assert!(err.contains(".docx"), "extension missing from: {err}");
        assert!(err.contains("epub"), "allowlist missing from: {err}");
    }

    #[test]
    fn check_extension_supported_rejects_missing_extension() {
        let err = check_extension_supported(&PathBuf::from("/tmp/noext")).unwrap_err();
        assert!(err.contains("no extension"), "unexpected message: {err}");
    }

    #[test]
    fn enqueue_files_appends_one_job_per_path() {
        let mut state = QueueState::default();
        let paths = vec![
            PathBuf::from("/tmp/a.epub"),
            PathBuf::from("/tmp/b.pdf"),
            PathBuf::from("/tmp/c.txt"),
        ];
        let ids = enqueue_files(
            &mut state,
            &paths,
            "books",
            ItemKind::Book,
            Priority::High,
            true,
            None,
        );
        assert_eq!(ids.len(), 3);
        assert_eq!(state.jobs.len(), 3);
        for (i, job) in state.jobs.iter().enumerate() {
            assert_eq!(job.id, ids[i]);
            assert_eq!(job.library, "books");
            assert_eq!(job.priority, Priority::High);
            assert_eq!(job.state, JobState::Pending);
            assert_eq!(
                job.op,
                JobOp::Ingest(IngestJob {
                    force: true,
                    ..IngestJob::file(&paths[i])
                })
            );
        }
    }

    #[test]
    fn apply_outcome_done_clears_error_and_stamps_finished_at() {
        let mut state = QueueState {
            schema_version: QUEUE_SCHEMA_VERSION,
            paused: false,
            jobs: vec![job("xx", Priority::Normal, JobState::Running)],
        };
        state.jobs[0].error = Some("stale".to_string());
        apply_outcome(&mut state, "xx", JobOutcome::Done { result: None });
        assert_eq!(state.jobs[0].state, JobState::Done);
        assert!(state.jobs[0].error.is_none());
        assert!(state.jobs[0].finished_at.is_some());
    }

    /// A finished job records the report it ran to, and any later
    /// outcome on the same row replaces it: a failure clears it, as a
    /// retry does.
    #[test]
    fn apply_outcome_records_a_done_jobs_result_and_later_outcomes_clear_it() {
        let report = serde_json::json!({ "intakes": 2, "chunks_written": 40 });
        let mut state = QueueState {
            schema_version: QUEUE_SCHEMA_VERSION,
            paused: false,
            jobs: vec![job("xx", Priority::Normal, JobState::Running)],
        };
        apply_outcome(
            &mut state,
            "xx",
            JobOutcome::Done {
                result: Some(report.clone()),
            },
        );
        assert_eq!(state.jobs[0].result, Some(report.clone()));

        apply_outcome(
            &mut state,
            "xx",
            JobOutcome::Failed(JobFailure::text("boom")),
        );
        assert_eq!(state.jobs[0].result, None);

        state.jobs[0].result = Some(report);
        reset_for_retry(&mut state.jobs[0]);
        assert_eq!(state.jobs[0].result, None);
    }

    /// Every shape an ingest run returns collapses to the terminal it
    /// names, and a success that names no intake to a plain `Done`.
    #[test]
    fn an_ingest_success_collapses_to_the_terminal_it_names() {
        let success = |no_op, needs_ocr, intake_id| JobSuccess {
            no_op,
            needs_ocr,
            intake_id,
        };
        let terminal = |outcome: JobOutcome| match outcome {
            JobOutcome::Done { result } => {
                assert_eq!(result, None);
                "done".to_string()
            }
            JobOutcome::SkippedDuplicate { intake_id } => format!("skipped {intake_id}"),
            JobOutcome::NeedsOcr { intake_id } => format!("needs_ocr {intake_id}"),
            JobOutcome::Failed(_) => "failed".to_string(),
        };
        for (given, expected) in [
            (success(false, false, Some(1)), "done"),
            (success(true, false, Some(2)), "skipped 2"),
            (success(true, false, None), "done"),
            (success(false, true, Some(3)), "needs_ocr 3"),
            (success(true, true, Some(4)), "needs_ocr 4"),
            (success(false, true, None), "done"),
        ] {
            assert_eq!(terminal(given.into_outcome()), expected, "{given:?}");
        }
    }

    #[test]
    fn apply_outcome_failed_records_error_message() {
        let mut state = QueueState {
            schema_version: QUEUE_SCHEMA_VERSION,
            paused: false,
            jobs: vec![job("xx", Priority::Normal, JobState::Running)],
        };
        let problem = Problem::new("cannot boom").hint("Do not boom.");
        apply_outcome(
            &mut state,
            "xx",
            JobOutcome::Failed(JobFailure {
                message: "boom".to_string(),
                problem: Some(problem.clone()),
                code: Some(-32602),
            }),
        );
        assert_eq!(state.jobs[0].state, JobState::Failed);
        assert_eq!(state.jobs[0].error.as_deref(), Some("boom"));
        assert_eq!(state.jobs[0].problem, Some(problem));
        assert_eq!(state.jobs[0].error_code, Some(-32602));
    }

    /// Every success arm clears the diagnostic a previous run left, as
    /// it clears `error`; a retried job that then succeeds must not keep
    /// the failure it recovered from.
    #[test]
    fn apply_outcome_success_arms_clear_problem() {
        for outcome in [
            JobOutcome::Done { result: None },
            JobOutcome::SkippedDuplicate { intake_id: 1 },
            JobOutcome::NeedsOcr { intake_id: 1 },
        ] {
            let mut state = QueueState {
                schema_version: QUEUE_SCHEMA_VERSION,
                paused: false,
                jobs: vec![job("xx", Priority::Normal, JobState::Running)],
            };
            state.jobs[0].problem = Some(Problem::new("stale"));
            state.jobs[0].error_code = Some(-32602);
            let label = format!("{outcome:?}");
            apply_outcome(&mut state, "xx", outcome);
            assert!(state.jobs[0].problem.is_none(), "{label} keeps the problem");
            assert!(
                state.jobs[0].error_code.is_none(),
                "{label} keeps the error code"
            );
        }
    }

    #[test]
    fn reset_for_retry_clears_problem() {
        let mut row = job("xx", Priority::Normal, JobState::Failed);
        row.error = Some("boom".to_string());
        row.problem = Some(Problem::new("cannot boom"));
        row.error_code = Some(-32602);
        reset_for_retry(&mut row);
        assert_eq!(row.state, JobState::Pending);
        assert!(row.error.is_none());
        assert!(row.problem.is_none());
        assert!(row.error_code.is_none());
    }

    /// A document an earlier binary wrote, written by this one after a
    /// failure, is relabelled at this binary's version and keeps the
    /// diagnostic through a reload.
    #[test]
    fn an_earlier_document_written_at_this_version_keeps_its_problem() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue.json");
        let v6 = r#"{"schema_version": 6, "paused": false, "jobs": [{
            "id": "0",
            "library": "default",
            "path": "/tmp/example.epub",
            "kind": "book",
            "priority": "normal",
            "force": false,
            "hold_for_metadata": false,
            "intake_ocr": null,
            "audit_profile": null,
            "state": "running",
            "queued_at": "2026-01-02T03:04:05Z",
            "started_at": "2026-01-02T03:04:06Z",
            "finished_at": null,
            "error": null,
            "merged_into": null
        }]}"#;
        std::fs::write(&path, v6).unwrap();
        let mut state = load(&path).unwrap();
        assert!(state.jobs[0].problem.is_none());

        let problem = Problem::new("cannot embed").hint("Pull it first.");
        apply_outcome(
            &mut state,
            "0",
            JobOutcome::Failed(JobFailure {
                message: "ingest: boom".to_string(),
                problem: Some(problem.clone()),
                code: None,
            }),
        );
        save_atomic(&mut state, &path).unwrap();

        let raw: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            raw["schema_version"],
            serde_json::json!(QUEUE_SCHEMA_VERSION)
        );
        assert!(raw["jobs"][0]["problem"].is_object(), "{raw}");
        assert_eq!(raw["jobs"][0]["op"]["path"], "/tmp/example.epub", "{raw}");
        assert!(raw["jobs"][0].get("path").is_none(), "{raw}");
        let reloaded = load(&path).unwrap();
        assert_eq!(reloaded.jobs[0].problem, Some(problem));
    }

    #[test]
    fn apply_outcome_needs_ocr_sets_state_and_anchor_without_error() {
        let mut state = QueueState {
            schema_version: QUEUE_SCHEMA_VERSION,
            paused: false,
            jobs: vec![job("xx", Priority::Normal, JobState::Running)],
        };
        state.jobs[0].error = Some("stale".to_string());
        apply_outcome(&mut state, "xx", JobOutcome::NeedsOcr { intake_id: 7 });
        assert_eq!(state.jobs[0].state, JobState::NeedsOcr);
        assert_eq!(state.jobs[0].merged_into, Some(7));
        assert!(state.jobs[0].error.is_none());
        assert!(state.jobs[0].finished_at.is_some());
    }

    #[tokio::test]
    async fn worker_loop_exits_on_shutdown_signal() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue.json");
        let state = Arc::new(Mutex::new(QueueState::default()));
        let (tx, rx) = broadcast::channel::<()>(2);
        let handle = tokio::spawn(worker_loop(
            path,
            Arc::clone(&state),
            rx,
            |_| async { Ok::<JobOutcome, JobError>(JobSuccess::done().into_outcome()) },
            EventStreamHandle::default(),
            Arc::new(AtomicBool::new(false)),
        ));
        tx.send(()).expect("send shutdown");
        let res = tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .expect("worker did not exit within 2 s");
        res.expect("join worker").expect("worker_loop result");
    }

    #[tokio::test]
    async fn worker_loop_picks_pending_then_marks_done() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue.json");
        let mut initial = QueueState::default();
        let _ids = enqueue_files(
            &mut initial,
            &[PathBuf::from("/tmp/only.epub")],
            "default",
            ItemKind::Book,
            Priority::Normal,
            false,
            None,
        );
        let state = Arc::new(Mutex::new(initial));
        let (tx, rx) = broadcast::channel::<()>(2);
        let handle = {
            let state = Arc::clone(&state);
            tokio::spawn(worker_loop(
                path.clone(),
                state,
                rx,
                |_job| async { Ok::<JobOutcome, JobError>(JobSuccess::done().into_outcome()) },
                EventStreamHandle::default(),
                Arc::new(AtomicBool::new(false)),
            ))
        };
        // The worker's tick is 200 ms; wait long enough for it to pull,
        // resolve the runner, and persist the outcome.
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        loop {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let done = {
                let guard = state.lock().unwrap();
                guard.jobs.iter().any(|j| j.state == JobState::Done)
            };
            if done {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "worker did not mark the job Done within 3 s"
            );
        }
        let snapshot = state.lock().unwrap().clone();
        assert_eq!(snapshot.jobs.len(), 1);
        assert_eq!(snapshot.jobs[0].state, JobState::Done);
        assert!(snapshot.jobs[0].finished_at.is_some());
        tx.send(()).expect("send shutdown");
        let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
    }

    /// Each job the worker finishes leaves one INFO event on the log
    /// stream, the channel `logs --follow` reads: the job's short id,
    /// its file, and how it ended, with a failure's message.
    #[tokio::test]
    async fn worker_loop_logs_one_outcome_line_per_job() {
        use tracing_subscriber::layer::SubscriberExt;
        let logs = bookrack_obs::LogStreamHandle::new(64, 64);
        let subscriber = tracing_subscriber::Registry::default()
            .with(bookrack_obs::BroadcastLayer::new(logs.clone()));
        let _subscriber = tracing::subscriber::set_default(subscriber);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue.json");
        let mut initial = QueueState::default();
        let ids = enqueue_files(
            &mut initial,
            &[
                PathBuf::from("/tmp/kept.epub"),
                PathBuf::from("/tmp/broken.epub"),
            ],
            "default",
            ItemKind::Book,
            Priority::Normal,
            false,
            None,
        );
        let state = Arc::new(Mutex::new(initial));
        let (tx, rx) = broadcast::channel::<()>(2);
        let handle = tokio::spawn(worker_loop(
            path,
            Arc::clone(&state),
            rx,
            |job: QueueJob| async move {
                if job.source_path() == Some(Path::new("/tmp/broken.epub")) {
                    Err(JobError::Book(JobFailure::text("no body blocks")))
                } else {
                    Ok::<JobOutcome, JobError>(JobSuccess::done().into_outcome())
                }
            },
            EventStreamHandle::default(),
            Arc::new(AtomicBool::new(false)),
        ));
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        loop {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let finished = {
                let guard = state.lock().unwrap();
                guard.jobs.iter().all(|j| j.finished_at.is_some())
            };
            if finished {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the worker did not finish both jobs within 3 s"
            );
        }
        tx.send(()).expect("send shutdown");
        let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;

        let lines: Vec<_> = logs
            .tail(64)
            .into_iter()
            .filter(|event| event.message.starts_with("queue: "))
            .collect();
        assert_eq!(lines.len(), 2, "{lines:?}");
        for (id, file, ending) in [
            (&ids[0], "kept.epub", "done"),
            (&ids[1], "broken.epub", "failed: no body blocks"),
        ] {
            let line = lines
                .iter()
                .find(|event| event.message.contains(file))
                .unwrap_or_else(|| panic!("no outcome line for {file}: {lines:?}"));
            let short: String = id.chars().take(8).collect();
            assert_eq!(line.level, "INFO", "{line:?}");
            assert!(line.message.contains(&short), "{line:?}");
            assert!(line.message.ends_with(ending), "{line:?}");
        }
    }

    #[tokio::test]
    async fn worker_loop_publishes_no_tick_when_persist_fails() {
        use crate::control::events::{DaemonState, DaemonStateFlag};

        // Every tick promises values derivable from the on-disk
        // document, so a worker whose persists all fail must publish
        // nothing. A regular file blocks the state path's parent, so
        // every save_atomic fails while the in-memory queue still
        // advances.
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("blocker");
        std::fs::write(&blocker, b"file-not-dir").unwrap();
        let path = blocker.join("queue.json");
        let mut initial = QueueState::default();
        let _ids = enqueue_files(
            &mut initial,
            &[PathBuf::from("/tmp/only.epub")],
            "default",
            ItemKind::Book,
            Priority::Normal,
            false,
            None,
        );
        let state = Arc::new(Mutex::new(initial));
        let flag = Arc::new(DaemonStateFlag::new(DaemonState::Idle));
        let events = EventStreamHandle::new(8, flag);
        let mut subscriber = events.subscribe();
        let (tx, rx) = broadcast::channel::<()>(2);
        let handle = {
            let state = Arc::clone(&state);
            tokio::spawn(worker_loop(
                path,
                state,
                rx,
                |_job| async { Ok::<JobOutcome, JobError>(JobSuccess::done().into_outcome()) },
                events,
                Arc::new(AtomicBool::new(false)),
            ))
        };
        // The job still settles in memory despite the failing persists.
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        loop {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let done = {
                let guard = state.lock().unwrap();
                guard.jobs.iter().any(|j| j.state == JobState::Done)
            };
            if done {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "worker did not settle the job within 3 s"
            );
        }
        tx.send(()).expect("send shutdown");
        let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;

        let mut ticks = 0;
        let mut changed = Vec::new();
        while let Ok(event) = subscriber.try_recv() {
            match event {
                Event::QueueTick(_) => ticks += 1,
                Event::LibraryChanged { library } => changed.push(library),
                _ => {}
            }
        }
        assert_eq!(
            ticks, 0,
            "a queue.tick was published without a successful persist"
        );
        // The library the job wrote is announced whatever became of the
        // queue document.
        assert_eq!(changed, ["default"]);
    }

    /// Runs the jobs in `state` through [`worker_loop`] with `runner`
    /// until a `queue.tick` closing each of `ids` has been published,
    /// then returns every event the loop published, in order.
    async fn drive_worker<R, Fut>(
        state: Arc<Mutex<QueueState>>,
        ids: &[&str],
        runner: R,
    ) -> Vec<Event>
    where
        R: Fn(QueueJob) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = std::result::Result<JobOutcome, JobError>> + Send + 'static,
    {
        use crate::control::events::{DaemonState, DaemonStateFlag};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue.json");
        let events = EventStreamHandle::new(256, Arc::new(DaemonStateFlag::new(DaemonState::Idle)));
        let mut subscriber = events.subscribe();
        let (tx, rx) = broadcast::channel::<()>(2);
        let handle = tokio::spawn(worker_loop(
            path,
            state,
            rx,
            runner,
            events,
            Arc::new(AtomicBool::new(false)),
        ));
        let mut seen = Vec::new();
        let collect = async {
            while !ids.iter().all(|id| closing_tick_at(&seen, id).is_some()) {
                seen.push(subscriber.recv().await.expect("event stream open"));
            }
        };
        tokio::time::timeout(Duration::from_secs(5), collect)
            .await
            .expect("the worker did not close every job within 5 s");
        tx.send(()).expect("send shutdown");
        let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
        seen
    }

    /// A queue holding `jobs`, in enqueue order.
    fn queue_of(jobs: Vec<QueueJob>) -> Arc<Mutex<QueueState>> {
        Arc::new(Mutex::new(QueueState {
            jobs,
            ..QueueState::default()
        }))
    }

    /// A pending book job `id` against `library`.
    fn pending_on(id: &str, library: &str) -> QueueJob {
        let mut job = job(id, Priority::Normal, JobState::Pending);
        job.library = library.to_string();
        job
    }

    /// The position of the `queue.tick` that closes job `id`, if any.
    fn closing_tick_at(events: &[Event], id: &str) -> Option<usize> {
        events.iter().position(|event| {
            matches!(event, Event::QueueTick(tick)
                if tick.last_finished.as_ref().is_some_and(|f| f.job_id == id))
        })
    }

    /// The positions of every `library.changed` naming `library`.
    fn announcements(events: &[Event], library: &str) -> Vec<usize> {
        events
            .iter()
            .enumerate()
            .filter(|(_, event)| {
                matches!(event, Event::LibraryChanged { library: named } if named == library)
            })
            .map(|(at, _)| at)
            .collect()
    }

    /// Every job the worker settles announces its library once, ahead
    /// of the tick that closes it, whatever the outcome: done, skipped
    /// as a duplicate, parked as needing OCR, or failed.
    #[tokio::test]
    async fn worker_loop_announces_a_settled_jobs_library_before_its_closing_tick() {
        let state = queue_of(vec![
            pending_on("done", "lib-done"),
            pending_on("skip", "lib-skip"),
            pending_on("ocr", "lib-ocr"),
            pending_on("fail", "lib-fail"),
        ]);
        let ids = ["done", "skip", "ocr", "fail"];
        let events = drive_worker(state, &ids, |job| async move {
            match job.id.as_str() {
                "done" => Ok(JobSuccess::done().into_outcome()),
                "skip" => Ok(JobSuccess {
                    no_op: true,
                    needs_ocr: false,
                    intake_id: Some(1),
                }
                .into_outcome()),
                "ocr" => Ok(JobSuccess {
                    no_op: false,
                    needs_ocr: true,
                    intake_id: Some(2),
                }
                .into_outcome()),
                _ => Err(JobError::Book(JobFailure::text("boom"))),
            }
        })
        .await;
        for (id, library) in [
            ("done", "lib-done"),
            ("skip", "lib-skip"),
            ("ocr", "lib-ocr"),
            ("fail", "lib-fail"),
        ] {
            let announced = announcements(&events, library);
            assert_eq!(
                announced.len(),
                1,
                "job {id} must announce {library} exactly once: {events:?}"
            );
            assert!(
                Some(announced[0]) < closing_tick_at(&events, id),
                "job {id} must announce {library} before its closing tick: {events:?}"
            );
        }
    }

    /// A job marked cancelled while it runs still wrote what it wrote
    /// by the time the runner returns, announces its library, and
    /// records how it ended.
    #[tokio::test]
    async fn worker_loop_announces_a_job_cancelled_while_it_ran() {
        let state = queue_of(vec![pending_on("ran", "lib-ran")]);
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let runner = {
            let (started, release) = (Arc::clone(&started), Arc::clone(&release));
            move |_job| {
                let (started, release) = (Arc::clone(&started), Arc::clone(&release));
                async move {
                    started.notify_one();
                    release.notified().await;
                    Ok(JobSuccess::done().into_outcome())
                }
            }
        };
        let driver = tokio::spawn({
            let state = Arc::clone(&state);
            async move { drive_worker(state, &["ran"], runner).await }
        });
        started.notified().await;
        let cancelled = cancel_matching(&mut state.lock().unwrap(), "ran").expect("cancel");
        assert_eq!(cancelled, "ran");
        release.notify_one();
        let events = driver.await.expect("driver task");
        assert_eq!(announcements(&events, "lib-ran").len(), 1, "{events:?}");
        assert_eq!(
            state.lock().unwrap().jobs[0].state,
            JobState::Done,
            "the row records how the run ended, not the cancellation"
        );
    }

    /// A job naming no library cannot be routed and touched nothing, so
    /// it closes with its tick and no announcement.
    #[tokio::test]
    async fn worker_loop_announces_nothing_for_a_job_naming_no_library() {
        let state = queue_of(vec![pending_on("unnamed", "")]);
        let events = drive_worker(state, &["unnamed"], |_job| async {
            Err(JobError::Book(JobFailure::text("names no library")))
        })
        .await;
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, Event::LibraryChanged { .. })),
            "{events:?}"
        );
    }

    #[tokio::test]
    async fn worker_loop_ticks_follow_each_successful_persist() {
        use crate::control::events::{DaemonState, DaemonStateFlag};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue.json");
        let mut initial = QueueState::default();
        let _ids = enqueue_files(
            &mut initial,
            &[PathBuf::from("/tmp/only.epub")],
            "default",
            ItemKind::Book,
            Priority::Normal,
            false,
            None,
        );
        let state = Arc::new(Mutex::new(initial));
        let flag = Arc::new(DaemonStateFlag::new(DaemonState::Idle));
        let events = EventStreamHandle::new(8, flag);
        let mut subscriber = events.subscribe();
        let (tx, rx) = broadcast::channel::<()>(2);
        let handle = {
            let state = Arc::clone(&state);
            tokio::spawn(worker_loop(
                path,
                state,
                rx,
                |_job| async { Ok::<JobOutcome, JobError>(JobSuccess::done().into_outcome()) },
                events,
                Arc::new(AtomicBool::new(false)),
            ))
        };
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        loop {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let done = {
                let guard = state.lock().unwrap();
                guard.jobs.iter().any(|j| j.state == JobState::Done)
            };
            if done {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "worker did not mark the job Done within 3 s"
            );
        }
        tx.send(()).expect("send shutdown");
        let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;

        let mut ticks = Vec::new();
        while let Ok(event) = subscriber.try_recv() {
            if let Event::QueueTick(tick) = event {
                ticks.push(tick);
            }
        }
        // Startup, pull, and outcome each persisted and ticked.
        assert!(
            ticks.len() >= 3,
            "expected startup, pull, and outcome ticks, got {}",
            ticks.len()
        );
        assert!(
            ticks.iter().any(|t| t.running == 1),
            "the pull tick reports the running job"
        );
        let last = ticks.last().expect("at least one tick");
        assert_eq!(last.pending, 0);
        assert_eq!(last.running, 0);
        assert!(
            matches!(&last.last_finished, Some(s) if s.state == JobState::Done),
            "the outcome tick carries the finished summary"
        );
    }

    #[tokio::test]
    async fn worker_loop_reads_working_for_the_execution_span() {
        use crate::control::events::{DaemonState, DaemonStateFlag};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue.json");
        let mut initial = QueueState::default();
        let _ids = enqueue_files(
            &mut initial,
            &[PathBuf::from("/tmp/only.epub")],
            "default",
            ItemKind::Book,
            Priority::Normal,
            false,
            None,
        );
        let state = Arc::new(Mutex::new(initial));
        let flag = Arc::new(DaemonStateFlag::new(DaemonState::Idle));
        let events = EventStreamHandle::new(8, Arc::clone(&flag));
        let release = Arc::new(tokio::sync::Notify::new());
        let release_for_runner = Arc::clone(&release);
        let (tx, rx) = broadcast::channel::<()>(2);
        let handle = {
            let state = Arc::clone(&state);
            tokio::spawn(worker_loop(
                path,
                state,
                rx,
                move |_job| {
                    let release = Arc::clone(&release_for_runner);
                    async move {
                        release.notified().await;
                        Ok::<JobOutcome, JobError>(JobSuccess::done().into_outcome())
                    }
                },
                events,
                Arc::new(AtomicBool::new(false)),
            ))
        };

        // While the runner is blocked, the daemon must read `working`.
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        loop {
            tokio::time::sleep(Duration::from_millis(50)).await;
            if flag.load() == DaemonState::Working {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "daemon never read `working` while the job ran"
            );
        }

        // Releasing the runner finishes the job and falls back to idle.
        release.notify_one();
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        loop {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let done = {
                let guard = state.lock().unwrap();
                guard.jobs.iter().any(|j| j.state == JobState::Done)
            };
            if done && flag.load() == DaemonState::Idle {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "job did not finish and fall back to idle within 3 s"
            );
        }
        tx.send(()).expect("send shutdown");
        let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
    }

    #[tokio::test]
    async fn worker_loop_maps_needs_ocr_success_to_needs_ocr_state() {
        // The core risk is the worker-loop match order: a
        // `needs_ocr` success must be recognized ahead of the `no_op`
        // arms and land as `NeedsOcr` with the anchor id, not `Done`.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue.json");
        let mut initial = QueueState::default();
        let _ids = enqueue_files(
            &mut initial,
            &[PathBuf::from("/tmp/scan.pdf")],
            "default",
            ItemKind::Book,
            Priority::Normal,
            false,
            None,
        );
        let state = Arc::new(Mutex::new(initial));
        let (tx, rx) = broadcast::channel::<()>(2);
        let handle = {
            let state = Arc::clone(&state);
            tokio::spawn(worker_loop(
                path,
                state,
                rx,
                |_job| async {
                    Ok::<JobOutcome, JobError>(
                        JobSuccess {
                            no_op: false,
                            needs_ocr: true,
                            intake_id: Some(42),
                        }
                        .into_outcome(),
                    )
                },
                EventStreamHandle::default(),
                Arc::new(AtomicBool::new(false)),
            ))
        };
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        loop {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let settled = {
                let guard = state.lock().unwrap();
                guard.jobs.iter().any(|j| j.finished_at.is_some())
            };
            if settled {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "worker did not finish the job within 3 s"
            );
        }
        let snapshot = state.lock().unwrap().clone();
        assert_eq!(snapshot.jobs[0].state, JobState::NeedsOcr);
        assert_eq!(snapshot.jobs[0].merged_into, Some(42));
        assert!(snapshot.jobs[0].error.is_none());
        tx.send(()).expect("send shutdown");
        let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
    }

    #[tokio::test]
    async fn process_level_failure_pauses_queue_and_keeps_pending_jobs() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue.json");
        let mut initial = QueueState::default();
        let _ids = enqueue_files(
            &mut initial,
            &[PathBuf::from("/tmp/a.epub"), PathBuf::from("/tmp/b.epub")],
            "default",
            ItemKind::Book,
            Priority::Normal,
            false,
            None,
        );
        let state = Arc::new(Mutex::new(initial));
        let paused = Arc::new(AtomicBool::new(false));
        let flag = Arc::new(crate::control::events::DaemonStateFlag::new(
            crate::control::events::DaemonState::Idle,
        ));
        let events = EventStreamHandle::new(8, Arc::clone(&flag));
        let (tx, rx) = broadcast::channel::<()>(2);
        let handle = {
            let state = Arc::clone(&state);
            let paused = Arc::clone(&paused);
            tokio::spawn(worker_loop(
                path.clone(),
                state,
                rx,
                |_job| async {
                    Err(JobError::Process(JobFailure::text(
                        "vector store error: Too many open files",
                    )))
                },
                events,
                paused,
            ))
        };
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        loop {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let failed = {
                let guard = state.lock().unwrap();
                guard.jobs.iter().any(|j| j.state == JobState::Failed)
            };
            if failed {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "worker did not mark the job Failed within 3 s"
            );
        }
        // Give the worker a few more ticks: were the queue not paused,
        // it would pull and fail the second job too.
        tokio::time::sleep(Duration::from_millis(600)).await;
        let snapshot = state.lock().unwrap().clone();
        assert!(paused.load(Ordering::Acquire), "pause flag not set");
        assert!(snapshot.paused, "persisted paused flag not set");
        let failed = snapshot
            .jobs
            .iter()
            .filter(|j| j.state == JobState::Failed)
            .count();
        let pending = snapshot
            .jobs
            .iter()
            .filter(|j| j.state == JobState::Pending)
            .count();
        assert_eq!(failed, 1, "exactly one job burns: {snapshot:?}");
        assert_eq!(pending, 1, "the second job survives: {snapshot:?}");
        assert_eq!(
            flag.load(),
            crate::control::events::DaemonState::Degraded,
            "a self-pause must surface as degraded once the worker quiesces"
        );
        tx.send(()).expect("send shutdown");
        let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
    }

    #[tokio::test]
    async fn process_level_failure_keeps_atomic_consistent_with_disk_when_persist_fails() {
        let dir = tempfile::tempdir().unwrap();
        // A regular file in the parent dir forces save_atomic to fail:
        // `create_dir_all` cannot turn a file into a directory, so every
        // attempt against `<blocker>/queue.json` errors out cross-
        // platform.
        let blocker = dir.path().join("blocker");
        std::fs::write(&blocker, b"").unwrap();
        let path = blocker.join("queue.json");

        let mut initial = QueueState::default();
        let _ids = enqueue_files(
            &mut initial,
            &[PathBuf::from("/tmp/a.epub")],
            "default",
            ItemKind::Book,
            Priority::Normal,
            false,
            None,
        );
        let state = Arc::new(Mutex::new(initial));
        let paused = Arc::new(AtomicBool::new(false));
        let flag = Arc::new(crate::control::events::DaemonStateFlag::new(
            crate::control::events::DaemonState::Idle,
        ));
        let events = EventStreamHandle::new(8, Arc::clone(&flag));
        let (tx, rx) = broadcast::channel::<()>(2);
        let handle = {
            let state = Arc::clone(&state);
            let paused = Arc::clone(&paused);
            tokio::spawn(worker_loop(
                path.clone(),
                state,
                rx,
                |_job| async {
                    Err(JobError::Process(JobFailure::text(
                        "vector store error: Too many open files",
                    )))
                },
                events,
                paused,
            ))
        };

        // Give the worker time to pull, fail, and attempt to persist.
        tokio::time::sleep(Duration::from_millis(800)).await;
        let snapshot = state.lock().unwrap().clone();
        let atomic_paused = paused.load(Ordering::Acquire);
        assert!(
            !atomic_paused,
            "atomic must not flip when save_atomic cannot persist"
        );
        assert!(
            !snapshot.paused,
            "in-memory QueueState::paused must be restored when save fails"
        );
        assert_ne!(
            flag.load(),
            crate::control::events::DaemonState::Degraded,
            "an unpersisted pause must not raise the degraded cause"
        );
        tx.send(()).expect("send shutdown");
        let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
    }

    // Raw errno 24 is EMFILE on the unix platforms this test runs on;
    // other platforms assign the code differently.
    #[cfg(unix)]
    #[test]
    fn classify_marks_fd_exhaustion_errno_as_process_level() {
        let io = std::io::Error::from_raw_os_error(24);
        let err = eyre::Report::new(io).wrap_err("open vector store");
        assert!(matches!(classify_ingest_error(&err), JobError::Process(_)));
    }

    #[test]
    fn classify_marks_fd_exhaustion_message_as_process_level() {
        let err = eyre::eyre!("lance: IO error: Too many open files");
        assert!(matches!(classify_ingest_error(&err), JobError::Process(_)));
    }

    #[test]
    fn classify_marks_ordinary_failures_as_book_level() {
        let err = eyre::eyre!("source needs OCR and cannot be ingested as text");
        let classified = classify_ingest_error(&err);
        assert!(matches!(classified, JobError::Book(_)));
        let JobError::Book(failure) = classified else {
            unreachable!()
        };
        assert!(
            failure.message.starts_with("ingest: "),
            "got: {}",
            failure.message
        );
    }

    /// The wrapper the ops layer puts around a typed error before the
    /// worker sees it.
    fn registry_wrapped(err: impl std::error::Error + Send + Sync + 'static) -> eyre::Report {
        eyre::Report::new(err).wrap_err("registry-mediated ingest")
    }

    /// The problem a failure built from `make()` records, checked
    /// against the envelope the same error takes on a write RPC through
    /// the production classifier: same summary, same data.
    fn problem_matching_the_envelope(make: impl Fn() -> eyre::Report) -> Problem {
        let (JobError::Book(failure) | JobError::Process(failure)) = classify_ingest_error(&make());
        assert!(
            failure.message.starts_with("ingest: "),
            "{}",
            failure.message
        );
        let problem = failure
            .problem
            .expect("a failure of a type the control plane knows records its problem");
        let rpc = crate::control::error_map::handler_err("ingest.submit", make());
        assert_eq!(problem.summary, rpc.message);
        let data: bookrack_core::ProblemData =
            serde_json::from_value(rpc.data.expect("the envelope carries data"))
                .expect("the envelope data is a ProblemData");
        assert_eq!(problem.data, data);
        problem
    }

    #[test]
    fn classify_ingest_error_records_the_control_planes_problem() {
        let problem = problem_matching_the_envelope(|| {
            registry_wrapped(bookrack_ops::pipeline::book::IngestError::Embed(
                bookrack_embed::EmbedError::ModelNotFound {
                    model: "m".to_string(),
                    reason: "model \"m\" not found".to_string(),
                },
            ))
        });
        assert!(problem.data.hint.is_some(), "{problem:?}");
        assert!(problem.data.detail.is_some(), "{problem:?}");
        assert!(!problem.data.retryable);
    }

    #[test]
    fn classify_ingest_error_keeps_retryable() {
        let problem = problem_matching_the_envelope(|| {
            registry_wrapped(bookrack_ops::pipeline::book::IngestError::Embed(
                bookrack_embed::EmbedError::Unreachable("connection refused".to_string()),
            ))
        });
        assert!(problem.data.retryable, "{problem:?}");
    }

    /// A type the classifier knows is recorded even when its wording
    /// has no hint: the summary is still the typed error's own, free of
    /// the pipeline framing the flattened text carries.
    #[test]
    fn classify_ingest_error_records_a_known_type_without_a_hint() {
        let problem = problem_matching_the_envelope(|| {
            registry_wrapped(bookrack_ops::pipeline::book::IngestError::EmptyExtraction)
        });
        assert!(problem.data.hint.is_none(), "{problem:?}");
        assert!(!problem.summary.starts_with("ingest: "), "{problem:?}");
    }

    #[test]
    fn classify_ingest_error_records_nothing_for_an_unknown_type() {
        let (JobError::Book(failure) | JobError::Process(failure)) =
            classify_ingest_error(&eyre::eyre!("boom"));
        assert_eq!(failure.message, "ingest: boom");
        assert!(failure.problem.is_none());
    }

    /// A running maintenance job of `op` on `kind`'s side.
    fn maintenance_job(kind: ItemKind, op: JobOp) -> QueueJob {
        QueueJob {
            kind,
            op,
            ..job("maint01", Priority::Normal, JobState::Running)
        }
    }

    fn overloaded() -> bookrack_embed::EmbedError {
        bookrack_embed::EmbedError::Overloaded {
            status: 503,
            body: "busy".to_string(),
        }
    }

    /// The failure `err` records on `job`, with the envelope the same
    /// error took when the call ran the write itself, through the
    /// production classifier, beside it.
    fn failure_and_envelope(
        job: &QueueJob,
        make: impl Fn() -> eyre::Report,
    ) -> (JobFailure, crate::control::jsonrpc::RpcError) {
        let (JobError::Book(failure) | JobError::Process(failure)) =
            classify_maintenance_error(job, &make());
        let rpc = crate::control::error_map::handler_err(&job.display_target(), make());
        (failure, rpc)
    }

    /// A maintenance job records the code and the three parts of the
    /// envelope its call answered with, under the call's own method,
    /// whichever side it ran on.
    #[test]
    fn a_maintenance_failure_records_the_envelope_its_call_answered_with() {
        for kind in [ItemKind::Book, ItemKind::Paper] {
            let job = maintenance_job(
                kind,
                JobOp::VectorsReembed(bookrack_core::queue::VectorsReembedJob {
                    pinned_ids: vec![7],
                }),
            );
            let (failure, rpc) = failure_and_envelope(&job, || {
                registry_wrapped(bookrack_ops::pipeline::book::IngestError::IntakeNotEmbedded(7))
            });
            let method = job.display_target();
            assert!(
                failure.message.starts_with(&format!("{method} failed: ")),
                "{kind:?}: {}",
                failure.message
            );
            assert_eq!(failure.code, Some(rpc.code), "{kind:?}");
            let problem = failure.problem.expect("a known type records its problem");
            assert_eq!(problem.summary, rpc.message, "{kind:?}");
            let data: bookrack_core::ProblemData =
                serde_json::from_value(rpc.data.expect("the envelope carries data"))
                    .expect("the envelope data is a ProblemData");
            assert_eq!(problem.data, data, "{kind:?}");
        }
    }

    /// A failure of a type the classifier does not know keeps only its
    /// text, worded as the call's residual summary was.
    #[test]
    fn an_unknown_maintenance_failure_records_the_calls_residual_summary_alone() {
        let job = maintenance_job(ItemKind::Paper, JobOp::VectorsDrop);
        let (failure, rpc) = failure_and_envelope(&job, || eyre::eyre!("boom"));
        assert_eq!(failure.message, "papers.vectors_drop failed: boom");
        assert_eq!(failure.message, rpc.message);
        assert!(failure.problem.is_none(), "{:?}", failure.problem);
        assert!(failure.code.is_none(), "{:?}", failure.code);
    }

    /// A reset that stopped while re-embedding keeps its leaf's code,
    /// summary, detail, and retryable, and its hint gains the resumed
    /// reset after the leaf's own.
    #[test]
    fn a_reset_stopped_while_rebuilding_gains_the_resume_step() {
        use bookrack_ops::error_class::RESET_RESUME_STEP;
        use bookrack_ops::pipeline::reset::ResetInterrupted;
        use eyre::WrapErr;

        let job = maintenance_job(
            ItemKind::Book,
            JobOp::VectorsReset(bookrack_core::queue::VectorsResetJob { resume: false }),
        );
        let (failure, bare) = failure_and_envelope(&job, || eyre::Report::new(overloaded()));
        let (JobError::Book(marked) | JobError::Process(marked)) = classify_maintenance_error(
            &job,
            &Err::<(), _>(overloaded())
                .wrap_err(ResetInterrupted::WhileRebuilding)
                .unwrap_err(),
        );
        let leaf = failure.problem.expect("the leaf is a known type");
        let problem = marked
            .problem
            .expect("a marked failure records its problem");
        assert_eq!(marked.code, Some(bare.code));
        assert_eq!(problem.summary, leaf.summary);
        assert_eq!(problem.data.detail, leaf.data.detail);
        assert_eq!(problem.data.retryable, leaf.data.retryable);
        let leaf_hint = leaf.data.hint.expect("the leaf writes a hint");
        assert_eq!(
            problem.data.hint,
            Some(format!("{leaf_hint} {RESET_RESUME_STEP}"))
        );
    }

    /// A reset that stopped while clearing gains the whole reset again,
    /// not the resume; so does one whose leaf the classifier does not
    /// know, which then records the residual summary with that step as
    /// its hint, under the internal-error code its call answered with.
    #[test]
    fn a_reset_stopped_while_clearing_gains_the_whole_reset_whatever_the_leaf() {
        use bookrack_ops::error_class::RESET_RESTART_STEP;
        use bookrack_ops::pipeline::reset::ResetInterrupted;
        use eyre::WrapErr;

        let job = maintenance_job(
            ItemKind::Paper,
            JobOp::VectorsReset(bookrack_core::queue::VectorsResetJob { resume: false }),
        );
        let (JobError::Book(known) | JobError::Process(known)) = classify_maintenance_error(
            &job,
            &Err::<(), _>(overloaded())
                .wrap_err(ResetInterrupted::WhileClearing)
                .unwrap_err(),
        );
        let hint = known.problem.and_then(|p| p.data.hint).expect("a hint");
        assert!(hint.ends_with(RESET_RESTART_STEP), "{hint}");
        assert!(!hint.contains("--resume"), "{hint}");

        let (JobError::Book(unknown) | JobError::Process(unknown)) = classify_maintenance_error(
            &job,
            &eyre::eyre!("boom").wrap_err(ResetInterrupted::WhileClearing),
        );
        let problem = unknown.problem.expect("the step is recorded as a problem");
        assert_eq!(problem.summary, unknown.message);
        assert!(
            problem.summary.starts_with("papers.vectors_reset failed: "),
            "{problem:?}"
        );
        assert_eq!(problem.data.hint.as_deref(), Some(RESET_RESTART_STEP));
        assert_eq!(unknown.code, Some(crate::control::jsonrpc::INTERNAL_ERROR));
    }

    /// A reset failure from before the pass began changed nothing: no
    /// step is added to what the classifier made of it.
    #[test]
    fn a_reset_failure_ahead_of_the_pass_is_left_as_classified() {
        let job = maintenance_job(
            ItemKind::Book,
            JobOp::VectorsReset(bookrack_core::queue::VectorsResetJob { resume: false }),
        );
        let (failure, bare) = failure_and_envelope(&job, || eyre::Report::new(overloaded()));
        let problem = failure.problem.expect("a known type");
        let data: bookrack_core::ProblemData =
            serde_json::from_value(bare.data.expect("data")).expect("a ProblemData");
        assert_eq!(problem.data, data);
    }

    #[test]
    fn classify_maintenance_error_marks_fd_exhaustion_as_process_level() {
        let job = maintenance_job(ItemKind::Book, JobOp::VectorsDrop);
        let err = eyre::Report::new(std::io::Error::from_raw_os_error(24)).wrap_err("open store");
        assert!(matches!(
            classify_maintenance_error(&job, &err),
            JobError::Process(_)
        ));
    }

    #[test]
    fn ingest_needs_ocr_recovers_the_anchor_from_a_wrapped_error() {
        // The typed error, wrapped exactly as the ops layer wraps it
        // before the worker sees it, still yields the anchor id.
        let typed = bookrack_ops::pipeline::book::IngestError::NeedsOcr {
            reason: "no text layer".to_string(),
            intake_id: 99,
        };
        let wrapped = eyre::Report::new(typed).wrap_err("registry-mediated ingest");
        assert_eq!(ingest_needs_ocr(&wrapped), Some(99));
    }

    #[test]
    fn ingest_needs_ocr_ignores_unrelated_and_string_errors() {
        // A plain string that merely mentions OCR is not the typed
        // variant, so it is not recognized — it flows through the
        // failure path instead.
        let strayed = eyre::eyre!("source needs OCR and cannot be ingested as text");
        assert_eq!(ingest_needs_ocr(&strayed), None);
    }
}
