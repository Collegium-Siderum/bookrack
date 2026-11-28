// SPDX-License-Identifier: Apache-2.0

//! A library-level command that names no library is refused in this
//! process, before it asks anything of a daemon.
//!
//! The refusal comes first whatever the command would do next: before
//! the connection, so a daemon that is down does not answer in its
//! place; before a confirmation prompt, so a caller without a terminal
//! is not told to pass `--yes` to a command that cannot run; and
//! before an event subscription, so no daemon sees the command at all.
//! It names the flag that fixes it and exits 2.
//!
//! A library the operator wrote out — `--library`, `--name` on
//! `libraries info`, or the key in `rpc call`'s own params — is never
//! refused, and a two-step destructive command sends its execute leg
//! to the library its dry run named.

#![cfg(unix)]

use bookrack_test_support::{Sandbox, bookrack_cmd};
use serde_json::{Value, json};
use tokio::process::Command;

use crate::version_skew::{Reply, StandIn};

const THIS_VERSION: &str = env!("CARGO_PKG_VERSION");

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// A stand-in answering every method with an empty object, and the
/// subscription as a daemon does.
fn stand_in() -> StandIn {
    StandIn::start(
        THIS_VERSION,
        &[(
            "events.subscribe",
            Reply::Result(json!({ "subscribed": true })),
        )],
        Reply::Result(json!({})),
    )
}

/// The local refusal: exit 2, the fact as the summary, the flag in the
/// hint.
fn assert_refused_locally(args: &[&str], out: &std::process::Output, flag: &str) {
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
        hint.contains(flag),
        "{args:?}: the hint names {flag}: {stderr}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_library_level_command_naming_no_library_asks_the_daemon_nothing() {
    let file = tempfile::NamedTempFile::with_suffix(".epub").expect("a source file");
    let source = file.path().to_str().expect("utf-8 path").to_string();
    let cases: [Vec<&str>; 6] = [
        vec!["search", "x"],
        vec!["list"],
        vec!["vectors", "drop"],
        vec!["libraries", "fork", "copy", "--data-dir", "/disk/copy"],
        vec!["ingest", &source],
        vec!["papers", "list"],
    ];
    for args in cases {
        let daemon = stand_in();
        let out = daemon.run(&args).await;
        assert_refused_locally(&args, &out, "--library");
        assert_eq!(
            daemon.calls(),
            Vec::<String>::new(),
            "{args:?} reached the daemon before refusing"
        );
    }

    let daemon = stand_in();
    let out = daemon.run(&["libraries", "info"]).await;
    assert_refused_locally(&["libraries", "info"], &out, "--name");
    assert_eq!(daemon.calls(), Vec::<String>::new());

    let daemon = stand_in();
    let out = daemon.run(&["rpc", "call", "library.stats", "{}"]).await;
    assert_refused_locally(&["rpc", "call"], &out, "--library");
    assert_eq!(daemon.calls(), Vec::<String>::new());
}

/// With no daemon running, the missing name is still what the command
/// reports: it is the operator's to fix whatever the daemon's state.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn with_no_daemon_the_missing_library_is_what_is_reported() {
    let sandbox = Sandbox::new();
    for args in [vec!["search", "x"], vec!["papers", "list"]] {
        let out = Command::from(bookrack_cmd!(&sandbox).build())
            .args(&args)
            .output()
            .await
            .expect("run bookrack");
        assert_refused_locally(&args, &out, "--library");
    }
}

/// A library the operator wrote out is never refused, whichever way it
/// was written.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_library_written_out_reaches_the_daemon() {
    for (args, method, key) in [
        (
            vec!["rpc", "call", "library.stats", r#"{"library":"alpha"}"#],
            "library.stats",
            "library",
        ),
        (
            vec!["libraries", "info", "--name", "alpha"],
            "library.info",
            "name",
        ),
        (
            vec!["--library", "alpha", "search", "x"],
            "library.search",
            "library",
        ),
        (
            vec!["--library", "alpha", "libraries", "info"],
            "library.info",
            "name",
        ),
    ] {
        let daemon = stand_in();
        let out = daemon.run(&args).await;
        assert_eq!(
            out.status.code(),
            Some(0),
            "{args:?}: {}",
            text(&out.stderr)
        );
        let sent = daemon.params_of(method);
        assert_eq!(sent.len(), 1, "{args:?}: {sent:?}");
        assert_eq!(sent[0][key], "alpha", "{args:?}: {sent:?}");
    }
}

/// The execute leg of a two-step destructive command goes to the
/// library the dry run named.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn both_legs_of_a_destructive_command_name_the_same_library() {
    let daemon = StandIn::start(
        THIS_VERSION,
        &[
            (
                "events.subscribe",
                Reply::Result(json!({ "subscribed": true })),
            ),
            ("remove", Reply::Result(json!({ "plan_id": "plan-1" }))),
        ],
        Reply::Result(json!({})),
    );
    let out = daemon
        .run(&["--library", "beta", "remove", "1", "--yes"])
        .await;
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    let legs = daemon.params_of("remove");
    assert_eq!(legs.len(), 2, "a dry run and an execute leg: {legs:?}");
    assert_eq!(legs[0]["dry_run"], Value::Bool(true), "{legs:?}");
    assert_eq!(legs[1]["plan_id"], "plan-1", "{legs:?}");
    for leg in &legs {
        assert_eq!(leg["library"], "beta", "{legs:?}");
    }
}
