// SPDX-License-Identifier: Apache-2.0

//! A library-level call names its library, on every transport and
//! whatever the daemon mounts.
//!
//! A routed method whose params carry no library key, `null`, or an
//! empty string is refused with `-32602` before any handler runs: the
//! summary states that the call names no library, the detail names the
//! method and the key it reads, and the hint lists the mounted
//! libraries — or, with none mounted, says how to mount one. One
//! library mounted is no exception. A key that is present but not a
//! string is a malformed request, the same code. The ops table's
//! methods and the host's own routed methods are refused alike.
//!
//! `doctor.gather` is the one method whose library is optional: named,
//! it reports that library; unnamed, it reports the process, however
//! many libraries are mounted. `daemon.methods` lists its selection as
//! `optional`.

#![cfg(unix)]

use bookrack_runtime::{DaemonRuntime, RuntimeOpts};
use bookrack_test_support::{ProcessEnv, process_env};
use eyre::{Result, eyre};
use serde_json::{Value, json};

use crate::common::{Reader, Writer, connect, join_with_deadline, recv, send};

const INVALID_PARAMS: i64 = -32602;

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

/// The refusal a call naming no library earns: the parameter code, the
/// fact as the summary, the method and its key in the detail, and
/// `hint_has` in the hint.
fn assert_names_no_library(method: &str, key: &str, resp: &Value, hint_has: &[&str]) {
    assert_eq!(
        resp["error"]["code"].as_i64(),
        Some(INVALID_PARAMS),
        "{method} naming no library must be refused as bad params: {resp}"
    );
    assert_eq!(
        resp["error"]["message"], "this call names no library",
        "{method}: {resp}"
    );
    let detail = resp["error"]["data"]["detail"].as_str().unwrap_or_default();
    assert!(
        detail.contains(&format!("`{method}`")) && detail.contains(&format!("`{key}`")),
        "{method}: the detail names the method and the key it reads: {resp}"
    );
    let hint = resp["error"]["data"]["hint"].as_str().unwrap_or_default();
    for needle in hint_has {
        assert!(
            hint.contains(needle),
            "{method}: hint lacks {needle:?}: {resp}"
        );
    }
}

/// One library mounted, and still every library-level call has to name
/// it: an ops method, the host's own routed methods, and `library.info`
/// under its `name` key. An empty name is no name; a name that is not
/// a string is a malformed request.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_call_naming_no_library_is_refused_with_the_mounted_names() -> Result<()> {
    let sandbox = process_env(ProcessEnv::daemon());
    let alpha = sandbox.data_root("alpha-root");
    sandbox.write_registry_entries(Some("alpha"), &[("alpha", alpha.as_path())]);
    let runtime_root = tempfile::tempdir()?;

    let mut opts = RuntimeOpts::headless(None);
    opts.runtime_dir = Some(runtime_root.path().to_path_buf());
    let runtime = DaemonRuntime::start(opts).await?;
    let sock = runtime.control_sock.path.clone();
    let repl_handle = tokio::task::spawn_blocking(|| -> Result<()> { Ok(()) });

    let driver = tokio::spawn(async move {
        let (mut reader, mut w) = connect(&sock).await?;

        let cases = [
            ("library.stats", "library", Value::Null),
            ("library.stats", "library", json!({ "library": null })),
            ("library.stats", "library", json!({ "library": "" })),
            ("library.info", "name", json!({})),
            ("verify.run", "library", json!({})),
            ("diagnose.run", "library", json!({})),
        ];
        for (id, (method, key, params)) in (1_u64..).zip(cases) {
            let resp = call(&mut reader, &mut w, id, method, params).await?;
            assert_names_no_library(method, key, &resp, &["alpha"]);
        }

        let resp = call(
            &mut reader,
            &mut w,
            20,
            "library.stats",
            json!({ "library": 7 }),
        )
        .await?;
        assert_eq!(
            resp["error"]["code"].as_i64(),
            Some(INVALID_PARAMS),
            "a library key that is not a string is malformed: {resp}"
        );
        assert_ne!(
            resp["error"]["message"], "this call names no library",
            "a key that is present names something, however malformed: {resp}"
        );

        let resp = call(
            &mut reader,
            &mut w,
            21,
            "library.stats",
            json!({ "library": "alpha" }),
        )
        .await?;
        assert!(
            resp.get("result").is_some(),
            "a named call resolves: {resp}"
        );

        let _ = call(&mut reader, &mut w, 99, "daemon.shutdown", Value::Null).await?;
        Ok::<(), eyre::Report>(())
    });

    join_with_deadline(runtime, repl_handle, driver).await
}

