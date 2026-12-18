// SPDX-License-Identifier: Apache-2.0

//! A vector reset that fails tells the caller which rerun is the next
//! step.
//!
//! A failure while the reset re-embeds leaves finished items at
//! `Embedded` and the rest at `Extracted`, so the error's hint gains the
//! resumed rerun after whatever step the cause itself calls for. A
//! failure while the reset clears the side leaves no item waiting at
//! `Extracted`, so the hint gains the whole reset again instead. A
//! failure while the reset is being set up changed nothing — a resume
//! there would skip a reset that never ran — so its hint is left alone
//! and no run is registered.
//!
//! A library whose index profile declares a dimension the backend does
//! not produce is refused before the reset touches anything: the store,
//! the stamps, and the catalog are left exactly as they were, and the
//! refusal is caller input with no resume step.
//!
//! A job, a re-embed, a corpus rebuild, or a resumed reset that meets a
//! corpus chunked under another version is repaired by its own
//! pipeline's reset, and its failure's hint names that one. A stamps
//! reconcile refused on the same corpus names that reset too.
//!
//! The daemon reads its embedder URL from the process environment, so
//! the switch this file flips is the shared stub's and it relies on the
//! per-test process `cargo nextest` runs it in; under a plain
//! `cargo test` the flipped switch reaches every test in the binary.

#![cfg(unix)]

use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::Duration;

use bookrack_catalog::{Catalog, IntakeStatus};
use bookrack_config::{
    DEFAULT_EMBED_MODEL, LibraryKind, ManifestIdentitySeed, set_manifest_index_profile,
};
use bookrack_corpus::{
    CHUNK_VERSION_KEY, Corpus, EMBED_MODEL_KEY, NORMALIZE_VERSION_KEY, VECTOR_DIM_KEY,
};
use bookrack_index_profile::USER_PROFILE_DIR_NAME;
use bookrack_test_support::{EmbedFailure, EmbedStub, ProcessEnv, process_env};
use bookrack_vectors::ChunkReader;
use eyre::{ContextCompat, Result, eyre};
use serde_json::{Value, json};

use crate::common::{
    LIBRARY, Reader, Writer, build_opts, connect, join_with_deadline, recv, send, settle,
};

/// One pipeline's reset surface.
#[derive(Clone, Copy)]
struct Side {
    submit: &'static str,
    reset: &'static str,
    reembed: &'static str,
    rebuild: &'static str,
    reconcile: &'static str,
    catalog: &'static str,
    /// The corpus database the side's stamps live in.
    corpus: &'static str,
    /// The side's vector store directory.
    lancedb: &'static str,
    /// The `pipeline_runs.command` a reset registers under.
    reset_run: &'static str,
    kind: bookrack_core::ItemKind,
}

const BOOKS: Side = Side {
    submit: "ingest.submit",
    reset: "vectors.reset",
    reembed: "vectors.reembed",
    rebuild: "corpus.rebuild",
    reconcile: "stamps.reconcile",
    catalog: "catalog.db",
    kind: bookrack_core::ItemKind::Book,
    corpus: "corpus.db",
    lancedb: "lancedb",
    reset_run: "reset",
};

const PAPERS: Side = Side {
    submit: "glean.submit",
    reset: "papers.vectors_reset",
    reembed: "papers.vectors_reembed",
    rebuild: "papers.corpus_rebuild",
    reconcile: "papers.stamps_reconcile",
    catalog: "papers_catalog.db",
    kind: bookrack_core::ItemKind::Paper,
    corpus: "papers_corpus.db",
    lancedb: "lancedb_papers",
    reset_run: "papers_reset",
};

/// A dimension no stub-backed library can be built at: the stub answers
/// every model at [`EmbedStub::DIMENSION`].
const UNREACHABLE_DIM: u32 = 1024;

fn write_source(dir: &Path) -> Result<PathBuf> {
    let path = dir.join("synthetic-ledger.txt");
    std::fs::write(
        &path,
        "Chapter One\n\n\
         The synthetic narrator opened the synthetic ledger and began to \
         count. Every entry in the ledger described a fictional object, and \
         every fictional object had a fictional weight. Counting the weights \
         took the narrator most of the morning.\n\n\
         By noon the ledger was balanced. The narrator celebrated with a \
         fictional meal and recorded the celebration as a footnote.\n",
    )?;
    Ok(path)
}

async fn call(
    reader: &mut Reader,
    w: &mut Writer,
    id: u64,
    method: &str,
    params: Value,
) -> Result<Value> {
    let req = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
    send(w, &req.to_string()).await?;
    let resp = recv(reader).await?;
    settle(reader, w, resp).await
}

/// The `error` of a call that must fail.
async fn error_of(
    reader: &mut Reader,
    w: &mut Writer,
    id: u64,
    method: &str,
    params: Value,
) -> Result<Value> {
    let resp = call(reader, w, id, method, params).await?;
    if resp["error"].is_null() {
        return Err(eyre!("{method} was expected to fail: {resp}"));
    }
    Ok(resp["error"].clone())
}

