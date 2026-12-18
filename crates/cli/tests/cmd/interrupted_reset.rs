// SPDX-License-Identifier: Apache-2.0

//! A vector reset whose daemon is killed mid-embed is failed when the
//! daemon comes back, and the step its failure names finishes it.
//!
//! The reset runs as a queue job. Its first embed request is held on
//! the test's own [`EmbedStub`] — every source carries
//! `EmbedStub::HOLD_MARKER` — and the daemon's whole process group is
//! sent `SIGKILL` while the request is parked, so the queue document
//! keeps the job `running` and the store is left as the reset left it:
//! stamps cleared, the table dropped, the items demoted. A daemon
//! started on the same root must serve the library, fail the job
//! rather than run it again unattended, and name the reset that
//! rebuilds the store; that reset, run as the hint says, must succeed.

#![cfg(unix)]

use std::path::Path;
use std::time::{Duration, Instant};

use bookrack_corpus::{
    CHUNK_VERSION_KEY, Corpus, EMBED_MODEL_KEY, NORMALIZE_VERSION_KEY, VECTOR_DIM_KEY,
};
use bookrack_test_support::{DaemonProcess, EmbedStub, Sandbox, bookrack_cmd};
use serde_json::Value;
use tokio::process::Command;

/// The name the sandbox's data root is registered under.
const LIBRARY: &str = "main";

/// How long the held reset's embed request may take to park.
const PARK_WITHIN: Duration = Duration::from_secs(30);

fn client_cmd(sandbox: &Sandbox, stub: &EmbedStub, args: &[&str]) -> Command {
    let mut cmd = Command::from(
        bookrack_cmd!(sandbox)
            .library(LIBRARY)
            .ollama_url(stub.url())
            .build(),
    );
    cmd.args(args);
    cmd
}

/// Run one client command and return its exit code, stdout and stderr.
async fn client(
    sandbox: &Sandbox,
    stub: &EmbedStub,
    args: &[&str],
) -> (Option<i32>, String, String) {
    let output = client_cmd(sandbox, stub, args)
        .output()
        .await
        .expect("run the bookrack client");
    (
        output.status.code(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

async fn client_json(sandbox: &Sandbox, stub: &EmbedStub, args: &[&str]) -> Value {
    let mut full = vec!["--json"];
    full.extend_from_slice(args);
    let (code, stdout, stderr) = client(sandbox, stub, &full).await;
    assert_eq!(code, Some(0), "{args:?} failed: {stderr}");
    serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("{args:?} is not JSON ({e}): {stdout}"))
}

/// Start `bookrack run` on the sandbox against `stub`, and wait until
/// it answers on the control plane.
async fn start_daemon(sandbox: &Sandbox, stub: &EmbedStub) -> DaemonProcess {
    let daemon_cmd = client_cmd(sandbox, stub, &["run"]);
    let daemon = DaemonProcess::spawn(daemon_cmd)
        .expect("spawn bookrack run")
        .wait_ready(&sandbox.tty_lock_path(), Duration::from_secs(30))
        .await
        .expect("bookrack run did not become ready");
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let (code, _, stderr) = client(sandbox, stub, &["queue", "list"]).await;
        if code == Some(0) {
            return daemon;
        }
        assert!(
            Instant::now() < deadline,
            "the daemon never answered queue.list: {stderr}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// A source whose every paragraph carries the hold marker.
fn write_held_source(dir: &Path, tag: &str) -> String {
    let marker = EmbedStub::HOLD_MARKER;
    let path = dir.join(format!("held-ledger-{tag}.txt"));
    std::fs::write(
        &path,
        format!(
            "Chapter One\n\n\
             The synthetic narrator opened the {marker} ledger numbered {tag} and \
             began to count the fictional weights it described, one entry at a time.\n\n\
             Chapter Two\n\n\
             On the second day the {marker} ledger grew a column of colours, which the \
             narrator sorted from dull to bright before closing the book.\n"
        ),
    )
    .expect("write a source");
    path.display().to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reset_killed_mid_embed_is_failed_on_restart_and_finished_by_its_hint() {
    let sandbox = Sandbox::new();
    let root = sandbox.name_data_dir(LIBRARY);
    let stub = EmbedStub::start();
    let daemon = start_daemon(&sandbox, &stub).await;
    for tag in ["one", "two"] {
        let source = write_held_source(&sandbox.inputs(), tag);
        let (code, _, stderr) = client(&sandbox, &stub, &["ingest", &source]).await;
        assert_eq!(code, Some(0), "ingest {tag}: {stderr}");
    }

    let hold = stub.hold_marked();
    let reset = tokio::spawn(client_cmd(&sandbox, &stub, &["vectors", "reset", "--yes"]).output());
    assert!(
        tokio::task::block_in_place(|| hold.wait_parked(1, PARK_WITHIN)),
        "the reset never reached its embed"
    );
    // A daemon still running at a zero deadline is killed with its
    // group and reaped; that its exit is not a clean one is the point.
    assert!(
        daemon.exit_within(Duration::ZERO).await.is_err(),
        "the daemon was killed, not stopped"
    );
    drop(hold);
    let waited = tokio::time::timeout(Duration::from_secs(30), reset)
        .await
        .expect("the client waiting on the reset ends once its daemon is gone")
        .expect("join the client")
        .expect("run the client");
    assert_ne!(
        waited.status.code(),
        Some(0),
        "a reset whose daemon was killed did not finish: {}",
        String::from_utf8_lossy(&waited.stderr)
    );

    let daemon = start_daemon(&sandbox, &stub).await;
    let listing = client_json(&sandbox, &stub, &["queue", "list"]).await;
    let row = listing["jobs"]
        .as_array()
        .and_then(|jobs| {
            jobs.iter()
                .find(|job| job["op"]["type"].as_str() == Some("vectors_reset"))
        })
        .unwrap_or_else(|| panic!("no reset job: {listing}"));
    assert_eq!(row["state"], "failed", "{row}");
    let hint = row["problem"]["hint"]
        .as_str()
        .unwrap_or_else(|| panic!("the failure names a next step: {row}"));
    assert!(
        hint.contains(&format!("bookrack vectors reset --library {LIBRARY}")),
        "{hint}"
    );

    let rebuilt = client_json(&sandbox, &stub, &["vectors", "reset", "--yes"]).await;
    assert_eq!(rebuilt["intakes_reembedded"], 2, "{rebuilt}");
    assert_eq!(rebuilt["library"], LIBRARY, "{rebuilt}");
    let corpus = Corpus::open_read_only(&root.join("corpus.db")).expect("open the corpus");
    for key in [
        EMBED_MODEL_KEY,
        VECTOR_DIM_KEY,
        CHUNK_VERSION_KEY,
        NORMALIZE_VERSION_KEY,
    ] {
        assert!(
            corpus.meta_get(key).expect("read a stamp").is_some(),
            "the reset left {key} unstamped"
        );
    }
    let hits = client_json(&sandbox, &stub, &["search", "ledger"]).await;
    assert!(
        hits["items"]
            .as_array()
            .is_some_and(|items| !items.is_empty()),
        "a search after the reset finds the books: {hits}"
    );

    daemon
        .stop(Duration::from_secs(10))
        .await
        .expect("daemon stops on SIGTERM");
}
