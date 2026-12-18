// SPDX-License-Identifier: Apache-2.0

//! The dry-run leg of a two-step destructive write is a read.
//!
//! The six legs — `remove`, `corpus.rebuild`, `vectors.reembed`, and
//! their paper-side peers, called with `dry_run = true` — take no write
//! session: each answers while another write holds the daemon's write
//! mutex, pauses no MCP write tool, and publishes no `library.changed`.
//! The execute leg minted from the same plan is the write, and it
//! announces: a removal runs on the call and pauses MCP around itself,
//! while a re-embed or a rebuild runs as a queue job, which pauses
//! nothing.
//!
//! Nothing holds a plan's target still between the two legs. What keeps
//! an execute leg off a target that moved is its own check before it
//! writes: a removal whose intake changed since the dry run is refused
//! with `-32016`, and a re-embed or a rebuild whose pinned intake left
//! the states it acts on fails its job with `-32602`. Either way the
//! item stays where it was.
//!
//! The embedder probe daemon bring-up performs, and the ingests the
//! drift test runs, are answered by `bookrack_test_support::EmbedStub`,
//! so no Ollama daemon is required.

#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use bookrack_catalog::{Catalog, IntakeStatus, NewIntake};
use bookrack_core::ItemKind;
use bookrack_embed::OllamaEmbedClient;
use bookrack_ops::Caller;
use bookrack_ops::registry::LibraryRegistry;
use bookrack_runtime::{DaemonRuntime, RuntimeOpts};
use bookrack_test_support::{ProcessEnv, Sandbox, process_env};
use bookrack_vectors::ChunkReader;
use eyre::{ContextCompat, Result, eyre};
use serde_json::{Value, json};

use crate::common::{Reader, Writer, connect, join_with_deadline, recv, send, settle};

/// The library every call here names: the registry's second entry, so
/// a leg that acted on another library than the one it was given would
/// not find its target.
const LIBRARY: &str = "beta";

const WRITE_BUSY: i64 = -32001;
const INVALID_PARAMS: i64 = -32602;
const PLAN_TARGET_DRIFTED: i64 = -32016;

/// The data root of `beta`.
struct Roots {
    beta: PathBuf,
}

/// Isolate the process and seed a two-library registry: `alpha` (the
/// registry default) and `beta`, each with its own data root under the
/// sandbox.
fn world() -> &'static Roots {
    static ROOTS: OnceLock<Roots> = OnceLock::new();
    let sandbox: &Sandbox = process_env(ProcessEnv::daemon());
    ROOTS.get_or_init(|| {
        let alpha = sandbox.data_root("alpha-root");
        let beta = sandbox.data_root("beta-root");
        sandbox.write_registry_entries(&[("alpha", alpha.as_path()), ("beta", beta.as_path())]);
        Roots { beta }
    })
}

async fn start(runtime_root: &Path) -> Result<DaemonRuntime> {
    let mut opts = RuntimeOpts::headless(None);
    opts.spawn_queue_worker = true;
    opts.runtime_dir = Some(runtime_root.to_path_buf());
    DaemonRuntime::start(opts).await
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
    settle(reader, writer, resp).await
}

/// The `result` of a call that must succeed.
async fn ok_result(
    reader: &mut Reader,
    writer: &mut Writer,
    id: u64,
    method: &str,
    params: Value,
) -> Result<Value> {
    let resp = call(reader, writer, id, method, params).await?;
    eyre::ensure!(resp["error"].is_null(), "{method} failed: {resp}");
    Ok(resp["result"].clone())
}

