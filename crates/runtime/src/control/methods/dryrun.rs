// SPDX-License-Identifier: Apache-2.0

//! `dryrun` JSON-RPC handler. Walks a path and runs the pre-vector
//! simulation, writing the JSONL plus a summary sidecar under
//! `<data_root>/dryruns/`.

// Parallel implementation: control-dryrun.

use bookrack_ops::audit_overlay::require_known_profile;
use bookrack_ops::methods::HostPath;
use serde::Deserialize;
use serde_json::Value;

use super::{MethodContext, run_dry_run};
use crate::cmd::dryrun;
use crate::control::error_map::{handler_err, ops_err, registry_err};
use crate::control::jsonrpc::{INTERNAL_ERROR, INVALID_PARAMS, RpcError};

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct DryrunParams {
    path: HostPath,
    #[serde(default)]
    out: Option<HostPath>,
    #[serde(default)]
    no_chunk: bool,
    /// Optional book-side audit profile name. Absent means the
    /// daemon's overlay-resolved default profile; a name in the shared
    /// built-in set (`default` / `trust-source` / `strict`) selects
    /// that built-in; any other name is refused as invalid params.
    #[serde(default)]
    audit_profile: Option<String>,
    /// The library this call acts on.
    library: String,
}

bookrack_ops::located_params!(DryrunParams {
    path: read,
    out: write,
});

pub async fn run(params: &Option<Value>, ctx: &MethodContext) -> Result<Value, RpcError> {
    let parsed: DryrunParams = match params {
        Some(v) if !v.is_null() => serde_json::from_value(v.clone())
            .map_err(|e| RpcError::new(INVALID_PARAMS, format!("invalid dryrun params: {e}")))?,
        _ => return Err(RpcError::new(INVALID_PARAMS, "missing dryrun params")),
    };
    // Ahead of `run_write`: a misspelt profile name should not first
    // take the write session and then fail, leaving a concurrent
    // caller to collide with `-32001` over a request that was never
    // going to run.
    require_known_profile(
        parsed.audit_profile.as_deref(),
        bookrack_audit_profile::ALL_BUILT_IN_NAMES,
    )
    .map_err(ops_err)?;
    let handle = ctx
        .registry
        .get(parsed.library.as_str())
        .map_err(registry_err)?;
    let cfg = handle.cfg_arc();
    run_dry_run(ctx, &handle, async move |_session| {
        let outcome = tokio::task::spawn_blocking(move || {
            dryrun::run(
                &cfg,
                &parsed.path,
                parsed.out.as_deref(),
                parsed.no_chunk,
                parsed.audit_profile.as_deref(),
            )
        })
        .await
        .map_err(|e| RpcError::new(INTERNAL_ERROR, format!("dryrun join: {e}")))?
        .map_err(|e| handler_err("dryrun", e))?;
        serde_json::to_value(&outcome)
            .map_err(|e| RpcError::new(INTERNAL_ERROR, format!("dryrun encode: {e}")))
    })
    .await
}

routed_params!(DryrunParams);
