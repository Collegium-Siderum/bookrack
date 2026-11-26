// SPDX-License-Identifier: Apache-2.0

//! Read-only control-plane methods.
//!
//! Carries the Phase 1 surface — `daemon.version` / `daemon.shutdown`
//! / `status` / `doctor.gather` / `queue.list` / `library.list` /
//! `events.snapshot` — plus the snapshot bundle the socket layer emits
//! on `events.subscribe`, which carries `queue.tick` and
//! `mcp.availability` beside them so a reconnecting client sees the
//! same view as a freshly connected one. The mounted set arrives as
//! `library.list`; `library.changed` is an increment on it and has no
//! snapshot.

use bookrack_ops::registry::{LibrarySummary, UnmountedLibrary};
use serde::Deserialize;
use serde_json::{Value, json};

use super::MethodContext;
use crate::control::events::{Event, JobOutcomeSummary, QueueTick};
use crate::control::jsonrpc::{INTERNAL_ERROR, INVALID_PARAMS, RpcError};
use crate::doctor;

/// Channel names emitted as part of the `events.subscribe` snapshot
/// bundle. Their order is the order clients receive the notifications.
pub const SNAPSHOT_CHANNELS: &[&str] = &[
    "daemon.state",
    "queue.list",
    "queue.tick",
    "library.list",
    "mcp.availability",
    "daemon.version",
];

/// Build the snapshot map used both for `events.subscribe`'s burst
/// and for `events.snapshot`'s response.
pub fn snapshot_for(channel: &str, ctx: &MethodContext) -> Option<Value> {
    match channel {
        "daemon.state" => Some(serde_json::to_value(ctx.event_stream.current_state()).ok()?),
        "queue.list" => {
            let state = ctx.queue_state.lock().ok()?;
            Some(serde_json::to_value(&*state).ok()?)
        }
        "queue.tick" => {
            let state = ctx.queue_state.lock().ok()?;
            let tick = derive_tick_snapshot(&state);
            Some(serde_json::to_value(tick).ok()?)
        }
        "library.list" => ctx.registry.list().ok().map(library_list_value),
        "mcp.availability" => Some(
            Event::McpAvailability {
                paused: ctx.event_stream.rpc_write_active(),
            }
            .value(),
        ),
        "daemon.version" => Some(daemon_version(ctx)),
        _ => None,
    }
}

/// The daemon's identity: the six fields of [`DaemonIdentity`], under
/// its field names.
///
/// [`DaemonIdentity`]: bookrack_core::DaemonIdentity
pub fn daemon_version(ctx: &MethodContext) -> Value {
    json!(ctx.identity)
}

/// Adapter to the uniform `(params, ctx) -> Result<Value, RpcError>`
/// signature consumed by the dispatch macro.
pub fn daemon_version_rpc(_params: &Option<Value>, ctx: &MethodContext) -> Result<Value, RpcError> {
    Ok(daemon_version(ctx))
}

/// `daemon.config`: the configuration this daemon is running under.
///
/// The process rows are the snapshot taken at start. The library rows
/// are read off each mounted handle, so a library shows what its mount
/// resolved, appears when it is mounted, and disappears when it is
/// unmounted. The mounted set at start and the queue's pause flag
/// travel in the same reply, so a caller does not stitch them from
/// separate calls that may straddle a change.
pub fn daemon_config(ctx: &MethodContext) -> Value {
    let snapshot = &ctx.config_snapshot;
    let libraries: Vec<Value> = ctx
        .registry
        .list()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|summary| ctx.registry.get(&summary.name).ok())
        .map(|handle| {
            json!({
                "name": handle.name(),
                "data_dir": handle.cfg().data_dir().display().to_string(),
                "rows": handle.config_rows(),
                "config_notices": handle.cfg().config_notices(),
            })
        })
        .collect();
    json!({
        "identity": ctx.identity,
        "dotenv_path": snapshot.dotenv_path,
        "rows": snapshot.rows,
        "retired_variables": snapshot.retired_variables,
        "unclaimed_variables": snapshot.unclaimed_variables,
        "libraries": libraries,
        "mounted_at_start": snapshot.mounted_at_start,
        "queue_paused": ctx.queue_paused.load(std::sync::atomic::Ordering::Relaxed),
    })
}

