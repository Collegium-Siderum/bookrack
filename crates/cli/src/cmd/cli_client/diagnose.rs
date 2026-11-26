//! `bookrack diagnose` — control-plane wrapper.

use std::path::PathBuf;

use eyre::Result;
use serde_json::json;

use bookrack_cli::library_param::prepare;

use super::helpers;

pub async fn run(
    out: Option<PathBuf>,
    days: u32,
    no_scrub: bool,
    runtime_dir: Option<PathBuf>,
) -> Result<()> {
    let call = prepare(
        "diagnose.run",
        json!({
            "out": out,
            "days": days,
            "no_scrub": no_scrub,
        }),
    )?;
    let client = helpers::connect(runtime_dir.as_deref()).await?;
    helpers::call_and_print(&client, call).await
}
