// SPDX-License-Identifier: Apache-2.0

//! `bookrack run` with nothing to mount, and the two starts it refuses.
//!
//! A first run with no registry and no terminal to offer the wizard on
//! comes up serving nothing and says how to add a library. What it
//! refuses, at exit 2 in three parts, is a start it cannot honour: one
//! named with a library the registry does not carry, and one whose
//! registry cannot be read.
//!
//! The embedder probe on the daemon's startup path is answered by
//! [`EmbedStub`], so no Ollama daemon is required.

#![cfg(unix)]

use std::time::Duration;

use bookrack_test_support::{DaemonProcess, EmbedStub, Sandbox, bookrack_cmd};
use tokio::process::Command;

/// The line a start serving no library prints after the ready line.
const EMPTY_START: &str = "no library is mounted; register one with bookrack libraries register \
                           <path> or create one with bookrack init";

/// Run `bookrack <args>` to completion; a start that comes up instead of
/// refusing is a failure, not a hang.
async fn run_to_exit(sandbox: &Sandbox, args: &[&str]) -> (Option<i32>, String) {
    let mut cmd = Command::from(
        bookrack_cmd!(sandbox)
            .ollama_url(EmbedStub::shared().url())
            .build(),
    );
    cmd.args(args).kill_on_drop(true);
    let output = tokio::time::timeout(Duration::from_secs(30), cmd.output())
        .await
        .unwrap_or_else(|_| panic!("`bookrack {}` did not exit: it started", args.join(" ")))
        .expect("run bookrack");
    (
        output.status.code(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

#[tokio::test]
async fn no_registry_without_a_terminal_starts_empty_and_points_at_init() {
    let sandbox = Sandbox::new();
    std::fs::remove_file(sandbox.registry_path()).expect("remove the sandbox registry");
    let lock_path = sandbox.tty_lock_path();

    let mut daemon_cmd = Command::from(
        bookrack_cmd!(&sandbox)
            .ollama_url(EmbedStub::shared().url())
            .build(),
    );
    daemon_cmd.arg("run");
    let daemon = DaemonProcess::spawn(daemon_cmd)
        .expect("spawn bookrack run")
        .wait_ready(&lock_path, Duration::from_secs(20))
        .await
        .expect("a first run with no terminal did not come up");

    let status = Command::from(bookrack_cmd!(&sandbox).build())
        .args(["rpc", "call", "daemon.status"])
        .output()
        .await
        .expect("run bookrack rpc call daemon.status");
    let status: serde_json::Value = serde_json::from_slice(&status.stdout)
        .unwrap_or_else(|e| panic!("daemon.status is not JSON ({e}): {status:?}"));
    assert_eq!(status["served"], serde_json::json!([]), "{status}");

    let output = Command::from(bookrack_cmd!(&sandbox).build())
        .arg("quit")
        .output()
        .await
        .expect("run bookrack quit");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let exit = daemon
        .exit_within(Duration::from_secs(5))
        .await
        .expect("daemon exits after quit");
    let lines: Vec<&str> = exit.stdout.lines().collect();
    assert!(
        lines
            .first()
            .is_some_and(|line| line.starts_with("bookrack daemon running: pid=")),
        "the ready line comes first: {}",
        exit.stdout
    );
    assert_eq!(
        lines.get(1).copied(),
        Some(EMPTY_START),
        "the line after the ready line says how to add a library: {}",
        exit.stdout
    );
    assert!(
        !sandbox.registry_path().exists(),
        "a start writes no registry"
    );
}

#[tokio::test]
async fn run_with_an_unregistered_library_refuses_to_start() {
    let sandbox = Sandbox::new();
    sandbox.name_data_dir("alpha");

    let (code, stderr) = run_to_exit(&sandbox, &["--library", "ghost", "run"]).await;
    assert_eq!(code, Some(2), "{stderr}");
    assert!(
        stderr.contains("cannot start: no library named \"ghost\" in the registry"),
        "{stderr}"
    );
    assert!(
        stderr.contains("alpha"),
        "the detail lists the registered names: {stderr}"
    );
    assert!(
        stderr.contains("bookrack libraries register"),
        "the hint says how to register it: {stderr}"
    );
}

#[tokio::test]
async fn an_unreadable_registry_refuses_to_start() {
    let sandbox = Sandbox::new();
    sandbox.write_registry("[libraries\nthis is not TOML\n");

    let (code, stderr) = run_to_exit(&sandbox, &["run"]).await;
    assert_eq!(code, Some(2), "{stderr}");
    assert!(
        stderr.contains("cannot start: the library registry cannot be read"),
        "{stderr}"
    );
    assert!(
        stderr.contains(&sandbox.registry_path().display().to_string()),
        "the detail names the file: {stderr}"
    );
    assert!(
        stderr.contains("BOOKRACK_REGISTRY"),
        "the hint names the variable that points elsewhere: {stderr}"
    );
}
