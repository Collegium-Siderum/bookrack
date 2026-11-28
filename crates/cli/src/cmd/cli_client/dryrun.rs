//! `bookrack dryrun` — control-plane wrapper.

use std::path::PathBuf;

use bookrack_cli_grammar::DryrunArgs;
use eyre::{Context, Result};
use serde_json::json;

use bookrack_cli::library_param::prepare;

use super::helpers;

pub async fn run(
    args: DryrunArgs,
    runtime_dir: Option<PathBuf>,
    audit_profile: Option<String>,
) -> Result<()> {
    let mut params = json!({
        "path": args.path,
        "out": args.out,
        "no_chunk": args.no_chunk,
    });
    if let Some(name) = audit_profile {
        params["audit_profile"] = serde_json::Value::String(name);
    }
    let call = prepare("dryrun", params)?;
    let client = helpers::connect(runtime_dir.as_deref()).await?;
    let value = helpers::call_with_progress_value(client, call).await?;
    let outcome: bookrack_runtime::cmd::dryrun::DryrunRunOutcome = serde_json::from_value(value)
        .context("dryrun response did not match the expected shape")?;
    bookrack_runtime::cmd::dryrun::render_outcome(&outcome, args.stdout)
}
