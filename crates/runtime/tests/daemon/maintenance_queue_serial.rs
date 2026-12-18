// SPDX-License-Identifier: Apache-2.0

//! The maintenance writes — the vector writes, the corpus rebuild, the
//! stamps reconcile, and the removal — run on the queue worker, one job
//! at a time with the ingests and gleans it also runs.
//!
//! Each test holds the first write mid-embed on the shared stub's hold
//! switch — its text carries `EmbedStub::HOLD_MARKER` — and sends the
//! second while the first is held. The second must queue behind the
//! first: it stays `pending` for as long as the hold lasts, where a
//! write running beside the job would have started, and finished, in
//! that time. Once the hold is dropped both run to the end, and the
//! store they leave is read back.
//!
//! The libraries are filled through the real submit path against
//! `bookrack_test_support::EmbedStub`, so no Ollama daemon is required.

#![cfg(unix)]

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use bookrack_catalog::Catalog;
use bookrack_core::{ItemKind, PartitionIdx};
use bookrack_corpus::{
    CHUNK_VERSION_KEY, Corpus, EMBED_MODEL_KEY, NORMALIZE_VERSION_KEY, VECTOR_DIM_KEY,
};
use bookrack_test_support::tool::sig::sha256_file;
use bookrack_test_support::{EmbedStub, HeldEmbeds, ProcessEnv, process_env};
use bookrack_vectors::ChunkReader;
use chrono::{DateTime, Utc};
use eyre::{ContextCompat, Result, eyre};
use serde_json::{Value, json};

use crate::common::{
    LIBRARY, Reader, Writer, await_channel, build_opts, connect, join_with_deadline, recv, send,
    settle,
};

/// How long a test waits for a held job's embed request to park.
const PARK_WITHIN: Duration = Duration::from_secs(30);

/// How long a write queued behind a held job is watched: long enough
/// for a write running beside the job to have started and finished.
const HELD_WINDOW: Duration = Duration::from_millis(1500);

/// How long a call refused at once may take to answer.
const ANSWER_WITHIN: Duration = Duration::from_secs(2);

/// One request and its response frame, as the call answers it.
async fn call_raw(
    reader: &mut Reader,
    w: &mut Writer,
    id: u64,
    method: &str,
    params: Value,
) -> Result<Value> {
    let req = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
    send(w, &req.to_string()).await?;
    recv(reader).await
}

/// One request and its response frame, a queued maintenance job read
/// back as the frame its write answered with ([`settle`]).
async fn call(
    reader: &mut Reader,
    w: &mut Writer,
    id: u64,
    method: &str,
    params: Value,
) -> Result<Value> {
    let resp = call_raw(reader, w, id, method, params).await?;
    settle(reader, w, resp).await
}

/// The `result` of a call that must succeed.
async fn ok_result(
    reader: &mut Reader,
    w: &mut Writer,
    id: u64,
    method: &str,
    params: Value,
) -> Result<Value> {
    let resp = call(reader, w, id, method, params).await?;
    if !resp["error"].is_null() {
        return Err(eyre!("{method} failed: {resp}"));
    }
    Ok(resp["result"].clone())
}

/// A synthetic text long enough to extract prose, plan chunks, and
/// embed them against the stub. `held` puts the hold marker in every
/// paragraph, so whichever batch a write embeds first is held. `tag`
/// makes each copy a distinct source.
fn write_source(dir: &Path, tag: &str, held: bool) -> Result<PathBuf> {
    let marker = if held {
        EmbedStub::HOLD_MARKER
    } else {
        "plain"
    };
    let path = dir.join(format!("ledger-{tag}.txt"));
    std::fs::write(
        &path,
        format!(
            "Chapter One\n\n\
             The synthetic narrator opened the {marker} ledger numbered {tag} and \
             began to count the fictional weights it described, one entry at a time.\n\n\
             By noon the {marker} ledger was balanced, and the narrator recorded the \
             balance as a footnote beside the last fictional weight.\n\n\
             Chapter Two\n\n\
             On the second day the {marker} ledger grew a column of colours, which the \
             narrator sorted from dull to bright before closing the book.\n"
        ),
    )?;
    Ok(path)
}

/// The queue row of `job`.
async fn job_row(reader: &mut Reader, w: &mut Writer, id: u64, job: &str) -> Result<Value> {
    let listed = ok_result(reader, w, id, "queue.list", Value::Null).await?;
    listed["jobs"]
        .as_array()
        .and_then(|rows| rows.iter().find(|row| row["id"].as_str() == Some(job)))
        .cloned()
        .with_context(|| format!("queue.list carries no row for {job}: {listed}"))
}

async fn job_state(reader: &mut Reader, w: &mut Writer, id: u64, job: &str) -> Result<String> {
    Ok(job_row(reader, w, id, job).await?["state"]
        .as_str()
        .unwrap_or("missing")
        .to_string())
}

