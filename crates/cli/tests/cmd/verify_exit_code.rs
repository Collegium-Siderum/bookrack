// SPDX-License-Identifier: Apache-2.0

//! `bookrack verify` judges the report it prints. A finding that says a
//! store is damaged, that an intake row names a file that is gone, or
//! that derived data has lost its intake row exits 1; a library whose
//! stores read back and whose files are in place exits 0.
//!
//! Several libraries on one daemon make each test discriminate: the
//! libraries differ in exactly one fact — a file present or gone, a
//! store at the version this build reads or not — so two exit codes
//! that agree mean the verdict ignored that fact.
//!
//! The embedder probe on the daemon's startup path is answered by
//! [`EmbedStub`], so no Ollama daemon is required.

#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::time::Duration;

use bookrack_catalog::{Catalog, NewIntake};
use bookrack_core::ItemKind;
use bookrack_corpus::Corpus;
use bookrack_refs::Refs;
use bookrack_test_support::{DaemonProcess, EmbedStub, Sandbox, bookrack_cmd};
use serde_json::Value;
use tokio::process::Command;

const STORED_PATH: &str = "aa/bb/source.txt";

/// Both book stores and one intake row whose `stored_path` is
/// `STORED_PATH`; the file itself is written only when `file_present`.
fn books_with_one_intake(root: &Path, file_present: bool) {
    let mut catalog =
        Catalog::open_for_write_unbacked(&root.join("catalog.db")).expect("open the catalog");
    let intake_id = catalog
        .register_intake(ItemKind::Book, &NewIntake::new("sha-1"))
        .expect("register an intake")
        .into_intake()
        .intake_id;
    catalog
        .set_stored_path(ItemKind::Book, intake_id, STORED_PATH)
        .expect("record the stored path");
    drop(catalog);
    drop(Corpus::open_for_write(&root.join("corpus.db")).expect("open the corpus"));
    if file_present {
        let file = root.join("books").join(STORED_PATH);
        std::fs::create_dir_all(file.parent().expect("parent")).expect("books dir");
        std::fs::write(&file, b"source bytes").expect("write the stored file");
    }
}

/// Both paper stores and one paper intake whose `stored_path` is an
/// absolute path under `papers/`, the shape glean records; the file
/// itself is written only when `file_present`.
fn papers_with_one_intake(root: &Path, file_present: bool) {
    let mut catalog = Catalog::open_for_write_unbacked(&root.join("papers_catalog.db"))
        .expect("open the papers catalog");
    let intake_id = catalog
        .register_intake(ItemKind::Paper, &NewIntake::new("sha-paper"))
        .expect("register a paper")
        .into_intake()
        .intake_id;
    let envelope = root.join("papers").join("paper-envelope.json");
    catalog
        .set_stored_path(
            ItemKind::Paper,
            intake_id,
            envelope.to_string_lossy().as_ref(),
        )
        .expect("record the stored path");
    drop(catalog);
    drop(Corpus::open_for_write(&root.join("papers_corpus.db")).expect("open the papers corpus"));
    if file_present {
        std::fs::create_dir_all(envelope.parent().expect("parent")).expect("papers dir");
        std::fs::write(&envelope, b"{}").expect("write the envelope");
    }
}

/// Spawn `bookrack run`, which mounts every registered library, and
/// wait for its lock.
async fn spawn_daemon(sandbox: &Sandbox) -> DaemonProcess {
    let mut daemon_cmd = Command::from(
        bookrack_cmd!(sandbox)
            .ollama_url(EmbedStub::shared().url())
            .build(),
    );
    daemon_cmd.arg("run");
    DaemonProcess::spawn(daemon_cmd)
        .expect("spawn bookrack run")
        .wait_ready(&sandbox.tty_lock_path(), Duration::from_secs(20))
        .await
        .expect("bookrack run did not become ready")
}

async fn stop_daemon(daemon: DaemonProcess) {
    daemon
        .stop(Duration::from_secs(5))
        .await
        .expect("daemon stops on SIGTERM");
}

/// Run one `bookrack` invocation; returns the exit code, stdout, and
/// stderr.
async fn run_verify(sandbox: &Sandbox, args: &[&str]) -> (Option<i32>, String, String) {
    let output = Command::from(bookrack_cmd!(sandbox).build())
        .args(args)
        .output()
        .await
        .expect("run bookrack verify");
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    (output.status.code(), stdout, stderr)
}

/// The `--json` report for `library`, with its exit code.
async fn json_report(sandbox: &Sandbox, library: &str) -> (Option<i32>, Value) {
    let (code, stdout, _) = run_verify(sandbox, &["--json", "--library", library, "verify"]).await;
    let report: Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("--json output is not JSON ({e}): {stdout}"));
    (code, report)
}

