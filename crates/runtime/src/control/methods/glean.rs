// SPDX-License-Identifier: Apache-2.0

//! `glean.submit` JSON-RPC handler.
//!
//! Peer of [`super::ingest::submit`] for the paper pipeline. Enqueues
//! one `QueueJob` per path with `kind = Paper` so the worker loop
//! dispatches it through [`bookrack_ops::registry::LibraryHandle::glean_paper`]
//! instead of `ingest_book`. Lifecycle methods (`ingest.cancel`,
//! `queue.list`, `queue.pause`, `queue.resume`, `queue.clear`)
//! already cover both kinds, so there is no `glean.cancel` peer.

// Parallel implementation: control-intake.

use bookrack_ops::methods::HostPath;
use serde::Deserialize;
use serde_json::{Value, json};

use super::MethodContext;
use super::ingest::PriorityRepr;
use crate::control::events::Event;
use crate::control::jsonrpc::{INVALID_PARAMS, RpcError};
use crate::queue;

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct GleanSubmitParams {
    paths: Vec<HostPath>,
    library: String,
    #[serde(default)]
    priority: Option<PriorityRepr>,
    #[serde(default)]
    force: bool,
}

bookrack_ops::located_params!(GleanSubmitParams { paths: read });

pub async fn submit(params: &Option<Value>, ctx: &MethodContext) -> Result<Value, RpcError> {
    let parsed: GleanSubmitParams = match params {
        Some(v) if !v.is_null() => serde_json::from_value(v.clone()).map_err(|e| {
            RpcError::new(INVALID_PARAMS, format!("invalid glean.submit params: {e}"))
        })?,
        _ => {
            return Err(RpcError::new(INVALID_PARAMS, "missing glean.submit params"));
        }
    };
    if parsed.paths.is_empty() {
        return Err(RpcError::new(INVALID_PARAMS, "paths: must be non-empty"));
    }
    let library = super::resolve_submit_target(ctx, parsed.library.as_str())?;
    let priority = parsed
        .priority
        .map(PriorityRepr::into_priority)
        .unwrap_or_default();
    // The paper pipeline runs the same extractor, so the same allowlist
    // applies: refuse an unsupported file here instead of enqueueing a
    // job that fails at EXTRACT.
    for path in &parsed.paths {
        queue::check_extension_supported(path).map_err(|msg| RpcError::new(INVALID_PARAMS, msg))?;
    }
    let paths: Vec<_> = parsed
        .paths
        .into_iter()
        .map(HostPath::into_path_buf)
        .collect();
    let (ids, tick) = super::queue_writes::enqueue_against(ctx, &library, |guard| {
        // The paper pipeline reads its audit profile from the daemon's
        // `glean_params_template` (paper_audit_profile). The book-side
        // per-job override on `QueueJob` is not consumed for paper
        // jobs, so pass `None` here.
        queue::enqueue_files(
            guard,
            &paths,
            &library,
            bookrack_core::ItemKind::Paper,
            priority,
            parsed.force,
            None,
        )
    })?;
    ctx.event_stream.publish(Event::QueueTick(tick));
    Ok(json!({ "job_ids": ids }))
}

routed_params!(GleanSubmitParams);
