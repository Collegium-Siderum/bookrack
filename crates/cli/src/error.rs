// SPDX-License-Identifier: Apache-2.0

//! Typed user-facing errors the `bookrack` binary returns instead of
//! reaching for `std::process::exit` in the middle of a subcommand.
//!
//! Each variant carries its own short, operator-targeted message and
//! its own exit code so the top-level reporter in `main` can render
//! a one-line "bookrack: …" prefix and pick the right `ExitCode`
//! without each call site re-rolling its own `eprintln!` /
//! `std::process::exit` pair.
//!
//! Anything that is **not** a [`BookrackCliError`] is treated as an
//! unexpected error and renders through `color-eyre`'s full cause
//! chain so the bug is debuggable.

use std::path::{Path, PathBuf};

use bookrack_control_client::ControlError;
use bookrack_core::{Explain, Problem, ProblemData};
use bookrack_runtime::control::jsonrpc::{
    BACKEND_UNAVAILABLE, BUSY, CONFIRMATION_REQUIRED, INTERNAL_ERROR, INVALID_LIBRARY,
    INVALID_PARAMS, INVALID_REQUEST, JOB_NOT_FOUND, METHOD_NOT_FOUND, NOT_READY, PARSE_ERROR,
    PLAN_KIND_MISMATCH, PLAN_LIBRARY_MISMATCH, PLAN_NOT_FOUND, PLAN_TARGET_DRIFTED, STATE_UNUSABLE,
};
use bookrack_runtime::identity_check::OfflineWriteRefusal;
use bookrack_runtime::wizard::WizardError;
use serde_json::Value;

/// Predictable, operator-facing failures the CLI emits.
#[derive(Debug, thiserror::Error)]
pub enum BookrackCliError {
    /// No daemon is listening at the resolved runtime directory. The
    /// hint names the command that starts one.
    #[error("no daemon is running")]
    DaemonNotRunning,

    /// The runtime directory or socket exists but the connect failed
    /// for some other reason (permission, codec mismatch, ...).
    #[error("daemon control socket unreachable: {source}")]
    DaemonUnreachable {
        #[source]
        source: ControlError,
    },

