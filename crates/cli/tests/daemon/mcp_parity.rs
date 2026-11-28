// SPDX-License-Identifier: Apache-2.0

//! Phase 5 control-plane parity: the control-plane method set is the
//! one `bookrack run` exposes, whether or not the runtime spawned a
//! queue worker, and a runtime without one must short-circuit
//! queue-bound writes with a stable
//! `-32002 queue worker disabled in headless mode` JSON-RPC error.
//!
//! The embedder probe daemon bring-up performs is answered by
//! [`bookrack_test_support::EmbedStub`], so no Ollama daemon is
//! required.

#![cfg(unix)]

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use bookrack_runtime::{DaemonRuntime, RuntimeOpts};
use bookrack_test_support::{ProcessEnv, Sandbox, process_env, register_root};
use eyre::Result;
use serde_json::Value;

/// Headless bring-up options for a daemon serving `data_dir` alone,
/// by `name`.
///
/// Both daemons of a test share the process's one registry, and a
/// daemon mounts every entry the registry lists when it starts. So the
/// registry holds this library and no other at the moment the daemon
/// is started: the caller starts each daemon before registering the
/// next library, and the two never contend for a root.
fn build_opts_with_queue_worker(
    sandbox: &Sandbox,
    name: &str,
    data_dir: &Path,
    runtime_dir: PathBuf,
    spawn_queue_worker: bool,
) -> RuntimeOpts {
    sandbox.write_registry("");
    register_root(&sandbox.registry_path(), name, data_dir);
    let mut opts = RuntimeOpts::headless(Some(name.to_string()));
    opts.runtime_dir = Some(runtime_dir);
    opts.spawn_queue_worker = spawn_queue_worker;
    opts.mcp_tools = bookrack_mcp::list_tools();
    opts
}

async fn collect_method_names(sock: &std::path::Path) -> Result<BTreeSet<String>> {
    let socket = bookrack_control_client::ControlSocket::from_path(sock.to_path_buf());
    let client = bookrack_control_client::connect(&socket).await?;
    let methods: Value = client.call_raw("daemon.methods", Value::Null).await?;
    let mut names = BTreeSet::new();
    if let Some(rows) = methods.get("methods").and_then(Value::as_array) {
        for row in rows {
            if let Some(name) = row.get("name").and_then(Value::as_str) {
                names.insert(name.to_string());
            }
        }
    }
    Ok(names)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bookrack_run_and_bookrack_mcp_share_method_set() -> Result<()> {
    let sandbox = process_env(ProcessEnv::daemon());
    let data_root_a = tempfile::tempdir()?;
    let runtime_root_a = tempfile::tempdir()?;
    let data_root_b = tempfile::tempdir()?;
    let runtime_root_b = tempfile::tempdir()?;

    let daemon_a = DaemonRuntime::start(build_opts_with_queue_worker(
        sandbox,
        "a",
        data_root_a.path(),
        runtime_root_a.path().into(),
        true,
    ))
    .await?;
    let daemon_b = DaemonRuntime::start(build_opts_with_queue_worker(
        sandbox,
        "b",
        data_root_b.path(),
        runtime_root_b.path().into(),
        false,
    ))
    .await?;

    let sock_a = daemon_a.control_sock.path.clone();
    let sock_b = daemon_b.control_sock.path.clone();
    let shutdown_a = daemon_a.shutdown_tx.clone();
    let shutdown_b = daemon_b.shutdown_tx.clone();

    tokio::time::sleep(Duration::from_millis(50)).await;

    let names_a = collect_method_names(&sock_a).await?;
    let names_b = collect_method_names(&sock_b).await?;
    assert_eq!(names_a, names_b, "method sets must match across entries");

    // A runtime without a queue worker short-circuits queue-bound
    // methods to -32002. `daemon_b` is the headless analogue.
    let socket_b = bookrack_control_client::ControlSocket::from_path(sock_b.clone());
    let client_b = bookrack_control_client::connect(&socket_b).await?;
    let err = client_b
        .call_raw(
            "ingest.submit",
            serde_json::json!({"paths": ["/tmp/x.txt"]}),
        )
        .await
        .expect_err("ingest.submit must short-circuit without queue worker");
    let msg = format!("{err}");
    assert!(
        msg.contains("-32002") || msg.contains("queue worker disabled"),
        "unexpected error: {msg}"
    );

    let _ = shutdown_a.send(());
    let _ = shutdown_b.send(());
    let repl_a = tokio::task::spawn_blocking(|| -> Result<()> { Ok(()) });
    let repl_b = tokio::task::spawn_blocking(|| -> Result<()> { Ok(()) });
    daemon_a.run_until_shutdown(None, repl_a).await?;
    daemon_b.run_until_shutdown(None, repl_b).await?;
    Ok(())
}