/// Adapter to the uniform dispatch signature.
pub fn daemon_config_rpc(_params: &Option<Value>, ctx: &MethodContext) -> Result<Value, RpcError> {
    Ok(daemon_config(ctx))
}

pub fn daemon_shutdown(ctx: &MethodContext) -> Value {
    crate::control::events::initiate_shutdown(&ctx.event_stream, &ctx.shutdown_tx);
    Value::Null
}

pub fn status(ctx: &MethodContext) -> Value {
    let queue_pending;
    let queue_running;
    {
        let state = ctx.queue_state.lock();
        let (pending, running) = match state {
            Ok(state) => (
                state
                    .jobs
                    .iter()
                    .filter(|j| matches!(j.state, bookrack_core::queue::JobState::Pending))
                    .count(),
                state
                    .jobs
                    .iter()
                    .filter(|j| matches!(j.state, bookrack_core::queue::JobState::Running))
                    .count(),
            ),
            Err(_) => (0, 0),
        };
        queue_pending = pending as u32;
        queue_running = running as u32;
    }
    // A poisoned lock is the only way this read fails. The rest of the
    // card is still worth printing, and `null` says the sets could not
    // be read rather than implying empty ones.
    let (served, unmounted) = match ctx.registry.snapshot() {
        Ok(snapshot) => (
            served_rows(snapshot.mounted),
            unmounted_rows(&snapshot.unmounted),
        ),
        Err(_) => (Value::Null, Value::Null),
    };
    let mut card = json!({
        "state": ctx.event_stream.current_state(),
        "queue_pending": queue_pending,
        "queue_running": queue_running,
        // `false` on a headless entry point without a queue worker;
        // clients that would enqueue work (e.g. `index-profile apply`)
        // check this up front instead of failing on their first call.
        "queue_worker_enabled": ctx.queue_worker_enabled,
        // The libraries this daemon serves; `[]` when it serves none.
        "served": served,
        // The registered libraries this daemon does not serve — skipped
        // at bring-up, unmounted, or refused by a mount — each with its
        // root and the three-part reason; `[]` when none is. Read in the
        // same instant as `served`, so a mount landing between two
        // reads cannot show one name in both lists.
        "unmounted": unmounted,
        // This process's open descriptors against its soft limit, read
        // now: they accumulate while the daemon runs, so a value cached
        // at bring-up would say nothing.
        "fds": crate::rlimit::FdUsage::current(),
    });
    // Which daemon is answering: the same six fields, with the same
    // values, as `daemon.version`.
    if let (Some(card), Value::Object(identity)) = (card.as_object_mut(), daemon_version(ctx)) {
        card.extend(identity);
    }
    card
}

/// Every library this daemon has mounted, one row each, sorted by name,
/// from the registry snapshot `summaries` was read in.
///
/// `default` marks the library an unnamed call resolves to. `data_dir`
/// is each library's own root, so a registry pointing two names at one
/// root is visible as such.
fn served_rows(summaries: Vec<LibrarySummary>) -> Value {
    let rows: Vec<Value> = summaries
        .into_iter()
        .map(|s| {
            json!({
                "name": s.name,
                "data_dir": s.data_dir.display().to_string(),
                "default": s.is_default,
            })
        })
        .collect();
    Value::Array(rows)
}

/// The registered libraries the daemon does not serve, one row each,
/// sorted by name: `{ name, data_dir, reason }`, the reason in the four
/// flat fields a `Problem` serializes to.
fn unmounted_rows(unmounted: &[UnmountedLibrary]) -> Value {
    let rows: Vec<Value> = unmounted
        .iter()
        .map(|library| {
            json!({
                "name": library.name(),
                "data_dir": library.data_dir().display().to_string(),
                "reason": serde_json::to_value(library.reason()).unwrap_or(Value::Null),
            })
        })
        .collect();
    Value::Array(rows)
}

/// Which library `doctor.gather` reports on, if any: the one method
/// whose library is optional.
#[derive(Debug, Default, Deserialize)]
pub struct DoctorGatherParams {
    /// The library whose root, stores, open runs, and free disk the
    /// report covers. Absent, `null`, or empty, the report covers the
    /// process alone.
    #[serde(default)]
    library: Option<String>,
}

