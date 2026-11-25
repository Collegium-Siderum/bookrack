// SPDX-License-Identifier: Apache-2.0

//! A registry entry carries `mount_at_start`, `true` when the key is
//! absent.
//!
//! `libraries add` and `libraries register` set it with
//! `--no-mount-at-start` and put it back with `--mount-at-start`; a run
//! that names neither leaves the entry's value as it was, and so does
//! every other registry write. `libraries list` reports it.

#![cfg(unix)]

use std::path::Path;
use std::process::{Output, Stdio};

use bookrack_test_support::{Sandbox, bookrack_cmd};
use serde_json::Value;

fn run(sandbox: &Sandbox, args: &[&str]) -> Output {
    bookrack_cmd!(sandbox)
        .build()
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("run bookrack")
}

fn assert_success(out: &Output, what: &str) {
    assert!(
        out.status.success(),
        "{what} failed: status={:?} stderr={}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The value of the `mount_at_start` key in the entry `name`, as the
/// registry file spells it, or `None` when the entry has no such key.
/// Read off the text: the registry writer emits one `[libraries.<name>]`
/// table per entry, and the key is a line of that table.
fn mount_line(registry: &Path, name: &str) -> Option<String> {
    let text = std::fs::read_to_string(registry).expect("read the registry");
    let header = format!("[libraries.{name}]");
    let mut lines = text.lines().skip_while(|line| line.trim() != header);
    assert!(lines.next().is_some(), "no table for {name}: {text}");
    lines
        .take_while(|line| !line.trim_start().starts_with('['))
        .find_map(|line| line.strip_prefix("mount_at_start = "))
        .map(str::to_string)
}

/// `mount_at_start` per entry, as `libraries list --json` reports it.
fn listed(sandbox: &Sandbox) -> Vec<(String, Value)> {
    let out = run(sandbox, &["libraries", "list", "--json"]);
    assert_success(&out, "libraries list --json");
    let rows: Value = serde_json::from_slice(&out.stdout).expect("list --json is JSON");
    rows.as_array()
        .expect("an array")
        .iter()
        .map(|row| {
            (
                row["name"].as_str().expect("name").to_string(),
                row.get("mount_at_start").cloned().unwrap_or(Value::Null),
            )
        })
        .collect()
}

#[test]
fn the_flags_record_and_clear_mount_at_start_on_the_entry() {
    let sandbox = Sandbox::new();
    let root = sandbox.data_root("alpha");
    let root = root.to_str().expect("utf-8 path");
    let registry = sandbox.registry_path();

    let out = run(
        &sandbox,
        &[
            "libraries",
            "add",
            "alpha",
            root,
            "--no-mount-at-start",
            "--yes",
        ],
    );
    assert_success(&out, "add --no-mount-at-start");
    assert_eq!(mount_line(&registry, "alpha").as_deref(), Some("false"));

    let out = run(
        &sandbox,
        &["libraries", "add", "alpha", root, "--mount-at-start"],
    );
    assert_success(&out, "add --mount-at-start");
    assert_eq!(
        mount_line(&registry, "alpha"),
        None,
        "the default is written as no key, so an older build reads the same file"
    );

    let out = run(
        &sandbox,
        &["libraries", "register", root, "--no-mount-at-start"],
    );
    assert_success(&out, "register --no-mount-at-start");
    assert_eq!(mount_line(&registry, "alpha").as_deref(), Some("false"));

    let out = run(
        &sandbox,
        &[
            "libraries",
            "add",
            "alpha",
            root,
            "--mount-at-start",
            "--no-mount-at-start",
        ],
    );
    assert_eq!(out.status.code(), Some(2), "the two flags are exclusive");
}

#[test]
fn a_write_that_does_not_name_the_flag_keeps_the_entry_value() {
    let sandbox = Sandbox::new();
    let root = sandbox.data_root("alpha");
    let root = root.to_str().expect("utf-8 path");
    let registry = sandbox.registry_path();
    assert_success(
        &run(
            &sandbox,
            &[
                "libraries",
                "add",
                "alpha",
                root,
                "--no-mount-at-start",
                "--yes",
            ],
        ),
        "add --no-mount-at-start",
    );

    assert_success(
        &run(
            &sandbox,
            &["libraries", "config", "alpha", "search.top_k=5"],
        ),
        "libraries config",
    );
    assert_eq!(
        mount_line(&registry, "alpha").as_deref(),
        Some("false"),
        "libraries config reset the entry's value"
    );

    assert_success(
        &run(&sandbox, &["libraries", "add", "alpha", root]),
        "add with neither flag",
    );
    assert_eq!(
        mount_line(&registry, "alpha").as_deref(),
        Some("false"),
        "a re-add naming neither flag reset the entry's value"
    );

    assert_success(
        &run(&sandbox, &["libraries", "register", root]),
        "register with neither flag",
    );
    assert_eq!(mount_line(&registry, "alpha").as_deref(), Some("false"));
}

#[test]
fn libraries_list_reports_mount_at_start_for_every_entry() {
    let sandbox = Sandbox::new();
    let alpha = sandbox.data_root("alpha");
    let beta = sandbox.data_root("beta");
    sandbox.write_registry_entries(
        None,
        &[("alpha", alpha.as_path()), ("beta", beta.as_path())],
    );
    assert_success(
        &run(
            &sandbox,
            &[
                "libraries",
                "add",
                "beta",
                beta.to_str().expect("utf-8 path"),
                "--no-mount-at-start",
            ],
        ),
        "add beta --no-mount-at-start",
    );

    assert_eq!(
        listed(&sandbox),
        [
            ("alpha".to_string(), Value::Bool(true)),
            ("beta".to_string(), Value::Bool(false)),
        ]
    );

    let out = run(&sandbox, &["libraries", "list"]);
    assert_success(&out, "libraries list");
    let text = String::from_utf8_lossy(&out.stdout);
    let header = text.lines().next().unwrap_or_default();
    assert!(
        header.contains("mount_at_start"),
        "the table has no mount_at_start column: {text}"
    );
    let beta_row = text
        .lines()
        .find(|line| line.starts_with("beta"))
        .unwrap_or_else(|| panic!("no beta row: {text}"));
    assert!(
        beta_row.contains(" no "),
        "beta's row does not say no: {beta_row}"
    );
}
