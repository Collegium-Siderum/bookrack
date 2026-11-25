// SPDX-License-Identifier: Apache-2.0

//! The daemon's record of the registered libraries it does not serve.
//!
//! Three things put a library on that record while the daemon runs:
//! bring-up skipping it, an operator unmounting it, and a runtime mount
//! of it failing — the last one replacing whatever reason the record
//! held before. A call naming a library on the record is refused with
//! the recorded reason and the mount command rather than as an unknown
//! name. The record follows the on-disk registry when it is read: a
//! library removed from the registry leaves it, and a registry that
//! cannot be read prunes nothing.
//!
//! The embedder probe each mount performs is answered by
//! `bookrack_test_support::EmbedStub`, so no Ollama daemon is required.

#![cfg(unix)]

use std::path::Path;
use std::sync::Arc;

use bookrack_core::DaemonIdentity;
use bookrack_runtime::control::methods::{DaemonRegistry, session};
use bookrack_runtime::{DaemonRuntime, RuntimeOpts};
use bookrack_session::RootLock;
use bookrack_test_support::{ProcessEnv, Sandbox, process_env};
use eyre::{Result, eyre};
use serde_json::{Value, json};

use crate::common::{Reader, Writer, connect, join_with_deadline, recv, send};

const INVALID_LIBRARY: i64 = -32010;
const STATE_UNUSABLE: i64 = -32018;

fn world() -> &'static Sandbox {
    process_env(ProcessEnv::daemon())
}

async fn start(runtime_root: &Path) -> Result<DaemonRuntime> {
    let mut opts = RuntimeOpts::headless(Some("alpha".to_string()));
    opts.runtime_dir = Some(runtime_root.to_path_buf());
    DaemonRuntime::start(opts).await
}

async fn call(
    reader: &mut Reader,
    w: &mut Writer,
    id: u64,
    method: &str,
    params: Value,
) -> Result<Value> {
    let req = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
    send(w, &req.to_string()).await?;
    recv(reader).await
}

/// The `unmounted` rows of a `daemon.status` reply, by name.
fn unmounted_names(status: &Value) -> Result<Vec<String>> {
    status["result"]["unmounted"]
        .as_array()
        .ok_or_else(|| eyre!("daemon.status carries no unmounted list: {status}"))?
        .iter()
        .map(|row| {
            row["name"]
                .as_str()
                .map(str::to_string)
                .ok_or_else(|| eyre!("an unmounted row carries no name: {row}"))
        })
        .collect()
}

/// The `unmounted` names `session.info` reports, through the function
/// the MCP tool answers with.
fn session_unmounted(registry: &DaemonRegistry, identity: &DaemonIdentity) -> Result<Vec<String>> {
    let info = session::info(registry, identity, std::time::Instant::now(), "", "")
        .map_err(|e| eyre!("session.info: {e:?}"))?;
    Ok(info.unmounted.into_iter().map(|row| row.name).collect())
}

