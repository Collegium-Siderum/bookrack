// SPDX-License-Identifier: Apache-2.0

//! The registry names no default library.
//!
//! A registry an older build wrote may still carry `default = "<name>"`.
//! It selects nothing: a command that acts on one library and names
//! none is refused whatever the key says, and every reader of the
//! registry reports the key as ignored. The writers keep the key as
//! they found it, for an older build sharing the file, and claim none
//! of their own. `libraries default` refuses, and a daemon answers
//! `library.set_default` as a method it does not have.
//!
//! The embedder probe on the daemon's startup path is answered by
//! [`EmbedStub`], so no Ollama daemon is required.

#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::Duration;

use bookrack_test_support::{DaemonProcess, EmbedStub, Sandbox, bookrack_cmd, register_root};
use serde_json::Value;
use tokio::process::Command;

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

async fn bookrack(sandbox: &Sandbox, args: &[&str]) -> Output {
    Command::from(bookrack_cmd!(sandbox).build())
        .args(args)
        .output()
        .await
        .expect("run bookrack")
}

/// Register each of `names` at a root of its own, then put a retired
/// `default = "<first>"` above the entries, as an older build left it.
fn world_with_default(names: &[&str]) -> (Sandbox, PathBuf) {
    let sandbox = Sandbox::new();
    let registry = sandbox.registry_path();
    for name in names {
        register_root(&registry, name, &sandbox.data_root(name));
    }
    let entries = std::fs::read_to_string(&registry).expect("read the registry");
    std::fs::write(
        &registry,
        format!("default = \"{}\"\n\n{entries}", names[0]),
    )
    .expect("write the default key");
    (sandbox, registry)
}

/// The local refusal: exit 2, the fact as the summary, the flag in the
/// hint.
fn assert_names_no_library(args: &[&str], out: &Output) {
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{args:?}: {stderr}");
    assert!(
        stderr.contains("names no library"),
        "{args:?} must say it names no library: {stderr}"
    );
    let hint = stderr
        .lines()
        .find(|line| line.trim_start().starts_with("hint:"))
        .unwrap_or_else(|| panic!("{args:?}: no hint line in: {stderr}"));
    assert!(
        hint.contains("--library"),
        "{args:?}: the hint names --library: {stderr}"
    );
}

/// The notices an object carries under `key`, by the key each is about.
fn notice_keys(report: &Value, key: &str) -> Vec<String> {
    report[key]
        .as_array()
        .unwrap_or_else(|| panic!("no {key} array in: {report}"))
        .iter()
        .map(|notice| notice["key"].as_str().unwrap_or_default().to_string())
        .collect()
}

/// A doctor `registry` row whose note names the retired key.
fn has_default_notice_row(report: &Value) -> bool {
    report["rows"].as_array().is_some_and(|rows| {
        rows.iter().any(|row| {
            row["label"] == "registry" && row.to_string().contains("`default` is retired")
        })
    })
}

/// A command that acts on one library, run offline with no library
/// named, is refused before it resolves anything — the registry's
/// `default` does not answer for it.
#[tokio::test]
async fn an_offline_library_level_command_naming_no_library_is_refused() {
    let (sandbox, _) = world_with_default(&["alpha"]);
    let cases: [&[&str]; 7] = [
        &["runs", "list"],
        &["retrieval", "list"],
        &["distill", "list"],
        &["index-profile", "current"],
        &["index-profile", "apply", "sandbox-flat", "--dry-run"],
        &["doctor", "--close-abandoned-runs", "--dry-run"],
        &["doctor", "--rename-envelopes", "--dry-run"],
    ];
    for args in cases {
        let out = bookrack(&sandbox, args).await;
        assert_names_no_library(args, &out);
    }
}

