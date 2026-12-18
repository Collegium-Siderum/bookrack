// SPDX-License-Identifier: Apache-2.0

//! `bookrack diagnose` warns on stderr when the bundle the daemon wrote
//! is less redacted than `scrubbed: true` suggests.
//!
//! The daemon comes up in this process, so its `HOME` is the sandbox's
//! home directory. Removing that directory after start-up leaves `HOME`
//! naming nothing, which the collector reports as the
//! `home_dir_unverified` gap; the command run against it is the
//! operator's whole path, client rendering included.

#![cfg(unix)]

use std::path::Path;
use std::time::Duration;

use bookrack_runtime::{DaemonRuntime, RuntimeOpts};
use bookrack_test_support::{ProcessEnv, bookrack_cmd, process_env};
use eyre::{Result, eyre};
use serde_json::Value;

fn seed_root(root: &Path) -> Result<()> {
    for db in ["catalog.db", "papers_catalog.db"] {
        bookrack_catalog::Catalog::open_for_write_unbacked(&root.join(db))?;
    }
    for db in ["corpus.db", "papers_corpus.db"] {
        bookrack_corpus::Corpus::open_for_write(&root.join(db))?;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bundle_with_a_redaction_gap_warns_on_stderr() -> Result<()> {
    let sandbox = process_env(ProcessEnv::daemon());
    let alpha = sandbox.data_root("alpha-root");
    seed_root(&alpha)?;
    sandbox.write_registry_entries(&[("alpha", alpha.as_path())]);
    let runtime_root = tempfile::tempdir()?;

    let mut opts = RuntimeOpts::headless(None);
    opts.runtime_dir = Some(runtime_root.path().to_path_buf());
    let runtime = DaemonRuntime::start(opts).await?;
    let shutdown_tx = runtime.shutdown_tx.clone();

    let home = sandbox.home();
    std::fs::remove_dir_all(&home)?;

    let runtime_dir_for_child = runtime_root.path().to_path_buf();
    let cmd = bookrack_cmd!(sandbox)
        .runtime_dir(&runtime_dir_for_child)
        .build();
    let child = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        tokio::process::Command::from(cmd)
            .args(["--library", "alpha", "diagnose"])
            .output()
            .await
    });
    let output = child.await??;

    std::fs::create_dir_all(&home)?;
    let _ = shutdown_tx.send(());
    let repl_handle = tokio::task::spawn_blocking(|| -> Result<()> { Ok(()) });
    runtime.run_until_shutdown(None, repl_handle).await?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "diagnose must still write the bundle: stdout={stdout}\nstderr={stderr}"
    );
    let reply: Value = serde_json::from_str(stdout.trim())
        .map_err(|e| eyre!("diagnose did not print its reply ({e}): {stdout}\n{stderr}"))?;
    assert_eq!(
        reply["scrub_gaps"],
        serde_json::json!(["home_dir_unverified"]),
        "the daemon must report the gap a missing home leaves: {reply}"
    );
    assert!(
        stderr.contains("warning: HOME names a directory that does not exist"),
        "the operator must be warned before the bundle is sent; stderr={stderr:?}"
    );
    assert!(
        stderr.contains("review the bundle before sending it"),
        "the warning must carry its remedy; stderr={stderr:?}"
    );
    Ok(())
}
