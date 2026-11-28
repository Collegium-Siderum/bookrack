// SPDX-License-Identifier: Apache-2.0

//! `bookrack doctor` with no library named: a report on the process and
//! the registry, judged without a library-level row to fail.

#![cfg(unix)]

use std::process::{Output, Stdio};

use bookrack_test_support::{Sandbox, Spawn, bookrack_cmd};
use eyre::Result;

/// An address nothing listens on, so the embed backend is unreachable
/// whatever the host runs.
const DEAD_OLLAMA: &str = "http://127.0.0.1:1";

/// The rows that describe one library, none of which a report with no
/// library named may carry.
const LIBRARY_LABELS: [&str; 15] = [
    "data root",
    "config.toml",
    "catalog.db",
    "corpus.db",
    "lancedb/",
    "papers_catalog.db",
    "papers_corpus.db",
    "lancedb_papers/",
    "reference.db",
    "backup dir",
    "pipeline runs",
    "disk free",
    "embed model",
    "llama-server binary",
    "reranker model",
];

/// Run `doctor --json` through `spawn`, returning the output and the
/// parsed report.
async fn doctor(spawn: Spawn, args: &[&str]) -> Result<(Output, serde_json::Value)> {
    let out = tokio::process::Command::from(spawn.build())
        .args(args)
        .args(["doctor", "--json"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let report = serde_json::from_str(stdout.trim()).map_err(|e| {
        eyre::eyre!(
            "doctor --json did not print a report ({e}); stdout={stdout} stderr={}",
            String::from_utf8_lossy(&out.stderr),
        )
    })?;
    Ok((out, report))
}

fn rows(report: &serde_json::Value) -> Vec<serde_json::Value> {
    report["rows"].as_array().cloned().unwrap_or_default()
}

fn row(report: &serde_json::Value, label: &str) -> Option<serde_json::Value> {
    rows(report).into_iter().find(|r| r["label"] == label)
}

/// Every failing row, as `label: value`, for an assertion message.
fn failing(report: &serde_json::Value) -> Vec<String> {
    rows(report)
        .into_iter()
        .filter(|r| r["status"] == "fail")
        .map(|r| format!("{}: {}", r["label"], r["value"]))
        .collect()
}

/// A sandbox whose children find PDFium, or `None` when the host has
/// none to lend; under `CI` the gate panics instead. The `PDFium
/// library` row fails without one, and the exit code under test is the
/// verdict over every row.
fn sandbox_with_pdfium() -> Option<Sandbox> {
    if !bookrack_extract::pdfium_gate::available() {
        return None;
    }
    Some(Sandbox::new().with_host_pdfium())
}

/// With nothing configured and no library named, the report covers the
/// process and the registry and passes: no data-root row fails it, no
/// embed-model row is judged against a library nobody chose, and an
/// embed backend that does not answer is a warning, since nothing is
/// embedding yet.
#[tokio::test]
async fn doctor_with_nothing_configured_reports_the_process_and_exits_zero() -> Result<()> {
    let Some(sandbox) = sandbox_with_pdfium() else {
        return Ok(());
    };

    let (out, report) = doctor(bookrack_cmd!(&sandbox).ollama_url(DEAD_OLLAMA), &[]).await?;

    assert_eq!(
        out.status.code(),
        Some(0),
        "doctor with no library named must pass; failing rows: {:?}",
        failing(&report),
    );
    for label in LIBRARY_LABELS {
        assert!(
            row(&report, label).is_none(),
            "no library was named, yet the report carries a `{label}` row: {report}",
        );
    }
    let ollama = row(&report, "Ollama daemon")
        .ok_or_else(|| eyre::eyre!("the embed backend is not reported: {report}"))?;
    assert_eq!(
        ollama["status"], "warn",
        "an unreachable embed backend with no library named is a warning: {ollama}",
    );
    for label in [
        "report by",
        "PDFium library",
        "daemon state",
        "MCP endpoint",
    ] {
        assert!(
            row(&report, label).is_some(),
            "the process row `{label}` is missing: {report}",
        );
    }
    let registry = row(&report, "registry")
        .ok_or_else(|| eyre::eyre!("an empty registry is not reported: {report}"))?;
    assert_eq!(registry["status"], "ok", "{registry}");
    assert!(
        registry["note"]
            .as_str()
            .is_some_and(|note| note.contains("bookrack init")),
        "the registry row does not say how to create the first library: {registry}",
    );

    // A name that does not resolve is a failure, not the unnamed report.
    let (out, report) = doctor(
        bookrack_cmd!(&sandbox).ollama_url(DEAD_OLLAMA),
        &["--library", "ghost"],
    )
    .await?;
    assert_eq!(out.status.code(), Some(1), "{report}");
    let root = row(&report, "data root")
        .ok_or_else(|| eyre::eyre!("a named library that does not resolve is unreported"))?;
    assert_eq!(root["status"], "fail", "{root}");
    Ok(())
}

/// Retired variables are a fact about the process, so the row naming
/// one appears whether or not a library was named.
#[tokio::test]
async fn doctor_with_no_library_named_still_reports_a_retired_variable() -> Result<()> {
    let Some(sandbox) = sandbox_with_pdfium() else {
        return Ok(());
    };

    let (out, report) = doctor(
        bookrack_cmd!(&sandbox)
            .ollama_url(DEAD_OLLAMA)
            .extra_env("BOOKRACK_SEARCH_TOP_K", "5"),
        &[],
    )
    .await?;

    let retired = row(&report, "retired variables").ok_or_else(|| {
        eyre::eyre!("a retired variable goes unreported with no library named: {report}")
    })?;
    assert!(
        retired["value"]
            .as_str()
            .is_some_and(|value| value.contains("BOOKRACK_SEARCH_TOP_K")),
        "{retired}",
    );
    assert_eq!(retired["status"], "warn", "{retired}");
    assert_eq!(
        out.status.code(),
        Some(0),
        "a retired variable warns and does not fail; failing rows: {:?}",
        failing(&report),
    );
    Ok(())
}