/// `libraries default` is refused, names what replaced it, and leaves
/// the registry as it was.
#[tokio::test]
async fn libraries_default_is_refused_and_writes_nothing() {
    let (sandbox, registry) = world_with_default(&["alpha", "beta"]);
    let before = std::fs::read(&registry).expect("read the registry");

    let out = bookrack(&sandbox, &["libraries", "default", "beta"]).await;
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert!(
        stderr.contains("there is no default library any more"),
        "{stderr}"
    );
    let hint = stderr
        .lines()
        .find(|line| line.trim_start().starts_with("hint:"))
        .unwrap_or_else(|| panic!("no hint line in: {stderr}"));
    assert!(hint.contains("--library"), "{stderr}");
    assert!(hint.contains("--mount-at-start"), "{stderr}");
    assert_eq!(
        std::fs::read(&registry).expect("read the registry"),
        before,
        "a refused `libraries default` rewrote the registry"
    );

    let help = bookrack(&sandbox, &["libraries", "--help"]).await;
    assert!(help.status.success(), "{}", text(&help.stderr));
    assert!(
        !text(&help.stdout)
            .lines()
            .any(|line| line.trim_start().starts_with("default ")),
        "`libraries --help` still lists `default`: {}",
        text(&help.stdout)
    );
}

/// A registration claims no default, and keeps one it finds; a removal
/// drops a key naming the removed entry and points at no default verb.
#[tokio::test]
async fn the_writers_keep_a_default_they_find_and_claim_none() {
    let sandbox = Sandbox::new();
    let fresh = sandbox.data_root("fresh");
    let path = fresh.display().to_string();
    let out = bookrack(&sandbox, &["libraries", "add", "fresh", &path, "--yes"]).await;
    assert!(out.status.success(), "{}", text(&out.stderr));
    let written = std::fs::read_to_string(sandbox.registry_path()).expect("read the registry");
    assert!(
        !written.contains("default"),
        "a first registration claimed a default: {written}"
    );
    assert!(
        !text(&out.stdout).contains("default"),
        "the report mentions a default: {}",
        text(&out.stdout)
    );

    let (sandbox, registry) = world_with_default(&["alpha"]);
    let beta = sandbox.data_root("beta").display().to_string();
    let out = bookrack(&sandbox, &["libraries", "add", "beta", &beta, "--yes"]).await;
    assert!(out.status.success(), "{}", text(&out.stderr));
    let rewritten = std::fs::read_to_string(&registry).expect("read the registry");
    assert!(
        rewritten.contains("default = \"alpha\""),
        "a registration dropped the default it found: {rewritten}"
    );

    let out = bookrack(&sandbox, &["libraries", "remove", "alpha"]).await;
    assert!(out.status.success(), "{}", text(&out.stderr));
    let after = std::fs::read_to_string(&registry).expect("read the registry");
    assert!(
        !after.contains("default"),
        "a default naming the removed entry stayed: {after}"
    );
    let said = format!("{}{}", text(&out.stdout), text(&out.stderr));
    assert!(
        !said.contains("libraries default"),
        "the removal points at a retired verb: {said}"
    );
}

/// Every offline reader of the registry reports the key, and none of
/// them treats it as a selection.
#[tokio::test]
async fn every_offline_reader_reports_the_retired_key() {
    let (sandbox, _) = world_with_default(&["alpha"]);

    let out = bookrack(&sandbox, &["--json", "config", "effective"]).await;
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    let report: Value = serde_json::from_slice(&out.stdout).expect("config effective --json");
    assert_eq!(notice_keys(&report, "registry_notices"), ["default"]);
    let data_dir = report["rows"]
        .as_array()
        .and_then(|rows| rows.iter().find(|row| row["key"] == "data_dir"))
        .cloned()
        .unwrap_or_else(|| panic!("no data_dir row: {report}"));
    assert_eq!(data_dir["value"], Value::Null, "{data_dir}");
    let human = bookrack(&sandbox, &["config", "effective"]).await;
    assert!(
        text(&human.stdout).contains("`default`") || text(&human.stdout).contains(" default "),
        "the human report does not name the key: {}",
        text(&human.stdout)
    );

    let out = bookrack(&sandbox, &["--json", "libraries", "list"]).await;
    assert!(out.status.success(), "{}", text(&out.stderr));
    let rows: Value = serde_json::from_slice(&out.stdout).expect("libraries list --json");
    for row in rows.as_array().expect("an array of entries") {
        assert!(row.get("is_default").is_none(), "{row}");
    }
    assert!(
        text(&out.stderr).contains("default"),
        "the listing does not report the key: {}",
        text(&out.stderr)
    );
    let human = bookrack(&sandbox, &["libraries", "list"]).await;
    let header = text(&human.stdout);
    let header = header.lines().next().unwrap_or_default();
    assert!(!header.contains("default"), "{header}");

    let out = bookrack(&sandbox, &["--json", "doctor"]).await;
    let report: Value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("doctor --json ({e}): {}", text(&out.stderr)));
    assert!(has_default_notice_row(&report), "{report}");
    assert!(
        !report["rows"]
            .as_array()
            .expect("rows")
            .iter()
            .any(|row| row["label"] == "data root"),
        "an unnamed doctor resolved a library: {report}"
    );
}

