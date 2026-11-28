// SPDX-License-Identifier: Apache-2.0

//! End-to-end bring-up + tear-down for [`DaemonRuntime`].
//!
//! Boots the runtime in the headless profile against a fresh tempdir
//! (so no preexisting catalog, corpus, queue state, or lock file
//! interferes), fires the shared shutdown broadcast immediately, and
//! checks the invariants the manual mandates: the session lock is
//! released for re-acquisition, and a missing queue file deserialises
//! to the empty state without ever materialising on disk.
//!
//! The data-root lock is covered from both sides: a serving daemon
//! excludes every other writer from its root until shutdown, and a root
//! already locked by someone else is skipped, the daemon serving none
//! when it was the only one.
//!
//! The embedder probe daemon bring-up performs is answered by
//! `bookrack_test_support::EmbedStub`, so no Ollama daemon is
//! required.

use bookrack_runtime::DaemonRuntime;
use bookrack_session::{RootLock, TtyLock, is_root_lock_conflict, tty_lock_name};
use eyre::Result;

use crate::common::build_opts;
use bookrack_test_support::{ProcessEnv, process_env};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn start_then_shutdown_releases_lock_and_skips_queue_file() -> Result<()> {
    process_env(ProcessEnv::daemon());
    let data_root = tempfile::tempdir()?;
    let runtime_root = tempfile::tempdir()?;
    let data_path = data_root.path().to_path_buf();
    let runtime_path = runtime_root.path().to_path_buf();

    let runtime =
        DaemonRuntime::start(build_opts(data_path.clone(), runtime_path.clone(), false)).await?;
    let shutdown_tx = runtime.shutdown_tx.clone();
    let lock_path = runtime.lock_path.clone();
    let queue_state_path = runtime.queue_state_path.clone();

    let repl_handle = tokio::task::spawn_blocking(|| -> Result<()> { Ok(()) });
    let _ = shutdown_tx.send(());
    runtime.run_until_shutdown(None, repl_handle).await?;

    assert_eq!(
        lock_path.file_name().and_then(|s| s.to_str()),
        Some(tty_lock_name())
    );
    let reacquired = TtyLock::acquire(&lock_path, std::process::id(), "test", None);
    assert!(
        reacquired.is_ok(),
        "session lock should be released after run_until_shutdown",
    );
    drop(reacquired);

    assert!(
        !queue_state_path.exists(),
        "{} should not exist when the queue worker is disabled",
        queue_state_path.display()
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn serving_daemon_holds_the_root_lock_until_shutdown() -> Result<()> {
    process_env(ProcessEnv::daemon());
    let data_root = tempfile::tempdir()?;
    let runtime_root = tempfile::tempdir()?;
    let data_path = data_root.path().to_path_buf();
    let runtime_path = runtime_root.path().to_path_buf();

    let runtime = DaemonRuntime::start(build_opts(data_path.clone(), runtime_path, false)).await?;
    let shutdown_tx = runtime.shutdown_tx.clone();

    let contended = RootLock::acquire(&data_path, std::process::id(), "test");
    let err = match contended {
        Ok(_) => panic!("root lock must be held while the daemon serves the root"),
        Err(e) => e,
    };
    assert!(
        is_root_lock_conflict(&err),
        "a contended root must report a lock conflict: {err}"
    );

    let repl_handle = tokio::task::spawn_blocking(|| -> Result<()> { Ok(()) });
    let _ = shutdown_tx.send(());
    runtime.run_until_shutdown(None, repl_handle).await?;

    let reacquired = RootLock::acquire(&data_path, std::process::id(), "test");
    assert!(
        reacquired.is_ok(),
        "root lock should be released after run_until_shutdown",
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_root_locked_by_another_writer_is_skipped_and_the_daemon_serves_none() -> Result<()> {
    process_env(ProcessEnv::daemon());
    let data_root = tempfile::tempdir()?;
    let runtime_root = tempfile::tempdir()?;
    let data_path = data_root.path().to_path_buf();
    let runtime_path = runtime_root.path().to_path_buf();

    let held = RootLock::acquire(&data_path, std::process::id(), "test")?;

    let runtime = DaemonRuntime::start(build_opts(data_path, runtime_path.clone(), false)).await?;
    assert!(runtime.registry.is_empty(), "the held root is not served");
    let unmounted = runtime.registry.unmounted()?;
    assert_eq!(unmounted.len(), 1, "{unmounted:?}");
    let detail = unmounted[0].reason().data.detail.as_deref().unwrap_or("");
    assert!(
        detail.contains("role=test"),
        "the skip names the writer holding the root: {:?}",
        unmounted[0].reason()
    );

    let shutdown_tx = runtime.shutdown_tx.clone();
    let repl_handle = tokio::task::spawn_blocking(|| -> Result<()> { Ok(()) });
    let _ = shutdown_tx.send(());
    runtime.run_until_shutdown(None, repl_handle).await?;
    let session_lock = runtime_path.join(tty_lock_name());
    let reacquired = TtyLock::acquire(&session_lock, std::process::id(), "test", None);
    assert!(
        reacquired.is_ok(),
        "the session lock is released at shutdown"
    );

    drop(held);
    Ok(())
}
