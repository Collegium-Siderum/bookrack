// SPDX-License-Identifier: Apache-2.0

//! The session tools: what MCP answers about the daemon itself — its
//! identity and mounted libraries, the tail of its log, a snapshot of
//! its queue — and the graceful shutdown it can be asked for.
//!
//! The control plane answers the same questions with methods of its
//! own (`daemon.status`, `logs.tail`, `queue.list`, `daemon.shutdown`)
//! and does not serve these names; a control-plane call to one is told
//! which method to use instead.
//!
//! [`SESSION_TOOLS`] lists the tools with their schemas, and
//! [`dispatch`] runs one: it reads the call's params, runs the tool's
//! body, and answers with the same [`Reply`] the library methods answer
//! with, or a [`SessionError`] the transport maps through
//! [`crate::control::error_map::session_err`].

use std::sync::{Arc, Mutex};
use std::time::Instant;

use bookrack_core::queue::{JobState, QueueState};
use bookrack_core::{DaemonIdentity, Problem};
use bookrack_obs::{LogEvent, LogStreamHandle};
use bookrack_ops::dto::UnknownFilterValue;
use bookrack_ops::methods::dispatch::Reply;
use bookrack_ops::methods::params::ParamsError;
use bookrack_ops::methods::{AccessKind, SchemaFn, input_schema, output_schema};
use bookrack_ops::registry::RegistryError;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::broadcast;

use super::DaemonRegistry;
use crate::control::events::EventStreamHandle;