/// Submit `path` through `method` and return the one job id it queued.
async fn submit(
    reader: &mut Reader,
    w: &mut Writer,
    id: u64,
    method: &str,
    path: &Path,
    force: bool,
) -> Result<String> {
    let params = json!({ "library": LIBRARY, "paths": [path], "force": force });
    let submitted = ok_result(reader, w, id, method, params).await?;
    Ok(submitted["job_ids"][0]
        .as_str()
        .with_context(|| format!("no job id: {submitted}"))?
        .to_string())
}

/// Poll until `job` is `done`; any other terminal state is a failure.
async fn wait_done(reader: &mut Reader, w: &mut Writer, job: &str) -> Result<Value> {
    let deadline = std::time::Instant::now() + Duration::from_secs(40);
    let mut id = 2_000;
    loop {
        id += 1;
        let row = job_row(reader, w, id, job).await?;
        match row["state"].as_str() {
            Some("done") => return Ok(row),
            Some("pending" | "running") if std::time::Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            _ => return Err(eyre!("job {job} did not end done: {row}")),
        }
    }
}

/// Fail as soon as `job` leaves `pending` within [`HELD_WINDOW`]: the
/// job queued behind a held one has started beside it.
async fn stays_pending(reader: &mut Reader, w: &mut Writer, job: &str, ahead: &str) -> Result<()> {
    let until = std::time::Instant::now() + HELD_WINDOW;
    let mut id = 3_000;
    while std::time::Instant::now() < until {
        id += 1;
        let state = job_state(reader, w, id, job).await?;
        if state != "pending" {
            return Err(eyre!(
                "{job} went {state} while {ahead} it was queued behind was still held"
            ));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Ok(())
}

/// Block this worker thread until `n` embed requests park on `hold`.
fn parked(hold: &HeldEmbeds, n: usize) -> bool {
    tokio::task::block_in_place(|| hold.wait_parked(n, PARK_WITHIN))
}

/// The rows the vector store under `root`'s `lancedb` holds.
async fn chunk_rows(root: &Path, lancedb: &str) -> Result<usize> {
    Ok(ChunkReader::open(&root.join(lancedb))
        .await?
        .context("the vector store exists")?
        .count_rows()
        .await?)
}

/// Bring a daemon up on a fresh root, hand `body` the socket and the
/// root, then shut it down.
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
        let _ = call_raw(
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

/// Send `method` with `params` on a connection of its own, in a task of
/// its own, and answer with its raw response frame: a write running on
/// the call answers only once it is done, so the caller must not wait
/// for it in line.
fn send_aside(
    sock: PathBuf,
    method: &'static str,
    params: Value,
) -> tokio::task::JoinHandle<Result<Value>> {
    tokio::spawn(async move {
        let (mut r, mut w) = connect(&sock).await?;
        call_raw(&mut r, &mut w, 1, method, params).await
    })
}

/// The one job id a queued write's reply names.
fn queued_job(reply: &Value, method: &str) -> Result<String> {
    reply["result"]["job_ids"][0]
        .as_str()
        .map(str::to_string)
        .with_context(|| format!("{method} ran on the call instead of queueing a job: {reply}"))
}

/// A forced ingest of a book submitted while a re-embed of that book is
/// held on the worker waits behind it, and the book ends with its
/// chunks once each, not twice.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_forced_ingest_submitted_while_a_reembed_runs_waits_behind_it() -> Result<()> {
    with_daemon(|sock, root| async move {
        let (mut r, mut w) = connect(&sock).await?;
        let source = write_source(&root, "reembed", true)?;
        let first = submit(&mut r, &mut w, 1, "ingest.submit", &source, false).await?;
        wait_done(&mut r, &mut w, &first).await?;
        let rows = chunk_rows(&root, "lancedb").await?;

        let hold = EmbedStub::shared().hold_marked();
        let plan = ok_result(
            &mut r,
            &mut w,
            2,
            "vectors.reembed",
            json!({ "library": LIBRARY, "dry_run": true }),
        )
        .await?;
        let plan_id = plan["plan_id"].as_str().context("a plan id")?.to_string();
        let reembed = send_aside(
            sock.clone(),
            "vectors.reembed",
            json!({ "library": LIBRARY, "plan_id": plan_id, "yes": true }),
        );
        assert!(parked(&hold, 1), "the re-embed never reached its embed");

        let forced = submit(&mut r, &mut w, 3, "ingest.submit", &source, true).await?;
        let held = stays_pending(&mut r, &mut w, &forced, "the re-embed").await;
        drop(hold);
        held?;

        let reply = reembed.await??;
        let reembed_job = queued_job(&reply, "vectors.reembed")?;
        wait_done(&mut r, &mut w, &reembed_job).await?;
        wait_done(&mut r, &mut w, &forced).await?;
        assert_eq!(
            chunk_rows(&root, "lancedb").await?,
            rows,
            "the book's chunks are stored once each"
        );
        Ok(())
    })
    .await
}

/// A reset sent while an ingest is held on the worker waits behind it
/// and then rebuilds the whole store: every item re-embedded, the four
/// build stamps written, and as many rows as the reset wrote.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reset_sent_while_an_ingest_runs_waits_behind_it() -> Result<()> {
    with_daemon(|sock, root| async move {
        let (mut r, mut w) = connect(&sock).await?;
        let base = write_source(&root, "base", false)?;
        let first = submit(&mut r, &mut w, 1, "ingest.submit", &base, false).await?;
        wait_done(&mut r, &mut w, &first).await?;

        let hold = EmbedStub::shared().hold_marked();
        let held_source = write_source(&root, "held", true)?;
        let ingest = submit(&mut r, &mut w, 2, "ingest.submit", &held_source, false).await?;
        assert!(parked(&hold, 1), "the ingest never reached its embed");

        let reset = send_aside(
            sock.clone(),
            "vectors.reset",
            json!({ "library": LIBRARY, "yes": true }),
        );
        let queued = match tokio::time::timeout(ANSWER_WITHIN, reset).await {
            Ok(reply) => queued_job(&reply??, "vectors.reset"),
            Err(_) => Err(eyre!(
                "vectors.reset ran on the call while the ingest it should queue behind was held"
            )),
        };
        let held = match &queued {
            Ok(job) => stays_pending(&mut r, &mut w, job, "the ingest").await,
            Err(_) => Ok(()),
        };
        drop(hold);
        let reset_job = queued?;
        held?;

        wait_done(&mut r, &mut w, &ingest).await?;
        let done = wait_done(&mut r, &mut w, &reset_job).await?;
        assert_eq!(done["result"]["intakes_reembedded"], json!(2), "{done}");
        let written = done["result"]["chunks_written"]
            .as_u64()
            .context("the reset reports what it wrote")?;
        assert_eq!(chunk_rows(&root, "lancedb").await? as u64, written);
        let corpus = Corpus::open_read_only(&root.join("corpus.db"))?;
        for key in [
            EMBED_MODEL_KEY,
            VECTOR_DIM_KEY,
            CHUNK_VERSION_KEY,
            NORMALIZE_VERSION_KEY,
        ] {
            assert!(
                corpus.meta_get(key)?.is_some(),
                "the reset left {key} unstamped"
            );
        }
        Ok(())
    })
    .await
}

/// A maintenance write sent while the queue is paused is refused before
/// anything is queued, and the plan its dry run confirmed is still
/// there once the queue resumes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_paused_queue_refuses_a_maintenance_write_and_keeps_its_plan() -> Result<()> {
    with_daemon(|sock, root| async move {
        let (mut r, mut w) = connect(&sock).await?;
        let source = write_source(&root, "paused", false)?;
        let first = submit(&mut r, &mut w, 1, "ingest.submit", &source, false).await?;
        wait_done(&mut r, &mut w, &first).await?;
        let plan = ok_result(
            &mut r,
            &mut w,
            2,
            "vectors.reembed",
            json!({ "library": LIBRARY, "dry_run": true }),
        )
        .await?;
        let plan_id = plan["plan_id"].as_str().context("a plan id")?.to_string();
        ok_result(&mut r, &mut w, 3, "queue.pause", Value::Null).await?;
        let jobs = |listed: &Value| listed["jobs"].as_array().map_or(0, Vec::len);
        let before = jobs(&ok_result(&mut r, &mut w, 4, "queue.list", Value::Null).await?);

        let execute = json!({ "library": LIBRARY, "plan_id": plan_id, "yes": true });
        let refused = call_raw(&mut r, &mut w, 5, "vectors.reembed", execute.clone()).await?;
        assert_eq!(refused["error"]["code"], json!(-32018), "{refused}");
        assert!(
            refused["error"]["data"]["hint"]
                .as_str()
                .is_some_and(|hint| hint.contains("bookrack queue resume")),
            "{refused}"
        );
        let after = jobs(&ok_result(&mut r, &mut w, 6, "queue.list", Value::Null).await?);
        assert_eq!(after, before, "a refused write queued a job");

        ok_result(&mut r, &mut w, 7, "queue.resume", Value::Null).await?;
        let done = ok_result(&mut r, &mut w, 8, "vectors.reembed", execute).await?;
        assert_eq!(done["reembedded_intakes"], json!(1), "{done}");
        Ok(())
    })
    .await
}

