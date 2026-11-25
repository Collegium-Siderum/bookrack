// SPDX-License-Identifier: Apache-2.0

//! Integration test for the pipeline-run lifecycle around
//! `bookrack distill build`: an invocation must open a `distill_build`
//! row in the catalog's `pipeline_runs` registry, stamp its id onto
//! every `book_distill_audit` row the invocation writes, close the run
//! with a terminal status, and refresh the rollup.
//!
//! The entry point is the `bookrack` binary, run as a child against a
//! library registered in a sandbox and named with `--library`, so
//! configuration resolution runs for real against a throwaway data
//! root.

#![cfg(unix)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use bookrack_catalog::{Catalog, GATE_STATUS_FAIL, GATE_STATUS_PASS};
use bookrack_test_support::fixtures::{DISTILL_TINY_BOOK_TOML, DISTILL_TINY_SOURCE};
use bookrack_test_support::{Sandbox, bookrack_cmd};

fn seed_book_dir(root: &Path, slug: &str) -> PathBuf {
    let book_dir = root.join("reference").join(slug);
    fs::create_dir_all(&book_dir).expect("mkdir");
    let toml = DISTILL_TINY_BOOK_TOML.replace("\"tiny\"", &format!("\"{slug}\""));
    fs::write(book_dir.join("book.toml"), toml).expect("write book.toml");
    fs::write(book_dir.join("source.md"), DISTILL_TINY_SOURCE).expect("write source.md");
    book_dir
}

/// The library every test here builds into.
const LIBRARY: &str = "main";

/// A sandbox with its data root registered as [`LIBRARY`], and that
/// root.
fn library() -> (Sandbox, PathBuf) {
    let sandbox = Sandbox::new();
    let root = sandbox.name_data_dir(LIBRARY);
    (sandbox, root)
}

/// Run `distill build` on `books` with `flags` through the binary,
/// failing with its stderr when it exits non-zero.
async fn distill_build(sandbox: &Sandbox, books: &[&Path], flags: &[&str]) -> eyre::Result<()> {
    let out = tokio::process::Command::from(bookrack_cmd!(sandbox).library(LIBRARY).build())
        .args(["distill", "build"])
        .args(books)
        .args(flags)
        .stdin(Stdio::null())
        .output()
        .await?;
    if out.status.success() {
        Ok(())
    } else {
        Err(eyre::eyre!(
            "distill build exited {:?}: {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        ))
    }
}

fn catalog_path(root: &Path) -> PathBuf {
    root.join("catalog.db")
}

#[tokio::test]
async fn distill_build_writes_audit_with_pipeline_run_id() {
    let (sandbox, root) = library();
    let book_dir = seed_book_dir(root.as_path(), "tiny");

    distill_build(&sandbox, &[&book_dir], &[])
        .await
        .expect("build");

    let catalog =
        Catalog::open_for_write_unbacked(&catalog_path(root.as_path())).expect("open catalog");
    let runs = catalog
        .list_pipeline_runs(Some("distill_build"), None)
        .expect("list runs");
    assert_eq!(runs.len(), 1, "one build invocation registers one run");
    let run = &runs[0];
    assert_eq!(run.status.as_deref(), Some("ok"));
    assert!(run.finished_at.is_some(), "a closed run stamps finished_at");
    assert_eq!(
        run.library_root.as_deref(),
        root.as_path().to_str(),
        "the run is attributed to the data root that owns catalog.db",
    );

    let rows = catalog
        .distill_audits_for_book("tiny")
        .expect("read audits");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].gate_status, GATE_STATUS_PASS);
    assert_eq!(
        rows[0].pipeline_run_id.as_deref(),
        Some(run.pipeline_run_id.as_str()),
        "the audit row must carry the run id the build opened",
    );

    let summary = catalog
        .pipeline_run_summary(&run.pipeline_run_id)
        .expect("read rollup")
        .expect("rollup row present");
    assert_eq!(summary.n_books, 1);
    assert_eq!(summary.n_papers, 0);
}

#[tokio::test]
async fn one_invocation_opens_one_run_for_all_books() {
    let (sandbox, root) = library();
    let alpha = seed_book_dir(root.as_path(), "alpha");
    let beta = seed_book_dir(root.as_path(), "beta");

    distill_build(&sandbox, &[&alpha, &beta], &[])
        .await
        .expect("build");

    let catalog =
        Catalog::open_for_write_unbacked(&catalog_path(root.as_path())).expect("open catalog");
    let runs = catalog
        .list_pipeline_runs(Some("distill_build"), None)
        .expect("list runs");
    assert_eq!(runs.len(), 1, "the run is per invocation, not per book");
    let run_id = runs[0].pipeline_run_id.as_str();

    for slug in ["alpha", "beta"] {
        let rows = catalog.distill_audits_for_book(slug).expect("read audits");
        assert_eq!(rows.len(), 1, "{slug} writes one audit row");
        assert_eq!(
            rows[0].pipeline_run_id.as_deref(),
            Some(run_id),
            "{slug} must share the invocation's run id",
        );
    }

    let summary = catalog
        .pipeline_run_summary(run_id)
        .expect("read rollup")
        .expect("rollup row present");
    assert_eq!(summary.n_books, 2, "the rollup counts both books");
}

