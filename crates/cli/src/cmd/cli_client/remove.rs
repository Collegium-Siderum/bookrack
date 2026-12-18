//! `bookrack remove` — control-plane wrapper.
//!
//! Drives the daemon's two-step pinned destructive RPC: send
//! `remove` with `dry_run = true`, print the plan, prompt
//! (unless `--yes`), then send the execute leg under the returned
//! `plan_id` so the daemon acts on exactly the intake the operator
//! confirmed.

use std::path::PathBuf;

use bookrack_cli_grammar::RemoveArgs;
use eyre::Result;
use serde_json::json;

use bookrack_cli::library_param::prepare;

use super::helpers;

// Parallel implementation: cli-kind-verbs.
pub async fn run(args: RemoveArgs, runtime_dir: Option<PathBuf>) -> Result<()> {
    let call = prepare(
        "remove",
        json!({
            "intake_id": args.intake_id,
            "sha": args.sha,
        }),
    )?;
    let client = helpers::connect(runtime_dir.as_deref()).await?;
    helpers::run_pinned_destructive(
        client,
        call,
        args.dry_run,
        args.yes,
        "About to delete this book from every store. This is\n\
         irreversible (vector tombstones are not recoverable).\n\
         Audit rows are preserved. Type 'yes' to continue: ",
    )
    .await
}
