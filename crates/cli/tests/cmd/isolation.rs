// SPDX-License-Identifier: Apache-2.0

//! The cornerstone of the host-isolation discipline: proof that a child
//! built by `bookrack_test_support::bookrack_cmd!` reads the sandbox and
//! nothing else.
//!
//! It lives in `bookrack-cli` because cargo defines the path to a
//! binary only while compiling a test target of the crate that declares
//! it, so this is the one place the macro can expand.

#![cfg(unix)]

use std::process::Stdio;

use bookrack_test_support::{Sandbox, bookrack_cmd};
use eyre::Result;

/// A child that names no library and no registry must report on no
/// library, and must name a registry path inside the sandbox.
///
/// The report is the whole booklet compressed. It carries a `data root`
/// row only when something selected a root, so the row's absence
/// proves three leaks are absent at once: no host registry default, no
/// host data-root variable, and no `.env` reaching the child. Any one
/// of them would have handed the child a *resolved* root and that row.
///
/// The path in the `registry` row is the one the child computed for
/// itself from `default_registry_path()`, the file it would create.
/// Asserting that it lands inside the sandbox proves the `HOME` /
/// `XDG_CONFIG_HOME` redirection survived the process boundary — an
/// assertion that a check on an empty `libraries list` could not make,
/// because an empty list is what a runner with no registry produces
/// anyway.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sandboxed_child_sees_no_library_and_names_the_sandbox_registry() -> Result<()> {
    let sandbox = Sandbox::new();
    let output = tokio::process::Command::from(bookrack_cmd!(&sandbox).without_registry().build())
        .args(["doctor", "--json"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let report: serde_json::Value = serde_json::from_str(stdout.trim()).map_err(|e| {
        eyre::eyre!(
            "doctor --json did not print a report ({e}); stdout={stdout} stderr={}",
            String::from_utf8_lossy(&output.stderr),
        )
    })?;
    let rows = report["rows"]
        .as_array()
        .ok_or_else(|| eyre::eyre!("no rows in the report: {report}"))?;

    if let Some(row) = rows.iter().find(|row| row["label"] == "data root") {
        panic!(
            "the child resolved a data root, so something outside the sandbox \
             reached it: {row}"
        );
    }
    let row = rows
        .iter()
        .find(|row| row["label"] == "registry")
        .ok_or_else(|| eyre::eyre!("no registry row in the report: {report}"))?;
    let path = row["value"]
        .as_str()
        .ok_or_else(|| eyre::eyre!("the registry row carries no value: {row}"))?;
    assert!(
        std::path::Path::new(path).starts_with(sandbox.path()),
        "the child computed its registry path as {path:?}, outside the \
         sandbox at {}: the home redirection did not cross the process \
         boundary",
        sandbox.path().display(),
    );
    Ok(())
}