    /// A session lock that is held, whose recorded daemon did not
    /// answer the control-plane probe. `bookrack run`, `bookrack
    /// status`, and the offline `doctor` repairs all return it; exit 3.
    ///
    /// The summary states the two facts the probe established: the
    /// lock is held, and nothing answered on the socket it records.
    /// Who holds the lock, and whether the recorded daemon still
    /// exists, are not among them: the pid in the lock is the last
    /// writer's word, and a `flock` follows the holder's file handle,
    /// not a pid. The hint therefore lists the processes that have the
    /// lock file open and asks for the holder to be resumed or ended,
    /// which releases the lock. It never says to delete the file: a
    /// held lock stays held when its file is unlinked, and the next
    /// daemon then locks a new file and runs beside the holder.
    #[error(
        "the session lock at \"{path}\" is held, and the daemon it records does not answer",
        path = .path.display()
    )]
    StaleSessionLock { path: PathBuf, pid: u32 },

    /// `bookrack run` could not read or interpret the session lock
    /// file. Carries the formatted upstream error verbatim so the
    /// operator sees the underlying cause.
    #[error("{message}")]
    SessionLockUnreadable { message: String },

    /// `bookrack doctor` reported at least one FAIL row. The doctor
    /// renderer already drew its table before the binary returned;
    /// the reporter only needs to set a non-zero exit code.
    #[error("doctor: at least one check failed; see the table above")]
    DoctorUnhealthy,

    /// `bookrack verify` judged at least one finding in the report as
    /// damage: a store that could not be read or verified, one of the
    /// two stores missing while the other is there, or an intake whose
    /// file is gone. The verify renderer already drew the report before
    /// the binary returned; the reporter only needs to set a non-zero
    /// exit code.
    #[error("verify: at least one store or file check failed; see the report above")]
    VerifyUnhealthy,

    /// Daemon rejected the call as a user-input failure: bad params,
    /// unknown library, unknown job/plan id, missing confirmation
    /// token, or an unknown RPC method (typo or unsupported by this
    /// daemon version).
    #[error("rpc error {code}: {message}")]
    RpcUserError {
        code: i32,
        message: String,
        /// The daemon's `error.data` object, carried through unparsed
        /// so the reporter can render detail and hint. `Display` stays
        /// a self-sufficient single line and ignores it.
        data: Option<Value>,
    },

    /// Daemon is busy or not yet ready to handle the call. A scripted
    /// caller can retry after a backoff.
    #[error("rpc error {code}: {message}")]
    RpcBusy {
        code: i32,
        message: String,
        /// See [`BookrackCliError::RpcUserError`].
        data: Option<Value>,
    },

    /// An external backend the daemon depends on is unusable — Ollama
    /// did not answer, or reported itself overloaded. Retryable, so it
    /// shares exit 4 with [`BookrackCliError::RpcBusy`], but stays its
    /// own variant: `RpcBusy` says the *daemon* is occupied and frees
    /// itself, while here the cause sits outside the daemon and may need
    /// the operator to repair it.
    #[error("rpc error {code}: {message}")]
    RpcBackendUnavailable {
        code: i32,
        message: String,
        /// See [`BookrackCliError::RpcUserError`].
        data: Option<Value>,
    },

    /// A store the call depends on is in a state this build cannot
    /// serve — a schema or reader stamp from another build, missing or
    /// drifted index stamps, a vector sidecar it cannot read. Exits 2
    /// like caller input, because the call will not succeed resent and
    /// the operator has a step to take, but stays its own variant:
    /// `RpcUserError` says the request was wrong, and here it was not.
    #[error("rpc error {code}: {message}")]
    RpcStateUnusable {
        code: i32,
        message: String,
        /// See [`BookrackCliError::RpcUserError`].
        data: Option<Value>,
    },

    /// Daemon raised an internal error, or returned a JSON-RPC
    /// protocol-layer code (`PARSE_ERROR`, `INVALID_REQUEST`) that
    /// implies the CLI sent something the daemon could not parse.
    /// Treated as a CLI/daemon bug; not retryable.
    #[error("rpc error {code}: {message}")]
    RpcInternal {
        code: i32,
        message: String,
        /// See [`BookrackCliError::RpcUserError`].
        data: Option<Value>,
    },

    /// Awaited a batch of queue jobs and one or more reached a failure
    /// terminal state (`Failed` or `Cancelled`). `scope` names the
    /// command that waited (`ingest`, `queue wait`). The per-job
    /// summary on stdout has already named the offenders; the binary
    /// only needs to surface a non-zero exit code so scripts can branch
    /// on partial failure.
    #[error("{scope}: {failed} failed, {cancelled} cancelled of {total} job(s)")]
    JobBatchPartialFailure {
        scope: &'static str,
        failed: u32,
        cancelled: u32,
        total: u32,
    },

    /// `bookrack rpc call <method> <params>` was handed a params
    /// argument that is not valid JSON. A usage mistake on the
    /// escape-hatch surface, so it shares the exit-2 bucket with the
    /// daemon's own
    /// `-32602 invalid params` rather than falling through to the
    /// exit-1 internal-error path.
    #[error("`{method}`: params are not valid JSON")]
    RpcParamsInvalid { method: String, detail: String },

    /// `bookrack rpc call` was handed a name that cannot be a
    /// control-plane method: every method is namespaced
    /// (`<namespace>.<verb>`). Judged locally, before the call is
    /// sent — the daemon would answer `-32601`, but only after a
    /// round trip and without being able to say what shape was
    /// expected. Shares the exit-2 user-error bucket.
    #[error("`{method}` is not a control-plane method name")]
    RpcMethodNotNamespaced { method: String },

    /// A locally-resolved command (one that acts on the registry or a
    /// data root without a daemon, e.g. `libraries remove <name>`
    /// naming a library the registry does not define) rejected the
    /// operator's input. Shares the exit-2 user-error bucket; carries
    /// the underlying message verbatim so the reason is self-contained.
    #[error("{message}")]
    LocalUserError { message: String },

    /// A destructive action needed a confirmation and stdin could not
    /// carry one — the stream ended before any byte arrived. Distinct
    /// from a decline, which is an answer and exits 0: nothing was
    /// decided here, so the caller must not read the run as either a
    /// completed action or a considered refusal. Shares the exit-2
    /// user-error bucket.
    #[error("{action}: {reason}. {hint}")]
    ConfirmationUnanswerable {
        action: String,
        reason: String,
        hint: String,
    },

    /// The invocation names a library with `--library`, but the
    /// command it names it on reports on the daemon itself — or on
    /// every library at once — so the selection cannot be honoured.
    /// Refusing is what keeps it from evaporating between the flag and
    /// the wire. Operator input, not a bug: exit 2, and the reporter
    /// draws the three parts.
    #[error("{}", .problem.summary)]
    LibraryNotRoutable { problem: Problem },

    /// The invocation names no library, and the command sends a call
    /// that acts on one. Refused in this process before anything is
    /// asked of a daemon: before the connection, a confirmation, or a
    /// subscription. Operator input, not a bug: exit 2, and the
    /// reporter draws the three parts.
    #[error("{}", .problem.summary)]
    LibraryRequired { problem: Problem },

    /// The daemon refused to start: an external backend it needs is
    /// unusable, an endpoint it must serve on is taken, or its queue
    /// document was written by a newer version. Each is decided before
    /// the daemon announces itself, so nothing was half-started.
    /// Operator input, not a bug: exit 2, and the reporter draws the
    /// three parts.
    #[error("{}", .problem.summary)]
    PreflightRefused { problem: Problem },

    /// A top-level verb was handed an item id it cannot act on: the
    /// string does not parse as `<kind>:<id>`, or it parses into a
    /// pipeline the verb has no read path for. Both are the operator's
    /// input rather than a bug: exit 2, and the reporter draws the
    /// three parts.
    #[error("{}", .problem.summary)]
    ItemIdUnusable { problem: Problem },

    /// A read by item id reached the daemon and the library has no such
    /// item: `show` got a `null` body for a book or paper, or no hits
    /// for a reference entry. Operator input, not a bug: exit 2, and
    /// the reporter draws the three parts.
    #[error("{}", .problem.summary)]
    ItemNotFound { problem: Problem },

    /// A top-level read verb was handed a filter only one catalog
    /// carries, under a scope that reaches the other. Refused before
    /// the call goes out, because the side that does not carry the
    /// column would answer with a params error naming a field the
    /// operator did not think they were addressing. Operator input
    /// rather than a bug: exit 2, and the reporter draws the three
    /// parts.
    #[error("{}", .problem.summary)]
    FilterOffItsSide { problem: Problem },

    /// `bookrack init` refused on the operator's input or the host:
    /// `--non-interactive` without `--data-dir`, a data root inside the
    /// application bundle, a path that is not a directory, a root that
    /// already holds a library without `--force`, or an embed backend
    /// that is unreachable or lacks the model. Each is decided before
    /// anything is written. Operator input, not a bug: exit 2, and the
    /// reporter draws the three parts.
    #[error("{}", .problem.summary)]
    InitRefused { problem: Problem },

    /// A command that checks its input in this process, with no daemon
    /// in between, refused it: a rule file that cannot run, a profile
    /// name outside the built-in set. The three parts are the ones the
    /// daemon's `-32602` reply carries for the same refusal. Operator
    /// input, not a bug: exit 2, and the reporter draws the three parts.
    #[error("{}", .problem.summary)]
    InputRefused { problem: Problem },

    /// A wait on queue jobs was refused: a `--job` fragment matched no
    /// job or more than one, a selected job is pending on a paused
    /// queue, or the daemon runs without a queue worker. Judged from
    /// the queue as read when the wait attaches, for `queue wait` and
    /// for the submissions that wait. The report of what the wait had
    /// seen has already gone to stdout. Operator input, not a bug: exit
    /// 2, and the reporter draws the three parts.
    #[error("{}", .problem.summary)]
    QueueWaitRefused { problem: Problem },

    /// A command that writes to a library from the CLI process, with no
    /// daemon in between, refused the library's data root: it carries
    /// neither an identity manifest nor library data, holds library data
    /// whose manifest is gone, or carries a manifest recording another
    /// uuid than the registry caches. Judged before anything in the
    /// root is read or written. Operator input, not a bug: exit 2, and
    /// the reporter draws the three parts.
    #[error("{}", .problem.summary)]
    RootIdentityRefused { problem: Problem },

    /// A command that opens a store itself, with no daemon in between,
    /// found it in a state this build cannot serve — a schema or stamp
    /// from another build. The counterpart of
    /// [`BookrackCliError::RpcStateUnusable`] for a failure that never
    /// crossed the control socket: exit 2, and the reporter draws the
    /// three parts.
    #[error("{}", .problem.summary)]
    StateUnusable { problem: Problem },

    /// `libraries detect <path>` determined the path is not a confirmed
    /// or probable bookrack data root — a plain not-a-library verdict or
    /// an unreadable manifest. The renderer already printed the verdict;
    /// the reporter only needs a non-zero (exit 1) code.
    #[error("detect: {} is not a bookrack data root", .0.display())]
    DetectNegative(PathBuf),
}