/// Why a session tool failed.
#[derive(Debug, thiserror::Error)]
pub enum SessionError {
    /// The library registry could not be read.
    #[error("read library registry")]
    Registry(#[source] RegistryError),
    /// The queue snapshot was asked for a state no job can be in.
    #[error("unknown queue state filter value {:?}", .0.value)]
    UnknownState(UnknownFilterValue),
    /// The queue snapshot's lock was poisoned by a panic while held.
    #[error("the queue state lock is poisoned")]
    QueueStateLock,
    /// The call's params do not fit the tool's.
    #[error(transparent)]
    Params(ParamsError),
    /// The tool's answer did not serialize.
    #[error("encode the reply of {tool}")]
    Encode {
        /// The tool whose answer did not serialize.
        tool: &'static str,
        /// The serializer's refusal.
        #[source]
        source: serde_json::Error,
    },
    /// [`SESSION_TOOLS`] lists a tool [`dispatch`] has no body for.
    #[error("{tool} has no body in the session tool table")]
    NoBody {
        /// The tool's name.
        tool: &'static str,
    },
}

/// Arguments for `session.info`. The tool takes no inputs.
#[derive(Debug, Deserialize, schemars::JsonSchema, Default)]
pub struct SessionInfoParams {}

/// Response shape returned by `session.info`.
#[derive(Debug, Serialize, schemars::JsonSchema)]
pub struct SessionInfoResult {
    /// A UUIDv7 the daemon drew when it started; distinct for every
    /// start.
    pub instance_id: String,
    /// `bookrack` workspace version the daemon was built from.
    pub version: String,
    /// The daemon's process id.
    pub pid: u32,
    /// The runtime directory holding the daemon's session lock.
    pub runtime_dir: String,
    /// The control-plane endpoint the daemon answers on, when it has
    /// one.
    pub control_sock: Option<String>,
    /// When the daemon entered service, RFC 3339.
    pub started_at: String,
    /// Wall-clock seconds since the daemon started.
    pub uptime_seconds: u64,
    /// Every library this session has mounted, one row each, sorted by
    /// name.
    pub libraries: Vec<SessionLibrary>,
    /// The registered libraries the daemon does not serve — skipped at
    /// bring-up, unmounted, or refused by a mount — one row each, sorted
    /// by name, each with its root and the reason; empty when there are
    /// none. Read in the same instant as
    /// `libraries`, so no name appears in both.
    pub unmounted: Vec<SessionUnmounted>,
    /// MCP listener address (`host:port`), or `disabled` when the
    /// daemon is running without `/mcp`.
    pub mcp_addr: String,
    /// Ollama HTTP endpoint the daemon will reach.
    pub ollama_url: String,
}

/// One mounted library in a [`SessionInfoResult`], with the same two
/// fields the control plane's `status.served` rows carry.
#[derive(Debug, Serialize, schemars::JsonSchema)]
pub struct SessionLibrary {
    /// The library's registered short name.
    pub name: String,
    /// The library's own data root (rendered), taken from its handle's
    /// configuration.
    pub data_dir: String,
}

/// One registered library the daemon did not mount, as `session.info`
/// reports it.
#[derive(Debug, Serialize, schemars::JsonSchema)]
pub struct SessionUnmounted {
    /// The library's registered short name.
    pub name: String,
    /// The data root the registry records for it (rendered).
    pub data_dir: String,
    /// Why the daemon does not serve it.
    pub reason: SessionProblem,
}

/// A three-part diagnostic as `session.info` carries it: the same four
/// fields a `Problem` serializes to, mirrored so the tool's schema can
/// describe them.
#[derive(Debug, Serialize, schemars::JsonSchema)]
pub struct SessionProblem {
    /// One line stating what failed.
    pub summary: String,
    /// Implementation-level evidence for the summary.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// What the operator should do next.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    /// Whether the same action, repeated unchanged, may succeed.
    pub retryable: bool,
}

/// Arguments for `session.logs_tail`.
#[derive(Debug, Deserialize, schemars::JsonSchema, Default)]
pub struct SessionLogsTailParams {
    /// Maximum number of log events to return, from the most recent.
    /// Capped server-side at [`bookrack_obs::stream::TAIL_REQUEST_MAX`];
    /// defaults to [`bookrack_obs::stream::TAIL_REQUEST_DEFAULT`] when
    /// omitted.
    #[serde(default)]
    pub n: Option<usize>,
}

/// Response shape returned by `session.logs_tail`: a slice of the
/// daemon's in-memory log ring buffer, oldest first.
#[derive(Debug, Serialize, schemars::JsonSchema)]
pub struct SessionLogsTailResult {
    /// The events themselves.
    pub events: Vec<LogEvent>,
    /// How many events the tool returned (`<= n` capped by buffer
    /// occupancy).
    pub returned: usize,
}

/// Arguments for `session.queue_status`.
#[derive(Debug, Deserialize, schemars::JsonSchema, Default)]
pub struct SessionQueueStatusParams {
    /// List only jobs in this lifecycle state in `recent`, under the
    /// same cap and order. The names are the ones a row reports in its
    /// `state`: `pending`, `running`, `done`, `skipped_duplicate`,
    /// `needs_ocr`, `failed`, `cancelled`. The counts cover the whole
    /// queue either way. An unrecognised name is refused rather than
    /// dropped.
    #[serde(default)]
    pub state: Option<String>,
}

/// Compact projection of one queued ingest job, used in the `recent`
/// list returned by `session.queue_status`.
#[derive(Debug, Serialize, schemars::JsonSchema)]
pub struct QueueJobSummary {
    /// UUIDv7 string identifying the job.
    pub id: String,
    /// Lifecycle state, lowercased to match the persisted serde form.
    pub state: String,
    /// Library name the job runs against.
    pub library: String,
    /// What the job does: `ingest`, or the maintenance operation it
    /// runs, such as `vectors_reset` or `remove`; the `type` of the
    /// row's `op` in `queue.list`.
    pub op: String,
    /// The file the job reads; absent for a job that reads none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// When the job reached its terminal state; absent while it has not
    /// reached one, as for a pending or running job.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<chrono::DateTime<chrono::Utc>>,
    /// The failure the job recorded — a `failed` job's cause, as one
    /// flattened chain — or absent when it recorded none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The failure as the daemon classified it — summary, detail, hint,
    /// `retryable` — when it did; absent otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub problem: Option<Problem>,
}

/// Response shape returned by `session.queue_status`: counts by state
/// and a small recent-job tail.
#[derive(Debug, Serialize, schemars::JsonSchema)]
pub struct SessionQueueStatusResult {
    /// Whether the worker is currently paused.
    pub paused: bool,
    /// Jobs in `Pending` state.
    pub pending: usize,
    /// Jobs in `Running` state.
    pub running: usize,
    /// Jobs in `Done` state.
    pub done: usize,
    /// Jobs in `SkippedDuplicate` state: the worker short-circuited
    /// because the source was already in the catalog with matching
    /// stamps, so no new intake row was written.
    pub skipped_duplicate: usize,
    /// Jobs in `NeedsOcr` state: the source had no usable text layer and
    /// was registered as a `needs_ocr` anchor until its text is ingested.
    pub needs_ocr: usize,
    /// Jobs in `Failed` state.
    pub failed: usize,
    /// Jobs in `Cancelled` state.
    pub cancelled: usize,
    /// The [`SESSION_QUEUE_STATUS_RECENT`] most recently enqueued jobs,
    /// newest first; with `state`, the most recently enqueued jobs in
    /// that state.
    pub recent: Vec<QueueJobSummary>,
}

/// Cap on the `recent` field returned by `session.queue_status`.
// setting: mcp.queue_status_recent
pub const SESSION_QUEUE_STATUS_RECENT: usize = 10;

/// Arguments for `session.shutdown`. The tool takes no inputs.
#[derive(Debug, Deserialize, schemars::JsonSchema, Default)]
pub struct SessionShutdownParams {}

/// Response shape returned by `session.shutdown`.
#[derive(Debug, Serialize, schemars::JsonSchema)]
pub struct SessionShutdownResult {
    /// Always `shutting down`: the signal is sent, and the daemon winds
    /// down after the reply.
    pub status: &'static str,
}

/// One session tool as MCP lists it: its name, what it does, and the
/// schemas of its params and of its answer, which is always an object.
#[derive(Debug, Clone, Copy)]
pub struct SessionTool {
    /// The tool's name.
    pub name: &'static str,
    /// What the tool does, as an MCP client reads it in the tool list.
    pub summary: &'static str,
    /// What the tool does to the daemon's state, on the storage axis the
    /// library methods declare theirs on: no session tool opens a
    /// library write session, and `session.shutdown` alone writes, by
    /// ending the daemon.
    pub access: AccessKind,
    /// The schema of its params.
    pub input_schema: SchemaFn,
    /// The schema of its answer.
    pub output_schema: SchemaFn,
}

/// The session tools, in the order MCP registers them.
pub const SESSION_TOOLS: &[SessionTool] = &[
    SessionTool {
        name: "session.info",
        access: AccessKind::Read,
        summary: "Daemon runtime summary: bookrack version, uptime, the libraries \
                  this session has mounted (each with its data root), the registered \
                  libraries it did not mount (each with its data root and the reason), \
                  MCP listener address, and Ollama endpoint.",
        input_schema: input_schema::<SessionInfoParams>,
        output_schema: output_schema::<SessionInfoResult>,
    },
    SessionTool {
        name: "session.logs_tail",
        access: AccessKind::Read,
        summary: "Return the most recent N log events from the daemon's in-memory \
                  ring buffer (oldest first within the returned slice). N defaults \
                  to 100 and is capped server-side at 1024.",
        input_schema: input_schema::<SessionLogsTailParams>,
        output_schema: output_schema::<SessionLogsTailResult>,
    },
    SessionTool {
        name: "session.queue_status",
        access: AccessKind::Read,
        summary: "Snapshot of the ingest queue: counts by lifecycle state across the \
                  whole queue, plus the most recently enqueued jobs (newest first, \
                  capped at 10). `state` lists only jobs in that state, so \
                  `{\"state\": \"failed\"}` finds failures however early they were \
                  enqueued; a failed job carries its `error` and, when the daemon \
                  classified the failure, a `problem` with summary, detail, hint and \
                  retryable. Returns an empty snapshot when run against a daemon that \
                  does not host a queue worker.",
        input_schema: input_schema::<SessionQueueStatusParams>,
        output_schema: output_schema::<SessionQueueStatusResult>,
    },
    SessionTool {
        name: "session.shutdown",
        access: AccessKind::Write,
        summary: "Ask the daemon to perform a graceful shutdown. Returns immediately \
                  after firing the shutdown signal; the listener and queue worker \
                  then wind down asynchronously.",
        input_schema: input_schema::<SessionShutdownParams>,
        output_schema: output_schema::<SessionShutdownResult>,
    },
];

/// What the session tools read and signal.
pub struct SessionContext<'a> {
    /// The libraries the daemon serves.
    pub registry: &'a DaemonRegistry,
    /// The daemon's own identity.
    pub identity: &'a DaemonIdentity,
    /// When the daemon came up.
    pub started_at: Instant,
    /// The MCP listener address, or `disabled`.
    pub mcp_addr: &'a str,
    /// The Ollama endpoint the daemon reaches.
    pub ollama_url: &'a str,
    /// The in-process log fan-out.
    pub log_stream: &'a LogStreamHandle,
    /// The queue snapshot the worker drives.
    pub queue_state: &'a Arc<Mutex<QueueState>>,
    /// Where `stopping` is published.
    pub event_stream: &'a EventStreamHandle,
    /// The session-wide shutdown signal.
    pub shutdown_tx: &'a broadcast::Sender<()>,
}