/// One pipeline's surface: the method that fills it, its two corpus
/// maintenance writes, its removal and a curation write, and the stores
/// they act on.
#[derive(Clone, Copy)]
struct Pipeline {
    kind: ItemKind,
    submit: &'static str,
    rebuild: &'static str,
    reconcile: &'static str,
    remove: &'static str,
    set: &'static str,
    /// The params key that names the intake on [`Self::set`].
    set_key: &'static str,
    catalog: &'static str,
    corpus: &'static str,
    lancedb: &'static str,
}

const BOOKS: Pipeline = Pipeline {
    kind: ItemKind::Book,
    submit: "ingest.submit",
    rebuild: "corpus.rebuild",
    reconcile: "stamps.reconcile",
    remove: "remove",
    set: "metadata.set",
    set_key: "book",
    catalog: "catalog.db",
    corpus: "corpus.db",
    lancedb: "lancedb",
};

const PAPERS: Pipeline = Pipeline {
    kind: ItemKind::Paper,
    submit: "glean.submit",
    rebuild: "papers.corpus_rebuild",
    reconcile: "papers.stamps_reconcile",
    remove: "papers.remove",
    set: "papers.metadata.set",
    set_key: "intake_id",
    catalog: "papers_catalog.db",
    corpus: "papers_corpus.db",
    lancedb: "lancedb_papers",
};

