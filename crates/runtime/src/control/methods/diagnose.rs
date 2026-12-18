// SPDX-License-Identifier: Apache-2.0

//! `diagnose.run` — collect the diagnose bundle for one library and
//! return where it landed, how many files it holds, and which
//! redactions it could not perform; rendering is the caller's.

use bookrack_ops::methods::HostPath;
use serde::Deserialize;
use serde_json::{Value, json};

use super::super::error_map::registry_err;
use super::super::jsonrpc::{INTERNAL_ERROR, INVALID_PARAMS, RpcError};
use super::MethodContext;

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct DiagnoseRunParams {
    /// The library whose catalog, stores, and audit overlay the bundle
    /// snapshots, and under whose root it lands unless `out` says
    /// otherwise.
    pub library: String,
    #[serde(default)]
    pub out: Option<HostPath>,
    #[serde(default = "default_days")]
    pub days: u32,
    #[serde(default)]
    pub no_scrub: bool,
}

routed_params!(DiagnoseRunParams);
bookrack_ops::located_params!(DiagnoseRunParams { out: write });

fn default_days() -> u32 {
    bookrack_ops::diagnose::DEFAULT_DAYS
}

pub async fn run(params: &Option<Value>, ctx: &MethodContext) -> Result<Value, RpcError> {
    let parsed: DiagnoseRunParams = match params {
        Some(v) if !v.is_null() => serde_json::from_value(v.clone()).map_err(|e| {
            RpcError::new(INVALID_PARAMS, format!("invalid diagnose.run params: {e}"))
        })?,
        _ => DiagnoseRunParams {
            library: String::new(),
            out: None,
            days: default_days(),
            no_scrub: false,
        },
    };
    // The library-level half of the bundle — catalog snapshot, store
    // stamps, audit overlay, landing place — comes from the selected
    // handle's own configuration. The process-level half — logs and
    // crash reports — is read from the daemon state directory whatever
    // library was named, and may mention every library the daemon
    // serves, so their roots are handed to the scrubber. The state
    // directory is the one the daemon resolved at start.
    let handle = super::select_library(ctx, parsed.library.as_str())?;
    let cfg = handle.cfg_arc();
    let library = handle.name().to_string();
    let other_roots = ctx
        .registry
        .list()
        .map_err(registry_err)?
        .into_iter()
        .filter(|summary| summary.name != library)
        .map(|summary| summary.data_dir)
        .collect();
    let scope = bookrack_ops::diagnose::Scope {
        library: Some(library.clone()),
        other_roots,
        state_dir: ctx
            .daemon_config
            .daemon_state_dir()
            .map(std::path::Path::to_path_buf),
    };
    let opts = bookrack_ops::diagnose::Options {
        days: parsed.days,
        scrub: !parsed.no_scrub,
        out: parsed.out.map(HostPath::into_path_buf),
        now: None,
    };
    let report =
        tokio::task::spawn_blocking(move || bookrack_ops::diagnose::collect(&cfg, &opts, &scope))
            .await
            .map_err(|e| RpcError::new(INTERNAL_ERROR, format!("diagnose join: {e}")))?
            .map_err(|e| RpcError::new(INTERNAL_ERROR, format!("diagnose collect: {e:#}")))?;
    Ok(json!({
        "library": library,
        "out_path": report.out_path,
        "files": report.files,
        "scrubbed": report.scrubbed,
        "scrub_gaps": report.scrub_gaps,
    }))
}