#[tokio::test]
async fn verify_exits_one_on_a_missing_intake_file_and_zero_on_a_whole_library() {
    let sandbox = Sandbox::new();
    let whole = sandbox.data_root("whole-root");
    let torn = sandbox.data_root("torn-root");
    let torn_papers = sandbox.data_root("torn-papers-root");
    books_with_one_intake(&whole, true);
    papers_with_one_intake(&whole, true);
    books_with_one_intake(&torn, false);
    papers_with_one_intake(&torn, true);
    books_with_one_intake(&torn_papers, true);
    papers_with_one_intake(&torn_papers, false);
    sandbox.write_registry_entries(&[
        ("whole", whole.as_path()),
        ("torn", torn.as_path()),
        ("torn-papers", torn_papers.as_path()),
    ]);
    let daemon = spawn_daemon(&sandbox).await;

    // The control: a library whose stores read back and whose files
    // are on disk, on both sides.
    let (code, stdout, stderr) = run_verify(&sandbox, &["--library", "whole", "verify"]).await;
    assert_eq!(
        code,
        Some(0),
        "a whole library must exit 0: stdout={stdout} stderr={stderr}"
    );

    // The finding: the same rows, the book's file gone.
    let (code, stdout, stderr) = run_verify(&sandbox, &["--library", "torn", "verify"]).await;
    assert_eq!(
        code,
        Some(1),
        "a missing intake file must exit 1: stdout={stdout} stderr={stderr}"
    );
    assert!(
        stdout.contains("intake 1"),
        "the report must name the intake whose file is missing: {stdout}"
    );
    assert!(
        !stderr.lines().any(|l| l.starts_with("bookrack:")),
        "the report is the failure surface; the reporter must add no line: {stderr}"
    );

    // `--json` keeps the wire shape on stdout and the verdict in the
    // exit code, so a script can have both.
    let (code, report) = json_report(&sandbox, "torn").await;
    assert_eq!(
        code,
        Some(1),
        "the verdict does not depend on the output mode"
    );
    assert_eq!(
        report["missing_intake_files"],
        serde_json::json!([1]),
        "{report}"
    );

    // The paper side: the same rows, the paper's file gone.
    let (code, stdout, stderr) =
        run_verify(&sandbox, &["--library", "torn-papers", "verify"]).await;
    assert_eq!(
        code,
        Some(1),
        "a missing paper file must exit 1: stdout={stdout} stderr={stderr}"
    );
    let papers_at = stdout
        .find("papers_catalog.db:")
        .unwrap_or_else(|| panic!("the report has no paper section: {stdout}"));
    let finding_at = stdout
        .find("1 missing under papers/:")
        .unwrap_or_else(|| panic!("the report does not name the missing paper: {stdout}"));
    assert!(
        finding_at > papers_at,
        "the missing paper is reported outside the paper section: {stdout}"
    );
    assert!(
        stdout[..papers_at].contains("every stored_path is present on disk"),
        "the book side of the same library was reported as damaged: {stdout}"
    );
    let (code, report) = json_report(&sandbox, "torn-papers").await;
    assert_eq!(code, Some(1), "{report}");
    assert_eq!(
        report["papers"]["missing_intake_files"],
        serde_json::json!([1]),
        "{report}"
    );
    assert_eq!(
        report["missing_intake_files"],
        serde_json::json!([]),
        "{report}"
    );

    stop_daemon(daemon).await;
}

/// A corpus partition, under the corpus at `corpus_db`, for an intake
/// the matching catalog holds no row for.
fn orphan_partition(corpus_db: &Path, intake_id: i64) {
    let mut corpus = Corpus::open_for_write(corpus_db).expect("open the corpus");
    corpus
        .allocate_partition(intake_id)
        .expect("allocate the partition");
}