fn log_messages(logs: &Path) -> Vec<Value> {
    let mut files: Vec<_> = std::fs::read_dir(logs)
        .unwrap_or_else(|e| panic!("read {}: {e}", logs.display()))
        .map(|entry| entry.expect("a log entry").path())
        .filter(|path| path.is_file())
        .collect();
    files.sort();
    files
        .iter()
        .flat_map(|path| {
            std::fs::read_to_string(path)
                .expect("read a log file")
                .lines()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .collect::<Vec<_>>()
        })
        .collect()
}

/// A daemon reports no default anywhere, does not serve the method that
/// set one, reports the key through the unnamed doctor, and logs it
/// when it starts.
#[tokio::test]
async fn the_daemon_serves_no_default() {
    let (sandbox, registry) = world_with_default(&["alpha", "beta"]);
    let mut daemon_cmd = Command::from(
        bookrack_cmd!(&sandbox)
            .ollama_url(EmbedStub::shared().url())
            .build(),
    );
    daemon_cmd.arg("run");
    let daemon = DaemonProcess::spawn(daemon_cmd)
        .expect("spawn bookrack run")
        .wait_ready(&sandbox.tty_lock_path(), Duration::from_secs(20))
        .await
        .expect("bookrack run did not become ready");
    let before = std::fs::read(&registry).expect("read the registry");

    let set = bookrack(
        &sandbox,
        &["rpc", "call", "library.set_default", r#"{"name":"beta"}"#],
    )
    .await;
    assert!(!set.status.success(), "{}", text(&set.stdout));
    assert!(
        text(&set.stderr).contains("-32601"),
        "library.set_default is not answered as an unknown method: {}",
        text(&set.stderr)
    );
    assert_eq!(std::fs::read(&registry).expect("read"), before);

    let list = bookrack(&sandbox, &["rpc", "call", "library.list"]).await;
    assert!(list.status.success(), "{}", text(&list.stderr));
    let rows: Value = serde_json::from_slice(&list.stdout).expect("library.list");
    let rows = rows.as_array().expect("library.list is an array");
    assert_eq!(rows.len(), 2, "{rows:?}");
    for row in rows {
        assert!(row.get("default").is_none(), "{row}");
    }

    let status = bookrack(&sandbox, &["rpc", "call", "daemon.status"]).await;
    assert!(status.status.success(), "{}", text(&status.stderr));
    let status: Value = serde_json::from_slice(&status.stdout).expect("daemon.status");
    for row in status["served"].as_array().expect("served") {
        assert!(row.get("default").is_none(), "{row}");
    }

    let card = bookrack(&sandbox, &["--json", "status"]).await;
    let card: Value = serde_json::from_slice(&card.stdout).expect("status --json");
    assert!(card["library"].get("default_library").is_none(), "{card}");

    let doctor = bookrack(&sandbox, &["--json", "doctor"]).await;
    let report: Value = serde_json::from_slice(&doctor.stdout)
        .unwrap_or_else(|e| panic!("doctor --json ({e}): {}", text(&doctor.stderr)));
    assert!(has_default_notice_row(&report), "{report}");

    let quit = bookrack(&sandbox, &["quit"]).await;
    assert!(quit.status.success(), "{}", text(&quit.stderr));
    daemon
        .exit_within(Duration::from_secs(5))
        .await
        .expect("the daemon exits after `bookrack quit`");
    let events = log_messages(&sandbox.daemon_state_dir().join("logs"));
    assert!(
        events.iter().any(|event| {
            event["level"] == "WARN"
                && event["fields"]["key"] == "default"
                && event["fields"]["message"]
                    .as_str()
                    .is_some_and(|m| m.contains("registry"))
        }),
        "no start-up warning names the registry's default key: {}",
        events
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
    );
}