/// Run session tool `tool` for a call carrying `params`.
///
/// `params` absent or `null` reads as an empty object, so a tool whose
/// params are all optional takes no params at all.
pub fn dispatch(
    ctx: &SessionContext<'_>,
    tool: &SessionTool,
    params: Option<Value>,
) -> Result<Reply, SessionError> {
    let params = match params {
        None | Some(Value::Null) => Value::Object(serde_json::Map::new()),
        Some(value) => value,
    };
    match tool.name {
        "session.info" => {
            let _: SessionInfoParams = parse(tool.name, params)?;
            reply(
                tool.name,
                &info(
                    ctx.registry,
                    ctx.identity,
                    ctx.started_at,
                    ctx.mcp_addr,
                    ctx.ollama_url,
                )?,
            )
        }
        "session.logs_tail" => {
            let p: SessionLogsTailParams = parse(tool.name, params)?;
            reply(tool.name, &logs_tail(ctx.log_stream, &p))
        }
        "session.queue_status" => {
            let p: SessionQueueStatusParams = parse(tool.name, params)?;
            reply(tool.name, &queue_status(ctx.queue_state, &p)?)
        }
        "session.shutdown" => {
            let _: SessionShutdownParams = parse(tool.name, params)?;
            reply(tool.name, &shutdown(ctx.event_stream, ctx.shutdown_tx))
        }
        // Every row of the table has an arm above; the table's own test
        // drives each row through here.
        _ => Err(SessionError::NoBody { tool: tool.name }),
    }
}

