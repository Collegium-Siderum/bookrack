// SPDX-License-Identifier: Apache-2.0

//! A daemon is not identified by any one library it serves.
//!
//! `status` names no library and no data root of its own: the set it
//! serves is `served`, and which daemon is answering is its identity.
//! A subscriber's snapshot carries no `library.changed`: the mounted set
//! arrives as `library.list`, and `library.changed` is an increment. The
//! queue document is the daemon's: a job that names no library is failed
//! with its reason rather than routed to some library, and a queue file
//! left under a library's root by an older binary is not read.
//!
//! The embedder probe each mount performs is answered by
//! `bookrack_test_support::EmbedStub`, so no Ollama daemon is required.

#![cfg(unix)]

use std::path::{Path, PathBuf};

use bookrack_core::ItemKind;
use bookrack_core::queue::{
    IngestJob, JobOp, JobState, Priority, QUEUE_SCHEMA_VERSION, QueueJob, QueueState,
};
use bookrack_runtime::{DaemonRuntime, RuntimeOpts};
use bookrack_test_support::{ProcessEnv, Sandbox, process_env};
use eyre::{Result, eyre};
use serde_json::{Value, json};

use crate::common::{Reader, Writer, connect, join_with_deadline, recv, send};

/// The sentence a job naming no library is failed with.
const UNNAMED_JOB: &str = "this job names no library; submit it again with --library <name>";

/// Isolate the process and register `alpha` as the registry default.
fn world() -> (&'static Sandbox, PathBuf) {
    let sandbox = process_env(ProcessEnv::daemon());
    let alpha = sandbox.data_root("alpha-root");
    sandbox.write_registry_entries(&[("alpha", alpha.as_path())]);
    (sandbox, alpha)
}

async fn start(runtime_root: &Path) -> Result<DaemonRuntime> {
    let mut opts = RuntimeOpts::headless(Some("alpha".to_string()));
    opts.runtime_dir = Some(runtime_root.to_path_buf());
    DaemonRuntime::start(opts).await
}

fn state_dir() -> Result<PathBuf> {
    Ok(PathBuf::from(std::env::var("BOOKRACK_DAEMON_STATE_DIR")?))
}

async fn call(reader: &mut Reader, w: &mut Writer, id: u64, method: &str) -> Result<Value> {
    let req = json!({ "jsonrpc": "2.0", "id": id, "method": method });
    send(w, &req.to_string()).await?;
    recv(reader).await
}

/// A pending book job against `library`, as a queue document holds it.
fn pending_job(id: &str, library: &str) -> QueueJob {
    QueueJob {
        id: id.to_string(),
        library: library.to_string(),
        kind: ItemKind::Book,
        priority: Priority::Normal,
        op: JobOp::Ingest(IngestJob::file("/tmp/bookrack-primary-retired.epub")),
        state: JobState::Pending,
        queued_at: chrono::Utc::now(),
        started_at: None,
        finished_at: None,
        error: None,
        problem: None,
        error_code: None,
        merged_into: None,
        result: None,
    }
}

fn write_queue(path: &Path, jobs: Vec<QueueJob>) -> Result<()> {
    let state = QueueState {
        schema_version: QUEUE_SCHEMA_VERSION,
        paused: true,
        jobs,
    };
    std::fs::write(path, serde_json::to_vec(&state)?)?;
    Ok(())
}

/// `status` carries the served set and the daemon's identity, and no
/// library or root of its own; no served row is marked as the one the
/// daemon came up under.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn status_carries_no_single_library_fields() -> Result<()> {
    world();
    let runtime_root = tempfile::tempdir()?;
    let runtime = start(runtime_root.path()).await?;

    let sock = runtime.control_sock.path.clone();
    let repl_handle = tokio::task::spawn_blocking(|| -> Result<()> { Ok(()) });
    let driver = tokio::spawn(async move {
        let (mut reader, mut w) = connect(&sock).await?;
        let resp = call(&mut reader, &mut w, 1, "daemon.status").await?;
        let status = resp["result"]
            .as_object()
            .ok_or_else(|| eyre!("daemon.status returned no object: {resp}"))?;
        for retired in ["library", "data_dir"] {
            assert!(
                !status.contains_key(retired),
                "status still carries `{retired}`: {resp}"
            );
        }
        for identity in ["version", "instance_id", "pid", "runtime_dir", "started_at"] {
            assert!(
                status.contains_key(identity),
                "status lost `{identity}`: {resp}"
            );
        }
        let served = status["served"]
            .as_array()
            .ok_or_else(|| eyre!("status carries no served list: {resp}"))?;
        assert_eq!(served.len(), 1, "{resp}");
        assert!(
            served[0].get("primary").is_none(),
            "a served row is still marked primary: {resp}"
        );
        assert_eq!(served[0]["name"], "alpha", "{resp}");
        let _ = call(&mut reader, &mut w, 99, "daemon.shutdown").await?;
        Ok::<(), eyre::Report>(())
    });
    join_with_deadline(runtime, repl_handle, driver).await
}

