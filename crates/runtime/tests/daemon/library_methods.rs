// SPDX-License-Identifier: Apache-2.0

//! The library methods the control plane serves from the ops method
//! table, driven over the socket: the reference book's overlay edit,
//! which the table brings to this surface, the book report, which
//! grades under the library's own audit overlays as a re-audit does,
//! and the two dry runs, which are reads.
//!
//! The embedder probe bring-up performs is answered by
//! `bookrack_test_support::EmbedStub`, so no Ollama daemon is required.

#![cfg(unix)]

use std::future::Future;
use std::path::{Path, PathBuf};

use bookrack_catalog::{Catalog, NewIntake, NewOverride};
use bookrack_core::ItemKind;
use bookrack_extract::{
    Biblio, Block, BlockKind, Extraction, Provenance, TextLayerQuality, Toc, envelope_filename,
    write_envelope,
};
use bookrack_ops::Caller;
use bookrack_refs::{NewBook, NewEntry, Refs};
use bookrack_test_support::{ProcessEnv, process_env};
use eyre::{Result, eyre};
use serde_json::{Value, json};

use crate::common::{LIBRARY, Reader, Writer, build_opts, connect, join_with_deadline, recv, send};

async fn call(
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

/// Bring a daemon up on a root `seed` prepared, run `body` against its
/// socket and root, then shut it down.
async fn with_seeded_daemon<T, S, F, Fut>(seed: S, body: F) -> Result<()>
where
    T: Send + 'static,
    S: FnOnce(&Path) -> Result<T>,
    F: FnOnce(PathBuf, PathBuf, T) -> Fut + Send + 'static,
    Fut: Future<Output = Result<()>> + Send + 'static,
{
    process_env(ProcessEnv::daemon());
    let data_root = tempfile::tempdir()?;
    let runtime_root = tempfile::tempdir()?;
    let seeded = seed(data_root.path())?;
    let runtime = bookrack_runtime::DaemonRuntime::start(build_opts(
        data_root.path().into(),
        runtime_root.path().into(),
        false,
    ))
    .await?;
    let sock = runtime.control_sock.path.clone();
    let root = data_root.path().to_path_buf();
    let repl_handle = tokio::task::spawn_blocking(|| -> Result<()> { Ok(()) });
    let driver = tokio::spawn(async move {
        let outcome = body(sock.clone(), root, seeded).await;
        let (_, mut w) = connect(&sock).await?;
        send(
            &mut w,
            r#"{"jsonrpc":"2.0","id":99,"method":"daemon.shutdown"}"#,
        )
        .await?;
        outcome
    });
    join_with_deadline(runtime, repl_handle, driver).await
}

/// The name the daemon serves its one library under.
async fn served_name(reader: &mut Reader, w: &mut Writer) -> Result<String> {
    let rows = ok_result(reader, w, 1, "library.list", json!({})).await?;
    rows[0]["name"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| eyre!("library.list names no library: {rows}"))
}

/// One reference book with one entry, written before bring-up.
fn seed_reference(root: &Path) -> Result<()> {
    let refs = Refs::open_for_write(&root.join("reference.db"), &root.join("backup"))?;
    refs.upsert_book(&NewBook {
        book_slug: "book_a".to_owned(),
        schema_name: "name_translation".to_owned(),
        schema_version: 1,
        parser_version: "0.1.0".to_owned(),
        title_zh: "book a".to_owned(),
        title_en: None,
        edition: None,
        publisher: None,
        year: None,
        isbn: None,
        authority_rank: 10,
        built_at: "2026-06-25T00:00:00Z".to_owned(),
        intake_id: None,
    })?;
    refs.upsert_entry(&NewEntry {
        book_slug: "book_a".to_owned(),
        entry_key: "ashgrovewren".to_owned(),
        headword: "Ashgrove, Wren".to_owned(),
        aliases: vec![],
        payload: json!({ "country": "UK" }),
        fts_text: "Ashgrove, Wren".to_owned(),
        source: json!({ "book_slug": "book_a", "page": 1, "sheet": 1 }),
        quality_flags: vec![],
    })?;
    Ok(())
}

/// The property-catalog key the overlay test edits.
const OVERLAY_KEY: &str = "country";

/// `reference.overlay_set` is a control-plane method: an edit lands and
/// the next lookup reads it, an overlay key outside the property
/// catalog is caller input, and a call naming no library is refused
/// as caller input.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reference_overlay_set_over_control_plane() -> Result<()> {
    with_seeded_daemon(seed_reference, |sock, _root, ()| async move {
        let (mut r, mut w) = connect(&sock).await?;
        let library = served_name(&mut r, &mut w).await?;

        let receipt = ok_result(
            &mut r,
            &mut w,
            2,
            "reference.overlay_set",
            json!({
                "library": library,
                "book_slug": "book_a",
                "entry_key": "ashgrovewren",
                "overlay": { OVERLAY_KEY: "GB" },
                "reason": "the second edition",
            }),
        )
        .await?;
        assert_eq!(receipt["book_slug"], "book_a", "{receipt}");
        assert_eq!(receipt["entry_key"], "ashgrovewren", "{receipt}");
        assert!(receipt["edited_at"].is_string(), "{receipt}");

        let found = ok_result(
            &mut r,
            &mut w,
            3,
            "reference.lookup",
            json!({ "library": library, "book": "book_a", "entry_key": "ashgrovewren" }),
        )
        .await?;
        let hit = &found["hits"][0];
        assert_eq!(hit["has_overlay"], true, "{found}");
        assert_eq!(hit["edit_reason"], "the second edition", "{found}");
        assert_eq!(hit["payload"][OVERLAY_KEY], "GB", "{found}");

        let refused = call(
            &mut r,
            &mut w,
            4,
            "reference.overlay_set",
            json!({
                "library": library,
                "book_slug": "book_a",
                "entry_key": "ashgrovewren",
                "overlay": { "no_such_property": 1 },
                "reason": "r",
            }),
        )
        .await?;
        assert_eq!(refused["error"]["code"], -32602, "{refused}");

        let unnamed = call(
            &mut r,
            &mut w,
            5,
            "reference.overlay_set",
            json!({
                "book_slug": "book_a",
                "entry_key": "ashgrovewren",
                "overlay": { OVERLAY_KEY: "IE" },
                "reason": "r",
            }),
        )
        .await?;
        assert_eq!(unnamed["error"]["code"], -32602, "{unnamed}");
        let message = unnamed["error"]["message"].as_str().unwrap_or_default();
        assert!(message.contains("library"), "{unnamed}");
        Ok(())
    })
    .await
}

