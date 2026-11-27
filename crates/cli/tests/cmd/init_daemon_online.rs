// SPDX-License-Identifier: Apache-2.0

//! `bookrack init` with a daemon running: the library is created through
//! the daemon, which serves it before the wizard closes, and the closing
//! screen starts from the next step rather than from a daemon start.
//!
//! The run passes `--non-interactive --no-smoke`; the embed-backend
//! probe of the wizard and the daemon's mount are answered by
//! [`EmbedStub`], so no Ollama daemon is required.

#![cfg(unix)]

use std::time::Duration;

use bookrack_test_support::{DaemonProcess, EmbedStub, Sandbox, bookrack_cmd};
use tokio::process::Command;

/// The names `daemon.status` lists as served.
async fn served(sandbox: &Sandbox) -> Vec<String> {
    let output = Command::from(bookrack_cmd!(sandbox).build())
        .args(["rpc", "call", "daemon.status"])
        .output()
        .await
        .expect("run bookrack rpc call daemon.status");
    let status: serde_json::Value = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|e| panic!("daemon.status is not JSON ({e}): {output:?}"));
    status["served"]
        .as_array()
        .map(|rows| {
            rows.iter()
                .filter_map(|row| row["name"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

#[tokio::test]
async fn init_with_a_daemon_running_creates_the_library_through_it_and_it_is_served() {
    let sandbox = Sandbox::new();
    sandbox.write_registry("");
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
        .expect("a start with an empty registry did not come up");

    let root = sandbox.path().join("roots").join("live-root");
    let output = Command::from(
        bookrack_cmd!(&sandbox)
            .ollama_url(EmbedStub::shared().url())
            .build(),
    )
    .arg("init")
    .args([
        "--non-interactive",
        "--no-smoke",
        "--name",
        "live",
        "--data-dir",
    ])
    .arg(&root)
    .output()
    .await
    .expect("run bookrack init");
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout: {stdout}\nstderr: {stderr}"
    );

    let served_now = served(&sandbox).await;
    let quit = Command::from(bookrack_cmd!(&sandbox).build())
        .arg("quit")
        .output()
        .await
        .expect("run bookrack quit");
    daemon
        .exit_within(Duration::from_secs(5))
        .await
        .expect("daemon exits after quit");
    assert!(
        quit.status.success(),
        "{}",
        String::from_utf8_lossy(&quit.stderr)
    );

    assert_eq!(
        served_now,
        ["live"],
        "the running daemon serves the library init created"
    );
    assert!(
        stdout.contains("The running daemon serves it now."),
        "the closing screen says it is served: {stdout}"
    );
    assert!(
        !stdout.contains("bookrack run"),
        "a daemon is running, so the first step is not to start one: {stdout}"
    );
    assert!(
        stdout.contains("bookrack ingest --library live /path/to/book.epub"),
        "the next step names the library: {stdout}"
    );
    let entry = bookrack_config::find_library(&sandbox.registry_path(), "live")
        .expect("read the registry")
        .expect("init registers live");
    assert_eq!(entry.data_dir, root);
    let manifest = bookrack_config::load_manifest(&root)
        .expect("read the manifest")
        .expect("init writes a manifest");
    assert_eq!(entry.uuid.as_deref(), Some(manifest.uuid.as_str()));
}
