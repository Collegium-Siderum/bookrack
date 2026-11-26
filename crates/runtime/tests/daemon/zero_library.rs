// SPDX-License-Identifier: Apache-2.0

//! Which registered libraries a start mounts, and a daemon that serves
//! none.
//!
//! A start named with `--library x` mounts `x` alone; one named with no
//! library mounts every entry whose `mount_at_start` is on. Each entry a
//! start leaves out is recorded with why, so naming it points at the
//! mount. The daemon comes up whatever its libraries do: an empty
//! registry, or one whose every library fails, leaves it serving none,
//! and an operator can unmount it down to none.
//!
//! The embedder probe each mount performs is answered by
//! `bookrack_test_support::EmbedStub`, so no Ollama daemon is required.

#![cfg(unix)]

use std::path::Path;

use bookrack_config::LibraryEntryFields;
use bookrack_runtime::{DaemonRuntime, RuntimeOpts};
use bookrack_session::RootLock;
use bookrack_test_support::{ProcessEnv, Sandbox, process_env};
use eyre::{Result, eyre};
use serde_json::{Value, json};

use crate::common::{Reader, Writer, connect, join_with_deadline, recv, send};

fn world() -> &'static Sandbox {
    process_env(ProcessEnv::daemon())
}

/// Start a headless daemon named with `library`, or with none.
async fn start(library: Option<&str>, runtime_root: &Path) -> Result<DaemonRuntime> {
    let mut opts = RuntimeOpts::headless(library.map(str::to_string));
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

/// The `name` of every row in `rows`, sorted.
fn names(rows: &Value) -> Result<Vec<String>> {
    let mut out = rows
        .as_array()
        .ok_or_else(|| eyre!("not a list of rows: {rows}"))?
        .iter()
        .map(|row| {
            row["name"]
                .as_str()
                .map(str::to_string)
                .ok_or_else(|| eyre!("a row carries no name: {row}"))
        })
        .collect::<Result<Vec<String>>>()?;
    out.sort();
    Ok(out)
}

/// The `unmounted` row named `name` of a `daemon.status` result.
fn unmounted_row<'a>(status: &'a Value, name: &str) -> Result<&'a Value> {
    status["unmounted"]
        .as_array()
        .and_then(|rows| rows.iter().find(|row| row["name"] == name))
        .ok_or_else(|| eyre!("{name} is not among the unmounted: {status}"))
}

/// Turn `name`'s `mount_at_start` off in the registry at `registry`,
/// leaving the rest of its entry as it is.
fn turn_mount_at_start_off(registry: &Path, name: &str) {
    let entry = bookrack_config::find_library(registry, name)
        .expect("read the sandbox registry")
        .unwrap_or_else(|| panic!("{name} is registered"));
    let fields = LibraryEntryFields {
        data_dir: entry.data_dir,
        kind: entry.kind,
        description: entry.description,
        index_profile: entry.index_profile,
        created_at: entry.created_at,
        uuid: entry.uuid,
        mount_at_start: Some(false),
    };
    bookrack_config::upsert_library_entry(registry, name, &fields)
        .expect("turn mount_at_start off");
}

/// A registry that lists nothing is a daemon serving nothing, not a
/// refused start.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_empty_registry_brings_the_daemon_up_with_nothing_mounted() -> Result<()> {
    let sandbox = world();
    sandbox.write_registry("");
    let runtime_root = tempfile::tempdir()?;
    let runtime = start(None, runtime_root.path())
        .await
        .map_err(|err| eyre!("an empty registry refused the start: {err:#}"))?;

    let sock = runtime.control_sock.path.clone();
    let repl_handle = tokio::task::spawn_blocking(|| -> Result<()> { Ok(()) });
    let driver = tokio::spawn(async move {
        let (mut reader, mut w) = connect(&sock).await?;
        let status = call(&mut reader, &mut w, 1, "daemon.status", Value::Null).await?;
        assert_eq!(status["result"]["served"], json!([]), "{status}");
        assert_eq!(status["result"]["unmounted"], json!([]), "{status}");
        let list = call(&mut reader, &mut w, 2, "library.list", Value::Null).await?;
        assert_eq!(list["result"], json!([]), "{list}");
        let _ = call(&mut reader, &mut w, 99, "daemon.shutdown", Value::Null).await?;
        Ok::<(), eyre::Report>(())
    });
    join_with_deadline(runtime, repl_handle, driver).await
}