#[tokio::test]
async fn verify_exits_one_on_derived_data_whose_intake_is_gone() {
    let sandbox = Sandbox::new();
    let whole = sandbox.data_root("whole-root");
    let orphaned = sandbox.data_root("orphaned-root");
    let orphaned_papers = sandbox.data_root("orphaned-papers-root");
    for root in [&whole, &orphaned, &orphaned_papers] {
        books_with_one_intake(root, true);
        papers_with_one_intake(root, true);
    }
    orphan_partition(&orphaned.join("corpus.db"), 4);
    orphan_partition(&orphaned_papers.join("papers_corpus.db"), 3);
    sandbox.write_registry_entries(&[
        ("whole", whole.as_path()),
        ("orphaned", orphaned.as_path()),
        ("orphaned-papers", orphaned_papers.as_path()),
    ]);
    let daemon = spawn_daemon(&sandbox).await;

    // The control: the same rows, every partition owned by an intake.
    let (code, stdout, stderr) = run_verify(&sandbox, &["--library", "whole", "verify"]).await;
    assert_eq!(
        code,
        Some(0),
        "a library whose derived data all has an intake must exit 0: \
         stdout={stdout} stderr={stderr}"
    );

    // The finding: one partition on the book side with no intake row.
    let (code, stdout, stderr) = run_verify(&sandbox, &["--library", "orphaned", "verify"]).await;
    assert_eq!(
        code,
        Some(1),
        "a partition whose intake is gone must exit 1: stdout={stdout} stderr={stderr}"
    );
    let papers_at = stdout
        .find("papers_catalog.db:")
        .unwrap_or_else(|| panic!("the report has no paper section: {stdout}"));
    let finding_at = stdout
        .find("corpus partitions: 1 with no intake")
        .unwrap_or_else(|| panic!("the report does not name the partition: {stdout}"));
    assert!(
        finding_at < papers_at && stdout[finding_at..papers_at].contains("intake 4"),
        "the partition is not reported, by id, in the book section: {stdout}"
    );
    let (code, report) = json_report(&sandbox, "orphaned").await;
    assert_eq!(code, Some(1), "{report}");
    assert_eq!(
        report["orphan_corpus_partitions"],
        serde_json::json!([4]),
        "{report}"
    );
    assert_eq!(
        report["papers"]["orphan_corpus_partitions"],
        serde_json::json!([]),
        "{report}"
    );

    // The paper side: the same finding under `papers`.
    let (code, stdout, stderr) =
        run_verify(&sandbox, &["--library", "orphaned-papers", "verify"]).await;
    assert_eq!(
        code,
        Some(1),
        "a paper partition whose intake is gone must exit 1: stdout={stdout} stderr={stderr}"
    );
    let papers_at = stdout
        .find("papers_catalog.db:")
        .unwrap_or_else(|| panic!("the report has no paper section: {stdout}"));
    assert!(
        stdout[papers_at..].contains("corpus partitions: 1 with no intake")
            && stdout[papers_at..].contains("intake 3")
            && !stdout[..papers_at].contains("with no intake"),
        "the paper partition is not reported in the paper section alone: {stdout}"
    );
    let (code, report) = json_report(&sandbox, "orphaned-papers").await;
    assert_eq!(code, Some(1), "{report}");
    assert_eq!(
        report["papers"]["orphan_corpus_partitions"],
        serde_json::json!([3]),
        "{report}"
    );

    stop_daemon(daemon).await;
}

#[tokio::test]
async fn verify_judges_a_root_holding_only_a_reference_store() {
    let sandbox = Sandbox::new();
    let readable = sandbox.data_root("reference-root");
    let behind = sandbox.data_root("reference-behind-root");
    let stores = |root: &PathBuf| {
        drop(
            Refs::open_for_write(&root.join("reference.db"), &root.join("backup"))
                .expect("create reference.db"),
        );
    };
    stores(&readable);
    stores(&behind);
    sandbox.write_registry_entries(&[
        ("reference", readable.as_path()),
        ("reference-behind", behind.as_path()),
    ]);
    let daemon = spawn_daemon(&sandbox).await;

    // The control: the store this build reads, and nothing else.
    let (code, stdout, stderr) = run_verify(&sandbox, &["--library", "reference", "verify"]).await;
    assert_eq!(
        code,
        Some(0),
        "a root holding a readable reference.db must exit 0: stdout={stdout} stderr={stderr}"
    );
    assert!(
        stdout.contains("books:\n  not in use"),
        "the book side of a reference-only root is not reported as unused: {stdout}"
    );
    assert!(
        !stdout.contains("is present)"),
        "the report claims a store that is not on disk: {stdout}"
    );
    let (code, report) = json_report(&sandbox, "reference").await;
    assert_eq!(code, Some(0), "{report}");
    assert_eq!(report["not_initialised"], false, "{report}");
    assert_eq!(report["reference_schema_ok"], true, "{report}");

    // The finding: the same store at a version the read path refuses.
    // The version is rewritten under the running daemon: mounting the
    // library migrates a store that is behind, so one that still is can
    // only have fallen behind afterwards.
    let conn =
        bookrack_dbkit::open_production(&behind.join("reference.db")).expect("open reference.db");
    conn.pragma_update(None, "user_version", 0)
        .expect("stamp an older version");
    drop(conn);
    let (code, stdout, stderr) =
        run_verify(&sandbox, &["--library", "reference-behind", "verify"]).await;
    assert_eq!(
        code,
        Some(1),
        "an unreadable reference.db must exit 1: stdout={stdout} stderr={stderr}"
    );
    assert!(
        stdout.contains("found user_version 0"),
        "the report does not carry the refusal: {stdout}"
    );

    stop_daemon(daemon).await;
}