/// Submit one source through `side` and wait for its job to be `done`.
async fn fill_one(reader: &mut Reader, w: &mut Writer, side: Side, path: &Path) -> Result<()> {
    let resp = call(
        reader,
        w,
        1,
        side.submit,
        json!({ "library": LIBRARY, "paths": [path] }),
    )
    .await?;
    let job = resp["result"]["job_ids"][0]
        .as_str()
        .with_context(|| format!("no job id: {resp}"))?
        .to_string();
    let deadline = std::time::Instant::now() + Duration::from_secs(40);
    loop {
        let listed = call(reader, w, 2, "queue.list", Value::Null).await?;
        let state = listed["result"]["jobs"]
            .as_array()
            .and_then(|rows| rows.iter().find(|row| row["id"].as_str() == Some(&job)))
            .and_then(|row| row["state"].as_str())
            .unwrap_or("missing")
            .to_string();
        match state.as_str() {
            "done" => return Ok(()),
            "failed" | "cancelled" | "missing" => {
                return Err(eyre!("the fixture job did not finish clean: {listed}"));
            }
            _ if std::time::Instant::now() > deadline => {
                return Err(eyre!("the fixture job is still {state}"));
            }
            _ => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    }
}

/// A brute-force profile declaring `model` at `dim`, in the per-user
/// profile file format.
fn profile_toml(name: &str, model: &str, dim: u32) -> String {
    format!(
        "schema_version = 1\n\
         name = \"{name}\"\n\
         description = \"A synthetic profile.\"\n\
         \n\
         [embed]\n\
         backend = \"ollama\"\n\
         model = \"{model}\"\n\
         dim = {dim}\n\
         \n\
         [ann]\n\
         kind = \"brute-force\"\n\
         num_partitions = 1\n\
         num_bits = 8\n\
         nprobes = 1\n\
         refine_factor = 1\n\
         \n\
         [reranker]\n\
         kind = \"none\"\n"
    )
}

/// Write a user profile beside the sandbox registry and point the
/// library at `root` to it. The reset handler resolves the reference
/// through the manifest at execution time, as `index-profile apply`
/// leaves it.
fn declare_profile(root: &Path, name: &str, model: &str, dim: u32) -> Result<()> {
    let sandbox = process_env(ProcessEnv::daemon());
    let dir = sandbox
        .registry_path()
        .parent()
        .context("the sandbox registry has a parent")?
        .join(USER_PROFILE_DIR_NAME);
    std::fs::create_dir_all(&dir)?;
    std::fs::write(
        dir.join(format!("{name}.toml")),
        profile_toml(name, model, dim),
    )?;
    set_manifest_index_profile(
        root,
        Some(name),
        ManifestIdentitySeed {
            name: "default",
            kind: &LibraryKind::Test,
            description: None,
            registered_uuid: None,
        },
    )?;
    Ok(())
}

/// Everything a reset could change on one side: the four index stamps,
/// how many intakes sit at each embed state, the persisted ANN
/// configuration, and the chunk count.
#[derive(Debug, PartialEq, Eq)]
struct SideState {
    stamps: [Option<String>; 4],
    embedded: usize,
    extracted: usize,
    ann_meta: Option<String>,
    chunks: usize,
}

async fn side_state(root: &Path, side: Side) -> Result<SideState> {
    let corpus = Corpus::open_read_only(&root.join(side.corpus))?;
    let mut stamps: [Option<String>; 4] = Default::default();
    for (slot, key) in stamps.iter_mut().zip([
        EMBED_MODEL_KEY,
        VECTOR_DIM_KEY,
        CHUNK_VERSION_KEY,
        NORMALIZE_VERSION_KEY,
    ]) {
        *slot = corpus.meta_get(key)?;
    }
    let catalog = Catalog::open_read_only(&root.join(side.catalog))?;
    let embedded = catalog
        .intakes_with_status(side.kind, IntakeStatus::Embedded)?
        .len();
    let extracted = catalog
        .intakes_with_status(side.kind, IntakeStatus::Extracted)?
        .len();
    let lancedb = root.join(side.lancedb);
    let ann_meta =
        std::fs::read_to_string(lancedb.join(bookrack_vectors::meta::META_FILENAME)).ok();
    let chunks = match ChunkReader::open(&lancedb).await? {
        Some(store) => store.count_rows().await?,
        None => 0,
    };
    Ok(SideState {
        stamps,
        embedded,
        extracted,
        ann_meta,
        chunks,
    })
}

fn reset_runs(root: &Path, side: Side) -> Result<usize> {
    Ok(Catalog::open_for_write_unbacked(&root.join(side.catalog))?
        .list_pipeline_runs(None, None)?
        .into_iter()
        .filter(|run| run.command == side.reset_run)
        .count())
}

async fn with_daemon<F, Fut>(body: F) -> Result<()>
where
    F: FnOnce(PathBuf, PathBuf) -> Fut + Send + 'static,
    Fut: Future<Output = Result<()>> + Send + 'static,
{
    process_env(ProcessEnv::daemon());
    let data_root = tempfile::tempdir()?;
    let runtime_root = tempfile::tempdir()?;
    let runtime = bookrack_runtime::DaemonRuntime::start(build_opts(
        data_root.path().into(),
        runtime_root.path().into(),
        true,
    ))
    .await?;
    let sock = runtime.control_sock.path.clone();
    let root = data_root.path().to_path_buf();
    let repl_handle = tokio::task::spawn_blocking(|| -> Result<()> { Ok(()) });
    let driver = tokio::spawn(async move {
        let result = body(sock.clone(), root).await;
        let (mut reader, mut w) = connect(&sock).await?;
        let _ = call(
            &mut reader,
            &mut w,
            u64::MAX,
            "daemon.shutdown",
            Value::Null,
        )
        .await?;
        result
    });
    join_with_deadline(runtime, repl_handle, driver).await
}

/// The embedder goes down partway through the pass. The envelope is
/// the one the same backend failure takes on a re-embed, a write with
/// no reset behind it — same code, summary, evidence, and retry
/// judgement — and its hint keeps that failure's own step first and
/// adds the resumed rerun after it.
async fn a_reset_interrupted_mid_pass_adds_the_resume_step(
    side: Side,
    sock: PathBuf,
    _root: PathBuf,
) -> Result<()> {
    let (mut r, mut w) = connect(&sock).await?;
    let sources = tempfile::tempdir()?;
    fill_one(&mut r, &mut w, side, &write_source(sources.path())?).await?;

    // The dimension probe is answered from a process-wide cache once
    // the daemon has made it, so the comparison write has to embed
    // chunk text for real: the re-embed execute leg does.
    let plan = call(
        &mut r,
        &mut w,
        3,
        side.reembed,
        json!({ "library": LIBRARY, "dry_run": true }),
    )
    .await?;
    let plan_id = plan["result"]["plan_id"]
        .as_str()
        .with_context(|| format!("no plan id: {plan}"))?
        .to_string();
    EmbedStub::shared().set_failure(EmbedFailure::Overloaded);
    let plain = error_of(
        &mut r,
        &mut w,
        4,
        side.reembed,
        json!({ "library": LIBRARY, "yes": true, "plan_id": plan_id }),
    )
    .await?;
    let reset = error_of(
        &mut r,
        &mut w,
        5,
        side.reset,
        json!({ "library": LIBRARY, "yes": true }),
    )
    .await?;
    EmbedStub::shared().set_failure(EmbedFailure::None);

    assert_eq!(reset["code"], plain["code"], "{reset} vs {plain}");
    assert_eq!(reset["message"], plain["message"], "{reset} vs {plain}");
    assert_eq!(reset["data"]["detail"], plain["data"]["detail"]);
    assert_eq!(reset["data"]["retryable"], plain["data"]["retryable"]);
    let own_step = plain["data"]["hint"]
        .as_str()
        .with_context(|| format!("the backend failure writes its own hint: {plain}"))?;
    let hint = reset["data"]["hint"]
        .as_str()
        .with_context(|| format!("no hint: {reset}"))?;
    assert!(
        hint.starts_with(own_step) && hint.len() > own_step.len(),
        "{}: the failure's own step comes first, the resume after it: {hint:?}",
        side.reset
    );
    assert!(hint.contains("--resume"), "{}: {hint:?}", side.reset);
    Ok(())
}

/// The reset cannot resolve its embedding configuration, so nothing
/// was changed: no resume is offered and no run is registered.
async fn a_reset_that_never_started_offers_no_resume(
    side: Side,
    sock: PathBuf,
    root: PathBuf,
) -> Result<()> {
    set_manifest_index_profile(
        &root,
        Some("no-such-profile"),
        ManifestIdentitySeed {
            name: "default",
            kind: &LibraryKind::Test,
            description: None,
            registered_uuid: None,
        },
    )?;
    let (mut r, mut w) = connect(&sock).await?;
    let err = error_of(
        &mut r,
        &mut w,
        1,
        side.reset,
        json!({ "library": LIBRARY, "yes": true }),
    )
    .await?;
    assert_eq!(
        err["code"].as_i64(),
        Some(-32602),
        "{}: an undefined profile is caller input: {err}",
        side.reset
    );
    let hint = err["data"]["hint"].as_str().unwrap_or_default();
    assert!(
        !hint.contains("--resume"),
        "{}: nothing ran, so there is nothing to resume: {err}",
        side.reset
    );
    assert_eq!(reset_runs(&root, side)?, 0, "{}", side.reset);
    Ok(())
}

/// Submit `path` through `side` and wait for its job to end; the row.
async fn submit_and_wait(
    reader: &mut Reader,
    w: &mut Writer,
    side: Side,
    path: &Path,
) -> Result<Value> {
    let resp = call(
        reader,
        w,
        5,
        side.submit,
        json!({ "library": LIBRARY, "paths": [path] }),
    )
    .await?;
    let job = resp["result"]["job_ids"][0]
        .as_str()
        .with_context(|| format!("no job id: {resp}"))?
        .to_string();
    let deadline = std::time::Instant::now() + Duration::from_secs(40);
    loop {
        let listed = call(reader, w, 6, "queue.list", Value::Null).await?;
        let row = listed["result"]["jobs"]
            .as_array()
            .and_then(|rows| rows.iter().find(|row| row["id"].as_str() == Some(&job)))
            .cloned()
            .with_context(|| format!("job {job} is not listed: {listed}"))?;
        match row["state"].as_str() {
            Some("done" | "failed" | "cancelled" | "skipped_duplicate") => return Ok(row),
            _ if std::time::Instant::now() > deadline => {
                return Err(eyre!("job {job} has not ended: {row}"));
            }
            _ => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    }
}

/// The side's corpus is stamped under another chunk version than this
/// build's, so the resubmitted source fails at the embed stage. Its
/// failure's hint names the reset of the pipeline the job ran in, the
/// one that re-chunks that corpus, and not the other pipeline's.
async fn a_job_meeting_another_chunk_stamp_names_its_pipelines_reset(
    side: Side,
    sock: PathBuf,
    root: PathBuf,
) -> Result<()> {
    let (mut r, mut w) = connect(&sock).await?;
    let sources = tempfile::tempdir()?;
    let source = write_source(sources.path())?;
    fill_one(&mut r, &mut w, side, &source).await?;
    Corpus::open_for_write(&root.join(side.corpus))?.meta_set(CHUNK_VERSION_KEY, "9999")?;

    let row = submit_and_wait(&mut r, &mut w, side, &source).await?;

    assert_eq!(row["state"], "failed", "{}: {row}", side.submit);
    let hint = row["problem"]["hint"].as_str().unwrap_or_default();
    let (own, other) = match side.kind {
        bookrack_core::ItemKind::Paper => (
            "`bookrack papers vectors reset --library <name>`",
            "`bookrack vectors reset",
        ),
        _ => (
            "`bookrack vectors reset --library <name>`",
            "`bookrack papers vectors reset",
        ),
    };
    assert!(
        hint.contains(own) && !hint.contains(other),
        "{}: the hint names another pipeline's repair: {row}",
        side.submit
    );
    assert!(!hint.contains("stamps reconcile"), "{}: {row}", side.submit);
    Ok(())
}

/// The re-embed execute leg finds the side's corpus stamped under
/// another chunk version and refuses before it embeds anything. The
/// refusal's hint names the reset of the pipeline the call wrote to,
/// and not the other pipeline's.
async fn a_reembed_meeting_another_chunk_stamp_names_its_pipelines_reset(
    side: Side,
    sock: PathBuf,
    root: PathBuf,
) -> Result<()> {
    let (mut r, mut w) = connect(&sock).await?;
    let sources = tempfile::tempdir()?;
    fill_one(&mut r, &mut w, side, &write_source(sources.path())?).await?;
    Corpus::open_for_write(&root.join(side.corpus))?.meta_set(CHUNK_VERSION_KEY, "9999")?;

    let plan = call(
        &mut r,
        &mut w,
        3,
        side.reembed,
        json!({ "library": LIBRARY, "dry_run": true }),
    )
    .await?;
    let plan_id = plan["result"]["plan_id"]
        .as_str()
        .with_context(|| format!("no plan id: {plan}"))?
        .to_string();
    let err = error_of(
        &mut r,
        &mut w,
        4,
        side.reembed,
        json!({ "library": LIBRARY, "yes": true, "plan_id": plan_id }),
    )
    .await?;

    let hint = err["data"]["hint"].as_str().unwrap_or_default();
    let (own, other) = match side.kind {
        bookrack_core::ItemKind::Paper => (
            "`bookrack papers vectors reset --library <name>`",
            "`bookrack vectors reset",
        ),
        _ => (
            "`bookrack vectors reset --library <name>`",
            "`bookrack papers vectors reset",
        ),
    };
    assert!(
        hint.contains(own) && !hint.contains(other),
        "{}: the hint names another pipeline's repair: {err}",
        side.reembed
    );
    Ok(())
}

/// The corpus rebuild's execute leg finds the side's corpus stamped
/// under another chunk version once the trees are rebuilt: stamping it
/// from the vectors on disk refuses, and so does re-embedding with
/// `include_vectors`. Either refusal's hint names the reset of the
/// pipeline the call wrote to, and not the other pipeline's.
async fn a_rebuild_meeting_another_chunk_stamp_names_its_pipelines_reset(
    side: Side,
    sock: PathBuf,
    root: PathBuf,
) -> Result<()> {
    let (mut r, mut w) = connect(&sock).await?;
    let sources = tempfile::tempdir()?;
    fill_one(&mut r, &mut w, side, &write_source(sources.path())?).await?;
    Corpus::open_for_write(&root.join(side.corpus))?.meta_set(CHUNK_VERSION_KEY, "9999")?;

    for include_vectors in [false, true] {
        let plan = call(
            &mut r,
            &mut w,
            3,
            side.rebuild,
            json!({ "library": LIBRARY, "dry_run": true, "include_vectors": include_vectors }),
        )
        .await?;
        let plan_id = plan["result"]["plan_id"]
            .as_str()
            .with_context(|| format!("no plan id: {plan}"))?
            .to_string();
        let err = error_of(
            &mut r,
            &mut w,
            4,
            side.rebuild,
            json!({ "library": LIBRARY, "yes": true, "plan_id": plan_id }),
        )
        .await?;

        let hint = err["data"]["hint"].as_str().unwrap_or_default();
        let (own, other) = match side.kind {
            bookrack_core::ItemKind::Paper => (
                "`bookrack papers vectors reset --library <name>`",
                "`bookrack vectors reset",
            ),
            _ => (
                "`bookrack vectors reset --library <name>`",
                "`bookrack papers vectors reset",
            ),
        };
        assert!(
            hint.contains(own) && !hint.contains(other),
            "{} (include_vectors {include_vectors}): the hint names another pipeline's repair: \
             {err}",
            side.rebuild
        );
    }
    Ok(())
}

/// A stamps reconcile finds the side's corpus stamped under another
/// chunk version and refuses before it writes. The refusal's hint names
/// the reset of the pipeline the call wrote to, and not the other
/// pipeline's, and does not send the caller back to the reconcile that
/// refused.
async fn a_reconcile_meeting_another_chunk_stamp_names_its_pipelines_reset(
    side: Side,
    sock: PathBuf,
    root: PathBuf,
) -> Result<()> {
    let (mut r, mut w) = connect(&sock).await?;
    let sources = tempfile::tempdir()?;
    fill_one(&mut r, &mut w, side, &write_source(sources.path())?).await?;
    Corpus::open_for_write(&root.join(side.corpus))?.meta_set(CHUNK_VERSION_KEY, "9999")?;

    let err = error_of(
        &mut r,
        &mut w,
        3,
        side.reconcile,
        json!({ "library": LIBRARY }),
    )
    .await?;

    assert_eq!(err["code"], json!(-32018), "{}: {err}", side.reconcile);
    let hint = err["data"]["hint"].as_str().unwrap_or_default();
    let (own, other) = match side.kind {
        bookrack_core::ItemKind::Paper => (
            "`bookrack papers vectors reset --library <name>`",
            "`bookrack vectors reset",
        ),
        _ => (
            "`bookrack vectors reset --library <name>`",
            "`bookrack papers vectors reset",
        ),
    };
    assert!(
        hint.contains(own) && !hint.contains(other),
        "{}: the hint names another pipeline's repair: {err}",
        side.reconcile
    );
    assert!(
        !hint.contains("stamps reconcile"),
        "{}: {err}",
        side.reconcile
    );
    assert_eq!(
        Corpus::open_read_only(&root.join(side.corpus))?.meta_get(CHUNK_VERSION_KEY)?,
        Some("9999".to_string()),
        "{}: the refused reconcile moved the stamp",
        side.reconcile
    );
    Ok(())
}

/// A resumed reset finds an item waiting at `Extracted` in a corpus
/// stamped under another chunk version, and stops before it embeds
/// anything. The failure's hint names the reset of the pipeline the
/// call wrote to, and not the other pipeline's, ahead of the resumed
/// rerun.
async fn a_resumed_reset_meeting_another_chunk_stamp_names_its_pipelines_reset(
    side: Side,
    sock: PathBuf,
    root: PathBuf,
) -> Result<()> {
    let (mut r, mut w) = connect(&sock).await?;
    let sources = tempfile::tempdir()?;
    fill_one(&mut r, &mut w, side, &write_source(sources.path())?).await?;
    {
        let catalog = Catalog::open_for_write_unbacked(&root.join(side.catalog))?;
        let waiting = catalog
            .intakes_with_status(side.kind, IntakeStatus::Embedded)?
            .first()
            .map(|intake| intake.intake_id)
            .with_context(|| format!("{}: nothing was filled", side.reset))?;
        catalog.set_intake_status(side.kind, waiting, IntakeStatus::Extracted)?;
    }
    Corpus::open_for_write(&root.join(side.corpus))?.meta_set(CHUNK_VERSION_KEY, "9999")?;

    let err = error_of(
        &mut r,
        &mut w,
        4,
        side.reset,
        json!({ "library": LIBRARY, "resume": true }),
    )
    .await?;

    let hint = err["data"]["hint"].as_str().unwrap_or_default();
    let (own, other) = match side.kind {
        bookrack_core::ItemKind::Paper => (
            "`bookrack papers vectors reset --library <name>`",
            "`bookrack vectors reset",
        ),
        _ => (
            "`bookrack vectors reset --library <name>`",
            "`bookrack papers vectors reset",
        ),
    };
    assert!(
        hint.contains(own) && !hint.contains(other),
        "{}: the hint names another pipeline's repair: {err}",
        side.reset
    );
    assert!(hint.contains("--resume"), "{}: {err}", side.reset);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_resumed_book_reset_meeting_another_chunk_stamp_names_the_book_reset() -> Result<()> {
    with_daemon(|sock, root| {
        a_resumed_reset_meeting_another_chunk_stamp_names_its_pipelines_reset(BOOKS, sock, root)
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_resumed_paper_reset_meeting_another_chunk_stamp_names_the_paper_reset() -> Result<()> {
    with_daemon(|sock, root| {
        a_resumed_reset_meeting_another_chunk_stamp_names_its_pipelines_reset(PAPERS, sock, root)
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_book_reembed_meeting_another_chunk_stamp_names_the_book_reset() -> Result<()> {
    with_daemon(|sock, root| {
        a_reembed_meeting_another_chunk_stamp_names_its_pipelines_reset(BOOKS, sock, root)
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_paper_reembed_meeting_another_chunk_stamp_names_the_paper_reset() -> Result<()> {
    with_daemon(|sock, root| {
        a_reembed_meeting_another_chunk_stamp_names_its_pipelines_reset(PAPERS, sock, root)
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_book_rebuild_meeting_another_chunk_stamp_names_the_book_reset() -> Result<()> {
    with_daemon(|sock, root| {
        a_rebuild_meeting_another_chunk_stamp_names_its_pipelines_reset(BOOKS, sock, root)
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_paper_rebuild_meeting_another_chunk_stamp_names_the_paper_reset() -> Result<()> {
    with_daemon(|sock, root| {
        a_rebuild_meeting_another_chunk_stamp_names_its_pipelines_reset(PAPERS, sock, root)
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_book_reconcile_meeting_another_chunk_stamp_names_the_book_reset() -> Result<()> {
    with_daemon(|sock, root| {
        a_reconcile_meeting_another_chunk_stamp_names_its_pipelines_reset(BOOKS, sock, root)
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_paper_reconcile_meeting_another_chunk_stamp_names_the_paper_reset() -> Result<()> {
    with_daemon(|sock, root| {
        a_reconcile_meeting_another_chunk_stamp_names_its_pipelines_reset(PAPERS, sock, root)
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_ingest_meeting_another_chunk_stamp_names_the_book_reset() -> Result<()> {
    with_daemon(|sock, root| {
        a_job_meeting_another_chunk_stamp_names_its_pipelines_reset(BOOKS, sock, root)
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_glean_meeting_another_chunk_stamp_names_the_paper_reset() -> Result<()> {
    with_daemon(|sock, root| {
        a_job_meeting_another_chunk_stamp_names_its_pipelines_reset(PAPERS, sock, root)
    })
    .await
}

/// Takes write permission off a directory, so nothing in it can be
/// removed, and gives it back when dropped.
struct ReadOnlyDir(PathBuf);

impl ReadOnlyDir {
    fn new(dir: &Path) -> Result<ReadOnlyDir> {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o555))?;
        let guard = ReadOnlyDir(dir.to_path_buf());
        let probe = dir.join(".write-probe");
        if std::fs::File::create(&probe).is_ok() {
            let _ = std::fs::remove_file(&probe);
            return Err(eyre!(
                "{} stayed writable: the fixture needs a user that directory permissions bind",
                dir.display()
            ));
        }
        Ok(guard)
    }
}

impl Drop for ReadOnlyDir {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
    }
}

fn intakes_at(root: &Path, side: Side, status: IntakeStatus) -> Result<usize> {
    Ok(Catalog::open_read_only(&root.join(side.catalog))?
        .intakes_with_status(side.kind, status)?
        .len())
}

/// The vector table cannot be removed, so the reset stops while it
/// clears the side, before any item is put back to `Extracted`: a
/// resume would find nothing to continue. The hint asks for the whole
/// reset again instead, and the whole reset then restores the side.
async fn a_reset_stopped_while_clearing_asks_for_the_whole_reset_again(
    side: Side,
    sock: PathBuf,
    root: PathBuf,
) -> Result<()> {
    let (mut r, mut w) = connect(&sock).await?;
    let sources = tempfile::tempdir()?;
    fill_one(&mut r, &mut w, side, &write_source(sources.path())?).await?;
    let table = root.join(side.lancedb).join("chunks.lance");
    let locked = ReadOnlyDir::new(&table)?;
    let err = error_of(
        &mut r,
        &mut w,
        3,
        side.reset,
        json!({ "library": LIBRARY, "yes": true }),
    )
    .await;
    drop(locked);
    let err = err?;

    assert_eq!(
        intakes_at(&root, side, IntakeStatus::Extracted)?,
        0,
        "{}: the reset stopped before it put an item back: {err}",
        side.reset
    );
    let hint = err["data"]["hint"].as_str().unwrap_or_default();
    assert!(
        !hint.contains("--resume"),
        "{}: the hint offers a resume that would find nothing to continue: {err}",
        side.reset
    );
    assert!(
        hint.contains("run the whole reset again"),
        "{}: {err}",
        side.reset
    );

    let resp = call(
        &mut r,
        &mut w,
        4,
        side.reset,
        json!({ "library": LIBRARY, "yes": true }),
    )
    .await?;
    assert!(resp["error"].is_null(), "{}: {resp}", side.reset);
    let after = side_state(&root, side).await?;
    assert!(
        after.stamps.iter().all(Option::is_some) && after.chunks > 0 && after.embedded == 1,
        "{}: the whole reset restores the side: {after:?}",
        side.reset
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn vectors_reset_stopped_while_clearing_asks_for_the_whole_reset_again() -> Result<()> {
    with_daemon(|sock, root| {
        a_reset_stopped_while_clearing_asks_for_the_whole_reset_again(BOOKS, sock, root)
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn papers_vectors_reset_stopped_while_clearing_asks_for_the_whole_reset_again() -> Result<()>
{
    with_daemon(|sock, root| {
        a_reset_stopped_while_clearing_asks_for_the_whole_reset_again(PAPERS, sock, root)
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn vectors_reset_interrupted_mid_pass_adds_the_resume_step() -> Result<()> {
    with_daemon(|sock, root| a_reset_interrupted_mid_pass_adds_the_resume_step(BOOKS, sock, root))
        .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn papers_vectors_reset_interrupted_mid_pass_adds_the_resume_step() -> Result<()> {
    with_daemon(|sock, root| a_reset_interrupted_mid_pass_adds_the_resume_step(PAPERS, sock, root))
        .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn vectors_reset_that_never_started_offers_no_resume() -> Result<()> {
    with_daemon(|sock, root| a_reset_that_never_started_offers_no_resume(BOOKS, sock, root)).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn papers_vectors_reset_that_never_started_offers_no_resume() -> Result<()> {
    with_daemon(|sock, root| a_reset_that_never_started_offers_no_resume(PAPERS, sock, root)).await
}

/// The profile declares a dimension the backend does not produce. The
/// reset is refused as caller input before it clears a stamp or drops
/// the table: nothing the reset could change has moved, no run is
/// registered, and there is no resume to offer.
async fn a_reset_against_an_unreachable_dimension_changes_nothing(
    side: Side,
    sock: PathBuf,
    root: PathBuf,
) -> Result<()> {
    let (mut r, mut w) = connect(&sock).await?;
    let sources = tempfile::tempdir()?;
    fill_one(&mut r, &mut w, side, &write_source(sources.path())?).await?;
    let before = side_state(&root, side).await?;
    let profile = format!("{}-unreachable", side.reset_run.replace('_', "-"));
    declare_profile(&root, &profile, DEFAULT_EMBED_MODEL, UNREACHABLE_DIM)?;

    let err = error_of(
        &mut r,
        &mut w,
        3,
        side.reset,
        json!({ "library": LIBRARY, "yes": true }),
    )
    .await?;
    assert_eq!(
        err["code"].as_i64(),
        Some(-32602),
        "{}: a declared dimension the backend does not produce is caller input: {err}",
        side.reset
    );
    let message = err["message"].as_str().unwrap_or_default();
    for needle in [
        profile.as_str(),
        &UNREACHABLE_DIM.to_string(),
        &format!("{}-dimensional", EmbedStub::DIMENSION),
    ] {
        assert!(
            message.contains(needle),
            "{}: {needle:?} missing from {message:?}",
            side.reset
        );
    }
    let hint = err["data"]["hint"].as_str().unwrap_or_default();
    assert!(
        !hint.contains("--resume"),
        "{}: nothing ran, so there is nothing to resume: {err}",
        side.reset
    );
    assert_eq!(reset_runs(&root, side)?, 0, "{}", side.reset);
    assert_eq!(
        side_state(&root, side).await?,
        before,
        "{}: the refused reset changed the library",
        side.reset
    );
    Ok(())
}

/// A reset stopped partway, then resumed under a profile whose
/// dimension the backend does not produce: the resume would finish a
/// library that can never match, so it is refused the same way and the
/// waiting intakes stay where they are.
async fn a_resumed_reset_against_an_unreachable_dimension_is_refused(
    side: Side,
    sock: PathBuf,
    root: PathBuf,
) -> Result<()> {
    let (mut r, mut w) = connect(&sock).await?;
    let sources = tempfile::tempdir()?;
    fill_one(&mut r, &mut w, side, &write_source(sources.path())?).await?;
    EmbedStub::shared().set_failure(EmbedFailure::Overloaded);
    let interrupted = error_of(
        &mut r,
        &mut w,
        3,
        side.reset,
        json!({ "library": LIBRARY, "yes": true }),
    )
    .await;
    EmbedStub::shared().set_failure(EmbedFailure::None);
    interrupted?;
    let before = side_state(&root, side).await?;
    assert!(
        before.extracted > 0,
        "{}: the fixture reset must leave an intake waiting: {before:?}",
        side.reset
    );

    let profile = format!("{}-unreachable-resume", side.reset_run.replace('_', "-"));
    declare_profile(&root, &profile, DEFAULT_EMBED_MODEL, UNREACHABLE_DIM)?;
    let err = error_of(
        &mut r,
        &mut w,
        4,
        side.reset,
        json!({ "library": LIBRARY, "yes": true, "resume": true }),
    )
    .await?;
    assert_eq!(err["code"].as_i64(), Some(-32602), "{}: {err}", side.reset);
    assert_eq!(
        side_state(&root, side).await?,
        before,
        "{}: the refused resume changed the library",
        side.reset
    );
    Ok(())
}

/// A resume with nothing waiting returns before the dimension check, so
/// even a profile the backend cannot satisfy reports the zero pass.
async fn a_resume_with_nothing_waiting_skips_the_check(
    side: Side,
    sock: PathBuf,
    root: PathBuf,
) -> Result<()> {
    let (mut r, mut w) = connect(&sock).await?;
    let sources = tempfile::tempdir()?;
    fill_one(&mut r, &mut w, side, &write_source(sources.path())?).await?;
    let profile = format!("{}-unreachable-idle", side.reset_run.replace('_', "-"));
    declare_profile(&root, &profile, DEFAULT_EMBED_MODEL, UNREACHABLE_DIM)?;

    let resp = call(
        &mut r,
        &mut w,
        3,
        side.reset,
        json!({ "library": LIBRARY, "yes": true, "resume": true }),
    )
    .await?;
    assert!(resp["error"].is_null(), "{}: {resp}", side.reset);
    assert_eq!(resp["result"]["resumed"], json!(true), "{resp}");
    assert_eq!(resp["result"]["intakes_reembedded"], json!(0), "{resp}");
    Ok(())
}

/// A declared dimension the backend does produce passes the check, under
/// a model the daemon was not serving: the handler resolves the new
/// model and the reset rebuilds the side under it.
async fn a_reset_whose_declared_dimension_matches_runs(
    side: Side,
    sock: PathBuf,
    root: PathBuf,
) -> Result<()> {
    let (mut r, mut w) = connect(&sock).await?;
    let sources = tempfile::tempdir()?;
    fill_one(&mut r, &mut w, side, &write_source(sources.path())?).await?;
    let profile = format!("{}-alternate", side.reset_run.replace('_', "-"));
    declare_profile(
        &root,
        &profile,
        EmbedStub::ALTERNATE_MODEL,
        EmbedStub::DIMENSION as u32,
    )?;

    let resp = call(
        &mut r,
        &mut w,
        3,
        side.reset,
        json!({ "library": LIBRARY, "yes": true }),
    )
    .await?;
    assert!(resp["error"].is_null(), "{}: {resp}", side.reset);
    let after = side_state(&root, side).await?;
    assert_eq!(
        after.stamps[0].as_deref(),
        Some(EmbedStub::ALTERNATE_MODEL),
        "{}: {after:?}",
        side.reset
    );
    assert_eq!(
        after.stamps[1].as_deref(),
        Some(EmbedStub::DIMENSION.to_string().as_str()),
        "{}: {after:?}",
        side.reset
    );
    Ok(())
}

/// The check passes, the reset clears the side, and the model then goes
/// missing mid-pass. That failure is caller input too — `-32602` — and
/// it still carries the resume step: the code alone does not say whether
/// a reset changed anything, only the hint the handler writes does.
async fn a_model_missing_mid_pass_is_caller_input_and_still_resumable(
    side: Side,
    sock: PathBuf,
    root: PathBuf,
) -> Result<()> {
    let (mut r, mut w) = connect(&sock).await?;
    let sources = tempfile::tempdir()?;
    fill_one(&mut r, &mut w, side, &write_source(sources.path())?).await?;
    // The served model at the stub's width: the dimension probe is
    // answered from the cache the daemon filled, so the check passes and
    // the failure lands inside the pass.
    let profile = format!("{}-served", side.reset_run.replace('_', "-"));
    declare_profile(
        &root,
        &profile,
        DEFAULT_EMBED_MODEL,
        EmbedStub::DIMENSION as u32,
    )?;

    EmbedStub::shared().set_failure(EmbedFailure::ModelNotFound);
    let err = error_of(
        &mut r,
        &mut w,
        3,
        side.reset,
        json!({ "library": LIBRARY, "yes": true }),
    )
    .await;
    EmbedStub::shared().set_failure(EmbedFailure::None);
    let err = err?;
    assert_eq!(err["code"].as_i64(), Some(-32602), "{}: {err}", side.reset);
    let hint = err["data"]["hint"].as_str().unwrap_or_default();
    assert!(
        hint.contains("--resume"),
        "{}: the pass had started, so the resume step belongs in the hint: {err}",
        side.reset
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn vectors_reset_against_an_unreachable_dimension_changes_nothing() -> Result<()> {
    with_daemon(|sock, root| {
        a_reset_against_an_unreachable_dimension_changes_nothing(BOOKS, sock, root)
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn papers_vectors_reset_against_an_unreachable_dimension_changes_nothing() -> Result<()> {
    with_daemon(|sock, root| {
        a_reset_against_an_unreachable_dimension_changes_nothing(PAPERS, sock, root)
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn vectors_resumed_reset_against_an_unreachable_dimension_is_refused() -> Result<()> {
    with_daemon(|sock, root| {
        a_resumed_reset_against_an_unreachable_dimension_is_refused(BOOKS, sock, root)
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn papers_vectors_resumed_reset_against_an_unreachable_dimension_is_refused() -> Result<()> {
    with_daemon(|sock, root| {
        a_resumed_reset_against_an_unreachable_dimension_is_refused(PAPERS, sock, root)
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn vectors_resume_with_nothing_waiting_skips_the_check() -> Result<()> {
    with_daemon(|sock, root| a_resume_with_nothing_waiting_skips_the_check(BOOKS, sock, root)).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn papers_vectors_resume_with_nothing_waiting_skips_the_check() -> Result<()> {
    with_daemon(|sock, root| a_resume_with_nothing_waiting_skips_the_check(PAPERS, sock, root))
        .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn vectors_reset_whose_declared_dimension_matches_runs() -> Result<()> {
    with_daemon(|sock, root| a_reset_whose_declared_dimension_matches_runs(BOOKS, sock, root)).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn papers_vectors_reset_whose_declared_dimension_matches_runs() -> Result<()> {
    with_daemon(|sock, root| a_reset_whose_declared_dimension_matches_runs(PAPERS, sock, root))
        .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn vectors_model_missing_mid_pass_is_caller_input_and_still_resumable() -> Result<()> {
    with_daemon(|sock, root| {
        a_model_missing_mid_pass_is_caller_input_and_still_resumable(BOOKS, sock, root)
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn papers_vectors_model_missing_mid_pass_is_caller_input_and_still_resumable() -> Result<()> {
    with_daemon(|sock, root| {
        a_model_missing_mid_pass_is_caller_input_and_still_resumable(PAPERS, sock, root)
    })
    .await
}
