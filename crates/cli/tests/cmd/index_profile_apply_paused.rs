// SPDX-License-Identifier: Apache-2.0

//! `bookrack index-profile apply` refuses a paused queue before it
//! writes anything.
//!
//! Apply queues each index action for the queue worker and waits for
//! it, and a paused worker pulls no job: run anyway, the declaration
//! would be written and the first action refused, leaving the library
//! declaring a profile none of whose actions ran. So the apply reads the
//! queue's pause flag before it renders the plan's execution, and a
//! paused queue refuses it with the declaration and the queue as they
//! were.
//!
//! The library holds one synthetic book ingested against [`EmbedStub`]
//! under the default model; the target profile declares the stub's
//! other model with an exhaustive scan, so its plan has work in it.

#![cfg(unix)]

use std::time::{Duration, Instant};

use bookrack_test_support::{DaemonProcess, EmbedStub, Sandbox, bookrack_cmd};
use serde_json::Value;
use tokio::process::Command;

const LIBRARY: &str = "main";
const PROFILE: &str = "scan-alternate-model";

fn profile_toml() -> String {
    format!(
        "schema_version = 1\n\
         name = \"{PROFILE}\"\n\
         description = \"The stub's second model with an exhaustive scan.\"\n\
         \n\
         [embed]\n\
         backend = \"ollama\"\n\
         model = \"{model}\"\n\
         dim = {dim}\n\
         \n\
         [ann]\n\
         kind = \"brute-force\"\n\
         num_partitions = 1\n\
         nprobes = 1\n\
         \n\
         [reranker]\n\
         kind = \"none\"\n",
        model = EmbedStub::ALTERNATE_MODEL,
        dim = EmbedStub::DIMENSION,
    )
}

const BOOK_TEXT: &str = "\
Chapter One

The synthetic surveyor unrolled the synthetic map and began to
measure. Every road on the map led to a fictional town, and every
fictional town had a fictional population.

Chapter Two

On the second day the map grew a legend. The legend listed rivers
instead of roads, and the surveyor ordered them from narrow to wide.
";

async fn client(sandbox: &Sandbox, args: &[&str]) -> (Option<i32>, String, String) {
    let output = Command::from(bookrack_cmd!(sandbox).library(LIBRARY).build())
        .args(args)
        .output()
        .await
        .expect("run the bookrack client");
    (
        output.status.code(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

#[tokio::test]
async fn apply_on_a_paused_queue_is_refused_before_it_declares_the_profile() {
    let sandbox = Sandbox::new();
    let root = sandbox.data_root(LIBRARY);
    let registry = sandbox.write_registry_entries(&[(LIBRARY, root.as_path())]);
    let profiles = registry
        .parent()
        .expect("the registry has a parent")
        .join("index-profiles");
    std::fs::create_dir_all(&profiles).expect("create the user profile directory");
    std::fs::write(profiles.join(format!("{PROFILE}.toml")), profile_toml())
        .expect("write the user profile");

    let mut daemon_cmd = Command::from(
        bookrack_cmd!(&sandbox)
            .ollama_url(EmbedStub::shared().url())
            .build(),
    );
    daemon_cmd.args(["--library", LIBRARY, "run"]);
    let daemon = DaemonProcess::spawn(daemon_cmd)
        .expect("spawn bookrack run")
        .wait_ready(&sandbox.tty_lock_path(), Duration::from_secs(30))
        .await
        .expect("bookrack run did not become ready");

    let book = sandbox.path().join("synthetic-survey.txt");
    std::fs::write(&book, BOOK_TEXT).expect("write the synthetic book");
    let book_arg = book.to_str().expect("utf-8 path");
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let (code, _, stderr) = client(&sandbox, &["ingest", book_arg]).await;
        if code == Some(0) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the fixture ingest never succeeded: {stderr}",
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let (code, _, stderr) = client(&sandbox, &["queue", "pause"]).await;
    assert_eq!(code, Some(0), "{stderr}");

    let (code, stdout, stderr) =
        client(&sandbox, &["index-profile", "apply", PROFILE, "--yes"]).await;
    assert_eq!(
        code,
        Some(2),
        "a paused queue refuses the apply: {stdout}{stderr}"
    );
    assert!(stderr.contains("queue paused"), "{stderr}");
    assert!(
        stderr.contains("bookrack queue resume"),
        "the refusal names the resume: {stderr}"
    );

    let (code, current, stderr) = client(&sandbox, &["index-profile", "current"]).await;
    assert_eq!(code, Some(0), "{stderr}");
    assert!(
        !current.contains(PROFILE),
        "the refused apply declared the profile: {current}"
    );
    let (code, listed, stderr) = client(&sandbox, &["--json", "queue", "list"]).await;
    assert_eq!(code, Some(0), "{stderr}");
    let listed: Value = serde_json::from_str(&listed).expect("queue list is JSON");
    let ops: Vec<&str> = listed["jobs"]
        .as_array()
        .expect("a jobs array")
        .iter()
        .filter_map(|job| job["op"]["type"].as_str())
        .collect();
    assert_eq!(ops, ["ingest"], "the refused apply queued a job: {listed}");

    daemon
        .stop(Duration::from_secs(10))
        .await
        .expect("daemon stops on SIGTERM");
}
