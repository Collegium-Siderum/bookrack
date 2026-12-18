// SPDX-License-Identifier: Apache-2.0

//! The queue side of the maintenance writes: how a control-plane call
//! becomes a queued job, and how the job's report reads once the queue
//! worker has run it.
//!
//! The execute leg of a maintenance write does not run the write. It
//! queues one [`JobOp`] on the library's side and answers with the
//! job's id, `{ "job_ids": [id], "library": name }`. The queue worker
//! runs the job in turn with every ingest and glean, one job at a time,
//! and records what the write reported as the job's `result`, in the
//! shape the call answered with when it ran the write itself
//! ([`job_result`]). A failure is recorded as that call's error
//! envelope would have read
//! ([`crate::queue::classify_maintenance_error`]).

use bookrack_core::queue::JobOp;
use bookrack_core::{ItemKind, Problem};
use bookrack_ops::pipeline::maintenance::MaintenanceReport;
use serde_json::{Value, json};

use super::{MethodContext, name_the_library, ok_reply};
use crate::control::error_map::{registry_err, rpc_from_problem};
use crate::control::events::Event;
use crate::control::jsonrpc::{RpcError, STATE_UNUSABLE};
use crate::queue;

/// Queue a maintenance job on `kind`'s side of `library` and answer
/// with its id, for the execute leg of `method`.
///
/// Under the queue lock, in this order: the registry must still serve
/// `library`; the queue must not be paused, else the call is refused
/// with `-32018` before `op` runs, so a confirmed plan the job would
/// have consumed stays registered; then `op` builds the job, and may
/// refuse the call itself. The job is appended at normal priority and
/// the queue persisted before the call answers; a persist that fails
/// leaves no job behind.
pub(crate) fn enqueue_maintenance_job(
    ctx: &MethodContext,
    library: &str,
    kind: ItemKind,
    method: &str,
    op: impl FnOnce() -> Result<JobOp, RpcError>,
) -> Result<Value, RpcError> {
    let (id, tick) = super::queue_writes::mutate_jobs_and_persist(
        &ctx.queue_state,
        &ctx.queue_state_path,
        |guard| {
            ctx.registry.get(library).map_err(registry_err)?;
            if guard.paused {
                return Err(paused_refusal(method));
            }
            let op = op()?;
            Ok(queue::enqueue_maintenance(guard, library, kind, op))
        },
    )?;
    ctx.event_stream.publish(Event::QueueTick(tick));
    Ok(json!({ "job_ids": [id], "library": library }))
}

/// The refusal of a maintenance write while the queue is paused: the
/// job would sit pending, and run unattended whenever the queue next
/// resumes.
fn paused_refusal(method: &str) -> RpcError {
    rpc_from_problem(
        STATE_UNUSABLE,
        Problem::new(format!("cannot queue {method} while the queue is paused"))
            .detail(
                "A paused queue worker pulls no job, so the write would wait until the queue \
                 resumes and then run unattended.",
            )
            .hint("Run `bookrack queue resume`, then run the command again."),
    )
}

/// What a finished maintenance job records as its `result`: the reply
/// the same write gave when the call ran it, naming `library`.
pub(crate) fn job_result(report: &MaintenanceReport, library: &str) -> Result<Value, RpcError> {
    let reply = match report {
        MaintenanceReport::VectorsRebuild(report) => ok_reply(report)?,
        MaintenanceReport::VectorsDrop(report) => ok_reply(report)?,
        MaintenanceReport::VectorsReset(report) => ok_reply(report)?,
        MaintenanceReport::VectorsReembed(report) => {
            let chunks_written: usize = report
                .intakes
                .iter()
                .map(|o| o.embed_run.chunks_written)
                .sum();
            json!({
                "reembedded_intakes": report.intakes.len(),
                "reembedded_chunks": chunks_written,
                "skipped_empty": report.skipped_empty,
            })
        }
        MaintenanceReport::CorpusRebuild(outcome) => super::corpus::execute_reply(outcome),
        MaintenanceReport::StampsReconcile(report) => ok_reply(report)?,
        MaintenanceReport::Remove(outcome) => super::remove::execute_reply(outcome),
    };
    Ok(name_the_library(reply, library))
}
