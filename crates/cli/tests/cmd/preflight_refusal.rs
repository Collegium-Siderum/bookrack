// SPDX-License-Identifier: Apache-2.0

//! `bookrack run` against a dependency it cannot use.
//!
//! The embed backend is the failure the whole error-message series
//! started from. It used to surface as a four-line `color-eyre` chain
//! ending in an escaped HTTP body, after the daemon had already paid
//! for a reranker start and begun warming libraries. The contract now:
//! the library that needs the backend is skipped before any of that,
//! its reason one sentence with one command, and the daemon comes up —
//! serving the rest, or none. A library no repair in place brings back
//! is skipped the same way, its reason naming the removal. A start the
//! daemon cannot honour at all is refused at exit 2 in three parts,
//! structured under `--json`.
//!
//! The MCP endpoint is a refusal of its own, and adds one clause the
//! backend case cannot express: a refusal must not be preceded by a
//! success line. An endpoint that reports itself served, then fails
//! inside its own task, leaves every health surface quoting an address
//! another process answers on.

#![cfg(unix)]

use std::io::{Read, Write};
use std::net::TcpListener;
use std::time::Duration;

use bookrack_test_support::{DaemonProcess, EmbedStub, Sandbox, bookrack_cmd};
use serde_json::Value;
use tokio::process::Command;

/// A loopback stand-in for Ollama that is up and answering but holds
/// no models — the state an operator lands in after a fresh install,
/// and the one that used to fail deep inside library warm-up.
fn spawn_empty_ollama() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind stub");
    let url = format!("http://{}", listener.local_addr().expect("stub addr"));
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut socket) = stream else { continue };
            let mut scratch = [0u8; 8192];
            let _ = socket.read(&mut scratch);
            let body = r#"{"models":[]}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\n\
                 Content-Type: application/json\r\n\
                 Content-Length: {}\r\n\
                 Connection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = socket.write_all(response.as_bytes());
            let _ = socket.flush();
        }
    });
    url
}

/// `bookrack run` pointed at an address this test holds. The Ollama
/// stand-in is the empty one, so a refusal that quoted a pull command
/// would mean the endpoint was not checked first.
async fn run_against_a_held_mcp_address(extra: &[&str]) -> (Option<i32>, String, String) {
    let occupant = TcpListener::bind("127.0.0.1:0").expect("hold an address");
    let addr = occupant.local_addr().expect("addr").to_string();
    run_with_mcp_address(&addr, extra).await
}

/// `bookrack run --mcp-addr <addr>` against the empty Ollama stand-in,
/// expected to refuse. A start that comes up instead is killed after
/// 30 seconds and fails the test, rather than leaving it waiting on a
/// daemon that never exits.
async fn run_with_mcp_address(addr: &str, extra: &[&str]) -> (Option<i32>, String, String) {
    let sandbox = Sandbox::new();
    sandbox.name_data_dir("main");

    let mut args: Vec<&str> = extra.to_vec();
    args.extend_from_slice(&["run", "--mcp-addr", addr]);
    let mut cmd = Command::from(
        bookrack_cmd!(&sandbox)
            .library("main")
            .ollama_url(spawn_empty_ollama())
            .build(),
    );
    cmd.args(&args).kill_on_drop(true);
    let output = tokio::time::timeout(Duration::from_secs(30), cmd.output())
        .await
        .unwrap_or_else(|_| panic!("`bookrack run --mcp-addr {addr}` was still running after 30s"))
        .expect("run bookrack run");

    (
        output.status.code(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

/// Start `bookrack run` against the Ollama at `ollama`, wait for it to
/// come up, read `daemon.status`, and stop it with `quit`. Returns the
/// status result and the daemon's stdout.
async fn status_of_a_start(sandbox: &Sandbox, ollama: String) -> (Value, String) {
    let mut daemon_cmd = Command::from(bookrack_cmd!(sandbox).ollama_url(ollama).build());
    daemon_cmd.arg("run");
    let daemon = DaemonProcess::spawn(daemon_cmd)
        .expect("spawn bookrack run")
        .wait_ready(&sandbox.tty_lock_path(), Duration::from_secs(20))
        .await
        .expect("a start whose libraries fail still comes up");
    let output = Command::from(bookrack_cmd!(sandbox).build())
        .args(["rpc", "call", "daemon.status"])
        .output()
        .await
        .expect("run bookrack rpc call daemon.status");
    let status: Value = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|e| panic!("daemon.status is not JSON ({e}): {output:?}"));
    let quit = Command::from(bookrack_cmd!(sandbox).build())
        .arg("quit")
        .output()
        .await
        .expect("run bookrack quit");
    assert!(
        quit.status.success(),
        "{}",
        String::from_utf8_lossy(&quit.stderr)
    );
    let exit = daemon
        .exit_within(Duration::from_secs(5))
        .await
        .expect("daemon exits after quit");
    (status, exit.stdout)
}

/// The reason `status` records for `name`, which it must not serve.
fn skip_reason<'a>(status: &'a Value, name: &str) -> &'a Value {
    let served = status["served"].as_array().cloned().unwrap_or_default();
    assert!(
        served.iter().all(|row| row["name"] != name),
        "{name} is served: {status}"
    );
    status["unmounted"]
        .as_array()
        .and_then(|rows| rows.iter().find(|row| row["name"] == name))
        .map(|row| &row["reason"])
        .unwrap_or_else(|| panic!("{name} is not among the unmounted: {status}"))
}