/// Deserialize a call's params into `T`, refusing them under the tool's
/// name when they do not fit.
fn parse<T: DeserializeOwned>(tool: &'static str, params: Value) -> Result<T, SessionError> {
    serde_json::from_value(params).map_err(|e| {
        SessionError::Params(ParamsError::Malformed {
            method: tool,
            message: format!("{e}"),
        })
    })
}

/// Serialize `tool`'s answer `value` into both forms of a [`Reply`].
fn reply<T: Serialize>(tool: &'static str, value: &T) -> Result<Reply, SessionError> {
    let encode = |source| SessionError::Encode { tool, source };
    let text = serde_json::to_string(value).map_err(encode)?;
    let value = serde_json::to_value(value).map_err(encode)?;
    Ok(Reply { text, value })
}

/// The daemon's runtime summary: its identity, the libraries mounted
/// and not mounted, and the two endpoints of the process.
///
/// One registry read yields the mounted and the unmounted rows, so a
/// mount landing mid-call cannot list one name twice.
pub fn info(
    registry: &DaemonRegistry,
    identity: &DaemonIdentity,
    started_at: Instant,
    mcp_addr: &str,
    ollama_url: &str,
) -> Result<SessionInfoResult, SessionError> {
    let snapshot = registry.snapshot().map_err(SessionError::Registry)?;
    let libraries: Vec<SessionLibrary> = snapshot
        .mounted
        .into_iter()
        .map(|s| SessionLibrary {
            name: s.name,
            data_dir: format!("{}", s.data_dir.display()),
        })
        .collect();
    let unmounted: Vec<SessionUnmounted> = snapshot
        .unmounted
        .iter()
        .map(|library| SessionUnmounted {
            name: String::from(library.name()),
            data_dir: format!("{}", library.data_dir().display()),
            reason: SessionProblem {
                summary: library.reason().summary.clone(),
                detail: library.reason().data.detail.clone(),
                hint: library.reason().data.hint.clone(),
                retryable: library.reason().data.retryable,
            },
        })
        .collect();
    Ok(SessionInfoResult {
        instance_id: identity.instance_id.clone(),
        version: identity.version.clone(),
        pid: identity.pid,
        runtime_dir: identity.runtime_dir.clone(),
        control_sock: identity.control_sock.clone(),
        started_at: identity.started_at.clone(),
        uptime_seconds: started_at.elapsed().as_secs(),
        libraries,
        unmounted,
        mcp_addr: String::from(mcp_addr),
        ollama_url: String::from(ollama_url),
    })
}