impl BookrackCliError {
    /// A held session lock at `lock_path` whose `control_sock=` line
    /// names an endpoint its daemon does not bind. `reason` is the
    /// endpoint check's refusal; `tail`, when given, is a sentence
    /// appended after it.
    pub fn invalid_lock_endpoint(lock_path: &Path, reason: &str, tail: Option<&str>) -> Self {
        let mut message = format!(
            "the session lock at {} records an invalid control socket: {reason}",
            lock_path.display()
        );
        if let Some(tail) = tail {
            message.push_str(". ");
            message.push_str(tail);
        }
        Self::SessionLockUnreadable { message }
    }

    /// Exit code the binary returns for this failure. See
    /// `docs/control-plane.md` for the full exit-code table.
    pub fn exit_code(&self) -> u8 {
        match self {
            Self::DaemonNotRunning | Self::DaemonUnreachable { .. } => 2,
            Self::StaleSessionLock { .. } => 3,
            Self::SessionLockUnreadable { .. } => 1,
            Self::DoctorUnhealthy | Self::VerifyUnhealthy => 1,
            Self::RpcUserError { .. } | Self::RpcStateUnusable { .. } => 2,
            Self::RpcBusy { .. } | Self::RpcBackendUnavailable { .. } => 4,
            Self::RpcInternal { .. } => 1,
            Self::JobBatchPartialFailure { .. } => 5,
            Self::RpcParamsInvalid { .. } | Self::RpcMethodNotNamespaced { .. } => 2,
            Self::LocalUserError { .. } => 2,
            Self::ConfirmationUnanswerable { .. } => 2,
            Self::LibraryNotRoutable { .. }
            | Self::LibraryRequired { .. }
            | Self::PreflightRefused { .. }
            | Self::ItemIdUnusable { .. }
            | Self::ItemNotFound { .. }
            | Self::FilterOffItsSide { .. }
            | Self::InitRefused { .. }
            | Self::QueueWaitRefused { .. }
            | Self::InputRefused { .. }
            | Self::RootIdentityRefused { .. }
            | Self::StateUnusable { .. } => 2,
            Self::DetectNegative(_) => 1,
        }
    }

    /// True for variants whose stdout/stderr renderer has already
    /// drawn the failure surface, so `main`'s reporter must skip
    /// the `bookrack: …` prefix to avoid an extra line of noise.
    pub fn is_self_reported(&self) -> bool {
        matches!(
            self,
            Self::DoctorUnhealthy
                | Self::VerifyUnhealthy
                | Self::JobBatchPartialFailure { .. }
                | Self::DetectNegative(_)
        )
    }

    /// Classify a JSON-RPC error into the matching CLI variant so the
    /// binary's exit code reflects whether the failure was a user
    /// input mistake (exit 2), a transient busy/not-ready state
    /// (exit 4), or an internal/protocol error (exit 1).
    pub fn from_rpc(code: i32, message: String, data: Option<Value>) -> Self {
        match code {
            METHOD_NOT_FOUND
            | INVALID_PARAMS
            | INVALID_LIBRARY
            | JOB_NOT_FOUND
            | CONFIRMATION_REQUIRED
            | PLAN_NOT_FOUND
            | PLAN_KIND_MISMATCH
            | PLAN_LIBRARY_MISMATCH
            | PLAN_TARGET_DRIFTED => Self::RpcUserError {
                code,
                message,
                data,
            },
            BUSY | NOT_READY => Self::RpcBusy {
                code,
                message,
                data,
            },
            // Kept out of the `BUSY` arm: a busy daemon frees itself, and
            // an unusable backend is a cause outside the daemon.
            BACKEND_UNAVAILABLE => Self::RpcBackendUnavailable {
                code,
                message,
                data,
            },
            STATE_UNUSABLE => Self::RpcStateUnusable {
                code,
                message,
                data,
            },
            PARSE_ERROR | INVALID_REQUEST | INTERNAL_ERROR => Self::RpcInternal {
                code,
                message,
                data,
            },
            _ => Self::RpcInternal {
                code,
                message,
                data,
            },
        }
    }