impl super::RoutedParams for DoctorGatherParams {
    const LIBRARY_KEY: &'static str = "library";

    fn library(&self) -> Option<&str> {
        self.library.as_deref().filter(|name| !name.is_empty())
    }
}

pub async fn doctor_gather(ctx: &MethodContext, library: Option<&str>) -> Result<Value, RpcError> {
    // The library-level rows come from the named handle's own
    // configuration; the daemon-level rows — the address this daemon
    // bound, the reranker it supervises, the state directory — are the
    // session's whatever library was named, and are the whole report
    // when none was.
    let target = match library {
        Some(name) => doctor::LibraryTarget::Resolved(super::select_library(ctx, name)?.cfg_arc()),
        None => doctor::LibraryTarget::Unnamed,
    };
    let report = doctor::gather_with(
        target,
        &ctx.daemon_config,
        doctor::Reporter::Daemon {
            rerank_slots: ctx.rerank_slots.as_deref(),
            mcp_addr: ctx.mcp_addr.as_str(),
            control_socket: ctx.control_socket.as_deref(),
        },
    )
    .await;
    Ok(serde_json::to_value(report).unwrap_or(Value::Null))
}

pub fn status_rpc(_params: &Option<Value>, ctx: &MethodContext) -> Result<Value, RpcError> {
    Ok(status(ctx))
}

pub async fn doctor_gather_rpc(
    params: &Option<Value>,
    ctx: &MethodContext,
) -> Result<Value, RpcError> {
    let parsed: DoctorGatherParams = match params {
        Some(v) if !v.is_null() => serde_json::from_value(v.clone()).map_err(|e| {
            RpcError::new(INVALID_PARAMS, format!("invalid doctor.gather params: {e}"))
        })?,
        _ => DoctorGatherParams::default(),
    };
    doctor_gather(ctx, super::RoutedParams::library(&parsed)).await
}

#[derive(Debug, Default, Deserialize)]
pub struct QueueListParams {
    #[serde(default)]
    limit: Option<u32>,
}

pub fn queue_list(params: &Option<Value>, ctx: &MethodContext) -> Result<Value, RpcError> {
    let parsed: QueueListParams = match params {
        Some(v) if !v.is_null() => serde_json::from_value(v.clone()).map_err(|e| {
            RpcError::new(INVALID_PARAMS, format!("invalid queue.list params: {e}"))
        })?,
        _ => QueueListParams::default(),
    };
    let state = ctx
        .queue_state
        .lock()
        .map_err(|_| RpcError::new(INTERNAL_ERROR, "queue state lock poisoned"))?;
    let summary = derive_queue_summary(&state);
    let mut jobs = state.jobs.clone();
    if let Some(limit) = parsed.limit {
        jobs.truncate(limit as usize);
    }
    // Two versions, because one cannot be read: `schema_version` is
    // what the document on disk records, `binary_schema_version` what
    // the serving binary reads. They differ whenever a document written
    // by an earlier binary has not been rewritten yet, and a client
    // comparing the first against its own constant would be measuring
    // the wrong pair.
    Ok(json!({
        "schema_version": state.schema_version,
        "binary_schema_version": bookrack_core::queue::QUEUE_SCHEMA_VERSION,
        "paused": state.paused,
        "summary": summary,
        "jobs": jobs,
    }))
}

/// Counts jobs by state across the whole queue, independent of any
/// `limit` applied to the returned `jobs` array, so clients get exact
/// totals without regrouping the truncated list.
fn derive_queue_summary(state: &bookrack_core::queue::QueueState) -> Value {
    use bookrack_core::queue::JobState;
    let mut pending = 0u32;
    let mut running = 0u32;
    let mut done = 0u32;
    let mut skipped_duplicate = 0u32;
    let mut needs_ocr = 0u32;
    let mut failed = 0u32;
    let mut cancelled = 0u32;
    for job in &state.jobs {
        match job.state {
            JobState::Pending => pending += 1,
            JobState::Running => running += 1,
            JobState::Done => done += 1,
            JobState::SkippedDuplicate => skipped_duplicate += 1,
            JobState::NeedsOcr => needs_ocr += 1,
            JobState::Failed => failed += 1,
            JobState::Cancelled => cancelled += 1,
        }
    }
    json!({
        "pending": pending,
        "running": running,
        "done": done,
        "skipped_duplicate": skipped_duplicate,
        "needs_ocr": needs_ocr,
        "failed": failed,
        "cancelled": cancelled,
        "total": state.jobs.len() as u32,
    })
}