/// An operator unmount leaves a record: naming the library says it is
/// not mounted and points at the mount, on both dispatchers, and
/// `status` lists it with that reason.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn naming_an_unmounted_library_points_at_mount() -> Result<()> {
    let sandbox = world();
    let alpha = sandbox.data_root("alpha-root");
    let beta = sandbox.data_root("beta-root");
    sandbox.write_registry_entries(
        Some("alpha"),
        &[("alpha", alpha.as_path()), ("beta", beta.as_path())],
    );
    let runtime_root = tempfile::tempdir()?;
    let runtime = start(runtime_root.path()).await?;

    let sock = runtime.control_sock.path.clone();
    let repl_handle = tokio::task::spawn_blocking(|| -> Result<()> { Ok(()) });
    let driver = tokio::spawn(async move {
        let (mut reader, mut w) = connect(&sock).await?;
        let resp = call(
            &mut reader,
            &mut w,
            1,
            "library.unmount",
            json!({ "name": "beta" }),
        )
        .await?;
        assert_eq!(resp["result"]["ok"], Value::Bool(true), "{resp}");

        // `library.info` is dispatched by the ops table, `doctor.gather`
        // by the host's: both resolve the name through the registry.
        for (id, method, params) in [
            (2, "library.info", json!({ "name": "beta" })),
            (3, "doctor.gather", json!({ "library": "beta" })),
        ] {
            let resp = call(&mut reader, &mut w, id, method, params).await?;
            assert_eq!(
                resp["error"]["code"].as_i64(),
                Some(INVALID_LIBRARY),
                "{method}: {resp}"
            );
            let message = resp["error"]["message"].as_str().unwrap_or_default();
            assert!(
                message.contains("registered but not mounted"),
                "{method}: an unmounted library is not an unknown one: {resp}"
            );
            assert_eq!(
                resp["error"]["data"]["hint"].as_str(),
                Some("Run `bookrack libraries mount beta`."),
                "{method}: {resp}"
            );
            let detail = resp["error"]["data"]["detail"].as_str().unwrap_or_default();
            assert!(
                detail.contains("unmounted by the operator"),
                "{method}: {resp}"
            );
            assert!(
                !detail.contains("Bring-up"),
                "{method}: an unmount is not a bring-up skip: {resp}"
            );
        }

        let status = call(&mut reader, &mut w, 4, "daemon.status", Value::Null).await?;
        assert_eq!(unmounted_names(&status)?, ["beta"], "{status}");
        let row = &status["result"]["unmounted"][0];
        assert_eq!(
            row["reason"]["summary"], "unmounted by the operator",
            "{status}"
        );
        assert!(
            row["data_dir"]
                .as_str()
                .is_some_and(|d| d.ends_with("beta-root")),
            "{status}"
        );

        // A mount clears the record again.
        let resp = call(
            &mut reader,
            &mut w,
            5,
            "library.mount",
            json!({ "name": "beta" }),
        )
        .await?;
        assert_eq!(resp["result"]["ok"], Value::Bool(true), "{resp}");
        let status = call(&mut reader, &mut w, 6, "daemon.status", Value::Null).await?;
        assert!(unmounted_names(&status)?.is_empty(), "{status}");

        let _ = call(&mut reader, &mut w, 99, "daemon.shutdown", Value::Null).await?;
        Ok::<(), eyre::Report>(())
    });
    join_with_deadline(runtime, repl_handle, driver).await
}

/// A runtime mount that fails records its reason, word for word what
/// the mount answered, for a library bring-up never saw.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failed_mount_records_its_reason() -> Result<()> {
    let sandbox = world();
    let alpha = sandbox.data_root("alpha-root");
    let beta = sandbox.path().join("roots").join("beta-missing");
    sandbox.write_registry_entries(Some("alpha"), &[("alpha", alpha.as_path())]);
    let runtime_root = tempfile::tempdir()?;
    let runtime = start(runtime_root.path()).await?;
    sandbox.write_registry_entries(
        Some("alpha"),
        &[("alpha", alpha.as_path()), ("beta", beta.as_path())],
    );

    let sock = runtime.control_sock.path.clone();
    let repl_handle = tokio::task::spawn_blocking(|| -> Result<()> { Ok(()) });
    let driver = tokio::spawn(async move {
        let (mut reader, mut w) = connect(&sock).await?;
        let mount = call(
            &mut reader,
            &mut w,
            1,
            "library.mount",
            json!({ "name": "beta" }),
        )
        .await?;
        assert_eq!(
            mount["error"]["code"].as_i64(),
            Some(STATE_UNUSABLE),
            "{mount}"
        );

        let resp = call(
            &mut reader,
            &mut w,
            2,
            "library.info",
            json!({ "name": "beta" }),
        )
        .await?;
        assert_eq!(
            resp["error"]["code"].as_i64(),
            Some(INVALID_LIBRARY),
            "{resp}"
        );
        let hint = resp["error"]["data"]["hint"].as_str().unwrap_or_default();
        assert_eq!(
            Some(hint),
            mount["error"]["data"]["hint"].as_str(),
            "naming the library carries the failed mount's hint: {resp}"
        );
        assert!(hint.contains("Reconnect the volume"), "{resp}");
        let detail = resp["error"]["data"]["detail"].as_str().unwrap_or_default();
        assert!(
            detail.contains(mount["error"]["message"].as_str().unwrap_or("<none>")),
            "the detail carries the mount's reason: {resp}"
        );

        let status = call(&mut reader, &mut w, 3, "daemon.status", Value::Null).await?;
        assert_eq!(unmounted_names(&status)?, ["beta"], "{status}");
        assert!(
            status["result"]["unmounted"][0]["data_dir"]
                .as_str()
                .is_some_and(|d| d.ends_with("beta-missing")),
            "the record carries the root the registry declares: {status}"
        );

        let _ = call(&mut reader, &mut w, 99, "daemon.shutdown", Value::Null).await?;
        Ok::<(), eyre::Report>(())
    });
    join_with_deadline(runtime, repl_handle, driver).await
}