    /// The detail / hint / retryable triple the daemon attached to this
    /// failure, if it attached one.
    ///
    /// Read back as a whole [`ProblemData`] rather than key by key, so
    /// the CLI cannot drift from the shape the control plane emits. A
    /// `data` slot that does not parse is treated as absent: an
    /// unrenderable extra is not worth failing the report over.
    pub fn problem_data(&self) -> Option<ProblemData> {
        let data = match self {
            Self::RpcUserError { data, .. }
            | Self::RpcBusy { data, .. }
            | Self::RpcInternal { data, .. }
            | Self::RpcBackendUnavailable { data, .. }
            | Self::RpcStateUnusable { data, .. } => data.as_ref()?,
            Self::LibraryNotRoutable { problem }
            | Self::LibraryRequired { problem }
            | Self::PreflightRefused { problem }
            | Self::ItemIdUnusable { problem }
            | Self::ItemNotFound { problem }
            | Self::FilterOffItsSide { problem }
            | Self::InitRefused { problem }
            | Self::QueueWaitRefused { problem }
            | Self::InputRefused { problem }
            | Self::RootIdentityRefused { problem }
            | Self::StateUnusable { problem } => {
                return Some(problem.data.clone());
            }
            Self::DaemonNotRunning => {
                return Some(ProblemData {
                    detail: None,
                    hint: Some(
                        "Start one with `bookrack run` in another terminal, then run this \
                         command again."
                            .to_string(),
                    ),
                    retryable: false,
                });
            }
            Self::RpcParamsInvalid { detail, .. } => {
                return Some(ProblemData {
                    detail: Some(detail.clone()),
                    hint: Some(
                        "Pass a JSON object, e.g. `{}`, or omit the argument entirely to \
                         send `null`."
                            .to_string(),
                    ),
                    retryable: false,
                });
            }
            Self::StaleSessionLock { path, pid } => {
                let path = path.to_string_lossy();
                let quoted = bookrack_core::shell::quote_arg(&path);
                return Some(ProblemData {
                    detail: Some(format!(
                        "The lock records pid {pid}; nothing answered `daemon.version` on the \
                         control socket it records."
                    )),
                    hint: Some(format!(
                        "The daemon may still be starting: retry in a moment. Otherwise \
                         `lsof {quoted}` lists the processes that have the lock open, and the \
                         holder is among them; check a candidate with \
                         `ps -p <pid> -o command=`. A bookrack daemon can be resumed with \
                         `kill -CONT <pid>`, or ended with `bookrack quit` or `kill <pid>`; \
                         stop any other process holding it. If nothing is listed, the lock \
                         has been released: retry. Deleting the lock file never releases it."
                    )),
                    retryable: true,
                });
            }
            Self::RpcMethodNotNamespaced { .. } => {
                return Some(ProblemData {
                    detail: Some(
                        "A control-plane method name carries a namespace: \
                         `<namespace>.<verb>`, for example `library.show_book`."
                            .to_string(),
                    ),
                    hint: Some(
                        "Run `bookrack rpc list` to see the method names the running \
                         daemon answers."
                            .to_string(),
                    ),
                    retryable: false,
                });
            }
            _ => return None,
        };
        serde_json::from_value(data.clone()).ok()
    }
}

/// Outcome of walking an `eyre::Report` chain for a known error type.
/// `main`'s reporter inspects this so that `.context("...")` wrappers
/// around an RPC call do not collapse the cause into the fallback
/// exit code.
pub enum CliReportCause<'a> {
    /// A typed `BookrackCliError` was found in the chain; use it
    /// verbatim.
    Cli(&'a BookrackCliError),
    /// A typed error from another crate was found in the chain — a
    /// JSON-RPC error from the control client, or a wizard refusal —
    /// and classified into an owned `BookrackCliError`.
    Classified(BookrackCliError),
}

impl CliReportCause<'_> {
    /// Borrow the underlying `BookrackCliError` regardless of whether
    /// it was found in the chain or freshly classified.
    pub fn as_cli(&self) -> &BookrackCliError {
        match self {
            Self::Cli(e) => e,
            Self::Classified(e) => e,
        }
    }
}

