// SPDX-License-Identifier: Apache-2.0

//! The host's read methods open no write session and leave the queue as
//! they found it.
//!
//! A write session pauses MCP around itself, so a subscriber sees an
//! `mcp.availability` pair for every session the daemon opens. Every
//! row of the host table declared `read` is called on a live daemon,
//! and one write closes the walk: a dry run, which opens no session
//! either, and the execute leg of the plan it mints, which queues a
//! job whose `library.changed` marks the end. The job runs in an intake
//! session, which pauses nothing, so no `mcp.availability` frame may
//! come before it. The queue as `queue.list` reports it before the walk
//! must equal the queue after it. The one `stream` row is the
//! subscription the observer itself holds.
//!
//! The diagnostics among the reads gather the registry and the daemon's
//! state directory, which `ProcessEnv::daemon()` points into the
//! sandbox. The embedder probe daemon bring-up performs is answered by
//! `bookrack_test_support::EmbedStub`, so no Ollama daemon is required.

#![cfg(unix)]

use std::path::Path;
use std::time::Duration;

use bookrack_runtime::control::methods::HOST_METHODS;
use bookrack_runtime::{DaemonRuntime, RuntimeOpts};
use bookrack_test_support::{ProcessEnv, process_env};
use eyre::{ContextCompat, Result};
use serde_json::{Value, json};

use crate::common::{Reader, Writer, connect, join_with_deadline, recv, send};

fn seed_root(root: &Path) -> Result<()> {
    for db in ["catalog.db", "papers_catalog.db"] {
        bookrack_catalog::Catalog::open_for_write_unbacked(&root.join(db))?;
    }
    for db in ["corpus.db", "papers_corpus.db"] {
        bookrack_corpus::Corpus::open_for_write(&root.join(db))?;
    }
    Ok(())
}

async fn call(
    reader: &mut Reader,
    writer: &mut Writer,
    id: u64,
    method: &str,
    params: Value,
) -> Result<Value> {
    let req = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
    send(writer, &req.to_string()).await?;
    let resp = recv(reader).await?;
    eyre::ensure!(resp["error"].is_null(), "{method} {params} failed: {resp}");
    Ok(resp["result"].clone())
}

/// Subscribe and drain the snapshot bundle, whose last channel is
/// `daemon.version`, so only live broadcasts follow.
async fn subscribe_live(sock: &Path) -> Result<Reader> {
    let (mut reader, mut writer) = connect(sock).await?;
    send(
        &mut writer,
        r#"{"jsonrpc":"2.0","id":1,"method":"events.subscribe"}"#,
    )
    .await?;
    let _ = recv(&mut reader).await?;
    loop {
        let frame = recv(&mut reader).await?;
        if frame["params"]["channel"].as_str() == Some("daemon.version") {
            break;
        }
    }
    Ok(reader)
}

/// The params each call of the read `name` is sent with: every form
/// the method takes, a library-level read naming `alpha`, and a
/// diagnose bundle landing at `out`.
fn read_calls(name: &str, out: &Path) -> Vec<Value> {
    match name {
        "doctor.gather" => vec![Value::Null, json!({ "library": "alpha" })],
        "events.snapshot" => vec![json!({ "channels": ["daemon.state", "queue.tick"] })],
        "verify.run" => vec![json!({ "library": "alpha" })],
        "diagnose.run" => vec![json!({ "library": "alpha", "out": out })],
        _ => vec![Value::Null],
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_host_read_opens_no_write_session_and_leaves_the_queue() -> Result<()> {
    let sandbox = process_env(ProcessEnv::daemon());
    let alpha = sandbox.data_root("alpha-root");
    seed_root(&alpha)?;
    sandbox.write_registry_entries(&[("alpha", alpha.as_path())]);
    let runtime_root = tempfile::tempdir()?;
    let out = runtime_root.path().join("bundle.tar.gz");

    let streams: Vec<&str> = HOST_METHODS
        .iter()
        .filter(|sig| sig.kind == "stream")
        .map(|sig| sig.name)
        .collect();
    assert_eq!(
        streams,
        ["events.subscribe"],
        "the observer holds the one stream"
    );
    let reads: Vec<&'static str> = HOST_METHODS
        .iter()
        .filter(|sig| sig.kind == "read")
        .map(|sig| sig.name)
        .collect();

    let mut opts = RuntimeOpts::headless(None);
    opts.spawn_queue_worker = true;
    opts.runtime_dir = Some(runtime_root.path().to_path_buf());
    let runtime = DaemonRuntime::start(opts).await?;
    let sock = runtime.control_sock.path.clone();
    let repl_handle = tokio::task::spawn_blocking(|| -> Result<()> { Ok(()) });

    let driver = tokio::spawn(async move {
        let mut observer = subscribe_live(&sock).await?;
        let (mut reader, mut writer) = connect(&sock).await?;
        let mut id = 10;

        let queue_before = call(&mut reader, &mut writer, 2, "queue.list", Value::Null).await?;
        for name in &reads {
            for params in read_calls(name, &out) {
                id += 1;
                call(&mut reader, &mut writer, id, name, params).await?;
            }
        }
        let queue_after = call(&mut reader, &mut writer, 3, "queue.list", Value::Null).await?;
        assert_eq!(queue_after, queue_before, "a read left the queue changed");
        assert!(
            out.is_file(),
            "diagnose.run wrote its bundle at {}",
            out.display()
        );

        let plan = call(
            &mut reader,
            &mut writer,
            4,
            "corpus.rebuild",
            json!({ "dry_run": true, "library": "alpha" }),
        )
        .await?;
        let plan_id = plan["plan_id"]
            .as_str()
            .context("the dry run returns a plan id")?
            .to_string();
        call(
            &mut reader,
            &mut writer,
            5,
            "corpus.rebuild",
            json!({ "plan_id": plan_id, "yes": true, "library": "alpha" }),
        )
        .await?;

        let deadline = tokio::time::sleep(Duration::from_secs(20));
        tokio::pin!(deadline);
        let mut availability: Vec<bool> = Vec::new();
        loop {
            tokio::select! {
                _ = &mut deadline => panic!(
                    "no library.changed after the closing write; mcp.availability so far: \
                     {availability:?}"
                ),
                frame = recv(&mut observer) => {
                    let frame = frame?;
                    match frame["params"]["channel"].as_str() {
                        Some("mcp.availability") => availability.push(
                            frame["params"]["value"]["paused"]
                                .as_bool()
                                .context("mcp.availability carries paused")?,
                        ),
                        Some("library.changed") => break,
                        _ => {}
                    }
                }
            }
        }
        assert_eq!(
            availability,
            Vec::<bool>::new(),
            "a read among {reads:?} or the dry run before the closing write opened a session",
        );

        send(
            &mut writer,
            r#"{"jsonrpc":"2.0","id":99,"method":"daemon.shutdown"}"#,
        )
        .await?;
        let _ = recv(&mut reader).await?;
        Ok::<(), eyre::Report>(())
    });

    join_with_deadline(runtime, repl_handle, driver).await
}