/// A failed mount of a library already on the record replaces the
/// reason bring-up recorded with this mount's own.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failed_mount_refreshes_the_unmounted_reason() -> Result<()> {
    let sandbox = world();
    let alpha = sandbox.data_root("alpha-root");
    let beta = sandbox.data_root("beta-root");
    sandbox.write_registry_entries(
        Some("alpha"),
        &[("alpha", alpha.as_path()), ("beta", beta.as_path())],
    );
    let held = RootLock::acquire(&beta, std::process::id(), "test").expect("hold beta's root");
    let runtime_root = tempfile::tempdir()?;
    let runtime = start(runtime_root.path()).await?;
    let before = runtime
        .registry
        .unmounted()?
        .into_iter()
        .find(|library| library.name() == "beta")
        .ok_or_else(|| eyre!("bring-up did not record beta"))?;
    assert!(
        before.reason().summary.contains("lock"),
        "the fixture starts with beta skipped for its held root: {}",
        before.reason().summary
    );
    drop(held);
    std::fs::remove_dir_all(&beta)?;

    let sock = runtime.control_sock.path.clone();
    let repl_handle = tokio::task::spawn_blocking(|| -> Result<()> { Ok(()) });
    let driver = tokio::spawn(async move {
        let (mut reader, mut w) = connect(&sock).await?;
        let mount = call(
            &mut reader,
            &mut w,
            1,
            "library.mount",
            json!({ "name": "beta" }),
        )
        .await?;
        assert_eq!(
            mount["error"]["code"].as_i64(),
            Some(STATE_UNUSABLE),
            "{mount}"
        );

        let resp = call(
            &mut reader,
            &mut w,
            2,
            "library.info",
            json!({ "name": "beta" }),
        )
        .await?;
        assert_eq!(
            resp["error"]["code"].as_i64(),
            Some(INVALID_LIBRARY),
            "{resp}"
        );
        let hint = resp["error"]["data"]["hint"].as_str().unwrap_or_default();
        assert!(
            hint.contains("Reconnect the volume"),
            "the record carries this mount's reason: {resp}"
        );
        assert!(
            !hint.contains("Another process holds the root"),
            "the bring-up reason is replaced, not kept: {resp}"
        );

        let _ = call(&mut reader, &mut w, 99, "daemon.shutdown", Value::Null).await?;
        Ok::<(), eyre::Report>(())
    });
    join_with_deadline(runtime, repl_handle, driver).await
}