/// Every library failing is every library recorded with its reason, and
/// a daemon that answers: one root held by another process, one root
/// that is gone. Each reason closes with the mount, the retry a serving
/// daemon offers.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_start_whose_every_candidate_fails_still_reaches_ready() -> Result<()> {
    let sandbox = world();
    let alpha = sandbox.data_root("alpha-root");
    let gone = sandbox.path().join("roots").join("beta-gone");
    sandbox.write_registry_entries(
        Some("alpha"),
        &[("alpha", alpha.as_path()), ("beta", gone.as_path())],
    );
    let _held = RootLock::acquire(&alpha, std::process::id(), "test")?;
    let runtime_root = tempfile::tempdir()?;
    let runtime = start(None, runtime_root.path())
        .await
        .map_err(|err| eyre!("a start whose libraries all failed was refused: {err:#}"))?;

    let sock = runtime.control_sock.path.clone();
    let repl_handle = tokio::task::spawn_blocking(|| -> Result<()> { Ok(()) });
    let driver = tokio::spawn(async move {
        let (mut reader, mut w) = connect(&sock).await?;
        let status = call(&mut reader, &mut w, 1, "daemon.status", Value::Null).await?;
        let status = &status["result"];
        assert_eq!(status["served"], json!([]), "{status}");
        assert_eq!(names(&status["unmounted"])?, ["alpha", "beta"], "{status}");

        let alpha = unmounted_row(status, "alpha")?;
        let detail = alpha["reason"]["detail"].as_str().unwrap_or_default();
        assert!(
            detail.contains("role=test"),
            "the locked root's reason names its holder: {alpha}"
        );
        let beta = unmounted_row(status, "beta")?;
        let summary = beta["reason"]["summary"].as_str().unwrap_or_default();
        assert!(
            summary.contains("data root is not an existing directory"),
            "{beta}"
        );
        for (name, row) in [("alpha", alpha), ("beta", beta)] {
            let hint = row["reason"]["hint"].as_str().unwrap_or_default();
            assert!(
                hint.ends_with(&format!("Then run `bookrack libraries mount {name}`.")),
                "a serving daemon's retry is the mount: {row}"
            );
        }
        let _ = call(&mut reader, &mut w, 99, "daemon.shutdown", Value::Null).await?;
        Ok::<(), eyre::Report>(())
    });
    join_with_deadline(runtime, repl_handle, driver).await
}

/// `--library gamma` mounts gamma alone, its `mount_at_start` off
/// notwithstanding; every other entry is recorded as left out of this
/// start, with the mount as its hint, and mounts when asked.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn run_with_a_library_mounts_only_that_library() -> Result<()> {
    let sandbox = world();
    let alpha = sandbox.data_root("alpha-root");
    let beta = sandbox.data_root("beta-root");
    let gamma = sandbox.data_root("gamma-root");
    let registry = sandbox.write_registry_entries(
        Some("alpha"),
        &[
            ("alpha", alpha.as_path()),
            ("beta", beta.as_path()),
            ("gamma", gamma.as_path()),
        ],
    );
    turn_mount_at_start_off(&registry, "gamma");
    let runtime_root = tempfile::tempdir()?;
    let runtime = start(Some("gamma"), runtime_root.path()).await?;

    let sock = runtime.control_sock.path.clone();
    let repl_handle = tokio::task::spawn_blocking(|| -> Result<()> { Ok(()) });
    let driver = tokio::spawn(async move {
        let (mut reader, mut w) = connect(&sock).await?;
        let status = call(&mut reader, &mut w, 1, "daemon.status", Value::Null).await?;
        let status = &status["result"];
        assert_eq!(names(&status["served"])?, ["gamma"], "{status}");
        assert_eq!(names(&status["unmounted"])?, ["alpha", "beta"], "{status}");
        for name in ["alpha", "beta"] {
            let row = unmounted_row(status, name)?;
            assert_eq!(
                row["reason"]["summary"], "this start mounted only \"gamma\"",
                "{row}"
            );
            assert_eq!(
                row["reason"]["hint"],
                format!("Run `bookrack libraries mount {name}`."),
                "{row}"
            );
        }

        let resp = call(
            &mut reader,
            &mut w,
            2,
            "library.mount",
            json!({ "name": "alpha" }),
        )
        .await?;
        assert_eq!(resp["result"]["ok"], Value::Bool(true), "{resp}");
        let status = call(&mut reader, &mut w, 3, "daemon.status", Value::Null).await?;
        assert_eq!(
            names(&status["result"]["served"])?,
            ["alpha", "gamma"],
            "{status}"
        );
        let _ = call(&mut reader, &mut w, 99, "daemon.shutdown", Value::Null).await?;
        Ok::<(), eyre::Report>(())
    });
    join_with_deadline(runtime, repl_handle, driver).await
}