/// The most recent log events from the daemon's in-memory ring buffer,
/// oldest first within the slice.
pub fn logs_tail(
    log_stream: &LogStreamHandle,
    params: &SessionLogsTailParams,
) -> SessionLogsTailResult {
    let n = params
        .n
        .unwrap_or(bookrack_obs::stream::TAIL_REQUEST_DEFAULT)
        .min(bookrack_obs::stream::TAIL_REQUEST_MAX);
    let events = log_stream.tail(n);
    let returned = events.len();
    SessionLogsTailResult { events, returned }
}

/// The queue's counts by lifecycle state, and its most recently
/// enqueued jobs, optionally only those in one state. The filter
/// applies before the cap, so an early failure in a long batch stays
/// reachable. A host that spawns no queue worker hands in an inert
/// snapshot, which reports an empty queue.
pub fn queue_status(
    queue_state: &Arc<Mutex<QueueState>>,
    params: &SessionQueueStatusParams,
) -> Result<SessionQueueStatusResult, SessionError> {
    let wanted = params
        .state
        .as_deref()
        .map(parse_job_state)
        .transpose()
        .map_err(SessionError::UnknownState)?;
    let state = queue_state
        .lock()
        .map_err(|_| SessionError::QueueStateLock)?;
    let mut counts = [0usize; 7];
    for job in &state.jobs {
        let idx = match job.state {
            JobState::Pending => 0,
            JobState::Running => 1,
            JobState::Done => 2,
            JobState::SkippedDuplicate => 3,
            JobState::NeedsOcr => 4,
            JobState::Failed => 5,
            JobState::Cancelled => 6,
        };
        counts[idx] += 1;
    }
    let recent: Vec<QueueJobSummary> = state
        .jobs
        .iter()
        .rev()
        .filter(|j| wanted.is_none_or(|state| j.state == state))
        .take(SESSION_QUEUE_STATUS_RECENT)
        .map(|j| QueueJobSummary {
            id: j.id.clone(),
            // The stable snake_case wire token, not `Debug`, so a
            // multi-word state reads `needs_ocr` rather than
            // `needsocr`.
            state: String::from(j.state.as_wire_str()),
            library: j.library.clone(),
            op: String::from(j.op.op_name()),
            path: j.source_path().map(|path| format!("{}", path.display())),
            finished_at: j.finished_at,
            error: j.error.clone(),
            problem: j.problem.clone(),
        })
        .collect();
    Ok(SessionQueueStatusResult {
        paused: state.paused,
        pending: counts[0],
        running: counts[1],
        done: counts[2],
        skipped_duplicate: counts[3],
        needs_ocr: counts[4],
        failed: counts[5],
        cancelled: counts[6],
        recent,
    })
}

