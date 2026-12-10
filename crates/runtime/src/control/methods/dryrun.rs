// SPDX-License-Identifier: Apache-2.0

//! `dryrun` and `papers.dryrun` JSON-RPC handlers. Each walks a path
//! and runs its pipeline's pre-vector simulation, writing the JSONL
//! plus a summary sidecar under `<data_root>/dryruns/`.

use bookrack_core::ItemKind;
use bookrack_ops::audit_overlay::require_known_profile;
use bookrack_ops::methods::HostPath;
use bookrack_ops::pipeline::dryrun_run;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use super::{MethodContext, run_dry_run};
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

/// One dry run, as the two methods' params resolve to it.
struct DryrunCall {
    library: String,
    path: HostPath,
    out: Option<HostPath>,
    no_chunk: bool,
    audit_profile: Option<String>,
}

/// `dryrun`: a book dry run.
pub async fn run(params: &Option<Value>, ctx: &MethodContext) -> Result<Value, RpcError> {
    let parsed: DryrunParams = parse(params, "dryrun")?;
    // Ahead of `run_write`: a misspelt profile name should not first
    // take the write session and then fail, leaving a concurrent
    // caller to collide with `-32001` over a request that was never
    // going to run.
    require_known_profile(
        parsed.audit_profile.as_deref(),
        bookrack_audit_profile::ALL_BUILT_IN_NAMES,
    )
    .map_err(ops_err)?;
    let call = DryrunCall {
        library: parsed.library,
        path: parsed.path,
        out: parsed.out,
        no_chunk: parsed.no_chunk,
        audit_profile: parsed.audit_profile,
    };
    run_kind(ctx, ItemKind::Book, "dryrun", call).await
}

/// `papers.dryrun`: a paper dry run.
pub async fn run_papers(params: &Option<Value>, ctx: &MethodContext) -> Result<Value, RpcError> {
    let parsed: PapersDryrunParams = parse(params, "papers.dryrun")?;
    let call = DryrunCall {
        library: parsed.library,
        path: parsed.path,
        out: parsed.out,
        no_chunk: parsed.no_chunk,
        audit_profile: None,
    };
    run_kind(ctx, ItemKind::Paper, "papers.dryrun", call).await
}

fn parse<P: DeserializeOwned>(params: &Option<Value>, method: &str) -> Result<P, RpcError> {
    match params {
        Some(v) if !v.is_null() => serde_json::from_value(v.clone())
            .map_err(|e| RpcError::new(INVALID_PARAMS, format!("invalid {method} params: {e}"))),
        _ => Err(RpcError::new(
            INVALID_PARAMS,
            format!("missing {method} params"),
        )),
    }
}

async fn run_kind(
    ctx: &MethodContext,
    kind: ItemKind,
    method: &'static str,
    call: DryrunCall,
) -> Result<Value, RpcError> {
    let handle = ctx
        .registry
        .get(call.library.as_str())
        .map_err(registry_err)?;
    let cfg = handle.cfg_arc();
    run_dry_run(ctx, &handle, async move |_session| {
        let outcome = tokio::task::spawn_blocking(move || {
            dryrun_run::run(
                &cfg,
                kind,
                &call.path,
                call.out.as_deref(),
                call.no_chunk,
                call.audit_profile.as_deref(),
            )
        })
        .await
        .map_err(|e| RpcError::new(INTERNAL_ERROR, format!("{method} join: {e}")))?
        .map_err(|e| handler_err(method, e))?;
        serde_json::to_value(&outcome)
            .map_err(|e| RpcError::new(INTERNAL_ERROR, format!("{method} encode: {e}")))
    })
    .await
}

routed_params!(DryrunParams);
routed_params!(PapersDryrunParams);
