// SPDX-License-Identifier: Apache-2.0

//! A library is selected by name only. The global `--data-dir` flag is
//! an unknown argument, and `BOOKRACK_DATA_DIR` is a retired variable:
//! the offline report lists it as retired and resolves no root from
//! it, and a daemon started with it set serves what the registry
//! names, not the root the variable points at.
//!
//! The embedder probe on the daemon's startup path is answered by
//! [`EmbedStub`], so no Ollama daemon is required.

#![cfg(unix)]

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use bookrack_test_support::{DaemonProcess, EmbedStub, Sandbox, bookrack_cmd};
use serde_json::Value;
use tokio::process::Command;

const RETIRED: &str = "BOOKRACK_DATA_DIR";

#[tokio::test]
async fn the_global_data_dir_flag_is_an_unknown_argument() {
    let sandbox = Sandbox::new();
    let root = sandbox.data_root("main");
    let root = root.display().to_string();

    for args in [
        vec!["--data-dir", root.as_str(), "status"],
        vec!["status", "--data-dir", root.as_str()],
    ] {
        let out = Command::from(bookrack_cmd!(&sandbox).build())
            .args(&args)
            .stdin(Stdio::null())
            .output()
            .await
            .expect("run bookrack");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            out.status.code(),
            Some(2),
            "`bookrack {}` was accepted: stderr={stderr}",
            args.join(" ")
        );
        assert!(
            stderr.contains("unexpected argument '--data-dir'"),
            "`bookrack {}` is not refused as an unknown flag: {stderr}",
            args.join(" ")
        );
    }
}

#[tokio::test]
async fn the_data_root_variable_is_reported_as_retired_and_selects_nothing() {
    let sandbox = Sandbox::new();
    let root = sandbox.data_root("main");
    sandbox.write_registry_entries(None, &[]);

    let out = Command::from(
        bookrack_cmd!(&sandbox)
            .extra_env(RETIRED, root.display().to_string())
            .build(),
    )
    .args(["config", "effective", "--json"])
    .stdin(Stdio::null())
    .output()
    .await
    .expect("run bookrack config effective");
    let report: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "config effective --json did not print a report ({e}): stderr={}",
            String::from_utf8_lossy(&out.stderr)
        )
    });

    let data_dir = report["rows"]
        .as_array()
        .and_then(|rows| rows.iter().find(|row| row["key"] == "data_dir"))
        .unwrap_or_else(|| panic!("no data_dir row: {report}"));
    assert_eq!(
        data_dir["value"],
        Value::Null,
        "the variable still selects a root: {data_dir}"
    );
    let retired = report["retired_variables"]
        .as_array()
        .and_then(|vars| vars.iter().find(|var| var["key"] == RETIRED))
        .unwrap_or_else(|| panic!("{RETIRED} is not listed as retired: {report}"));
    assert_eq!(retired["source"], "environment", "{retired}");
    assert!(
        retired["help"]
            .as_str()
            .is_some_and(|help| help.contains("--library")),
        "the retirement does not say how a library is selected now: {retired}"
    );
    assert_eq!(out.status.code(), Some(0), "{report}");
}

/// Every JSON event in the files under `logs`, in file-name order.
fn log_events(logs: &Path) -> Vec<Value> {
    let mut files: Vec<_> = std::fs::read_dir(logs)
        .unwrap_or_else(|e| panic!("read the daemon log directory {}: {e}", logs.display()))
        .map(|entry| entry.expect("read a log directory entry").path())
        .filter(|path| path.is_file())
        .collect();
    files.sort();
    files
        .iter()
        .flat_map(|path| {
            std::fs::read_to_string(path)
                .unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
                .lines()
                .map(|line| {
                    serde_json::from_str::<Value>(line)
                        .unwrap_or_else(|e| panic!("a log line is not JSON ({e}): {line}"))
                })
                .collect::<Vec<_>>()
        })
        .collect()
}

#[tokio::test]
async fn a_daemon_started_with_the_data_root_variable_does_not_serve_that_root() {
    let sandbox = Sandbox::new();
    let alpha = sandbox.data_root("alpha-root");
    let stray = sandbox.data_root("stray-root");
    let registry = sandbox.write_registry_entries(Some("alpha"), &[("alpha", alpha.as_path())]);
    let registry_before = std::fs::read_to_string(&registry).expect("read the registry");
    let lock_path = sandbox.tty_lock_path();

    let mut daemon_cmd = Command::from(
        bookrack_cmd!(&sandbox)
            .ollama_url(EmbedStub::shared().url())
            .extra_env(RETIRED, stray.display().to_string())
            .build(),
    );
    daemon_cmd.arg("run");
    let daemon = DaemonProcess::spawn(daemon_cmd)
        .expect("spawn bookrack run")
        .wait_ready(&lock_path, Duration::from_secs(20))
        .await
        .expect("bookrack run did not become ready");

    let status = Command::from(bookrack_cmd!(&sandbox).build())
        .args(["rpc", "call", "daemon.status"])
        .output()
        .await
        .expect("run bookrack rpc call daemon.status");
    let status: Value = serde_json::from_slice(&status.stdout)
        .unwrap_or_else(|e| panic!("daemon.status is not JSON ({e}): {status:?}"));

    let quit = Command::from(bookrack_cmd!(&sandbox).build())
        .arg("quit")
        .output()
        .await
        .expect("run bookrack quit");
    assert!(
        quit.status.success(),
        "bookrack quit failed: {}",
        String::from_utf8_lossy(&quit.stderr)
    );
    daemon
        .exit_within(Duration::from_secs(5))
        .await
        .expect("the daemon exits after `bookrack quit`");

    let served: Vec<&str> = status["served"]
        .as_array()
        .unwrap_or_else(|| panic!("daemon.status carries no served list: {status}"))
        .iter()
        .filter_map(|row| row["name"].as_str())
        .collect();
    assert_eq!(
        served,
        ["alpha"],
        "the daemon serves something other than the registry's library: {status}"
    );
    assert_eq!(
        std::fs::read_to_string(&registry).expect("read the registry"),
        registry_before,
        "the root the variable points at was written into the registry"
    );
    let events = log_events(&sandbox.daemon_state_dir().join("logs"));
    assert!(
        events.iter().any(|event| {
            event["fields"]["message"] == "a retired environment variable is set and ignored"
                && event["fields"]["variable"] == RETIRED
        }),
        "the daemon log does not report {RETIRED} as retired: {events:?}"
    );
}