/// Ask the daemon to shut down gracefully: publish the `stopping` state
/// to control-plane subscribers, then fire the session-wide signal the
/// signal listener, the control socket, the queue worker, and the MCP
/// listener all subscribe to. Returns as soon as the signal is sent;
/// the shutdown itself runs in the daemon's main loop.
pub fn shutdown(
    event_stream: &EventStreamHandle,
    shutdown_tx: &broadcast::Sender<()>,
) -> SessionShutdownResult {
    crate::control::events::initiate_shutdown(event_stream, shutdown_tx);
    SessionShutdownResult {
        status: "shutting down",
    }
}

/// Parse a `session.queue_status` `state` filter from the wire token a
/// row reports ([`JobState::as_wire_str`]).
fn parse_job_state(value: &str) -> Result<JobState, UnknownFilterValue> {
    JobState::ALL
        .into_iter()
        .find(|state| state.as_wire_str() == value)
        .ok_or_else(|| UnknownFilterValue {
            parameter: "state",
            value: String::from(value),
            accepted: JobState::ALL.map(JobState::as_wire_str).to_vec(),
        })
}

#[cfg(test)]
mod tests {
    use bookrack_core::ItemKind;
    use bookrack_core::queue::{IngestJob, JobOp, Priority, QueueJob};
    use serde_json::{Value, json};
    use tracing_subscriber::layer::SubscriberExt;

    use super::*;
    use crate::control::events::{DaemonState, Event};
    use crate::control::methods::{logs, reads, test_method_context};

    fn job(n: u32, state: JobState) -> QueueJob {
        let at =
            chrono::DateTime::from_timestamp(1_700_000_000 + i64::from(n), 0).expect("timestamp");
        QueueJob {
            id: format!("job-{n:02}"),
            library: "alpha".to_owned(),
            priority: Priority::Normal,
            kind: ItemKind::Book,
            op: JobOp::Ingest(IngestJob::file(format!("/srv/books/{n:02}.epub"))),
            state,
            queued_at: at,
            started_at: Some(at),
            finished_at: Some(at),
            error: None,
            problem: None,
            error_code: None,
            merged_into: None,
            result: None,
        }
    }

    /// The tool tails the ring the control plane's `logs.tail` reads,
    /// and returns the same events under the same cap.
    #[test]
    fn the_log_tail_matches_logs_tail() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = test_method_context(dir.path(), Some("alpha"));
        let subscriber = tracing_subscriber::registry().with(
            bookrack_obs::stream::BroadcastLayer::new(ctx.log_stream.clone()),
        );
        tracing::subscriber::with_default(subscriber, || {
            for n in 0..5 {
                tracing::info!(n, "an event the ring keeps");
            }
        });