/// Walk an `eyre::Report` chain for a typed CLI error, an unwrapped
/// JSON-RPC error from the control client, a wizard refusal, or an
/// offline write's identity refusal; failing those, read the chain for
/// a store in a state this build cannot serve.
pub fn classify_eyre(err: &eyre::Report) -> Option<CliReportCause<'_>> {
    for cause in err.chain() {
        if let Some(cli_err) = cause.downcast_ref::<BookrackCliError>() {
            return Some(CliReportCause::Cli(cli_err));
        }
        if let Some(ControlError::Rpc {
            code,
            message,
            data,
        }) = cause.downcast_ref::<ControlError>()
        {
            return Some(CliReportCause::Classified(BookrackCliError::from_rpc(
                *code,
                message.clone(),
                data.clone(),
            )));
        }
        if let Some(refusal) = cause.downcast_ref::<WizardError>() {
            return Some(CliReportCause::Classified(BookrackCliError::InitRefused {
                problem: refusal.explain(),
            }));
        }
        if let Some(refusal) = cause.downcast_ref::<OfflineWriteRefusal>() {
            return Some(CliReportCause::Classified(
                BookrackCliError::RootIdentityRefused {
                    problem: refusal.explain(),
                },
            ));
        }
    }
    bookrack_runtime::control::error_map::state_refusal(err)
        .map(|problem| CliReportCause::Classified(BookrackCliError::StateUnusable { problem }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A store refusal met with no daemon in between reads as the
    /// daemon would word it, without an RPC prefix, and exits 2.
    #[test]
    fn a_store_state_refusal_met_offline_is_drawn_in_three_parts() {
        let err = eyre::Report::from(bookrack_catalog::CatalogError::SchemaTooOld {
            found: 16,
            expected: 17,
        })
        .wrap_err("open /some/where/catalog.db");

        let Some(CliReportCause::Classified(cli_err)) = classify_eyre(&err) else {
            panic!("a state refusal must be classified");
        };
        assert!(
            matches!(cli_err, BookrackCliError::StateUnusable { .. }),
            "{cli_err:?}"
        );
        assert_eq!(cli_err.exit_code(), 2);
        let line = cli_err.to_string();
        assert!(
            line.starts_with("catalog schema is behind this build:") && !line.contains("rpc error"),
            "{line}"
        );
        let data = cli_err.problem_data().expect("three parts");
        assert!(data.hint.is_some(), "the operator's next step");
    }

    /// A reference store behind this build, met by a command that reads
    /// it with no daemon in between, is drawn the same way.
    #[test]
    fn a_reference_store_behind_this_build_met_offline_is_drawn_in_three_parts() {
        let err = eyre::Report::from(bookrack_refs::RefsError::SchemaTooOld {
            found: 1,
            supported: 2,
        })
        .wrap_err("open /some/where/reference.db");

        let Some(CliReportCause::Classified(cli_err)) = classify_eyre(&err) else {
            panic!("a state refusal must be classified");
        };
        assert!(
            matches!(cli_err, BookrackCliError::StateUnusable { .. }),
            "{cli_err:?}"
        );
        assert_eq!(cli_err.exit_code(), 2);
        let line = cli_err.to_string();
        assert!(
            line.starts_with("reference.db schema is behind this build:")
                && !line.contains("rpc error")
                && !line.contains("/some/where"),
            "{line}"
        );
        let data = cli_err.problem_data().expect("three parts");
        assert!(data.hint.is_some(), "the operator's next step");
    }

    /// An error with no next step keeps its cause chain: it is not
    /// classified, so the reporter prints the chain and exits 1.
    #[test]
    fn a_store_failure_with_no_next_step_stays_unclassified() {
        let err = eyre::Report::from(bookrack_catalog::CatalogError::Io(std::io::Error::other(
            "backup directory is not writable",
        )))
        .wrap_err("open /some/where/catalog.db");
        assert!(classify_eyre(&err).is_none());
    }

    /// The stale-lock message is three parts: a one-line summary that
    /// states only what the probe established, a detail naming the
    /// recorded pid, and a hint that lists the lock's openers with a
    /// shell-quoted path and never says to delete the file. The path
    /// carries a space and a single quote so the quoting is exercised.
    #[test]
    fn the_stale_lock_remedy_finds_the_holder_and_never_removes_the_lock() {
        let err = BookrackCliError::StaleSessionLock {
            path: PathBuf::from("/run/book rack's/bookrack.tty.lock"),
            pid: 4242,
        };
        let summary = err.to_string();
        assert_eq!(summary.lines().count(), 1, "one line: {summary}");
        assert!(
            summary.contains("/run/book rack's/bookrack.tty.lock"),
            "the summary shows the path as it is: {summary}"
        );
        assert!(!summary.contains("rm "), "{summary}");
        assert!(!summary.contains("2s"), "{summary}");

        let data = err.problem_data().expect("a stale lock is explained");
        let detail = data.detail.expect("the detail names the recorded pid");
        assert!(detail.contains("4242"), "{detail}");
        let hint = data.hint.expect("the hint says how to find the holder");
        let lsof = hint
            .find("lsof '/run/book rack'\\''s/bookrack.tty.lock'")
            .unwrap_or_else(|| panic!("no shell-quoted `lsof` step in: {hint}"));
        for step in ["ps -p", "kill -CONT", "bookrack quit"] {
            let at = hint
                .find(step)
                .unwrap_or_else(|| panic!("no `{step}` step in: {hint}"));
            assert!(lsof < at, "`lsof` comes before `{step}`: {hint}");
        }
        assert!(!hint.contains("rm "), "no removal step: {hint}");
        assert!(!hint.contains("2s"), "{hint}");
        assert!(
            data.retryable,
            "a daemon still starting answers the next probe"
        );
    }

    #[test]
    fn exit_codes_match_documented_values() {
        assert_eq!(BookrackCliError::DaemonNotRunning.exit_code(), 2);
        assert_eq!(
            BookrackCliError::StaleSessionLock {
                path: PathBuf::from("/x"),
                pid: 4242,
            }
            .exit_code(),
            3
        );
        assert_eq!(BookrackCliError::DoctorUnhealthy.exit_code(), 1);
        assert_eq!(
            BookrackCliError::LibraryNotRoutable {
                problem: bookrack_core::Problem {
                    summary: "cannot run this command against library 'x'".into(),
                    data: ProblemData {
                        detail: None,
                        hint: None,
                        retryable: false,
                    },
                },
            }
            .exit_code(),
            2
        );
        assert_eq!(
            BookrackCliError::LocalUserError {
                message: "x".into()
            }
            .exit_code(),
            2
        );
        assert_eq!(
            BookrackCliError::ItemNotFound {
                problem: bookrack_core::Problem::new("no item \"book:999\" in library \"x\""),
            }
            .exit_code(),
            2
        );
    }

    /// A confirmation that could not be asked is a user error, not a
    /// decline: it must exit 2 and it must tell the operator how to
    /// proceed without a terminal, because the callers that hit it are
    /// scripts whose only signal is the exit code.
    #[test]
    fn confirmation_unanswerable_is_exit_two_and_names_the_escape_hatch() {
        let err = BookrackCliError::ConfirmationUnanswerable {
            action: "libraries remove --purge".into(),
            reason: crate::render::confirm::NoAnswer::EndOfStream.reason(),
            hint: "re-run with --yes to confirm".into(),
        };
        assert_eq!(err.exit_code(), 2);
        assert!(
            !err.is_self_reported(),
            "the reporter must print this one; no call site renders it"
        );
        let rendered = err.to_string();
        assert!(
            rendered.contains("libraries remove --purge"),
            "the message must name the action: {rendered}"
        );
        assert!(
            rendered.contains("end of file"),
            "the message must say why no answer arrived: {rendered}"
        );
        assert!(
            rendered.contains("--yes"),
            "the message must name the escape hatch: {rendered}"
        );
    }

    /// A three-part refusal renders its summary alone on the one-line
    /// surface; the detail and hint are the reporter's to draw. A
    /// `Display` that reached into `data` would print the same
    /// sentence twice.
    #[test]
    fn a_routing_refusal_renders_its_summary_and_carries_the_rest() {
        let err = BookrackCliError::LibraryNotRoutable {
            problem: bookrack_core::Problem {
                summary: "cannot run this command against library 'asked'".into(),
                data: ProblemData {
                    detail: Some("The `status` call behind it reports on the daemon.".into()),
                    hint: Some("Drop the flag to report on the daemon.".into()),
                    retryable: false,
                },
            },
        };
        let rendered = err.to_string();
        assert!(rendered.contains("'asked'"), "{rendered}");
        assert!(
            !rendered.contains("Drop the flag"),
            "the hint belongs to the reporter, not to the one-line form: {rendered}"
        );
        let data = err.problem_data().expect("the three parts survive");
        assert_eq!(
            data.hint.as_deref(),
            Some("Drop the flag to report on the daemon.")
        );
    }

    /// The summary states the fact alone; starting the daemon is the
    /// hint's to say. Resending the same command changes nothing until
    /// someone starts one, so the failure is not retryable.
    #[test]
    fn daemon_not_running_states_the_fact_and_hints_the_remedy() {
        let err = BookrackCliError::DaemonNotRunning;
        assert_eq!(err.to_string(), "no daemon is running");
        let data = err.problem_data().expect("no daemon is explained");
        let hint = data.hint.expect("the hint names the remedy");
        assert!(hint.contains("`bookrack run`"), "{hint}");
        assert!(!data.retryable, "nothing clears without an operator");
    }

    #[test]
    fn doctor_unhealthy_is_self_reported() {
        assert!(BookrackCliError::DoctorUnhealthy.is_self_reported());
        assert!(!BookrackCliError::DaemonNotRunning.is_self_reported());
    }

    /// The verify renderer draws the whole report before this variant
    /// is raised, so the reporter printing its one-line form would put
    /// a `bookrack: …` line under a report that already said it.
    #[test]
    fn verify_unhealthy_exits_one_and_is_self_reported() {
        let err = BookrackCliError::VerifyUnhealthy;
        assert_eq!(err.exit_code(), 1);
        assert!(
            err.is_self_reported(),
            "the report is the failure surface; the reporter must stay quiet"
        );
    }

    #[test]
    fn job_batch_partial_failure_uses_exit_five_and_is_self_reported() {
        let err = BookrackCliError::JobBatchPartialFailure {
            scope: "queue wait",
            failed: 1,
            cancelled: 0,
            total: 3,
        };
        assert_eq!(err.exit_code(), 5);
        assert!(err.is_self_reported());
        let s = err.to_string();
        assert!(s.starts_with("queue wait: "), "{s}");
        assert!(s.contains("1 failed"));
        assert!(s.contains("0 cancelled"));
        assert!(s.contains("3 job"));
    }

    #[test]
    fn queue_wait_refused_uses_exit_two_and_carries_its_hint() {
        let hint = "Run `bookrack queue resume`, then `bookrack queue wait` to pick up what is still queued.";
        let err = BookrackCliError::QueueWaitRefused {
            problem: bookrack_core::Problem {
                summary: "cannot wait on pending jobs while the queue is paused".into(),
                data: ProblemData {
                    detail: None,
                    hint: Some(hint.into()),
                    retryable: false,
                },
            },
        };
        assert_eq!(err.exit_code(), 2);
        assert!(!err.is_self_reported());
        assert_eq!(
            err.problem_data().and_then(|d| d.hint).as_deref(),
            Some(hint)
        );
    }

    #[test]
    fn rpc_params_invalid_uses_exit_two_and_teaches_the_operator() {
        let err = BookrackCliError::RpcParamsInvalid {
            method: "library.stats".into(),
            detail: "invalid number at line 1 column 2".into(),
        };
        assert_eq!(err.exit_code(), 2);
        assert!(!err.is_self_reported());
        // The summary states the fact and nothing else; the evidence
        // and the next step live in their own fields, so a terse
        // renderer that drops them still prints a true line.
        let s = err.to_string();
        assert!(s.contains("library.stats"), "{s}");
        assert!(!s.contains("omit"), "the summary gives no advice: {s}");
        assert!(
            !s.contains("invalid number at line 1 column 2"),
            "the summary carries no serde evidence: {s}"
        );

        let data = err.problem_data().expect("a usage failure is explained");
        assert_eq!(
            data.detail.as_deref(),
            Some("invalid number at line 1 column 2"),
        );
        let hint = data.hint.expect("a usage failure says what to do next");
        assert!(hint.contains("{}"), "{hint}");
        assert!(hint.contains("omit"), "{hint}");
        assert!(!data.retryable, "the same bad JSON fails again");
    }

    #[test]
    fn rpc_method_not_namespaced_uses_exit_two_and_points_at_the_method_list() {
        let err = BookrackCliError::RpcMethodNotNamespaced {
            method: "info".into(),
        };
        assert_eq!(err.exit_code(), 2);
        assert!(!err.is_self_reported());
        let s = err.to_string();
        assert!(s.contains("info"), "{s}");
        assert!(!s.contains("rpc list"), "the summary gives no advice: {s}");

        let data = err.problem_data().expect("a usage failure is explained");
        assert!(
            data.detail
                .as_deref()
                .is_some_and(|d| d.contains("namespace")),
            "{data:?}"
        );
        let hint = data.hint.expect("a usage failure says what to do next");
        assert!(hint.contains("rpc list"), "{hint}");
        assert!(!data.retryable, "the same name fails again");
    }

    #[test]
    fn from_rpc_classifies_user_codes_as_exit_two() {
        for &code in &[
            METHOD_NOT_FOUND,
            INVALID_PARAMS,
            INVALID_LIBRARY,
            JOB_NOT_FOUND,
            CONFIRMATION_REQUIRED,
            PLAN_NOT_FOUND,
            PLAN_KIND_MISMATCH,
            PLAN_LIBRARY_MISMATCH,
            PLAN_TARGET_DRIFTED,
        ] {
            let err = BookrackCliError::from_rpc(code, "boom".into(), None);
            assert!(
                matches!(err, BookrackCliError::RpcUserError { .. }),
                "code {code} should be RpcUserError"
            );
            assert_eq!(err.exit_code(), 2, "code {code}");
        }
    }

    /// `docs/control-plane.md` promises the plan block `-32013..-32016`
    /// exits 2. `from_rpc` ends in a `_` arm, so a code added inside
    /// that block and never registered would exit 1 in silence. Walk
    /// the range rather than the constants: the range is what the
    /// document commits to, and a constant list would be updated by the
    /// same edit that forgets the arm.
    #[test]
    fn every_code_in_the_documented_plan_block_exits_two() {
        for code in -32016..=-32013 {
            let err = BookrackCliError::from_rpc(code, "boom".into(), None);
            assert_eq!(
                err.exit_code(),
                2,
                "code {code} is inside the documented plan block"
            );
        }
    }

    /// A busy or not-ready daemon exits 4. The `data` slot survives
    /// classification: a busy refusal's detail and hint say what holds
    /// the lock and how to wait for it, and its `retryable` is what a
    /// `--json` caller reads.
    #[test]
    fn from_rpc_classifies_busy_codes_as_exit_four() {
        for &code in &[BUSY, NOT_READY] {
            let err = BookrackCliError::from_rpc(code, "later".into(), None);
            assert!(matches!(err, BookrackCliError::RpcBusy { .. }));
            assert_eq!(err.exit_code(), 4, "code {code}");
            assert!(
                err.problem_data().is_none(),
                "code {code}: nothing attached"
            );
        }

        let err = BookrackCliError::from_rpc(
            BUSY,
            "the paper side is busy".into(),
            Some(serde_json::json!({
                "detail": "A paper job on this library holds the paper side's pipeline lock.",
                "hint": "Run `bookrack queue wait`, then try again.",
                "retryable": true,
            })),
        );
        assert!(matches!(err, BookrackCliError::RpcBusy { .. }), "{err:?}");
        assert_eq!(err.exit_code(), 4);
        let data = err
            .problem_data()
            .expect("a busy refusal's detail and hint must survive classification");
        assert!(
            data.detail.is_some_and(|d| d.contains("pipeline lock")),
            "the detail must reach the operator"
        );
        assert!(
            data.hint.is_some_and(|h| h.contains("bookrack queue wait")),
            "the hint must reach the operator"
        );
        assert!(data.retryable, "the wire says the call may succeed resent");
    }

    /// An unusable store exits 2 like caller input — the operator has a
    /// step to take and the call will not succeed resent — but through
    /// its own variant: `RpcUserError` says the request was wrong, and
    /// here it was not. The `data` slot has to survive, since the hint
    /// is the whole difference between this and "internal error".
    #[test]
    fn from_rpc_classifies_an_unusable_state_as_exit_two_and_keeps_its_data() {
        let err = BookrackCliError::from_rpc(
            STATE_UNUSABLE,
            "catalog schema is newer than this build".into(),
            Some(serde_json::json!({
                "hint": "Run a newer bookrack build.",
                "retryable": false,
            })),
        );
        assert!(
            matches!(err, BookrackCliError::RpcStateUnusable { .. }),
            "{err:?}"
        );
        assert_eq!(err.exit_code(), 2);
        let data = err
            .problem_data()
            .expect("the hint must survive classification");
        assert!(
            data.hint
                .is_some_and(|h| h.contains("newer bookrack build"))
        );
    }

    /// An unusable external backend exits 4 like a busy daemon, but
    /// through its own variant: the cause sits outside the daemon. The
    /// `data` slot has to survive, since the hint names the repair.
    #[test]
    fn from_rpc_classifies_an_unavailable_backend_as_exit_four_and_keeps_its_data() {
        let err = BookrackCliError::from_rpc(
            BACKEND_UNAVAILABLE,
            "could not reach Ollama".into(),
            Some(serde_json::json!({
                "detail": "The request failed before a response arrived.",
                "hint": "Start Ollama, or point BOOKRACK_OLLAMA_URL at the host that runs it.",
                "retryable": true,
            })),
        );
        assert!(matches!(
            err,
            BookrackCliError::RpcBackendUnavailable { .. }
        ));
        assert_eq!(err.exit_code(), 4);
        let data = err
            .problem_data()
            .expect("the hint must survive classification");
        assert!(
            data.hint.expect("hint").contains("BOOKRACK_OLLAMA_URL"),
            "the repair must reach the operator",
        );
        assert!(data.retryable);
    }

    #[test]
    fn from_rpc_classifies_protocol_and_internal_codes_as_exit_one() {
        for &code in &[PARSE_ERROR, INVALID_REQUEST, INTERNAL_ERROR, -32999] {
            let err = BookrackCliError::from_rpc(code, "bug".into(), None);
            assert!(matches!(err, BookrackCliError::RpcInternal { .. }));
            assert_eq!(err.exit_code(), 1, "code {code}");
        }
    }

    #[test]
    fn classify_eyre_finds_typed_cli_error_through_context_wrappers() {
        let err: eyre::Report = eyre::Report::from(BookrackCliError::DaemonNotRunning)
            .wrap_err("running `library.show_book`")
            .wrap_err("first context");
        let cause = classify_eyre(&err).expect("typed CLI error must be found");
        assert!(matches!(cause.as_cli(), BookrackCliError::DaemonNotRunning));
    }

    #[test]
    fn classify_eyre_classifies_wrapped_rpc_error() {
        let rpc = ControlError::Rpc {
            code: INVALID_PARAMS,
            message: "bad arg `n`".into(),
            data: None,
        };
        let err: eyre::Report = eyre::Report::from(rpc).wrap_err("logs.tail rpc");
        let cause = classify_eyre(&err).expect("wrapped RPC must classify");
        let cli_err = cause.as_cli();
        assert!(matches!(cli_err, BookrackCliError::RpcUserError { .. }));
        assert_eq!(cli_err.exit_code(), 2);
    }

    /// The daemon attaches detail and hint to `error.data`; the CLI
    /// has to still be holding them when the reporter runs. Before
    /// this, `classify_eyre` destructured `ControlError::Rpc` with a
    /// `..` that dropped the slot on the floor.
    #[test]
    fn classify_eyre_keeps_the_data_slot_from_the_rpc_error() {
        let rpc = ControlError::Rpc {
            code: INTERNAL_ERROR,
            message: "cannot embed: the model \"m\" is not available".into(),
            data: Some(serde_json::json!({
                "detail": "Ollama answered HTTP 404: model not found.",
                "hint": "Pull it first: ollama pull m.",
                "retryable": false,
            })),
        };
        let err: eyre::Report = eyre::Report::from(rpc).wrap_err("library.search rpc");
        let cause = classify_eyre(&err).expect("wrapped RPC must classify");
        let problem = cause
            .as_cli()
            .problem_data()
            .expect("the data slot must survive classification");
        assert_eq!(
            problem.hint.as_deref(),
            Some("Pull it first: ollama pull m.")
        );
        assert!(!problem.retryable);
    }

    /// A daemon that sends no `data`, or sends something the CLI
    /// cannot parse, must not turn into a reporting failure — the
    /// single-line report is still correct.
    #[test]
    fn an_absent_or_unparseable_data_slot_reads_as_no_problem_data() {
        let none = BookrackCliError::from_rpc(INVALID_PARAMS, "bad arg".into(), None);
        assert!(none.problem_data().is_none());

        let junk = BookrackCliError::from_rpc(
            INVALID_PARAMS,
            "bad arg".into(),
            Some(serde_json::json!(["not", "an", "object"])),
        );
        assert!(junk.problem_data().is_none());
    }

    /// The wizard's refusals are typed in the runtime crate and reach
    /// `main` through `init::run`'s eyre chain; they classify like a
    /// typed CLI error, so the reporter draws the three parts and the
    /// binary exits 2 rather than printing a cause chain at exit 1.
    #[test]
    fn classify_eyre_finds_a_wizard_refusal_through_context_wrappers() {
        let err = eyre::Report::new(WizardError::DataRootRequired).wrap_err("init");
        let cause = classify_eyre(&err).expect("a wizard refusal must classify");
        let cli_err = cause.as_cli();
        assert!(
            matches!(cli_err, BookrackCliError::InitRefused { .. }),
            "unexpected variant: {cli_err:?}"
        );
        assert_eq!(cli_err.exit_code(), 2);
        assert!(
            !cli_err.is_self_reported(),
            "the wizard draws no failure surface"
        );
        let data = cli_err.problem_data().expect("a refusal carries its parts");
        assert!(
            data.hint.is_some_and(|h| h.contains("--data-dir")),
            "the hint names the flag"
        );
    }

    #[test]
    fn classify_eyre_returns_none_for_unrelated_errors() {
        let err: eyre::Report = eyre::eyre!("something else");
        assert!(classify_eyre(&err).is_none());
    }
}