fn sample_extraction() -> Extraction {
    Extraction {
        blocks: vec![
            Block {
                kind: BlockKind::Heading { level: 1 },
                text: "Chapter One".into(),
                source_unit: 0,
                style: None,
            },
            Block {
                kind: BlockKind::Body,
                text: "Some sample prose for the audit body sample.".into(),
                source_unit: 0,
                style: None,
            },
        ],
        toc: Toc::default(),
        biblio: Biblio::default(),
        provenance: Provenance {
            adapter: "txt".into(),
            extractor_version: 1,
            text_layer_quality: TextLayerQuality::BornDigital,
            skipped_units: vec![],
            derived_from_sha256: None,
            partial_pages: None,
            source_of_structure: None,
            fallbacks: Vec::new(),
            rule: None,
        },
    }
}

/// A book with a cached extraction whose title is overridden to the
/// placeholder `Untitled`.
fn seed_placeholder_book(root: &Path) -> Result<i64> {
    let books = root.join("books");
    std::fs::create_dir_all(&books)?;
    let mut catalog = Catalog::open_for_write_unbacked(&root.join("catalog.db"))?;
    let intake_id = catalog
        .register_intake(
            ItemKind::Book,
            &NewIntake::new("sha-report").format("txt").byte_size(1),
        )?
        .into_intake()
        .intake_id;
    let path = books.join(envelope_filename(ItemKind::Book, intake_id));
    write_envelope(&path, &sample_extraction(), intake_id, "sha-report")?;
    catalog.set_stored_path(ItemKind::Book, intake_id, &path.to_string_lossy())?;
    catalog.set_override(&NewOverride::new(
        intake_id,
        ItemKind::Book,
        "title",
        Some("Untitled".to_owned()),
        "human",
    ))?;
    Ok(intake_id)
}

