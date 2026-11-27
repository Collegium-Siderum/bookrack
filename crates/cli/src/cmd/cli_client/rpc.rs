// SPDX-License-Identifier: Apache-2.0

//! `bookrack rpc` — the control-plane escape hatch.
//!
//! Two actions, both implemented entirely on top of the control plane:
//!
//! - `list`: the method table the running daemon answers — the call
//!   surface for `rpc call` — alongside the MCP endpoint tools for
//!   visibility. Both rows come from the `daemon.methods` and
//!   `daemon.mcp_tools` RPCs.
//! - `call <method> [<params-json>]`: any control-plane method name
//!   (e.g. `library.show_book`, `library.search`,
//!   `library.show_metadata_audit`). The optional second argument is
//!   the JSON params object; defaults to `null` when omitted. The
//!   `daemon.methods` row set is the source of truth for available
//!   method names; the MCP endpoint tools shown by `list` are not
//!   callable through this surface, though the `library.*` read
//!   proxies share a name with their MCP counterparts.
//!
//! Both output paths honour the global `--json` and `--quiet` flags
//! installed in `bookrack_cli::render::ctx()`: the RPCs still run on
//! `--quiet` so a missing daemon surfaces as an error instead of a
//! silent no-op; only the print step is suppressed.

use std::path::Path;

use bookrack_cli::error::BookrackCliError;
use bookrack_cli::render::ctx;
use bookrack_cli_grammar::RpcAction;
use eyre::Result;
use serde_json::{Value, json};

use bookrack_cli::library_param::prepare;

use super::helpers;

pub async fn run(action: &RpcAction, runtime_dir: Option<&Path>) -> Result<()> {
    match action {
        RpcAction::List => list(runtime_dir).await,
        RpcAction::Call { method, params } => call(method, params.as_deref(), runtime_dir).await,
    }
}

async fn call(method: &str, params: Option<&str>, runtime_dir: Option<&Path>) -> Result<()> {
    // A name without a namespace cannot be a method, so it is refused
    // here rather than spent on a round trip: the daemon's `-32601`
    // can only report the name back, while this side knows the shape
    // that was expected and where the live list is.
    if !method.contains('.') {
        return Err(BookrackCliError::RpcMethodNotNamespaced {
            method: method.to_string(),
        }
        .into());
    }
    let payload = match params {
        Some(raw) => {
            serde_json::from_str::<Value>(raw).map_err(|e| BookrackCliError::RpcParamsInvalid {
                method: method.to_string(),
                detail: e.to_string(),
            })?
        }
        None => Value::Null,
    };
    let call = prepare(method, payload)?;
    let client = helpers::connect(runtime_dir).await?;
    let value = helpers::dispatch(&client, call).await?;
    helpers::print_value(&value);
    Ok(())
}

async fn list(runtime_dir: Option<&Path>) -> Result<()> {
    let client = helpers::connect(runtime_dir).await?;
    let methods = helpers::dispatch(&client, prepare("daemon.methods", Value::Null)?).await?;
    let mcp = helpers::dispatch(&client, prepare("daemon.mcp_tools", Value::Null)?).await?;
    let ctx = ctx();
    if ctx.is_quiet() {
        return Ok(());
    }
    if ctx.is_json() {
        let payload = json!({
            "control_methods": methods.get("methods").cloned().unwrap_or(Value::Array(vec![])),
            "mcp_tools": mcp.get("tools").cloned().unwrap_or(Value::Array(vec![])),
        });
        helpers::print_value(&payload);
        return Ok(());
    }
    println!("Control-plane methods:");
    if let Some(rows) = methods.get("methods").and_then(Value::as_array) {
        for row in rows {
            println!("{}", format_method_line(row));
        }
    }
    println!();
    println!(
        "MCP endpoint tools (visibility only; `bookrack rpc call` calls control-plane methods):"
    );
    if let Some(rows) = mcp.get("tools").and_then(Value::as_array) {
        for row in rows {
            let name = row.get("name").and_then(Value::as_str).unwrap_or("?");
            let description = row.get("description").and_then(Value::as_str).unwrap_or("");
            println!("  {name}");
            if !description.is_empty() {
                println!("    {description}");
            }
        }
    }
    Ok(())
}

/// One `daemon.methods` row as `rpc list` prints it: the kind, the
/// name, the parameter a library selection travels in for the methods
/// that act on one, and the host paths the method takes, each as
/// `key:access`. A column the row has nothing for stays blank: an empty
/// column reads as "takes none", where a placeholder would read as a
/// value.
fn format_method_line(row: &Value) -> String {
    let name = row.get("name").and_then(Value::as_str).unwrap_or("?");
    let kind = row.get("kind").and_then(Value::as_str).unwrap_or("?");
    let library = row
        .get("library_key")
        .and_then(Value::as_str)
        .map(|key| format!("  [{key}]"))
        .unwrap_or_default();
    let locations: Vec<String> = row
        .get("locations")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|at| {
            let key = at.get("key").and_then(Value::as_str).unwrap_or("?");
            let access = at.get("access").and_then(Value::as_str).unwrap_or("?");
            format!("{key}:{access}")
        })
        .collect();
    let locations = if locations.is_empty() {
        String::new()
    } else {
        format!("  ({})", locations.join(", "))
    };
    format!("  {kind:<6}  {name}{library}{locations}")
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::format_method_line;

    /// A method taking host paths lists each key with what it does
    /// there after the library key; a method taking none prints as it
    /// always has.
    #[test]
    fn a_method_line_lists_the_host_paths_it_takes() {
        let diagnose = json!({
            "name": "diagnose.run",
            "kind": "read",
            "library_key": "library",
            "locations": [{ "key": "out", "access": "write" }],
        });
        assert_eq!(
            format_method_line(&diagnose),
            "  read    diagnose.run  [library]  (out:write)"
        );
        let ingest = json!({
            "name": "ingest.submit",
            "kind": "write",
            "library_key": "library",
            "locations": [
                { "key": "paths", "access": "read" },
                { "key": "rule", "access": "read" },
            ],
        });
        assert_eq!(
            format_method_line(&ingest),
            "  write   ingest.submit  [library]  (paths:read, rule:read)"
        );
        let create = json!({
            "name": "library.create",
            "kind": "write",
            "library_key": null,
            "locations": [{ "key": "root", "access": "write" }],
        });
        assert_eq!(
            format_method_line(&create),
            "  write   library.create  (root:write)"
        );
        let status = json!({
            "name": "status",
            "kind": "read",
            "library_key": null,
            "locations": [],
        });
        assert_eq!(format_method_line(&status), "  read    status");
    }
}