/// The snapshot bundle a subscriber receives names the mounted set
/// through `library.list` and carries no `library.changed`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_subscription_snapshot_has_no_library_changed() -> Result<()> {
    world();
    let runtime_root = tempfile::tempdir()?;
    let runtime = start(runtime_root.path()).await?;

    let sock = runtime.control_sock.path.clone();
    let repl_handle = tokio::task::spawn_blocking(|| -> Result<()> { Ok(()) });
    let driver = tokio::spawn(async move {
        let (mut reader, mut w) = connect(&sock).await?;
        let resp = call(&mut reader, &mut w, 1, "events.subscribe").await?;
        assert_eq!(resp["result"]["subscribed"], Value::Bool(true), "{resp}");
        // `daemon.version` closes the bundle.
        let mut channels = Vec::new();
        loop {
            let notif = recv(&mut reader).await?;
            let channel = notif["params"]["channel"]
                .as_str()
                .ok_or_else(|| eyre!("a snapshot notification names no channel: {notif}"))?
                .to_string();
            let last = channel == "daemon.version";
            channels.push(channel);
            if last || channels.len() > 16 {
                break;
            }
        }
        assert!(
            channels.iter().any(|c| c == "library.list"),
            "the bundle carries the mounted set: {channels:?}"
        );
        assert!(
            !channels.iter().any(|c| c == "library.changed"),
            "the bundle still carries library.changed: {channels:?}"
        );
        let _ = call(&mut reader, &mut w, 99, "daemon.shutdown").await?;
        Ok::<(), eyre::Report>(())
    });
    join_with_deadline(runtime, repl_handle, driver).await
}

/// A pending job written before jobs named their library is failed at
/// start with the sentence saying what to do, and a named job beside it
/// is left alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unnamed_job_in_an_old_queue_file_fails_with_its_reason() -> Result<()> {
    world();
    let state_dir = state_dir()?;
    std::fs::create_dir_all(&state_dir)?;
    write_queue(
        &state_dir.join("queue.json"),
        vec![
            pending_job("01900000-0000-7000-8000-00000000000a", ""),
            pending_job("01900000-0000-7000-8000-00000000000b", "alpha"),
        ],
    )?;
    let runtime_root = tempfile::tempdir()?;
    let runtime = start(runtime_root.path()).await?;

    {
        let state = runtime
            .queue_state
            .lock()
            .map_err(|_| eyre!("queue lock poisoned"))?;
        let unnamed = &state.jobs[0];
        assert_eq!(unnamed.library, "", "the row is not routed anywhere");
        assert_eq!(unnamed.state, JobState::Failed, "{unnamed:?}");
        assert_eq!(unnamed.error.as_deref(), Some(UNNAMED_JOB), "{unnamed:?}");
        let named = &state.jobs[1];
        assert_eq!(named.state, JobState::Pending, "{named:?}");
    }
    let on_disk: QueueState =
        serde_json::from_slice(&std::fs::read(state_dir.join("queue.json"))?)?;
    assert_eq!(
        on_disk.jobs[0].state,
        JobState::Failed,
        "the failure is saved"
    );

    let sock = runtime.control_sock.path.clone();
    let repl_handle = tokio::task::spawn_blocking(|| -> Result<()> { Ok(()) });
    let driver = tokio::spawn(async move {
        let (mut reader, mut w) = connect(&sock).await?;
        let _ = call(&mut reader, &mut w, 99, "daemon.shutdown").await?;
        Ok::<(), eyre::Report>(())
    });
    join_with_deadline(runtime, repl_handle, driver).await
}

/// A queue document under a library's root, where an older binary kept
/// it, is neither moved nor read: the daemon's queue is the one in its
/// state directory.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_legacy_queue_file_in_a_root_is_left_alone() -> Result<()> {
    let (_, alpha) = world();
    let state_dir = state_dir()?;
    let legacy = alpha.join(".bookrack-queue.json");
    write_queue(
        &legacy,
        vec![pending_job("01900000-0000-7000-8000-00000000000c", "alpha")],
    )?;
    let before = std::fs::read(&legacy)?;
    let runtime_root = tempfile::tempdir()?;
    let runtime = start(runtime_root.path()).await?;

    assert_eq!(
        std::fs::read(&legacy).ok(),
        Some(before),
        "the legacy document is left where it was, as it was"
    );
    {
        let state = runtime
            .queue_state
            .lock()
            .map_err(|_| eyre!("queue lock poisoned"))?;
        assert!(
            state.jobs.is_empty(),
            "the legacy jobs were read: {state:?}"
        );
    }
    let queue = state_dir.join("queue.json");
    if queue.exists() {
        let on_disk: QueueState = serde_json::from_slice(&std::fs::read(&queue)?)?;
        assert!(
            on_disk.jobs.is_empty(),
            "the legacy jobs were moved: {on_disk:?}"
        );
    }

    let sock = runtime.control_sock.path.clone();
    let repl_handle = tokio::task::spawn_blocking(|| -> Result<()> { Ok(()) });
    let driver = tokio::spawn(async move {
        let (mut reader, mut w) = connect(&sock).await?;
        let _ = call(&mut reader, &mut w, 99, "daemon.shutdown").await?;
        Ok::<(), eyre::Report>(())
    });
    join_with_deadline(runtime, repl_handle, driver).await
}