pub fn library_list(ctx: &MethodContext) -> Result<Value, RpcError> {
    let summaries = ctx
        .registry
        .list()
        .map_err(|e| RpcError::new(INTERNAL_ERROR, format!("registry list failed: {e}")))?;
    Ok(library_list_value(summaries))
}

pub fn library_list_rpc(_params: &Option<Value>, ctx: &MethodContext) -> Result<Value, RpcError> {
    library_list(ctx)
}

fn library_list_value(summaries: Vec<bookrack_ops::registry::LibrarySummary>) -> Value {
    let rows: Vec<Value> = summaries
        .into_iter()
        .map(|s| {
            json!({
                "name": s.name,
                "default": s.is_default,
                "dimension": s.dimension,
            })
        })
        .collect();
    Value::Array(rows)
}

#[derive(Debug, Deserialize)]
pub struct EventsSnapshotParams {
    channels: Vec<String>,
}

pub fn events_snapshot(params: &Option<Value>, ctx: &MethodContext) -> Result<Value, RpcError> {
    let parsed: EventsSnapshotParams = match params {
        Some(v) if !v.is_null() => serde_json::from_value(v.clone()).map_err(|e| {
            RpcError::new(
                INVALID_PARAMS,
                format!("invalid events.snapshot params: {e}"),
            )
        })?,
        _ => return Err(RpcError::new(INVALID_PARAMS, "channels: missing")),
    };
    let mut out = serde_json::Map::new();
    for channel in parsed.channels {
        if let Some(value) = snapshot_for(&channel, ctx) {
            out.insert(channel, value);
        }
    }
    Ok(Value::Object(out))
}