/// When a job started and when it finished, as its row reads.
fn run_window(row: &Value) -> Result<(DateTime<Utc>, DateTime<Utc>)> {
    let at = |field: &str| -> Result<DateTime<Utc>> {
        let text = row[field]
            .as_str()
            .with_context(|| format!("no {field}: {row}"))?;
        Ok(DateTime::parse_from_rfc3339(text)?.with_timezone(&Utc))
    };
    Ok((at("started_at")?, at("finished_at")?))
}

/// The job a write sent aside queued, or the reason it did not: it
/// answered without one, having run on the call, or did not answer in
/// time, running on the call beside the held job.
async fn queued_aside(
    reply: tokio::task::JoinHandle<Result<Value>>,
    method: &str,
) -> Result<String> {
    match tokio::time::timeout(ANSWER_WITHIN, reply).await {
        Ok(reply) => queued_job(&reply??, method),
        Err(_) => Err(eyre!(
            "{method} ran on the call while the job it should queue behind was held"
        )),
    }
}

/// A corpus rebuild and a stamps reconcile sent while a submit is held
/// on the worker, with a low-priority submit pending behind it, are
/// queued at normal priority: each answers with its job at once and
/// stays pending while the held job runs, and both run after it and
/// before the low-priority job.
async fn rebuild_and_reconcile_queue_behind_a_running_job_and_ahead_of_low_priority(
    side: Pipeline,
    sock: PathBuf,
    root: PathBuf,
) -> Result<()> {
    let (mut r, mut w) = connect(&sock).await?;
    let base = write_source(&root, "base", false)?;
    let first = submit(&mut r, &mut w, 1, side.submit, &base, false).await?;
    wait_done(&mut r, &mut w, &first).await?;

    let hold = EmbedStub::shared().hold_marked();
    let held_source = write_source(&root, "held", true)?;
    let held = submit(&mut r, &mut w, 2, side.submit, &held_source, false).await?;
    assert!(
        parked(&hold, 1),
        "{}: the submit never reached its embed",
        side.submit
    );
    let low_source = write_source(&root, "low", false)?;
    let low = ok_result(
        &mut r,
        &mut w,
        3,
        side.submit,
        json!({ "library": LIBRARY, "paths": [low_source], "priority": "low" }),
    )
    .await?["job_ids"][0]
        .as_str()
        .context("the low-priority submit queued a job")?
        .to_string();
    let plan = ok_result(
        &mut r,
        &mut w,
        4,
        side.rebuild,
        json!({ "library": LIBRARY, "dry_run": true }),
    )
    .await?;
    let plan_id = plan["plan_id"].as_str().context("a plan id")?.to_string();

    let rebuild = send_aside(
        sock.clone(),
        side.rebuild,
        json!({ "library": LIBRARY, "plan_id": plan_id, "yes": true }),
    );
    let reconcile = send_aside(sock.clone(), side.reconcile, json!({ "library": LIBRARY }));
    let rebuild = queued_aside(rebuild, side.rebuild).await;
    let reconcile = queued_aside(reconcile, side.reconcile).await;
    let mut kept = Ok(());
    for job in [&rebuild, &reconcile].into_iter().flatten() {
        if kept.is_ok() {
            kept = stays_pending(&mut r, &mut w, job, "the held submit").await;
        }
    }
    drop(hold);
    let (rebuild, reconcile) = (rebuild?, reconcile?);
    kept?;

    let (_, held_end) = run_window(&wait_done(&mut r, &mut w, &held).await?)?;
    let rebuilt = wait_done(&mut r, &mut w, &rebuild).await?;
    let reconciled = wait_done(&mut r, &mut w, &reconcile).await?;
    let (low_start, _) = run_window(&wait_done(&mut r, &mut w, &low).await?)?;
    for (method, row) in [(side.rebuild, &rebuilt), (side.reconcile, &reconciled)] {
        let (start, end) = run_window(row)?;
        assert!(
            held_end <= start,
            "{method} started before the job it queued behind finished: {row}"
        );
        assert!(
            end <= low_start,
            "{method} finished after the low-priority job started: {row}"
        );
    }
    assert_eq!(rebuilt["result"]["library"], json!(LIBRARY), "{rebuilt}");
    assert!(
        rebuilt["result"]["rebuilt"]
            .as_array()
            .is_some_and(|ids| !ids.is_empty()),
        "{}: the rebuild reports what it rebuilt: {rebuilt}",
        side.rebuild
    );
    assert_eq!(
        rebuilt["result"]["stamped_from_existing_chunks"],
        json!(true),
        "{}: a rebuild without vectors stamps from the stored chunks: {rebuilt}",
        side.rebuild
    );
    assert_eq!(reconciled["result"]["ok"], json!(true), "{reconciled}");
    assert_eq!(
        reconciled["result"]["library"],
        json!(LIBRARY),
        "{reconciled}"
    );
    assert!(
        reconciled["result"]["embed_model"].is_string(),
        "{}: the reconcile reports the stamps: {reconciled}",
        side.reconcile
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_book_rebuild_and_reconcile_queue_behind_a_running_ingest_and_ahead_of_low_priority()
-> Result<()> {
    with_daemon(|sock, root| {
        rebuild_and_reconcile_queue_behind_a_running_job_and_ahead_of_low_priority(
            BOOKS, sock, root,
        )
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_paper_rebuild_and_reconcile_queue_behind_a_running_glean_and_ahead_of_low_priority()
-> Result<()> {
    with_daemon(|sock, root| {
        rebuild_and_reconcile_queue_behind_a_running_job_and_ahead_of_low_priority(
            PAPERS, sock, root,
        )
    })
    .await
}

/// While a paper vector job holds the library's paper intake lock on
/// the worker, `papers.metadata.reaudit` is refused busy at once and
/// pauses nothing on the event stream, and a paper metadata write goes
/// through.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_paper_reaudit_is_refused_busy_while_a_paper_vector_job_runs() -> Result<()> {
    with_daemon(|sock, root| async move {
        let (mut r, mut w) = connect(&sock).await?;
        let source = write_source(&root, "paper", true)?;
        let glean = submit(&mut r, &mut w, 1, "glean.submit", &source, false).await?;
        wait_done(&mut r, &mut w, &glean).await?;
        let paper = Catalog::open_read_only(&root.join("papers_catalog.db"))?
            .intake_by_sha(ItemKind::Paper, &sha256_file(&source)?)?
            .context("the glean registered its source")?
            .intake_id;

        let (mut observer, mut subscriber) = connect(&sock).await?;
        send(
            &mut subscriber,
            r#"{"jsonrpc":"2.0","id":1,"method":"events.subscribe"}"#,
        )
        .await?;
        let _ = recv(&mut observer).await?;
        await_channel(&mut observer, "daemon.version", PARK_WITHIN).await?;

        let hold = EmbedStub::shared().hold_marked();
        let plan = ok_result(
            &mut r,
            &mut w,
            2,
            "papers.vectors_reembed",
            json!({ "library": LIBRARY, "dry_run": true }),
        )
        .await?;
        let plan_id = plan["plan_id"].as_str().context("a plan id")?.to_string();
        let reembed = send_aside(
            sock.clone(),
            "papers.vectors_reembed",
            json!({ "library": LIBRARY, "plan_id": plan_id, "yes": true }),
        );
        assert!(
            parked(&hold, 1),
            "the paper re-embed never reached its embed"
        );

        let reaudit = tokio::time::timeout(
            ANSWER_WITHIN,
            call_raw(
                &mut r,
                &mut w,
                3,
                "papers.metadata.reaudit",
                json!({ "library": LIBRARY, "intake_id": paper }),
            ),
        )
        .await
        .map_err(|_| eyre!("papers.metadata.reaudit waited on the paper job"))??;
        let set = call_raw(
            &mut r,
            &mut w,
            4,
            "papers.metadata.set",
            json!({
                "library": LIBRARY,
                "intake_id": paper,
                "field": "title",
                "value": "Edited Alongside",
            }),
        )
        .await?;
        drop(hold);
        assert_eq!(
            reaudit["error"]["message"],
            json!("could not re-audit paper metadata: a paper job is running on the library"),
            "{reaudit}"
        );
        assert_eq!(reaudit["error"]["code"], json!(-32001), "{reaudit}");
        assert_eq!(
            reaudit["error"]["data"]["retryable"],
            json!(true),
            "{reaudit}"
        );
        assert!(
            set["error"].is_null(),
            "a paper metadata write goes through beside a paper vector job: {set}"
        );

        // The first `library.changed` is the write's; every
        // `mcp.availability` frame before it is that write's own pause.
        let mut availability: Vec<bool> = Vec::new();
        let deadline = tokio::time::sleep(Duration::from_secs(20));
        tokio::pin!(deadline);
        loop {
            tokio::select! {
                _ = &mut deadline => {
                    return Err(eyre!("no library.changed; mcp.availability: {availability:?}"));
                }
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
        assert_eq!(availability, vec![true], "the refused re-audit paused MCP");

        let reply = reembed.await??;
        let job = queued_job(&reply, "papers.vectors_reembed")?;
        wait_done(&mut r, &mut w, &job).await?;
        Ok(())
    })
    .await
}

/// A search after a reset on the same model answers from the store the
/// reset rebuilt, on the daemon that was serving before it, with no
/// restart: the job leaves the warm store bound as it was, and the
/// warm store reads the table the reset rebuilt.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_search_after_a_reset_reads_the_rebuilt_store_without_a_restart() -> Result<()> {
    with_daemon(|sock, root| async move {
        let (mut r, mut w) = connect(&sock).await?;
        let source = write_source(&root, "warm", false)?;
        let first = submit(&mut r, &mut w, 1, "ingest.submit", &source, false).await?;
        wait_done(&mut r, &mut w, &first).await?;
        let search = json!({ "library": LIBRARY, "query": "ledger", "kind": "book" });
        let before = ok_result(&mut r, &mut w, 2, "library.search", search.clone()).await?;
        assert!(
            !before.as_array().is_none_or(Vec::is_empty),
            "the search before the reset finds the book: {before}"
        );

        let reset = ok_result(
            &mut r,
            &mut w,
            3,
            "vectors.reset",
            json!({ "library": LIBRARY, "yes": true }),
        )
        .await?;
        assert_eq!(reset["intakes_reembedded"], json!(1), "{reset}");

        let after = call(&mut r, &mut w, 4, "library.search", search).await?;
        assert!(
            after["error"].is_null(),
            "a search after the reset failed: {after}"
        );
        assert_eq!(
            after["result"].as_array().map(Vec::len),
            before.as_array().map(Vec::len),
            "{after}"
        );
        Ok(())
    })
    .await
}

/// What one intake still holds on a side's stores.
#[derive(Debug, Default, PartialEq, Eq)]
struct Holdings {
    /// Whether the catalog still has its `intake` row.
    intake_row: bool,
    /// Its rows in the catalog tables a removal cascades through.
    catalog_rows: u64,
    /// Its nodes in the corpus.
    corpus_nodes: u64,
    /// Its rows in the vector store.
    vector_rows: usize,
}

/// What `intake_id` holds on `side`'s stores under `root`.
async fn holdings(root: &Path, side: Pipeline, intake_id: i64) -> Result<Holdings> {
    let partition = PartitionIdx::new(intake_id);
    let catalog = Catalog::open_read_only(&root.join(side.catalog))?;
    let vector_rows = match ChunkReader::open(&root.join(side.lancedb)).await? {
        Some(store) => store.scan_partition(partition).await?.len(),
        None => 0,
    };
    Ok(Holdings {
        intake_row: catalog.intake_by_id(intake_id)?.is_some(),
        catalog_rows: catalog
            .count_book_derived(intake_id, partition.root().get())?
            .total(),
        corpus_nodes: Corpus::open_read_only(&root.join(side.corpus))?
            .count_book_nodes(partition.root())?,
        vector_rows,
    })
}

/// The intake `side`'s catalog under `root` registered for `source`.
fn intake_of(root: &Path, side: Pipeline, source: &Path) -> Result<i64> {
    Ok(Catalog::open_read_only(&root.join(side.catalog))?
        .intake_by_sha(side.kind, &sha256_file(source)?)?
        .with_context(|| format!("{}: {} is not registered", side.submit, source.display()))?
        .intake_id)
}

/// The response the call that queued `job` would have answered with,
/// once the job has ended: its `result`, or its failure as an `error`.
async fn job_reply(reader: &mut Reader, w: &mut Writer, job: &str) -> Result<Value> {
    let queued = json!({ "jsonrpc": "2.0", "id": 0, "result": { "job_ids": [job] } });
    settle(reader, w, queued).await
}

/// The plan id a removal's dry run returns for `intake_id` on `side`.
async fn removal_plan(
    reader: &mut Reader,
    w: &mut Writer,
    id: u64,
    side: Pipeline,
    intake_id: i64,
) -> Result<String> {
    let plan = ok_result(
        reader,
        w,
        id,
        side.remove,
        json!({ "library": LIBRARY, "intake_id": intake_id, "dry_run": true }),
    )
    .await?;
    Ok(plan["plan_id"]
        .as_str()
        .with_context(|| format!("{}: the dry run returns a plan id: {plan}", side.remove))?
        .to_string())
}

/// A removal of an item whose submit is held on the worker, its intake
/// registered and its vectors not yet written, waits behind the submit.
/// When its turn comes the item is whole or gone: refused as drifted
/// with everything the submit wrote still there, or removed with nothing
/// left behind in the catalog, the corpus, or the vector store.
async fn a_removal_queues_behind_the_submit_of_its_item(
    side: Pipeline,
    sock: PathBuf,
    root: PathBuf,
) -> Result<()> {
    let (mut r, mut w) = connect(&sock).await?;
    let hold = EmbedStub::shared().hold_marked();
    let source = write_source(&root, "removed", true)?;
    let held = submit(&mut r, &mut w, 1, side.submit, &source, false).await?;
    assert!(
        parked(&hold, 1),
        "{}: the submit never reached its embed",
        side.submit
    );
    let intake_id = intake_of(&root, side, &source)?;
    let plan_id = removal_plan(&mut r, &mut w, 2, side, intake_id).await?;

    let removal = send_aside(
        sock.clone(),
        side.remove,
        json!({ "library": LIBRARY, "plan_id": plan_id, "yes": true }),
    );
    let removal = queued_aside(removal, side.remove).await;
    let kept = match &removal {
        Ok(job) => stays_pending(&mut r, &mut w, job, "the submit of its item").await,
        Err(_) => Ok(()),
    };
    drop(hold);
    let removal = removal?;
    kept?;

    wait_done(&mut r, &mut w, &held).await?;
    let reply = job_reply(&mut r, &mut w, &removal).await?;
    let left = holdings(&root, side, intake_id).await?;
    if reply["error"].is_null() {
        assert_eq!(
            left,
            Holdings::default(),
            "{}: the removal left part of the item behind: {reply}",
            side.remove
        );
    } else {
        assert_eq!(
            reply["error"]["code"],
            json!(-32016),
            "{}: a removal whose item moved is refused as drifted: {reply}",
            side.remove
        );
        assert!(
            left.intake_row && left.corpus_nodes > 0 && left.vector_rows > 0,
            "{}: a refused removal leaves the item the submit wrote whole: {left:?}",
            side.remove
        );
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_book_removal_queues_behind_the_ingest_of_its_book() -> Result<()> {
    with_daemon(|sock, root| a_removal_queues_behind_the_submit_of_its_item(BOOKS, sock, root))
        .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_paper_removal_queues_behind_the_glean_of_its_paper() -> Result<()> {
    with_daemon(|sock, root| a_removal_queues_behind_the_submit_of_its_item(PAPERS, sock, root))
        .await
}

/// A removal waiting its turn behind a held submit holds nothing: a
/// curation write on its item answers at once, and the removal, when it
/// runs, finds the item moved and fails its job as drifted, leaving the
/// item and the value the write set.
async fn a_curation_write_while_a_removal_waits_fails_the_removal_as_drifted(
    side: Pipeline,
    sock: PathBuf,
    root: PathBuf,
) -> Result<()> {
    let (mut r, mut w) = connect(&sock).await?;
    let source = write_source(&root, "kept", false)?;
    let first = submit(&mut r, &mut w, 1, side.submit, &source, false).await?;
    wait_done(&mut r, &mut w, &first).await?;
    let intake_id = intake_of(&root, side, &source)?;
    let plan_id = removal_plan(&mut r, &mut w, 2, side, intake_id).await?;

    let hold = EmbedStub::shared().hold_marked();
    let held_source = write_source(&root, "held", true)?;
    let held = submit(&mut r, &mut w, 3, side.submit, &held_source, false).await?;
    assert!(
        parked(&hold, 1),
        "{}: the submit never reached its embed",
        side.submit
    );
    let removal = send_aside(
        sock.clone(),
        side.remove,
        json!({ "library": LIBRARY, "plan_id": plan_id, "yes": true }),
    );
    let removal = queued_aside(removal, side.remove).await;
    let title = "A Title Set While The Removal Waits";
    let set = match &removal {
        Ok(_) => Some(
            tokio::time::timeout(
                ANSWER_WITHIN,
                call_raw(
                    &mut r,
                    &mut w,
                    4,
                    side.set,
                    json!({
                        "library": LIBRARY,
                        side.set_key: intake_id,
                        "field": "title",
                        "value": title,
                    }),
                ),
            )
            .await,
        ),
        Err(_) => None,
    };
    drop(hold);
    let removal = removal?;
    let set = set
        .context("the removal was queued")?
        .map_err(|_| eyre!("{}: waited on the queued removal", side.set))??;
    assert!(
        set["error"].is_null(),
        "{}: a curation write goes through while a removal waits: {set}",
        side.set
    );

    wait_done(&mut r, &mut w, &held).await?;
    let reply = job_reply(&mut r, &mut w, &removal).await?;
    assert_eq!(
        reply["error"]["code"],
        json!(-32016),
        "{}: the item moved while the removal waited: {reply}",
        side.remove
    );
    let left = holdings(&root, side, intake_id).await?;
    assert!(
        left.intake_row && left.corpus_nodes > 0 && left.vector_rows > 0,
        "{}: a removal refused as drifted deletes nothing: {left:?}",
        side.remove
    );
    let overrides = Catalog::open_read_only(&root.join(side.catalog))?
        .overrides_for_address(intake_id, side.kind)?;
    assert!(
        overrides
            .iter()
            .any(|o| o.field == "title" && o.value.as_deref() == Some(title)),
        "{}: the value set while the removal waited is kept: {overrides:?}",
        side.set
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_book_curation_write_while_a_removal_waits_fails_the_removal_as_drifted() -> Result<()> {
    with_daemon(|sock, root| {
        a_curation_write_while_a_removal_waits_fails_the_removal_as_drifted(BOOKS, sock, root)
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_paper_curation_write_while_a_removal_waits_fails_the_removal_as_drifted() -> Result<()> {
    with_daemon(|sock, root| {
        a_curation_write_while_a_removal_waits_fails_the_removal_as_drifted(PAPERS, sock, root)
    })
    .await
}

/// Paper re-audits and metadata writes sent over and over across a
/// paper removal's turn on the worker each answer within the bound —
/// done, busy, or refused for an intake that is gone — and the removal
/// leaves no catalog row of the paper behind. Each write repeats one
/// already made before the dry run, so none of them moves the plan's
/// target.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn paper_curation_writes_across_a_paper_removal_neither_wait_nor_leave_rows() -> Result<()> {
    with_daemon(|sock, root| async move {
        let side = PAPERS;
        let (mut r, mut w) = connect(&sock).await?;
        let source = write_source(&root, "hammered", false)?;
        let first = submit(&mut r, &mut w, 1, side.submit, &source, false).await?;
        wait_done(&mut r, &mut w, &first).await?;
        let paper = intake_of(&root, side, &source)?;
        let set = json!({
            "library": LIBRARY,
            "intake_id": paper,
            "field": "title",
            "value": "A Title Set Over And Over",
        });
        let reaudit = json!({ "library": LIBRARY, "intake_id": paper });
        ok_result(&mut r, &mut w, 2, side.set, set.clone()).await?;
        ok_result(
            &mut r,
            &mut w,
            3,
            "papers.metadata.reaudit",
            reaudit.clone(),
        )
        .await?;
        let plan_id = removal_plan(&mut r, &mut w, 4, side, paper).await?;

        let hold = EmbedStub::shared().hold_marked();
        let held_source = write_source(&root, "held", true)?;
        let held = submit(&mut r, &mut w, 5, side.submit, &held_source, false).await?;
        assert!(parked(&hold, 1), "the glean never reached its embed");
        let removal = send_aside(
            sock.clone(),
            side.remove,
            json!({ "library": LIBRARY, "plan_id": plan_id, "yes": true }),
        );
        let removal = queued_aside(removal, side.remove).await;

        let stop = Arc::new(AtomicBool::new(false));
        let hammer = {
            let (sock, stop) = (sock.clone(), Arc::clone(&stop));
            tokio::spawn(async move {
                let (mut r, mut w) = connect(&sock).await?;
                let mut id = 10_000;
                let mut answered = 0usize;
                while !stop.load(Ordering::SeqCst) {
                    for (method, params) in [
                        ("papers.metadata.reaudit", &reaudit),
                        ("papers.metadata.set", &set),
                    ] {
                        id += 1;
                        let resp = tokio::time::timeout(
                            ANSWER_WITHIN,
                            call_raw(&mut r, &mut w, id, method, params.clone()),
                        )
                        .await
                        .map_err(|_| eyre!("{method} waited on the paper removal"))??;
                        let code = resp["error"]["code"].as_i64();
                        if !matches!(code, None | Some(-32001) | Some(-32602)) {
                            return Err(eyre!("{method} answered neither done nor busy: {resp}"));
                        }
                        answered += 1;
                    }
                }
                Ok::<usize, eyre::Report>(answered)
            })
        };

        drop(hold);
        let removal = removal?;
        wait_done(&mut r, &mut w, &held).await?;
        let reply = job_reply(&mut r, &mut w, &removal).await?;
        stop.store(true, Ordering::SeqCst);
        let answered = hammer.await??;
        assert!(
            answered > 0,
            "no curation write was sent across the removal"
        );
        assert!(
            reply["error"].is_null(),
            "the repeated writes do not move the removal's target: {reply}"
        );
        assert_eq!(
            holdings(&root, side, paper).await?,
            Holdings::default(),
            "the paper removal left rows behind"
        );
        Ok(())
    })
    .await
}