/// With nothing mounted there is no name to offer: the hint says how
/// to mount one instead.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn with_nothing_mounted_the_refusal_points_at_the_mount() -> Result<()> {
    let sandbox = process_env(ProcessEnv::daemon());
    let alpha = sandbox.data_root("alpha-root");
    sandbox.write_registry_entries(Some("alpha"), &[("alpha", alpha.as_path())]);
    let runtime_root = tempfile::tempdir()?;

    let mut opts = RuntimeOpts::headless(None);
    opts.runtime_dir = Some(runtime_root.path().to_path_buf());
    let runtime = DaemonRuntime::start(opts).await?;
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
        assert!(resp.get("result").is_some(), "alpha unmounts: {resp}");

        for (id, method) in [(2_u64, "library.stats"), (3, "verify.run")] {
            let resp = call(&mut reader, &mut w, id, method, json!({})).await?;
            assert_names_no_library(method, "library", &resp, &["libraries mount"]);
        }

        let _ = call(&mut reader, &mut w, 99, "daemon.shutdown", Value::Null).await?;
        Ok::<(), eyre::Report>(())
    });

    join_with_deadline(runtime, repl_handle, driver).await
}

/// `doctor.gather` with no library named reports the process rather
/// than refusing, though two libraries are mounted; `daemon.methods`
/// files it as the one optional selection.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn doctor_naming_no_library_reports_the_process() -> Result<()> {
    let sandbox = process_env(ProcessEnv::daemon());
    let alpha = sandbox.data_root("alpha-root");
    let beta = sandbox.data_root("beta-root");
    sandbox.write_registry_entries(
        None,
        &[("alpha", alpha.as_path()), ("beta", beta.as_path())],
    );
    let runtime_root = tempfile::tempdir()?;

    let mut opts = RuntimeOpts::headless(None);
    opts.runtime_dir = Some(runtime_root.path().to_path_buf());
    let runtime = DaemonRuntime::start(opts).await?;
    let sock = runtime.control_sock.path.clone();
    let repl_handle = tokio::task::spawn_blocking(|| -> Result<()> { Ok(()) });

    let driver = tokio::spawn(async move {
        let (mut reader, mut w) = connect(&sock).await?;

        let resp = call(&mut reader, &mut w, 1, "doctor.gather", json!({})).await?;
        let rows = resp["result"]["rows"]
            .as_array()
            .ok_or_else(|| eyre!("doctor.gather naming no library must report: {resp}"))?;
        let labels: Vec<&str> = rows.iter().filter_map(|r| r["label"].as_str()).collect();
        for library_row in ["data root", "catalog.db", "embed model"] {
            assert!(
                !labels.contains(&library_row),
                "an unnamed report carries no `{library_row}` row: {labels:?}"
            );
        }
        assert!(labels.contains(&"registry"), "{labels:?}");
        let reporter = rows
            .iter()
            .find(|r| r["label"] == "report by")
            .and_then(|r| r["value"].as_str())
            .ok_or_else(|| eyre!("no report-by row: {resp}"))?;
        assert!(
            !reporter.contains("library"),
            "a report naming no library says nothing of a library it serves: {reporter:?}"
        );

        let resp = call(&mut reader, &mut w, 2, "daemon.methods", Value::Null).await?;
        let methods = resp["result"]["methods"]
            .as_array()
            .ok_or_else(|| eyre!("daemon.methods lists no methods: {resp}"))?;
        let selection_of = |name: &str| {
            methods
                .iter()
                .find(|row| row["name"] == name)
                .map(|row| row["selection"].clone())
        };
        assert_eq!(
            selection_of("doctor.gather"),
            Some(json!("optional")),
            "{resp}"
        );
        assert_eq!(selection_of("verify.run"), Some(json!("routed")), "{resp}");
        let optional: Vec<&str> = methods
            .iter()
            .filter(|row| row["selection"] == "optional")
            .filter_map(|row| row["name"].as_str())
            .collect();
        assert_eq!(optional, ["doctor.gather"], "{resp}");

        let _ = call(&mut reader, &mut w, 99, "daemon.shutdown", Value::Null).await?;
        Ok::<(), eyre::Report>(())
    });

    join_with_deadline(runtime, repl_handle, driver).await
}
