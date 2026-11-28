// SPDX-License-Identifier: Apache-2.0

//! `papers.dryrun` JSON-RPC handler.
//!
//! Peer of [`super::dryrun::run`] for the paper pipeline.

// Parallel implementation: control-dryrun.

use bookrack_ops::methods::HostPath;
use serde::Deserialize;
use serde_json::Value;

use super::{MethodContext, run_dry_run};
use crate::cmd::papers_dryrun;
use crate::control::error_map::{handler_err, registry_err};
use crate::control::jsonrpc::{INTERNAL_ERROR, INVALID_PARAMS, RpcError};

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct PapersDryrunParams {
    path: HostPath,
    #[serde(default)]
    out: Option<HostPath>,
    #[serde(default)]
    no_chunk: bool,
    /// The library this call acts on.
    library: String,
}

bookrack_ops::located_params!(PapersDryrunParams {
    path: read,
    out: write,
});

pub async fn run(params: &Option<Value>, ctx: &MethodContext) -> Result<Value, RpcError> {
    let parsed: PapersDryrunParams = match params {
        Some(v) if !v.is_null() => serde_json::from_value(v.clone()).map_err(|e| {
            RpcError::new(INVALID_PARAMS, format!("invalid papers.dryrun params: {e}"))
        })?,
        _ => {
            return Err(RpcError::new(
                INVALID_PARAMS,
                "missing papers.dryrun params",
            ));
        }
    };
    let handle = ctx
        .registry
        .get(parsed.library.as_str())
        .map_err(registry_err)?;
    let cfg = handle.cfg_arc();
    run_dry_run(ctx, &handle, async move |_session| {
        let outcome = tokio::task::spawn_blocking(move || {
            papers_dryrun::run(&cfg, &parsed.path, parsed.out.as_deref(), parsed.no_chunk)
        })
        .await
        .map_err(|e| RpcError::new(INTERNAL_ERROR, format!("papers.dryrun join: {e}")))?
        .map_err(|e| handler_err("papers.dryrun", e))?;
        serde_json::to_value(&outcome)
            .map_err(|e| RpcError::new(INTERNAL_ERROR, format!("papers.dryrun encode: {e}")))
    })
    .await
}

routed_params!(PapersDryrunParams);