/// A start named with no library mounts the entries whose
/// `mount_at_start` is on and records the rest as switched off.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_entry_with_mount_at_start_off_is_not_mounted_at_start() -> Result<()> {
    let sandbox = world();
    let alpha = sandbox.data_root("alpha-root");
    let beta = sandbox.data_root("beta-root");
    let registry = sandbox.write_registry_entries(
        Some("alpha"),
        &[("alpha", alpha.as_path()), ("beta", beta.as_path())],
    );
    turn_mount_at_start_off(&registry, "beta");
    let runtime_root = tempfile::tempdir()?;
    let runtime = start(None, runtime_root.path()).await?;

    let sock = runtime.control_sock.path.clone();
    let repl_handle = tokio::task::spawn_blocking(|| -> Result<()> { Ok(()) });
    let driver = tokio::spawn(async move {
        let (mut reader, mut w) = connect(&sock).await?;
        let status = call(&mut reader, &mut w, 1, "daemon.status", Value::Null).await?;
        let status = &status["result"];
        assert_eq!(names(&status["served"])?, ["alpha"], "{status}");
        let beta = unmounted_row(status, "beta")?;
        assert_eq!(
            beta["reason"]["summary"], "mount_at_start is off for \"beta\"",
            "{beta}"
        );
        assert_eq!(
            beta["reason"]["hint"], "Run `bookrack libraries mount beta`.",
            "{beta}"
        );
        let _ = call(&mut reader, &mut w, 99, "daemon.shutdown", Value::Null).await?;
        Ok::<(), eyre::Report>(())
    });
    join_with_deadline(runtime, repl_handle, driver).await
}

/// The library the daemon was started with, and the last one it serves,
/// unmount like any other: a daemon serving none is a legal state, and
/// the library mounts again from there.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_last_library_can_be_unmounted() -> Result<()> {
    let sandbox = world();
    let alpha = sandbox.data_root("alpha-root");
    sandbox.write_registry_entries(Some("alpha"), &[("alpha", alpha.as_path())]);
    let runtime_root = tempfile::tempdir()?;
    let runtime = start(Some("alpha"), runtime_root.path()).await?;

    let sock = runtime.control_sock.path.clone();
    let repl_handle = tokio::task::spawn_blocking(|| -> Result<()> { Ok(()) });
    let driver = tokio::spawn(async move {
        let (mut reader, mut w) = connect(&sock).await?;
        let resp = call(
            &mut reader,
            &mut w,
            1,
            "library.unmount",
            json!({ "name": "alpha" }),
        )
        .await?;
        assert_eq!(
            resp["result"]["ok"],
            Value::Bool(true),
            "the only library, and the one the daemon was started with, unmounts: {resp}"
        );
        let status = call(&mut reader, &mut w, 2, "daemon.status", Value::Null).await?;
        assert_eq!(status["result"]["served"], json!([]), "{status}");
        assert_eq!(
            names(&status["result"]["unmounted"])?,
            ["alpha"],
            "{status}"
        );

        let resp = call(
            &mut reader,
            &mut w,
            3,
            "library.mount",
            json!({ "name": "alpha" }),
        )
        .await?;
        assert_eq!(resp["result"]["ok"], Value::Bool(true), "{resp}");
        let status = call(&mut reader, &mut w, 4, "daemon.status", Value::Null).await?;
        assert_eq!(names(&status["result"]["served"])?, ["alpha"], "{status}");
        let _ = call(&mut reader, &mut w, 99, "daemon.shutdown", Value::Null).await?;
        Ok::<(), eyre::Report>(())
    });
    join_with_deadline(runtime, repl_handle, driver).await
}