        let tool = logs_tail(&ctx.log_stream, &SessionLogsTailParams { n: Some(3) });
        let method = logs::tail(&Some(json!({ "n": 3 })), &ctx).expect("logs.tail");
        assert_eq!(tool.returned, 3);
        assert_eq!(
            serde_json::to_value(&tool).expect("serialize"),
            method,
            "the tool and the method read one ring"
        );
    }

    /// The tool's counts are `queue.list`'s summary, and `state`
    /// narrows `recent` without narrowing the counts.
    #[test]
    fn the_queue_snapshot_counts_what_queue_list_counts() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = test_method_context(dir.path(), Some("alpha"));
        ctx.queue_state.lock().unwrap().jobs = vec![
            job(1, JobState::Failed),
            job(2, JobState::Done),
            job(3, JobState::Done),
            job(4, JobState::Pending),
        ];

        let all = queue_status(&ctx.queue_state, &SessionQueueStatusParams::default())
            .expect("the snapshot");
        let list = reads::queue_list(&None, &ctx).expect("queue.list");
        let summary = &list["summary"];
        for (state, count) in [
            ("pending", all.pending),
            ("running", all.running),
            ("done", all.done),
            ("skipped_duplicate", all.skipped_duplicate),
            ("needs_ocr", all.needs_ocr),
            ("failed", all.failed),
            ("cancelled", all.cancelled),
        ] {
            assert_eq!(summary[state], json!(count), "{state}: {summary}");
        }
        let ids: Vec<&str> = all.recent.iter().map(|row| row.id.as_str()).collect();
        assert_eq!(
            ids,
            ["job-04", "job-03", "job-02", "job-01"],
            "newest first"
        );

        let failed = queue_status(
            &ctx.queue_state,
            &SessionQueueStatusParams {
                state: Some("failed".to_owned()),
            },
        )
        .expect("the filtered snapshot");
        let ids: Vec<&str> = failed.recent.iter().map(|row| row.id.as_str()).collect();
        assert_eq!(ids, ["job-01"]);
        assert_eq!(failed.done, 2, "the counts cover the whole queue");
    }

    /// Each recent row names its operation as `queue.list` tags the
    /// row's `op`; a maintenance job, which reads no file, carries no
    /// `path`.
    #[test]
    fn a_recent_row_names_the_operation_the_job_runs() {
        use bookrack_core::queue::VectorsResetJob;

        let dir = tempfile::tempdir().unwrap();
        let ctx = test_method_context(dir.path(), Some("alpha"));
        ctx.queue_state.lock().unwrap().jobs = vec![
            job(1, JobState::Done),
            QueueJob {
                kind: ItemKind::Paper,
                op: JobOp::VectorsReset(VectorsResetJob { resume: false }),
                ..job(2, JobState::Running)
            },
        ];

        let status = queue_status(&ctx.queue_state, &SessionQueueStatusParams::default())
            .expect("the snapshot");
        let list = reads::queue_list(&None, &ctx).expect("queue.list");
        let rows = serde_json::to_value(&status.recent).expect("serialize");
        assert_eq!(rows[0]["id"], "job-02");
        assert_eq!(rows[0]["op"], "vectors_reset");
        assert!(rows[0].get("path").is_none(), "{rows}");
        assert_eq!(rows[1]["op"], "ingest");
        assert_eq!(rows[1]["path"], "/srv/books/01.epub");
        for row in rows.as_array().expect("an array") {
            let listed = list["jobs"]
                .as_array()
                .expect("listed jobs")
                .iter()
                .find(|listed| listed["id"] == row["id"])
                .expect("the row is listed");
            assert_eq!(row["op"], listed["op"]["type"], "{row}");
        }
    }

    /// A state no job can be in is refused as caller input, naming the
    /// states that exist.
    #[test]
    fn an_unknown_state_filter_is_refused_as_caller_input() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = test_method_context(dir.path(), Some("alpha"));
        let err = queue_status(
            &ctx.queue_state,
            &SessionQueueStatusParams {
                state: Some("stuck".to_owned()),
            },
        )
        .expect_err("an unknown state");
        let rpc = crate::control::error_map::session_err(err);
        assert_eq!(rpc.code, crate::control::jsonrpc::INVALID_PARAMS);
        assert!(rpc.message.contains("stuck"), "{}", rpc.message);
        let hint = rpc.data.as_ref().and_then(|data| data["hint"].as_str());
        assert!(
            hint.is_some_and(|hint| hint.contains("needs_ocr")),
            "{:?}",
            rpc.data
        );
    }

    /// A shutdown publishes `stopping` before the signal goes out, so a
    /// subscriber hears why the daemon is going away.
    #[test]
    fn a_shutdown_announces_stopping_before_the_signal() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = test_method_context(dir.path(), Some("alpha"));
        let mut events = ctx.event_stream.subscribe();
        let mut signal = ctx.shutdown_tx.subscribe();

        let reply = shutdown(&ctx.event_stream, &ctx.shutdown_tx);
        assert_eq!(
            serde_json::to_value(&reply).expect("serialize"),
            json!({ "status": "shutting down" })
        );
        assert!(signal.try_recv().is_ok(), "the shutdown signal was sent");
        let mut saw_stopping = false;
        while let Ok(event) = events.try_recv() {
            if matches!(event, Event::DaemonState(DaemonState::Stopping)) {
                saw_stopping = true;
            }
        }
        assert!(saw_stopping, "stopping was published");
    }

    /// The card lists the mounted library, names no default anywhere,
    /// and carries the two endpoints it was handed.
    #[test]
    fn the_session_card_lists_the_mounted_library_and_the_endpoints() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = test_method_context(dir.path(), Some("alpha"));
        let card = info(
            &ctx.registry,
            &ctx.identity,
            Instant::now(),
            "127.0.0.1:9",
            "http://127.0.0.1:11434",
        )
        .expect("the card");
        let value: Value = serde_json::to_value(&card).expect("serialize");
        assert!(value.get("default_library").is_none(), "{value}");
        assert_eq!(value["libraries"][0]["name"], "alpha", "{value}");
        assert!(value["libraries"][0].get("default").is_none(), "{value}");
        assert_eq!(value["mcp_addr"], "127.0.0.1:9", "{value}");
        assert_eq!(value["instance_id"], ctx.identity.instance_id, "{value}");
    }

    /// The session context a test method context stands for.
    fn session_context(ctx: &crate::control::methods::MethodContext) -> SessionContext<'_> {
        SessionContext {
            registry: &ctx.registry,
            identity: &ctx.identity,
            started_at: Instant::now(),
            mcp_addr: "127.0.0.1:9",
            ollama_url: "http://127.0.0.1:11434",
            log_stream: &ctx.log_stream,
            queue_state: &ctx.queue_state,
            event_stream: &ctx.event_stream,
            shutdown_tx: &ctx.shutdown_tx,
        }
    }

    /// Every row of the table reaches a body, and answers with the
    /// object its output schema describes: the text and the value are
    /// one answer. Each schema is an object at the root carrying
    /// neither a root `title` nor a root `description`.
    #[test]
    fn every_session_tool_reaches_a_body_and_answers_an_object() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = test_method_context(dir.path(), Some("alpha"));
        let names: Vec<&str> = SESSION_TOOLS.iter().map(|tool| tool.name).collect();
        assert_eq!(
            names,
            [
                "session.info",
                "session.logs_tail",
                "session.queue_status",
                "session.shutdown"
            ]
        );
        for tool in SESSION_TOOLS {
            assert!(!tool.summary.trim().is_empty(), "{}", tool.name);
            for schema in [(tool.input_schema)(), (tool.output_schema)()] {
                assert_eq!(schema["type"], "object", "{}: {schema:?}", tool.name);
                for root_key in ["title", "description"] {
                    assert!(!schema.contains_key(root_key), "{}: {schema:?}", tool.name);
                }
            }
            let reply = dispatch(&session_context(&ctx), tool, None)
                .unwrap_or_else(|e| panic!("{}: {e:?}", tool.name));
            assert!(reply.value.is_object(), "{}: {}", tool.name, reply.text);
            assert_eq!(
                serde_json::from_str::<Value>(&reply.text).expect("the text is JSON"),
                reply.value,
                "{}",
                tool.name
            );
        }
    }

    /// Params that do not fit a tool's are caller input, refused under
    /// the tool's name.
    #[test]
    fn params_that_do_not_fit_are_refused_under_the_tools_name() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = test_method_context(dir.path(), Some("alpha"));
        let tool = SESSION_TOOLS
            .iter()
            .find(|tool| tool.name == "session.logs_tail")
            .expect("a table row");
        let err = dispatch(&session_context(&ctx), tool, Some(json!({ "n": "three" })))
            .expect_err("a count that is not a number");
        let rpc = crate::control::error_map::session_err(err);
        assert_eq!(rpc.code, crate::control::jsonrpc::INVALID_PARAMS);
        assert!(
            rpc.message.starts_with("invalid session.logs_tail params:"),
            "{}",
            rpc.message
        );
    }

    /// The recent-jobs cap is registered as this crate's compiled-in
    /// value, under the key its marker names.
    #[test]
    fn the_recent_cap_is_a_runtime_setting() {
        let row = crate::fixed::FIXED_SETTINGS
            .iter()
            .find(|row| row.key == "mcp.queue_status_recent")
            .expect("the cap is registered");
        assert_eq!(row.owner, "runtime");
        assert_eq!((row.value)(), format!("{SESSION_QUEUE_STATUS_RECENT}"));
    }
}
