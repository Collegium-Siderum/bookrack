// SPDX-License-Identifier: Apache-2.0

//! Eager multi-mount bring-up: a daemon started with no library named
//! mounts every registered library whose `mount_at_start` is on, routes
//! registry lookups to each of them, and reports the full set through
//! the control-plane `library.list` method and `daemon.status`.
//!
//! The embedder probe daemon bring-up performs — once per mounted
//! library here — is answered by `bookrack_test_support::EmbedStub`,
//! so no Ollama daemon is required.

#![cfg(unix)]

use std::sync::OnceLock;

use bookrack_runtime::{DaemonRuntime, RuntimeOpts};
use bookrack_test_support::{ProcessEnv, Sandbox, process_env};
use eyre::{Result, eyre};

use crate::common::{connect, join_with_deadline, recv, send};

/// Isolate the process and seed a two-library registry: `alpha` (the
/// registry default) and `beta`, each with its own data root under the
/// sandbox. Seeding is guarded so a second test in this binary reuses
/// the file rather than rewriting it.
fn world() -> &'static Sandbox {
    static SEEDED: OnceLock<()> = OnceLock::new();
    let sandbox = process_env(ProcessEnv::daemon());
    SEEDED.get_or_init(|| {
        let alpha = sandbox.data_root("alpha-root");
        let beta = sandbox.data_root("beta-root");
        sandbox.write_registry_entries(
            Some("alpha"),
            &[("alpha", alpha.as_path()), ("beta", beta.as_path())],
        );
    });
    sandbox
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_start_named_with_no_library_mounts_every_registered_library() -> Result<()> {
    world();
    let runtime_root = tempfile::tempdir()?;

    let mut opts = RuntimeOpts::headless(None);
    opts.runtime_dir = Some(runtime_root.path().to_path_buf());

    let runtime = DaemonRuntime::start(opts).await?;

    // Both registered libraries answer a registry lookup; the default
    // pointer starts at the registry's default entry.
    assert!(runtime.registry.get("alpha").is_ok());
    assert!(runtime.registry.get("beta").is_ok());
    assert_eq!(runtime.registry.default_name()?.as_deref(), Some("alpha"));

    let sock = runtime.control_sock.path.clone();
    let repl_handle = tokio::task::spawn_blocking(|| -> Result<()> { Ok(()) });

    let driver = tokio::spawn(async move {
        let (mut reader, mut w) = connect(&sock).await?;
        send(
            &mut w,
            r#"{"jsonrpc":"2.0","id":1,"method":"library.list"}"#,
        )
        .await?;
        let resp = recv(&mut reader).await?;
        let entries = resp["result"]
            .as_array()
            .ok_or_else(|| eyre!("library.list did not return an array: {resp}"))?;
        let mut names: Vec<&str> = entries.iter().filter_map(|e| e["name"].as_str()).collect();
        names.sort_unstable();
        assert_eq!(names, ["alpha", "beta"], "{resp}");
        send(
            &mut w,
            r#"{"jsonrpc":"2.0","id":2,"method":"daemon.shutdown"}"#,
        )
        .await?;
        let _ = recv(&mut reader).await?;
        Ok::<(), eyre::Report>(())
    });
    join_with_deadline(runtime, repl_handle, driver).await
}

/// `daemon.status` reports the whole served set, each library with its
/// own root, and marks the registry default.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn status_reports_every_served_library_marking_the_default() -> Result<()> {
    world();
    let runtime_root = tempfile::tempdir()?;

    let mut opts = RuntimeOpts::headless(None);
    opts.runtime_dir = Some(runtime_root.path().to_path_buf());

    let runtime = DaemonRuntime::start(opts).await?;
    let sock = runtime.control_sock.path.clone();
    let repl_handle = tokio::task::spawn_blocking(|| -> Result<()> { Ok(()) });

    let driver = tokio::spawn(async move {
        let (mut reader, mut w) = connect(&sock).await?;
        send(
            &mut w,
            r#"{"jsonrpc":"2.0","id":1,"method":"daemon.status"}"#,
        )
        .await?;
        let resp = recv(&mut reader).await?;
        let served = resp["result"]["served"]
            .as_array()
            .ok_or_else(|| eyre!("status carries no served set: {resp}"))?;
        let names: Vec<&str> = served.iter().filter_map(|e| e["name"].as_str()).collect();
        assert_eq!(
            names,
            ["alpha", "beta"],
            "every mounted library is reported, sorted by name: {resp}"
        );

        let defaults: Vec<&str> = served
            .iter()
            .filter(|e| e["default"] == true)
            .filter_map(|e| e["name"].as_str())
            .collect();
        assert_eq!(
            defaults,
            ["alpha"],
            "exactly the registry default carries `default`: {resp}"
        );

        // Each row's root is its own, so a client can tell which library
        // an unnamed call would reach without asking a second method.
        for row in served {
            let name = row["name"].as_str().unwrap_or_default();
            let root = row["data_dir"]
                .as_str()
                .ok_or_else(|| eyre!("served row carries no data_dir: {resp}"))?;
            assert!(
                root.ends_with(&format!("{name}-root")),
                "row for {name} reports another library's root: {resp}"
            );
        }

        send(
            &mut w,
            r#"{"jsonrpc":"2.0","id":2,"method":"daemon.shutdown"}"#,
        )
        .await?;
        let _ = recv(&mut reader).await?;
        Ok::<(), eyre::Report>(())
    });
    join_with_deadline(runtime, repl_handle, driver).await
}

/// Both served roots hold the daemon's root lock while it runs — the
/// eager-mount counterpart of the single-library lock test in
/// `daemon_lifecycle.rs`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_served_root_is_locked_while_the_daemon_runs() -> Result<()> {
    use bookrack_session::{RootLock, is_root_lock_conflict};

    let sandbox = world();
    let runtime_root = tempfile::tempdir()?;
    let mut opts = RuntimeOpts::headless(None);
    opts.runtime_dir = Some(runtime_root.path().to_path_buf());
    let runtime = DaemonRuntime::start(opts).await?;

    let alpha_root = sandbox.data_root("alpha-root");
    let beta_root = sandbox.data_root("beta-root");
    for root in [&alpha_root, &beta_root] {
        let err = match RootLock::acquire(root, std::process::id(), "test") {
            Ok(_) => panic!(
                "{} must be locked while the daemon serves it",
                root.display()
            ),
            Err(e) => e,
        };
        assert!(is_root_lock_conflict(&err), "{err}");
    }

    let shutdown_tx = runtime.shutdown_tx.clone();
    let repl_handle = tokio::task::spawn_blocking(|| -> Result<()> { Ok(()) });
    let _ = shutdown_tx.send(());
    runtime.run_until_shutdown(None, repl_handle).await?;
    Ok(())
}