fn text(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_string()
}

#[tokio::test]
async fn an_unusable_embed_backend_skips_its_library_before_bring_up() {
    let sandbox = Sandbox::new();
    sandbox.name_data_dir("main");

    let (status, stdout) = status_of_a_start(&sandbox, spawn_empty_ollama()).await;
    assert_eq!(status["served"], serde_json::json!([]), "{status}");
    let reason = skip_reason(&status, "main");
    let summary = text(&reason["summary"]);
    let hint = text(&reason["hint"]);
    assert_eq!(
        summary,
        "cannot mount: the model \"qwen3-embedding:0.6b\" is not available on the Ollama daemon",
        "the summary must say what failed, in words, and no start failed: {reason}"
    );
    assert!(
        hint.contains("ollama pull"),
        "the hint must name the repair: {reason}"
    );
    assert!(
        hint.ends_with("Then run `bookrack libraries mount main`."),
        "a serving daemon's retry is the mount: {reason}"
    );

    // The skip happens before step 6 opens a library, and before 5b
    // may spawn and wait on a llama-server. Both markers would appear
    // in the reason if the sequence had got that far.
    for field in ["summary", "detail", "hint"] {
        let part = text(&reason[field]);
        for marker in [
            "bring up library",
            "bring up the reranker",
            "embed error",
            "\\\"",
        ] {
            assert!(
                !part.contains(marker),
                "the reason must precede warm-up and carry no module name or escaped payload: {reason}"
            );
        }
    }
    assert!(
        stdout
            .lines()
            .any(|line| line.starts_with("not mounted: main")),
        "the skip follows the ready line: {stdout}"
    );
}

#[tokio::test]
async fn an_occupied_mcp_address_exits_two_and_prints_no_success_line() {
    let (code, stdout, stderr) = run_against_a_held_mcp_address(&[]).await;

    assert_eq!(
        code,
        Some(2),
        "an address held by someone else is operator input: {stderr}"
    );
    assert!(
        stderr.contains("cannot serve MCP on"),
        "the summary must say what failed, in words: {stderr}"
    );
    assert!(
        stderr.contains("BOOKRACK_MCP_ADDR") || stderr.contains("--mcp-addr"),
        "the hint must name a way out: {stderr}"
    );

    // The clause the embed case cannot express: nothing may announce
    // the daemon before the endpoint is in hand. A success line here
    // is what sent operators to a `curl` that answered as someone
    // else's service.
    assert!(
        !stdout.contains("bookrack daemon running"),
        "a refused bring-up must announce nothing: {stdout}"
    );

    // The endpoint is taken before the backend is probed, so the
    // cheaper check is what the operator hears about first.
    assert!(
        !stderr.contains("ollama pull"),
        "the endpoint must be checked before the embed backend: {stderr}"
    );
}

/// Only loopback is served. An address other machines could reach is
/// refused like an occupied one: exit 2, three parts, no success line.
#[tokio::test]
async fn a_non_loopback_mcp_address_exits_two_and_prints_no_success_line() {
    let (code, stdout, stderr) = run_with_mcp_address("0.0.0.0:0", &[]).await;

    assert_eq!(
        code,
        Some(2),
        "a non-loopback address is operator input: {stderr}"
    );
    assert!(
        stderr.contains("cannot serve MCP on \"0.0.0.0:0\": the address is not a loopback address"),
        "the summary must say what failed, in words: {stderr}"
    );
    assert!(
        stderr.contains("BOOKRACK_MCP_ADDR") && stderr.contains("127.0.0.1"),
        "the hint must name a loopback way out: {stderr}"
    );
    assert!(
        !stdout.contains("bookrack daemon running"),
        "a refused bring-up must announce nothing: {stdout}"
    );
}