#[tokio::test]
async fn failed_build_closes_the_run_with_error_status() {
    let (sandbox, root) = library();
    let book_dir = seed_book_dir(root.as_path(), "tiny");

    // An out-of-range threshold trips the retention guard's validity
    // check, so the build bails after the audit row lands.
    let err = distill_build(&sandbox, &[&book_dir], &["--retention-threshold", "1.5"])
        .await
        .expect_err("retention must fail");
    let msg = format!("{err:#}");
    assert!(
        msg.contains("threshold"),
        "the run must fail on the retention guard, not elsewhere: {msg}",
    );

    let catalog =
        Catalog::open_for_write_unbacked(&catalog_path(root.as_path())).expect("open catalog");
    let runs = catalog
        .list_pipeline_runs(Some("distill_build"), None)
        .expect("list runs");
    assert_eq!(runs.len(), 1, "a failed build still registers its run");
    let run = &runs[0];
    assert_eq!(
        run.status.as_deref(),
        Some("error"),
        "a build that bails closes its run as error, not ok",
    );
    assert!(run.finished_at.is_some(), "a failed run is still closed");

    let rows = catalog
        .distill_audits_for_book("tiny")
        .expect("read audits");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].gate_status, GATE_STATUS_FAIL);
    assert_eq!(
        rows[0].pipeline_run_id.as_deref(),
        Some(run.pipeline_run_id.as_str()),
        "the gate-failure row is attributed to the run like any other",
    );
}

#[tokio::test]
async fn dry_run_still_registers_the_run_and_stamps_the_audit_row() {
    let (sandbox, root) = library();
    let book_dir = seed_book_dir(root.as_path(), "tiny");
    // A preview records into a catalog that is already there. It does
    // not bring one into existence for the sake of its own bookkeeping,
    // so the fixture creates it rather than letting the dry run do it.
    drop(
        Catalog::open_for_write_unbacked(&catalog_path(root.as_path()))
            .expect("initialise catalog.db"),
    );

    distill_build(&sandbox, &[&book_dir], &["--dry-run"])
        .await
        .expect("dry-run build");

    let catalog =
        Catalog::open_for_write_unbacked(&catalog_path(root.as_path())).expect("open catalog");
    // The preview registers under its own command name, so a `runs`
    // listing never mistakes it for a build that wrote `reference.db`.
    let runs = catalog
        .list_pipeline_runs(Some("distill_dryrun"), None)
        .expect("list runs");
    assert_eq!(runs.len(), 1, "a dry run is an observation worth recording");
    let run = &runs[0];
    assert_eq!(run.status.as_deref(), Some("ok"));
    assert!(
        catalog
            .list_pipeline_runs(Some("distill_build"), None)
            .expect("list builds")
            .is_empty(),
        "a dry run must not register as a build",
    );

    let rows = catalog
        .distill_audits_for_book("tiny")
        .expect("read audits");
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].pipeline_run_id.as_deref(),
        Some(run.pipeline_run_id.as_str()),
    );
}

/// A `catalog.db` the preview would have to migrate before it could
/// record anything is left without a schema.
///
/// The fixture is an empty file, which reads as schema revision 0 and
/// so takes the same verdict an outdated database takes — without
/// pinning a historical schema into the test. The witness is that a
/// read-only open still finds no tables: a migrated file opens cleanly
/// there. Migration is forward-only and this door takes no backup, so
/// a command that reads a directory and prints a report could
/// otherwise move a library to a revision an older build can no longer
/// open, for the sake of one bookkeeping row.
#[tokio::test]
async fn a_dry_run_does_not_migrate_the_catalog_it_records_into() {
    let (sandbox, root) = library();
    let book_dir = seed_book_dir(root.as_path(), "tiny");
    fs::write(catalog_path(root.as_path()), b"").expect("seed an uninitialised catalog.db");

    distill_build(&sandbox, &[&book_dir], &["--dry-run"])
        .await
        .expect("a dry run proceeds whether or not it can record itself");

    let err = Catalog::open_read_only(&catalog_path(root.as_path()))
        .err()
        .expect("the dry run migrated catalog.db");
    assert!(
        matches!(err, bookrack_catalog::CatalogError::SchemaTooOld { .. }),
        "{err:?}"
    );
}

/// The peer of the test above: a real build still takes the door that
/// migrates. Deciding not to migrate for a preview must not turn into
/// refusing to migrate for the command that owns the write.
#[tokio::test]
async fn a_real_build_still_migrates_the_catalog() {
    let (sandbox, root) = library();
    let book_dir = seed_book_dir(root.as_path(), "tiny");
    fs::write(catalog_path(root.as_path()), b"").expect("seed an uninitialised catalog.db");

    distill_build(&sandbox, &[&book_dir], &[])
        .await
        .expect("build");

    let catalog = Catalog::open_read_only(&catalog_path(root.as_path()))
        .expect("a real build must have brought the catalog to this revision");
    assert_eq!(
        catalog
            .list_pipeline_runs(Some("distill_build"), None)
            .expect("list runs")
            .len(),
        1,
        "the migrated catalog carries the run the build opened",
    );
}

#[tokio::test]
async fn no_audit_write_opens_no_run() {
    let (sandbox, root) = library();
    let book_dir = seed_book_dir(root.as_path(), "tiny");

    distill_build(&sandbox, &[&book_dir], &["--no-audit-write"])
        .await
        .expect("build");

    assert!(
        !catalog_path(root.as_path()).exists(),
        "--no-audit-write must not open a run, and so must not create catalog.db",
    );
}