/// Whether the report's `title` row carries the placeholder flag.
fn title_is_flagged(report: &Value) -> bool {
    report["fields"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|row| row["field"] == "title")
        .and_then(|row| row["flags"].as_array())
        .is_some_and(|flags| flags.iter().any(|flag| flag == "placeholder_value"))
}

/// The control plane's book report grades under the library's audit
/// profile overlay, read when the call arrives: the rules a re-audit of
/// the book would store under.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_book_report_grades_under_the_librarys_profile_overlay() -> Result<()> {
    with_seeded_daemon(seed_placeholder_book, |sock, root, book| async move {
        let (mut r, mut w) = connect(&sock).await?;
        let shipped = ok_result(
            &mut r,
            &mut w,
            2,
            "library.show_metadata_report",
            json!({ "library": LIBRARY, "intake_id": book }),
        )
        .await?;
        assert!(
            title_is_flagged(&shipped),
            "the shipped profile flags a placeholder title: {shipped}"
        );

        let rules = root.join("audit-rules");
        std::fs::create_dir_all(&rules)?;
        std::fs::write(
            rules.join("audit_profile.local.toml"),
            "schema_version = 1\n\n[title]\nplaceholder_check = false\n",
        )?;
        let overlaid = ok_result(
            &mut r,
            &mut w,
            3,
            "library.show_metadata_report",
            json!({ "library": LIBRARY, "intake_id": book }),
        )
        .await?;
        assert!(
            !title_is_flagged(&overlaid),
            "the overlay turns the placeholder check off: {overlaid}"
        );
        Ok(())
    })
    .await
}

/// Both catalogs at the current schema, so a dry run that registered
/// its run would find a catalog to put the row in, and a directory
/// holding one source each dry run accepts.
fn seed_dry_run_inputs(root: &Path) -> Result<PathBuf> {
    drop(Catalog::open_for_write_unbacked(&root.join("catalog.db"))?);
    drop(Catalog::open_for_write_unbacked(
        &root.join("papers_catalog.db"),
    )?);
    let inputs = root.join("inputs");
    std::fs::create_dir_all(&inputs)?;
    std::fs::write(
        inputs.join("sample.txt"),
        "A Sample Title\n\nOne paragraph of body text.\n",
    )?;
    Ok(inputs)
}