/// A library removed from the registry while the daemon runs leaves
/// the record: `status` and `session.info` stop listing it, and naming
/// it is an unknown library.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_removed_library_leaves_the_unmounted_table() -> Result<()> {
    let sandbox = world();
    let alpha = sandbox.data_root("alpha-root");
    let beta = sandbox.path().join("roots").join("beta-missing");
    sandbox.write_registry_entries(
        Some("alpha"),
        &[("alpha", alpha.as_path()), ("beta", beta.as_path())],
    );
    let runtime_root = tempfile::tempdir()?;
    let runtime = start(runtime_root.path()).await?;
    let registry = Arc::clone(&runtime.registry);
    let identity = runtime.identity.clone();
    assert_eq!(
        session_unmounted(&registry, &identity)?,
        ["beta"],
        "the fixture starts with beta skipped"
    );
    bookrack_config::remove_library(&sandbox.registry_path(), "beta")?;

    let sock = runtime.control_sock.path.clone();
    let repl_handle = tokio::task::spawn_blocking(|| -> Result<()> { Ok(()) });
    let driver = tokio::spawn(async move {
        let (mut reader, mut w) = connect(&sock).await?;
        let status = call(&mut reader, &mut w, 1, "daemon.status", Value::Null).await?;
        assert!(
            unmounted_names(&status)?.is_empty(),
            "a removed library is not listed: {status}"
        );
        assert!(session_unmounted(&registry, &identity)?.is_empty());

        let resp = call(
            &mut reader,
            &mut w,
            2,
            "library.info",
            json!({ "name": "beta" }),
        )
        .await?;
        assert_eq!(
            resp["error"]["code"].as_i64(),
            Some(INVALID_LIBRARY),
            "{resp}"
        );
        assert_eq!(
            resp["error"]["message"].as_str(),
            Some("no library named \"beta\""),
            "{resp}"
        );
        assert!(
            registry.unmounted()?.is_empty(),
            "the record is cleared, not only hidden"
        );

        let _ = call(&mut reader, &mut w, 99, "daemon.shutdown", Value::Null).await?;
        Ok::<(), eyre::Report>(())
    });
    join_with_deadline(runtime, repl_handle, driver).await
}

/// The record is pruned only against a registry that was read: a
/// malformed or missing file leaves it as it is, and the first read
/// that succeeds again prunes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unreadable_registry_leaves_the_unmounted_table_alone() -> Result<()> {
    let sandbox = world();
    let alpha = sandbox.data_root("alpha-root");
    let beta = sandbox.path().join("roots").join("beta-missing");
    sandbox.write_registry_entries(
        Some("alpha"),
        &[("alpha", alpha.as_path()), ("beta", beta.as_path())],
    );
    let runtime_root = tempfile::tempdir()?;
    let runtime = start(runtime_root.path()).await?;
    let registry_path = sandbox.registry_path();

    let sock = runtime.control_sock.path.clone();
    let repl_handle = tokio::task::spawn_blocking(|| -> Result<()> { Ok(()) });
    let driver = tokio::spawn(async move {
        let (mut reader, mut w) = connect(&sock).await?;

        std::fs::write(&registry_path, "libraries = [[[")?;
        let status = call(&mut reader, &mut w, 1, "daemon.status", Value::Null).await?;
        assert_eq!(
            unmounted_names(&status)?,
            ["beta"],
            "a malformed registry prunes nothing: {status}"
        );
        let resp = call(
            &mut reader,
            &mut w,
            2,
            "library.info",
            json!({ "name": "beta" }),
        )
        .await?;
        let message = resp["error"]["message"].as_str().unwrap_or_default();
        assert!(message.contains("registered but not mounted"), "{resp}");

        std::fs::remove_file(&registry_path)?;
        let status = call(&mut reader, &mut w, 3, "daemon.status", Value::Null).await?;
        assert_eq!(
            unmounted_names(&status)?,
            ["beta"],
            "a missing registry prunes nothing: {status}"
        );

        sandbox.write_registry_entries(Some("alpha"), &[("alpha", alpha.as_path())]);
        let status = call(&mut reader, &mut w, 4, "daemon.status", Value::Null).await?;
        assert!(
            unmounted_names(&status)?.is_empty(),
            "a registry read again prunes what it no longer carries: {status}"
        );

        let _ = call(&mut reader, &mut w, 99, "daemon.shutdown", Value::Null).await?;
        Ok::<(), eyre::Report>(())
    });
    join_with_deadline(runtime, repl_handle, driver).await
}