fn derive_tick_snapshot(state: &bookrack_core::queue::QueueState) -> QueueTick {
    let mut pending = 0u32;
    let mut running = 0u32;
    let mut current = None;
    let mut last_finished: Option<JobOutcomeSummary> = None;
    for job in &state.jobs {
        match job.state {
            bookrack_core::queue::JobState::Pending => pending += 1,
            bookrack_core::queue::JobState::Running => {
                running += 1;
                if current.is_none() {
                    current = Some(job.id.clone());
                }
            }
            bookrack_core::queue::JobState::Done
            | bookrack_core::queue::JobState::SkippedDuplicate
            | bookrack_core::queue::JobState::NeedsOcr
            | bookrack_core::queue::JobState::Failed
            | bookrack_core::queue::JobState::Cancelled => {
                if let Some(finished_at) = job.finished_at {
                    let candidate = JobOutcomeSummary {
                        job_id: job.id.clone(),
                        kind: job.kind,
                        state: job.state,
                        error: job.error.clone(),
                        problem: job.problem.clone(),
                        finished_at,
                    };
                    last_finished = Some(match last_finished {
                        Some(prev) if prev.finished_at >= candidate.finished_at => prev,
                        _ => candidate,
                    });
                }
            }
        }
    }
    QueueTick {
        current,
        pending,
        running,
        last_finished,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::jsonrpc::Request;
    use crate::control::methods::DispatchOutcome;
    use crate::control::methods::test_method_context as method_context;

    #[test]
    fn mcp_availability_snapshot_tracks_the_rpc_write_source() {
        // A client reconnecting mid-write must see `paused: true`,
        // the same view a subscriber of the live event stream holds.
        let dir = tempfile::tempdir().unwrap();
        let ctx = method_context(dir.path(), None);
        assert_eq!(
            snapshot_for("mcp.availability", &ctx).unwrap(),
            json!({ "paused": false })
        );
        ctx.event_stream.set_rpc_write(true);
        assert_eq!(
            snapshot_for("mcp.availability", &ctx).unwrap(),
            json!({ "paused": true })
        );
        ctx.event_stream.set_rpc_write(false);
        assert_eq!(
            snapshot_for("mcp.availability", &ctx).unwrap(),
            json!({ "paused": false })
        );
    }

    #[test]
    fn every_snapshot_channel_produces_a_value() {
        // `events.subscribe` promises a full bundle; a channel whose
        // snapshot silently resolves to None would leave reconnecting
        // clients with a stale view of that channel.
        let dir = tempfile::tempdir().unwrap();
        let ctx = method_context(dir.path(), Some("main"));
        for channel in SNAPSHOT_CHANNELS {
            assert!(
                snapshot_for(channel, &ctx).is_some(),
                "channel {channel} must produce a snapshot value",
            );
        }
    }

    /// `status` names no library and no root of its own: the served
    /// rows carry each library's name and root, and only the default
    /// is marked.
    #[test]
    fn status_names_the_served_set_and_no_library_of_its_own() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = method_context(dir.path(), Some("main"));
        let value = status(&ctx);
        assert!(value.get("library").is_none(), "{value}");
        assert!(value.get("data_dir").is_none(), "{value}");
        assert_eq!(
            value["served"],
            json!([{
                "name": "main",
                "data_dir": dir.path().display().to_string(),
                "default": true,
            }]),
            "{value}"
        );
    }

    /// The snapshot bundle carries the mounted set and no
    /// `library.changed`, which is an increment on it.
    #[test]
    fn the_snapshot_bundle_has_the_mounted_set_and_no_library_changed() {
        assert!(SNAPSHOT_CHANNELS.contains(&"library.list"));
        assert!(!SNAPSHOT_CHANNELS.contains(&"library.changed"));
        let dir = tempfile::tempdir().unwrap();
        let ctx = method_context(dir.path(), Some("main"));
        assert_eq!(snapshot_for("library.changed", &ctx), None);
    }

    /// Route one parameterless method through the real router and
    /// return its result value.
    async fn dispatch_result(method: &str, ctx: &MethodContext) -> Value {
        let req = Request {
            jsonrpc: "2.0".to_string(),
            id: Some(json!(1)),
            method: method.to_string(),
            params: None,
        };
        match crate::control::methods::dispatch(&req, ctx).await.unwrap() {
            DispatchOutcome::Result(value) => value,
            DispatchOutcome::Shutdown(value) => value,
        }
    }

    #[tokio::test]
    async fn daemon_status_answers_the_same_body_as_the_status_rpc() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = method_context(dir.path(), Some("main"));
        assert_eq!(
            dispatch_result("daemon.status", &ctx).await,
            dispatch_result("status", &ctx).await,
        );
    }

    #[test]
    fn status_keeps_the_queue_and_state_fields() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = method_context(dir.path(), None);
        let value = status(&ctx);
        for key in [
            "state",
            "queue_pending",
            "queue_running",
            "queue_worker_enabled",
        ] {
            assert!(value.get(key).is_some(), "missing key {key}: {value}");
        }
    }

    /// A library bring-up skipped is listed under `unmounted` with its
    /// root and reason, beside the served rows.
    #[test]
    fn status_lists_skipped_libraries_with_their_reason() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = method_context(dir.path(), Some("alpha"));
        ctx.registry
            .record_unmounted(bookrack_ops::registry::UnmountedLibrary::new(
                "beta",
                "/disk/library/beta",
                bookrack_core::Problem::new("cannot read the catalog")
                    .detail("The read failed under /disk/library/beta.")
                    .hint("Upgrade bookrack."),
            ))
            .unwrap();
        let card = status(&ctx);
        let unmounted = card["unmounted"]
            .as_array()
            .unwrap_or_else(|| panic!("status carries no unmounted rows: {card}"));
        assert_eq!(unmounted.len(), 1, "{card}");
        let row = &unmounted[0];
        assert_eq!(row["name"], "beta", "{card}");
        assert_eq!(row["data_dir"], "/disk/library/beta", "{card}");
        assert_eq!(
            row["reason"]["summary"], "cannot read the catalog",
            "{card}"
        );
        assert_eq!(row["reason"]["hint"], "Upgrade bookrack.", "{card}");
        assert_eq!(row["reason"]["retryable"], Value::Bool(false), "{card}");
        assert_eq!(
            row["reason"]["detail"], "The read failed under /disk/library/beta.",
            "{card}"
        );
        assert_eq!(card["served"].as_array().map(Vec::len), Some(1), "{card}");
    }
}