/// Subscribe on a fresh connection and drain the snapshot bundle, whose
/// last channel is `daemon.version`, so only live broadcasts follow.
async fn subscribe_live(sock: &Path) -> Result<Reader> {
    let (mut reader, mut w) = connect(sock).await?;
    send(
        &mut w,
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

/// The commands of every `pipeline_runs` row in the catalog at `db`.
fn pipeline_run_commands(db: &Path) -> Result<Vec<String>> {
    Ok(Catalog::open_read_only(db)?
        .list_pipeline_runs(None, None)?
        .into_iter()
        .map(|run| run.command)
        .collect())
}

/// Bring a daemon up on a root seeded by [`seed_dry_run_inputs`], with
/// or without a queue worker, and run `dryrun` and `papers.dryrun` over
/// the input directory; each must answer for the one file there.
///
/// With `hold_write`, a write session is held over the library from
/// before the first call until both have answered, and a subscriber
/// watches the event stream across them: the session's release is then
/// the first `mcp.availability` it sees, because neither dry run
/// pauses MCP.
///
/// Returns the data root once the daemon is down, so a caller can read
/// what the runs left in its stores.
async fn run_both_dry_runs(queue_worker: bool, hold_write: bool) -> Result<tempfile::TempDir> {
    process_env(ProcessEnv::daemon());
    let data_root = tempfile::tempdir()?;
    let runtime_root = tempfile::tempdir()?;
    let inputs = seed_dry_run_inputs(data_root.path())?;
    let runtime = bookrack_runtime::DaemonRuntime::start(build_opts(
        data_root.path().into(),
        runtime_root.path().into(),
        queue_worker,
    ))
    .await?;
    let sock = runtime.control_sock.path.clone();
    let held = if hold_write {
        Some(
            runtime
                .registry
                .begin_host_write(Caller::control_plane(), LIBRARY, None)
                .map_err(|_| eyre!("the write mutex is taken at bring-up"))?,
        )
    } else {
        None
    };
    let repl_handle = tokio::task::spawn_blocking(|| -> Result<()> { Ok(()) });
    let driver = tokio::spawn(async move {
        let mut observer = match held {
            Some(_) => Some(subscribe_live(&sock).await?),
            None => None,
        };
        let (mut r, mut w) = connect(&sock).await?;
        for (id, method) in [(2, "dryrun"), (3, "papers.dryrun")] {
            let result = ok_result(
                &mut r,
                &mut w,
                id,
                method,
                json!({ "library": LIBRARY, "path": inputs }),
            )
            .await?;
            assert_eq!(result["file_count"], json!(1), "{method}: {result}");
            let keys: Vec<&str> = result
                .as_object()
                .map(|reply| reply.keys().map(String::as_str).collect())
                .unwrap_or_default();
            assert_eq!(
                keys,
                ["file_count", "jsonl_path", "summary", "summary_path"],
                "{method}: the reply is the outcome alone, with no library key"
            );
        }
        drop(held);
        if let Some(observer) = observer.as_mut() {
            let first = crate::common::await_channel(
                observer,
                "mcp.availability",
                std::time::Duration::from_secs(10),
            )
            .await?;
            assert_eq!(
                first["params"]["value"],
                json!({ "paused": false }),
                "the first mcp.availability after the dry runs must be the held \
                 session's release, not a pause of their own: {first}"
            );
        }
        send(
            &mut w,
            r#"{"jsonrpc":"2.0","id":99,"method":"daemon.shutdown"}"#,
        )
        .await?;
        let _ = recv(&mut r).await?;
        Ok::<(), eyre::Report>(())
    });
    join_with_deadline(runtime, repl_handle, driver).await?;
    Ok(data_root)
}

/// Both dry runs answer on a host that spawned no queue worker: they
/// enqueue nothing, so there is nothing for the missing worker to run.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_dry_runs_answer_on_a_host_without_a_queue_worker() -> Result<()> {
    run_both_dry_runs(false, false).await.map(drop)
}

/// Both dry runs answer while a write session is open on their
/// library, and neither pauses MCP: they read the library and take no
/// session of their own.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_dry_runs_answer_beside_a_write_in_flight_and_pause_nothing() -> Result<()> {
    run_both_dry_runs(true, true).await.map(drop)
}

/// Neither dry run registers a pipeline run, though both catalogs could
/// take the row: `bookrack runs list` lists the runs that wrote.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_dry_runs_register_no_pipeline_run() -> Result<()> {
    let root = run_both_dry_runs(true, false).await?;
    for catalog in ["catalog.db", "papers_catalog.db"] {
        let commands = pipeline_run_commands(&root.path().join(catalog))?;
        assert!(commands.is_empty(), "{catalog} registered {commands:?}");
    }
    Ok(())
}