/// The `error` of a call that must fail.
async fn error_of(
    reader: &mut Reader,
    writer: &mut Writer,
    id: u64,
    method: &str,
    params: Value,
) -> Result<Value> {
    let resp = call(reader, writer, id, method, params).await?;
    eyre::ensure!(!resp["error"].is_null(), "{method} must fail: {resp}");
    Ok(resp["error"].clone())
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

/// Register one book and one paper intake in `beta`'s catalogs, so each
/// removal leg has an intake to plan. Returns the book's id and the
/// paper's.
fn seed_intakes(root: &Path) -> Result<(i64, i64)> {
    let register = |db: &str, kind: ItemKind, sha: &str| -> Result<i64> {
        let mut catalog = Catalog::open_for_write_unbacked(&root.join(db))?;
        Ok(catalog
            .register_intake(kind, &NewIntake::new(sha).format("epub"))?
            .into_intake()
            .intake_id)
    };
    Ok((
        register("catalog.db", ItemKind::Book, "sha-book")?,
        register("papers_catalog.db", ItemKind::Paper, "sha-paper")?,
    ))
}

/// The six dry-run legs over `beta`, each method with its params.
fn dry_run_legs(book: i64, paper: i64) -> [(&'static str, Value); 6] {
    [
        (
            "remove",
            json!({ "intake_id": book, "dry_run": true, "library": LIBRARY }),
        ),
        (
            "papers.remove",
            json!({ "intake_id": paper, "dry_run": true, "library": LIBRARY }),
        ),
        (
            "corpus.rebuild",
            json!({ "dry_run": true, "library": LIBRARY }),
        ),
        (
            "papers.corpus_rebuild",
            json!({ "dry_run": true, "library": LIBRARY }),
        ),
        (
            "vectors.reembed",
            json!({ "dry_run": true, "library": LIBRARY }),
        ),
        (
            "papers.vectors_reembed",
            json!({ "dry_run": true, "library": LIBRARY }),
        ),
    ]
}

/// Every dry-run leg answers with a plan while a write session holds
/// the daemon's write mutex over the very library it plans: none of
/// them asks for the mutex.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_dry_run_legs_answer_while_a_write_holds_the_mutex() -> Result<()> {
    let roots = world();
    let (book, paper) = seed_intakes(&roots.beta)?;
    let runtime_root = tempfile::tempdir()?;
    let runtime = start(runtime_root.path()).await?;
    let sock = runtime.control_sock.path.clone();
    let held = runtime
        .registry
        .begin_host_write(Caller::control_plane(), LIBRARY, None)
        .map_err(|_| eyre!("the write mutex is taken at bring-up"))?;
    let repl_handle = tokio::task::spawn_blocking(|| -> Result<()> { Ok(()) });

    let driver = tokio::spawn(async move {
        let (mut reader, mut writer) = connect(&sock).await?;
        let mut id = 1;
        for (method, params) in dry_run_legs(book, paper) {
            id += 1;
            let resp = call(&mut reader, &mut writer, id, method, params).await?;
            assert_ne!(
                resp["error"]["code"].as_i64(),
                Some(WRITE_BUSY),
                "{method}: a dry-run leg must not wait on the write mutex: {resp}"
            );
            assert!(
                resp["result"]["plan_id"].is_string(),
                "{method}: the leg answers with a plan beside the held write: {resp}"
            );
            assert_eq!(
                resp["result"]["library"],
                json!(LIBRARY),
                "{method}: {resp}"
            );
        }
        drop(held);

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

/// The six dry-run legs, then the execute leg of the empty rebuild plan
/// one of them minted. On the event stream the dry runs leave nothing:
/// the first `library.changed` belongs to the job the execute leg
/// queued, and no `mcp.availability` frame comes before it, since the
/// job pauses nothing either.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dry_run_leg_pauses_nothing_and_announces_no_change() -> Result<()> {
    let roots = world();
    let (book, paper) = seed_intakes(&roots.beta)?;
    let runtime_root = tempfile::tempdir()?;
    let runtime = start(runtime_root.path()).await?;
    let sock = runtime.control_sock.path.clone();
    let repl_handle = tokio::task::spawn_blocking(|| -> Result<()> { Ok(()) });

    let driver = tokio::spawn(async move {
        let mut observer = subscribe_live(&sock).await?;
        let (mut reader, mut writer) = connect(&sock).await?;

        let mut id = 1;
        let mut rebuild_plan = None;
        for (method, params) in dry_run_legs(book, paper) {
            id += 1;
            let plan = ok_result(&mut reader, &mut writer, id, method, params).await?;
            let plan_id = plan["plan_id"]
                .as_str()
                .with_context(|| format!("{method}: the dry run returns a plan id: {plan}"))?
                .to_string();
            if method == "corpus.rebuild" {
                rebuild_plan = Some(plan_id);
            }
        }
        let plan_id = rebuild_plan.context("corpus.rebuild minted a plan")?;

        id += 1;
        let executed = ok_result(
            &mut reader,
            &mut writer,
            id,
            "corpus.rebuild",
            json!({ "plan_id": plan_id, "yes": true, "library": LIBRARY }),
        )
        .await?;
        assert_eq!(executed["library"], json!(LIBRARY), "{executed}");

        let deadline = tokio::time::sleep(Duration::from_secs(20));
        tokio::pin!(deadline);
        let mut availability: Vec<bool> = Vec::new();
        let changed = loop {
            tokio::select! {
                _ = &mut deadline => panic!(
                    "no library.changed after the execute leg; mcp.availability so far: \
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
                        Some("library.changed") => break frame["params"]["value"].clone(),
                        _ => {}
                    }
                }
            }
        };
        assert_eq!(
            availability,
            Vec::<bool>::new(),
            "no dry-run leg may pause MCP, and the first library.changed must belong to \
             the execute leg's job; the mcp.availability frames before it were \
             {availability:?} and the event carried {changed}",
        );
        assert_eq!(changed["library"], json!(LIBRARY), "{changed}");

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

/// One pipeline's two-step surface.
#[derive(Clone, Copy)]
struct Side {
    kind: ItemKind,
    noun: &'static str,
    submit: &'static str,
    set: &'static str,
    /// The params key that names the intake on a curation write.
    set_key: &'static str,
    remove: &'static str,
    reembed: &'static str,
    rebuild: &'static str,
    /// The params key that names one intake on a re-embed or a rebuild.
    only_key: &'static str,
    catalog: &'static str,
    lancedb: &'static str,
}

const BOOKS: Side = Side {
    kind: ItemKind::Book,
    noun: "book",
    submit: "ingest.submit",
    set: "metadata.set",
    set_key: "book",
    remove: "remove",
    reembed: "vectors.reembed",
    rebuild: "corpus.rebuild",
    only_key: "book",
    catalog: "catalog.db",
    lancedb: "lancedb",
};

const PAPERS: Side = Side {
    kind: ItemKind::Paper,
    noun: "paper",
    submit: "glean.submit",
    set: "papers.metadata.set",
    set_key: "intake_id",
    remove: "papers.remove",
    reembed: "papers.vectors_reembed",
    rebuild: "papers.corpus_rebuild",
    only_key: "paper",
    catalog: "papers_catalog.db",
    lancedb: "lancedb_papers",
};

fn write_source(dir: &Path, side: Side) -> Result<PathBuf> {
    let path = dir.join(format!("synthetic-{}.txt", side.noun));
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

/// Submit one source through `side`, wait for its job to be `done`, and
/// return the intake it embedded.
async fn fill_one(
    reader: &mut Reader,
    writer: &mut Writer,
    root: &Path,
    side: Side,
    path: &Path,
) -> Result<i64> {
    let submitted = ok_result(
        reader,
        writer,
        2,
        side.submit,
        json!({ "library": LIBRARY, "paths": [path] }),
    )
    .await?;
    let job = submitted["job_ids"][0]
        .as_str()
        .with_context(|| format!("no job id: {submitted}"))?
        .to_string();
    let deadline = std::time::Instant::now() + Duration::from_secs(40);
    loop {
        let listed = ok_result(reader, writer, 3, "queue.list", Value::Null).await?;
        let state = listed["jobs"]
            .as_array()
            .and_then(|rows| rows.iter().find(|row| row["id"].as_str() == Some(&job)))
            .and_then(|row| row["state"].as_str())
            .unwrap_or("missing")
            .to_string();
        match state.as_str() {
            "done" => break,
            "failed" | "cancelled" | "missing" => {
                return Err(eyre!("the fixture job did not finish clean: {listed}"));
            }
            _ if std::time::Instant::now() > deadline => {
                return Err(eyre!("the fixture job is still {state}"));
            }
            _ => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    }
    let embedded = Catalog::open_read_only(&root.join(side.catalog))?
        .intakes_with_status(side.kind, IntakeStatus::Embedded)?;
    match embedded.as_slice() {
        [intake] => Ok(intake.intake_id),
        other => Err(eyre!("expected one embedded {}: {other:?}", side.noun)),
    }
}

async fn chunk_count(lancedb: &Path) -> Result<usize> {
    Ok(match ChunkReader::open(lancedb).await? {
        Some(store) => store.count_rows().await?,
        None => 0,
    })
}

/// One side of the drift test. The three dry runs are taken while a
/// write session holds the mutex — the window a leg that takes no
/// session opens — and the target moves once it ends: a curation write
/// changes the removal's target, and the intake leaving `Embedded` for
/// `Aborted` takes it out of both the re-embed's and the rebuild's
/// states. Each execute leg is refused, and the item keeps its row and
/// its vectors.
async fn execute_legs_refuse_a_moved_target(
    registry: Arc<LibraryRegistry<OllamaEmbedClient>>,
    reader: &mut Reader,
    writer: &mut Writer,
    root: &Path,
    side: Side,
) -> Result<()> {
    let sources = tempfile::tempdir()?;
    let intake_id = fill_one(
        reader,
        writer,
        root,
        side,
        &write_source(sources.path(), side)?,
    )
    .await?;

    let held = registry
        .begin_host_write(Caller::control_plane(), LIBRARY, None)
        .map_err(|_| eyre!("{}: the write mutex is taken", side.noun))?;
    let removal = ok_result(
        reader,
        writer,
        10,
        side.remove,
        json!({ "intake_id": intake_id, "dry_run": true, "library": LIBRARY }),
    )
    .await?;
    assert_eq!(removal["intake_id"], json!(intake_id), "{removal}");
    let reembed = ok_result(
        reader,
        writer,
        11,
        side.reembed,
        json!({ side.only_key: intake_id, "dry_run": true, "library": LIBRARY }),
    )
    .await?;
    assert_eq!(
        reembed["plans"][0]["intake_id"],
        json!(intake_id),
        "{reembed}"
    );
    let rebuild = ok_result(
        reader,
        writer,
        12,
        side.rebuild,
        json!({ side.only_key: intake_id, "dry_run": true, "library": LIBRARY }),
    )
    .await?;
    assert_eq!(rebuild["rebuilt"], json!([intake_id]), "{rebuild}");
    drop(held);

    ok_result(
        reader,
        writer,
        13,
        side.set,
        json!({
            side.set_key: intake_id,
            "field": "title",
            "value": "A Title Set Between The Legs",
            "library": LIBRARY,
        }),
    )
    .await?;
    let err = error_of(
        reader,
        writer,
        14,
        side.remove,
        json!({ "plan_id": removal["plan_id"], "yes": true, "library": LIBRARY }),
    )
    .await?;
    assert_eq!(
        err["code"].as_i64(),
        Some(PLAN_TARGET_DRIFTED),
        "{}: the removal's target changed since its dry run: {err}",
        side.remove
    );
    let catalog_db = root.join(side.catalog);
    assert!(
        Catalog::open_read_only(&catalog_db)?
            .intake_by_id(intake_id)?
            .is_some(),
        "{}: a refused removal deletes nothing",
        side.remove
    );

    assert!(
        Catalog::open_for_write_unbacked(&catalog_db)?.set_intake_status(
            side.kind,
            intake_id,
            IntakeStatus::Aborted
        )?,
        "{}: the intake moves",
        side.noun
    );
    let lancedb = root.join(side.lancedb);
    let chunks = chunk_count(&lancedb).await?;
    assert!(chunks > 0, "{}: the fixture embedded chunks", side.noun);
    for (id, method, plan) in [(15, side.reembed, &reembed), (16, side.rebuild, &rebuild)] {
        let err = error_of(
            reader,
            writer,
            id,
            method,
            json!({ "plan_id": plan["plan_id"], "yes": true, "library": LIBRARY }),
        )
        .await?;
        assert_eq!(
            err["code"].as_i64(),
            Some(INVALID_PARAMS),
            "{method}: the pinned intake left the states the plan was minted over: {err}"
        );
        assert!(
            err["message"]
                .as_str()
                .is_some_and(|m| m.contains(&intake_id.to_string())),
            "{method}: the refusal names the intake: {err}"
        );
    }
    assert_eq!(
        chunk_count(&lancedb).await?,
        chunks,
        "{}: a refused execute leg leaves the vectors",
        side.noun
    );
    Ok(())
}

/// For both kinds: the execute legs of a removal, a re-embed, and a
/// rebuild planned while another write held the mutex each refuse the
/// target that moved before they were presented.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_execute_leg_refuses_a_target_that_moved_after_its_dry_run() -> Result<()> {
    let roots = world();
    let root = roots.beta.clone();
    let runtime_root = tempfile::tempdir()?;
    let runtime = start(runtime_root.path()).await?;
    let sock = runtime.control_sock.path.clone();
    let registry = Arc::clone(&runtime.registry);
    let repl_handle = tokio::task::spawn_blocking(|| -> Result<()> { Ok(()) });

    let driver = tokio::spawn(async move {
        let (mut reader, mut writer) = connect(&sock).await?;
        for side in [BOOKS, PAPERS] {
            execute_legs_refuse_a_moved_target(
                Arc::clone(&registry),
                &mut reader,
                &mut writer,
                &root,
                side,
            )
            .await?;
        }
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