/// A refusal goes through the same typed path as every other classified
/// failure, so `--json` gets the structured object rather than the
/// prose that a flattened `LocalUserError` would have given.
#[tokio::test]
async fn the_refusal_is_structured_under_json() {
    let sandbox = Sandbox::new();
    sandbox.name_data_dir("main");

    let mut cmd = Command::from(
        bookrack_cmd!(&sandbox)
            .ollama_url(EmbedStub::shared().url())
            .build(),
    );
    cmd.args(["--json", "--library", "ghost", "run"])
        .kill_on_drop(true);
    let output = tokio::time::timeout(Duration::from_secs(30), cmd.output())
        .await
        .expect("a refused start exits")
        .expect("run bookrack run");
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();

    assert_eq!(output.status.code(), Some(2), "{stderr}");
    let parsed: Value = serde_json::from_str(stderr.trim())
        .unwrap_or_else(|e| panic!("stderr is not JSON ({e}): {stderr}"));
    assert!(
        parsed
            .get("hint")
            .and_then(|v| v.as_str())
            .is_some_and(|h| h.contains("bookrack libraries register")),
        "{parsed}"
    );
    assert_eq!(
        parsed.get("retryable"),
        Some(&Value::Bool(false)),
        "a library the registry does not carry will not appear on a retry: {parsed}"
    );
}

/// Every registered library fails to come up: the daemon comes up
/// serving none and names each library with its reason, so the operator
/// does not fix one to find the next.
#[tokio::test]
async fn no_servable_library_still_comes_up_naming_each() {
    let sandbox = Sandbox::new();
    let alpha = sandbox.data_root("alpha-root");
    let beta = sandbox.path().join("roots").join("beta-missing");
    sandbox.write_registry_entries(&[("alpha", alpha.as_path()), ("beta", beta.as_path())]);
    // `alpha` resolves and is then skipped because this process holds
    // its root; `beta` has no root at all.
    let _held = bookrack_session::RootLock::acquire(&alpha, std::process::id(), "test")
        .expect("hold the alpha root");

    let (status, stdout) = status_of_a_start(&sandbox, EmbedStub::shared().url().to_string()).await;
    assert_eq!(status["served"], serde_json::json!([]), "{status}");
    assert!(
        text(&skip_reason(&status, "alpha")["hint"]).contains("Another process holds the root"),
        "alpha's reason carries its hint: {status}"
    );
    assert!(
        text(&skip_reason(&status, "beta")["hint"]).contains("Reconnect the volume"),
        "beta's reason carries its hint: {status}"
    );
    let named = stdout
        .lines()
        .find(|line| line.starts_with("not mounted: "))
        .unwrap_or_else(|| panic!("no not-mounted line follows the ready line: {stdout}"));
    for name in ["alpha (", "beta ("] {
        assert!(named.contains(name), "each library is named: {stdout}");
    }
}

/// Give `root` a catalog one revision behind the one that retires the
/// OCR intake labels, holding one row that carries two of them.
fn retire_catalog(root: &std::path::Path) {
    let db = root.join("catalog.db");
    bookrack_catalog::fixtures::create_at_version(&db, 17);
    bookrack_dbkit::open_production(&db)
        .expect("open catalog")
        .execute_batch(
            "INSERT INTO intake (source_sha256, intake_at, status, format, adapter) \
             VALUES ('sha-a', '2026-01-01T00:00:00Z', 'embedded', 'ocr-markdown', 'ocr-pages');",
        )
        .expect("seed a row of the removed intake path");
}

/// The only registered library holds rows of the removed OCR intake
/// path: the daemon comes up serving none, and the reason counts the
/// labels and names the removal of that library, with no retry after
/// it and no cause chain.
#[tokio::test]
async fn a_lone_library_holding_retired_labels_is_skipped_naming_its_removal() {
    let sandbox = Sandbox::new();
    let beta = sandbox.data_root("beta-root");
    sandbox.write_registry_entries(&[("beta", beta.as_path())]);
    retire_catalog(&beta);

    let (status, _) = status_of_a_start(&sandbox, EmbedStub::shared().url().to_string()).await;
    let reason = skip_reason(&status, "beta");
    assert!(
        text(&reason["summary"]).contains("holds rows from the removed OCR intake path"),
        "the summary states the fact: {reason}"
    );
    assert!(
        text(&reason["detail"]).contains("format = ocr-markdown (1)"),
        "the detail counts each label: {reason}"
    );
    let hint = text(&reason["hint"]);
    assert!(
        hint.contains("`bookrack libraries remove beta --purge`"),
        "the hint names the removal of the library: {reason}"
    );
    let whole = reason.to_string();
    for trace in ["Location:", "Backtrace", "bring up library"] {
        assert!(
            !whole.contains(trace),
            "no cause chain reaches the operator: {reason}"
        );
    }
    for retry in ["libraries mount", "start the daemon again"] {
        assert!(
            !hint.contains(retry),
            "no retry follows a catalog with no in-place repair: {reason}"
        );
    }
}
