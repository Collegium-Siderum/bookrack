// SPDX-License-Identifier: Apache-2.0

//! Handler-level contract tests through the real MCP transport.
//!
//! Each test boots `bookrack_mcp::serve` over a registry whose single
//! handle wraps a real, freshly seeded catalog in a tempdir, connects
//! a real streamable-HTTP MCP client, and drives tool calls end to
//! end. The pinned contracts are the ones an agent client depends on
//! and no other layer asserts:
//!
//! * a successful tool response is one text content block whose text
//!   is the JSON body, fields in their declared order; a tool whose
//!   answer is always an object publishes an output schema and carries
//!   the same value as structured content, and a tool whose answer may
//!   be `null` or is an array publishes none and carries structured
//!   content only beside an object — for the per-request client too;
//! * `library.show_book` reads an unknown intake as a `null` body
//!   rather than an error;
//! * an unknown or skipped `library` selector is `-32010`, the code the
//!   control plane gives it; a caller-input edit fault, a write against
//!   an unknown intake, a malformed `kind`, and params that do not fit
//!   a tool all surface as `invalid_params`, while an environmental
//!   fault surfaces as `internal_error`;
//! * every recorded tool-call row carries `source = "mcp"`: the
//!   shared `Ops` carries no caller, and the tool passes its own to
//!   the read it runs;
//! * a metadata write refused once it holds the write mutex is
//!   logged as an `error` row, and one refused busy is not logged;
//! * `library.info` for a selected library reports that library's
//!   root and name, not the ones of the library the daemon came up
//!   on;
//! * `library.metadata.reaudit` and `library.show_metadata_report`
//!   grade under the library's audit overlays, read when the call
//!   arrives;
//! * `session.info` lists each mounted library with its own root, and
//!   names no default;
//! * `session.queue_status` filters `recent` on a state before capping
//!   it, counts the whole queue, refuses a state no job can be in,
//!   carries a failure's cause as the job recorded it, and names the
//!   operation of each row, a maintenance job's without a path;
//! * a client on protocol version 2026-07-28, served one request at a
//!   time, receives a tool's `invalid_params` in band under HTTP 200,
//!   and a request that neither initializes nor names a session is
//!   answered HTTP 400;
//! * `initialize` advertises the tools capability alone, and the list
//!   and completion methods of the capabilities it leaves out are
//!   answered method-not-found.
//!
//! The registry carries two libraries on two roots so a card whose
//! identity and counts came from different libraries is observable.

use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bookrack_catalog::{Catalog, IntakeStatus, NewIntake};
use bookrack_config::{Config, DaemonConfig, DaemonFlags, EnvSnapshot};
use bookrack_core::queue::{IngestJob, JobOp, JobState, Priority, QueueJob, QueueState};
use bookrack_core::{ItemKind, PartitionIdx};
use bookrack_embed::OllamaEmbedClient;
use bookrack_extract::{Biblio, Block, BlockKind, Extraction, Provenance, TextLayerQuality, Toc};
use bookrack_extract::{envelope_filename, write_envelope};
use bookrack_mcp::{ProcessEndpoints, TRANSLATE_TOOLS};
use bookrack_obs::LogStreamHandle;
use bookrack_ops::methods::AccessKind;
use bookrack_ops::registry::{LibraryHandle, LibraryRegistry};
use bookrack_ops::write_session::{ChangeSink, WriteIntent};
use bookrack_ops::{Caller, Ops};
use bookrack_runtime::control::jsonrpc::{BUSY, INVALID_LIBRARY};
use bookrack_test_support::{ProcessEnv, process_env};
use rmcp::ServiceExt;
use rmcp::model::{CallToolRequestParams, CallToolResult, ErrorCode, JsonObject};
use rmcp::service::{RoleClient, RunningService, ServiceError};
use rmcp::transport::StreamableHttpClientTransport;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::broadcast;
use tokio::time::timeout;

struct Fixture {
    _tmp: tempfile::TempDir,
    /// Root of the first registered library, `fixture`.
    root: PathBuf,
    /// Root of the second registered library, `second`.
    second_root: PathBuf,
    catalog_db: PathBuf,
    intake_id: i64,
    /// The registry `serve` routes through.
    registry: Arc<LibraryRegistry<OllamaEmbedClient>>,
    /// What the registry's sessions told their host.
    changes: Arc<RecordingSink>,
    /// The queue snapshot `serve` reads, held so a test can seed jobs.
    queue_state: Arc<Mutex<QueueState>>,
    addr: SocketAddr,
    shutdown_tx: broadcast::Sender<()>,
    server: tokio::task::JoinHandle<eyre::Result<()>>,
}

impl Fixture {
    /// Seed a one-book catalog under the first library's root, add an
    /// empty second library on its own root, boot `serve` on an
    /// ephemeral port, and wait until the listener accepts.
    async fn start() -> Fixture {
        // Both libraries resolve through the sandbox registry, as the
        // daemon's do, so each configuration carries its own name and
        // root; the sandbox also keeps the status card's registry read
        // off the machine running the tests.
        let sandbox = process_env(ProcessEnv::isolated());
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().join("fixture-root");
        let second_root = tmp.path().join("second-root");
        for dir in [&root, &second_root] {
            std::fs::create_dir_all(dir).expect("library root");
        }
        let (cfg, second_cfg) = {
            // The registry is one file per process: write and resolve
            // under a lock so concurrent fixtures see their own entries.
            static REGISTRY: Mutex<()> = Mutex::new(());
            let _guard = REGISTRY.lock().expect("registry lock");
            sandbox.write_registry_entries(&[
                ("fixture", root.as_path()),
                ("second", second_root.as_path()),
            ]);
            (resolve("fixture"), resolve("second"))
        };
        let catalog_db = root.join("catalog.db");
        // An empty catalog, so the second library is a real root rather
        // than a bare directory.
        Catalog::open_for_write_unbacked(&second_root.join("catalog.db"))
            .expect("open second catalog");
        let intake_id = {
            let mut catalog = Catalog::open_for_write_unbacked(&catalog_db).expect("open catalog");
            catalog
                .register_intake(
                    ItemKind::Book,
                    &NewIntake::new("sha-fixture").format("epub"),
                )
                .expect("register intake")
                .into_intake()
                .intake_id
        };

        let changes = Arc::new(RecordingSink::default());
        let registry = LibraryRegistry::from_handles_with_sink(
            [handle("fixture", cfg), handle("second", second_cfg)],
            Arc::clone(&changes) as Arc<dyn ChangeSink>,
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local addr");

        let (shutdown_tx, shutdown_rx) = broadcast::channel::<()>(4);
        let endpoints = ProcessEndpoints {
            mcp_addr: addr.to_string(),
            ollama_url: "http://127.0.0.1:1".to_string(),
        };
        let serve_tx = shutdown_tx.clone();
        let serve_registry = registry.clone();
        let queue_state = Arc::new(Mutex::new(QueueState::default()));
        let serve_queue = queue_state.clone();
        let server = tokio::spawn(async move {
            bookrack_mcp::serve(
                serve_registry,
                endpoints,
                Instant::now(),
                test_identity(),
                LogStreamHandle::default(),
                serve_queue,
                serve_tx,
                test_event_stream(),
                listener,
                shutdown_rx,
            )
            .await
        });

        timeout(Duration::from_secs(5), async {
            loop {
                match TcpStream::connect(addr).await {
                    Ok(stream) => break drop(stream),
                    Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
                }
            }
        })
        .await
        .expect("serve accepts a connection within 5s");

        Fixture {
            _tmp: tmp,
            root,
            second_root,
            catalog_db,
            intake_id,
            registry,
            changes,
            queue_state,
            addr,
            shutdown_tx,
            server,
        }
    }

    /// Register one book and drive it to `status`, returning its
    /// intake id.
    fn seed_book(&self, sha: &str, status: IntakeStatus) -> i64 {
        let mut catalog = Catalog::open_for_write_unbacked(&self.catalog_db).expect("open catalog");
        let intake_id = catalog
            .register_intake(ItemKind::Book, &NewIntake::new(sha).format("epub"))
            .expect("register intake")
            .into_intake()
            .intake_id;
        catalog
            .set_intake_status(ItemKind::Book, intake_id, status)
            .expect("set status");
        intake_id
    }

    /// Register one book with a cached extraction envelope, so a
    /// re-audit has something to grade, and return its intake id.
    fn seed_audited_book(&self, sha: &str) -> i64 {
        let books_dir = self.root.join("books");
        std::fs::create_dir_all(&books_dir).expect("books dir");
        let mut catalog = Catalog::open_for_write_unbacked(&self.catalog_db).expect("open catalog");
        let intake_id = catalog
            .register_intake(
                ItemKind::Book,
                &NewIntake::new(sha).format("txt").byte_size(1),
            )
            .expect("register intake")
            .into_intake()
            .intake_id;
        let path = books_dir.join(envelope_filename(ItemKind::Book, intake_id));
        write_envelope(&path, &sample_extraction(), intake_id, sha).expect("write envelope");
        catalog
            .set_stored_path(ItemKind::Book, intake_id, &path.to_string_lossy())
            .expect("stored path");
        intake_id
    }

    /// Write `contents` as `file` under the first library's
    /// `audit-rules/` overlay directory.
    fn write_audit_rule(&self, file: &str, contents: &str) {
        let rules = self.root.join("audit-rules");
        std::fs::create_dir_all(&rules).expect("audit-rules dir");
        std::fs::write(rules.join(file), contents).expect("write overlay");
    }

    /// The `flagged` count of the newest re-audit row on `intake_id`'s
    /// pipeline trail: how many fields that re-audit flagged.
    fn last_reaudit_flagged(&self, intake_id: i64) -> u64 {
        let rows = Catalog::open_for_write_unbacked(&self.catalog_db)
            .expect("reopen catalog")
            .pipeline_audit_for_book(PartitionIdx::new(intake_id).root().get())
            .expect("pipeline trail");
        let summary = rows
            .iter()
            .rev()
            .find(|row| row.pipeline_run_id.starts_with("reaudit-"))
            .and_then(|row| row.metric_summary.clone())
            .expect("a re-audit row with a metric summary");
        let summary: serde_json::Value =
            serde_json::from_str(&summary).expect("metric summary is JSON");
        summary["flagged"]
            .as_u64()
            .unwrap_or_else(|| panic!("no flagged count: {summary}"))
    }

    /// Replace the queue snapshot with `jobs`, in enqueue order.
    fn seed_queue(&self, jobs: impl IntoIterator<Item = QueueJob>) {
        let mut queue = self.queue_state.lock().expect("queue state lock");
        queue.jobs = jobs.into_iter().collect();
    }

    async fn connect(&self) -> RunningService<RoleClient, ()> {
        let transport =
            StreamableHttpClientTransport::from_uri(format!("http://{}/mcp", self.addr));
        ().serve(transport).await.expect("mcp client handshake")
    }

    async fn stop(self) {
        let _ = self.shutdown_tx.send(());
        let _ = timeout(Duration::from_secs(5), self.server).await;
    }
}

/// One call of each translate write tool against the default library,
/// with params that deserialize.
fn translate_writes() -> Vec<CallToolRequestParams> {
    vec![
        call(
            "translate.plan",
            serde_json::json!({ "library": "fixture", "intake_id": 1, "target_lang": "zh" }),
        ),
        call(
            "translate.resegment",
            serde_json::json!({ "library": "fixture", "unit_id": 1, "new_spans": [] }),
        ),
        call(
            "translate.propose",
            serde_json::json!({
                "library": "fixture",
                "segment_id": 1,
                "expected_version": 1,
                "stage": "draft",
                "text": "a draft",
                "rationale": "contract test",
            }),
        ),
        call(
            "translate.seal",
            serde_json::json!({ "library": "fixture", "segment_id": 1, "expected_version": 1 }),
        ),
        call(
            "translate.import",
            serde_json::json!({
                "library": "fixture",
                "unit_id": 1,
                "fills": [],
                "source_kind": "imported",
            }),
        ),
        call(
            "translate.tm_rebuild",
            serde_json::json!({ "library": "fixture" }),
        ),
        new_term(),
    ]
}

/// A `translate.glossary_propose` call recording one library-scoped
/// term.
fn new_term() -> CallToolRequestParams {
    call(
        "translate.glossary_propose",
        serde_json::json!({
            "library": "fixture",
            "mode": "create_term",
            "rationale": "contract test",
            "scope": "library",
            "source_lang": "en",
            "source_term": "lantern",
            "term_kind": "term",
            "target_lang": "zh",
            "target_term": "deng",
        }),
    )
}

/// One call of each translate read tool against the default library,
/// with params that deserialize.
fn translate_reads() -> Vec<CallToolRequestParams> {
    vec![
        call(
            "translate.fetch_segment",
            serde_json::json!({ "library": "fixture", "segment_id": 1 }),
        ),
        call(
            "translate.tm_search",
            serde_json::json!({
                "library": "fixture",
                "text": "a lantern",
                "source_lang": "en",
                "target_lang": "zh",
            }),
        ),
        call(
            "translate.list_pending",
            serde_json::json!({ "library": "fixture", "intake_id": 1, "target_lang": "zh" }),
        ),
    ]
}

/// The names `calls` address.
fn names_of(calls: &[CallToolRequestParams]) -> BTreeSet<String> {
    calls.iter().map(|call| call.name.to_string()).collect()
}

/// The translate tools the table declares `kind`.
fn translate_tools_declared(kind: AccessKind) -> BTreeSet<String> {
    TRANSLATE_TOOLS
        .iter()
        .filter(|tool| tool.access == kind)
        .map(|tool| tool.name.to_owned())
        .collect()
}

/// A translate tool takes the daemon's write mutex exactly when the
/// table declares it a write. While another session holds the mutex
/// every declared write is refused as retryable and creates nothing,
/// and every declared read is served. Once the session ends a write
/// lands inside a session of its own, which starts and ends without
/// announcing the library.
#[tokio::test]
async fn a_translate_tool_takes_the_write_mutex_as_its_table_row_declares() {
    let reads = translate_reads();
    let writes = translate_writes();
    assert_eq!(
        names_of(&reads),
        translate_tools_declared(AccessKind::Read),
        "one read call per translate tool the table declares read"
    );
    assert_eq!(
        names_of(&writes),
        translate_tools_declared(AccessKind::Write),
        "one write call per translate tool the table declares write"
    );

    let fx = Fixture::start().await;
    let client = fx.connect().await;
    let translate_db = bookrack_config::translate_db_in(&fx.root);

    let held = fx
        .registry
        .begin_host_write(Caller::cli(), "fixture", None)
        .expect("hold the write mutex");
    fx.changes.take();
    for request in reads {
        let name = request.name.to_string();
        if let Err(err) = client.call_tool(request).await {
            let refused = rpc_error(err);
            assert_ne!(
                refused.code,
                ErrorCode(BUSY),
                "{name} is declared read and must not wait for the write mutex: {refused:?}"
            );
        }
    }
    for request in writes {
        let name = request.name.to_string();
        let busy = rpc_error(
            client
                .call_tool(request)
                .await
                .expect_err("the write must wait its turn"),
        );
        assert_eq!(busy.code, ErrorCode(BUSY), "{name}: {busy:?}");
        assert_eq!(
            busy.data.as_ref().map(|data| data["retryable"].clone()),
            Some(serde_json::json!(true)),
            "{name}: {busy:?}"
        );
    }
    assert!(
        !translate_db.exists(),
        "a busy write must not have created the translation store"
    );

    drop(held);
    fx.changes.take();
    client
        .call_tool(new_term())
        .await
        .expect("the write goes through once the session ends");
    assert!(translate_db.exists(), "the write created the store");
    assert_eq!(fx.changes.take(), ["started fixture", "ended fixture"]);

    let _ = client.cancel().await;
    fx.stop().await;
}

/// A translate tool naming a library the registry does not serve is
/// refused as every other tool is: the invalid-library code, with the
/// served names in the hint.
#[tokio::test]
async fn a_translate_tool_naming_an_unknown_library_is_an_invalid_library() {
    let fx = Fixture::start().await;
    let client = fx.connect().await;

    for request in [
        call(
            "translate.list_pending",
            serde_json::json!({ "library": "ghost", "intake_id": 1, "target_lang": "zh" }),
        ),
        call(
            "translate.tm_rebuild",
            serde_json::json!({ "library": "ghost" }),
        ),
    ] {
        let name = request.name.to_string();
        let refused = rpc_error(
            client
                .call_tool(request)
                .await
                .expect_err("an unknown library must be refused"),
        );
        assert_eq!(
            refused.code,
            ErrorCode(INVALID_LIBRARY),
            "{name}: {refused:?}"
        );
        let hint = refused.data.as_ref().map(|data| data["hint"].to_string());
        assert!(
            hint.as_deref().is_some_and(|hint| hint.contains("fixture")),
            "{name}: the hint names a served library: {refused:?}"
        );
    }

    let _ = client.cancel().await;
    fx.stop().await;
}

/// A change sink that keeps what it heard, one line per call, in order.
#[derive(Default)]
struct RecordingSink(Mutex<Vec<String>>);

impl RecordingSink {
    fn push(&self, line: String) {
        self.0.lock().expect("sink lock").push(line);
    }

    /// Everything heard so far, leaving the record empty.
    fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.0.lock().expect("sink lock"))
    }
}

impl ChangeSink for RecordingSink {
    fn exclusive_write_started(&self, intent: &WriteIntent) {
        self.push(format!("started {}", intent.library));
    }

    fn library_changed(&self, library: &str) {
        self.push(format!("changed {library}"));
    }

    fn exclusive_write_ended(&self, intent: &WriteIntent) {
        self.push(format!("ended {}", intent.library));
    }
}

/// Resolve the registry library `name` the way the daemon does for
/// each library it serves.
fn resolve(name: &str) -> Arc<Config> {
    Arc::new(
        Config::resolve(
            name,
            &DaemonConfig::resolve(&EnvSnapshot::capture(), &DaemonFlags::default()),
        )
        .expect("resolve a registered library"),
    )
}

/// A library handle over `cfg`. The configuration names the same root
/// the catalog was opened under, so the handle's two halves are one
/// library's.
fn handle(name: &str, cfg: Arc<Config>) -> Arc<LibraryHandle<OllamaEmbedClient>> {
    let ops = Ops::<OllamaEmbedClient>::catalog_only(
        cfg.corpus_db(),
        cfg.catalog_db(),
        &cfg.lancedb_dir(),
        cfg.books_dir(),
        cfg.backup_dir(),
    );
    LibraryHandle::new(name, cfg, ops)
}

/// A two-block extraction with no bibliographic fields, so every
/// field the audit grades comes from the catalog's effective view.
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

/// A finished book job `job-<n>` in `state`, enqueued `n` seconds after
/// a fixed origin so that seeding jobs in order of `n` is enqueue order.
fn finished_job(n: u32, state: JobState, error: Option<&str>) -> QueueJob {
    finished_job_with(n, state, error, None)
}

/// [`finished_job`] with the classified diagnostic the daemon records
/// beside a failure it recognised.
fn finished_job_with(
    n: u32,
    state: JobState,
    error: Option<&str>,
    problem: Option<bookrack_core::Problem>,
) -> QueueJob {
    let at = chrono::DateTime::from_timestamp(1_700_000_000 + i64::from(n), 0).expect("timestamp");
    QueueJob {
        id: format!("job-{n:02}"),
        library: "fixture".to_string(),
        priority: Priority::Normal,
        kind: ItemKind::Book,
        op: JobOp::Ingest(IngestJob::file(format!("/srv/books/{n:02}.epub"))),
        state,
        queued_at: at,
        started_at: Some(at),
        finished_at: Some(at),
        error: error.map(str::to_string),
        problem,
        error_code: None,
        merged_into: None,
        result: None,
    }
}

/// The ids of a `session.queue_status` body's `recent` rows, in order.
fn recent_ids(body: &serde_json::Value) -> Vec<String> {
    body["recent"]
        .as_array()
        .expect("recent list")
        .iter()
        .map(|row| row["id"].as_str().expect("row id").to_string())
        .collect()
}

/// A tool call: `name` with a JSON-object argument payload.
fn call(name: &'static str, arguments: serde_json::Value) -> CallToolRequestParams {
    let arguments: JsonObject = arguments
        .as_object()
        .cloned()
        .expect("tool arguments are a JSON object");
    CallToolRequestParams::new(name).with_arguments(arguments)
}

/// Decode the single text content block a successful tool call
/// returns.
fn body_json(result: &CallToolResult) -> serde_json::Value {
    assert_ne!(
        result.is_error,
        Some(true),
        "tool reported an error: {result:?}"
    );
    assert_eq!(
        result.content.len(),
        1,
        "one text block per response: {result:?}"
    );
    let text = result.content[0]
        .as_text()
        .expect("a text content block")
        .text
        .clone();
    serde_json::from_str(&text).expect("tool body is JSON")
}

/// Unwrap the JSON-RPC error a rejected tool call surfaces as.
fn rpc_error(err: ServiceError) -> rmcp::model::ErrorData {
    match err {
        ServiceError::McpError(data) => data,
        other => panic!("expected an MCP error, got {other:?}"),
    }
}

/// Send one raw HTTP/1.1 `POST /mcp` carrying `headers` and `body`,
/// and return the status code with the whole response as text. The
/// MCP client folds a non-2xx status into a transport error, so the
/// status line is only observable on a raw socket.
async fn post_raw(addr: SocketAddr, headers: &[(&str, &str)], body: String) -> (u16, String) {
    use std::fmt::Write as _;
    use std::io::{Read, Write};

    let mut request = format!(
        "POST /mcp HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\
         Content-Type: application/json\r\nAccept: application/json, text/event-stream\r\n\
         Content-Length: {}\r\n",
        body.len()
    );
    for (name, value) in headers {
        let _ = write!(request, "{name}: {value}\r\n");
    }
    request.push_str("\r\n");
    request.push_str(&body);

    tokio::task::spawn_blocking(move || {
        let mut stream = std::net::TcpStream::connect(addr).expect("connect to /mcp");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("set read timeout");
        stream.write_all(request.as_bytes()).expect("write request");
        let mut raw = Vec::new();
        // A timeout ends the read with what has arrived; the asserts
        // below say whether that was enough.
        let _ = stream.read_to_end(&mut raw);
        let text = String::from_utf8_lossy(&raw).into_owned();
        let status = text
            .split(' ')
            .nth(1)
            .and_then(|code| code.parse().ok())
            .unwrap_or_else(|| panic!("an HTTP status line, got: {text:?}"));
        (status, text)
    })
    .await
    .expect("raw request task")
}

#[tokio::test]
async fn a_tool_call_round_trips_and_is_attributed_to_the_mcp_surface() {
    let fx = Fixture::start().await;
    let client = fx.connect().await;

    let result = client
        .call_tool(call(
            "library.stats",
            serde_json::json!({ "library": "fixture" }),
        ))
        .await
        .expect("library.stats");
    let body = body_json(&result);
    let by_status = body["intake_counts_by_status"]
        .as_object()
        .expect("counts map");
    let total: u64 = by_status.values().filter_map(|v| v.as_u64()).sum();
    assert_eq!(total, 1, "one seeded intake, got: {body}");
    assert_eq!(body["intake_count_by_format"]["epub"], 1);

    // The handle is shared by every surface and names none, so the
    // recorded source is the one the tool passed with the read.
    let catalog = Catalog::open_for_write_unbacked(&fx.catalog_db).expect("reopen catalog");
    let rows = catalog
        .tool_calls_for_tool("library.stats")
        .expect("tool calls");
    assert_eq!(rows.len(), 1, "one recorded call");
    assert_eq!(rows[0].source, "mcp");
    assert_eq!(rows[0].status, "ok");

    let _ = client.cancel().await;
    fx.stop().await;
}

#[tokio::test]
async fn show_book_reads_an_unknown_intake_as_a_null_body() {
    let fx = Fixture::start().await;
    let client = fx.connect().await;

    let result = client
        .call_tool(call(
            "library.show_book",
            serde_json::json!({ "library": "fixture", "intake_id": 999_999 }),
        ))
        .await
        .expect("library.show_book");
    assert!(
        body_json(&result).is_null(),
        "an unknown intake must read as null, not an error"
    );

    let _ = client.cancel().await;
    fx.stop().await;
}

/// The two reads by node answer `kind: "reference"` with
/// `invalid_params`. The deadline is part of the assertion: a tool
/// body that ends without a result leaves the request open, which a
/// client sees as a call that never returns.
#[tokio::test]
async fn a_passage_read_of_the_reference_kind_is_invalid_params() {
    let fx = Fixture::start().await;
    let client = fx.connect().await;

    for tool in ["library.read_context", "library.read_span"] {
        let answer = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            client.call_tool(call(
                tool,
                serde_json::json!({ "library": "fixture", "node_id": 1, "kind": "reference" }),
            )),
        )
        .await
        .unwrap_or_else(|_| panic!("{tool} sent no answer for kind reference"));
        let data = rpc_error(answer.expect_err("the reference kind must be rejected"));
        assert_eq!(
            data.code,
            ErrorCode::INVALID_PARAMS,
            "{tool}: {}",
            data.message
        );
        assert_eq!(
            data.message, "cannot read passages of kind \"reference\"",
            "{tool}"
        );
    }

    let _ = client.cancel().await;
    fx.stop().await;
}

/// A tool call naming no library is refused as bad params, with the
/// mounted libraries in the hint: a library-level tool always names
/// its library.
#[tokio::test]
async fn a_tool_call_naming_no_library_is_invalid_params_with_the_mounted_names() {
    let fx = Fixture::start().await;
    let client = fx.connect().await;

    for (tool, arguments) in [
        ("library.search", serde_json::json!({ "query": "almanac" })),
        ("library.stats", serde_json::json!({})),
        ("library.info", serde_json::json!({ "library": "" })),
    ] {
        let err = client
            .call_tool(call(tool, arguments))
            .await
            .expect_err("a call naming no library must be refused");
        let data = rpc_error(err);
        assert_eq!(
            data.code,
            ErrorCode::INVALID_PARAMS,
            "{tool}: {}",
            data.message
        );
        assert_eq!(data.message, "this call names no library", "{tool}");
        let problem: bookrack_core::ProblemData =
            serde_json::from_value(data.data.expect("data slot filled")).expect("ProblemData");
        let detail = problem.detail.unwrap_or_default();
        assert!(detail.contains("`library`"), "{tool}: {detail}");
        let hint = problem.hint.unwrap_or_default();
        for name in ["fixture", "second"] {
            assert!(
                hint.contains(name),
                "{tool}: the hint must offer {name}: {hint}"
            );
        }
    }

    let _ = client.cancel().await;
    fx.stop().await;
}

/// A translate tool call naming no library — the key absent, `null`, or
/// an empty string — is refused as bad params with the mounted
/// libraries in the hint, as a library tool's is, before the tool
/// takes the write mutex or opens a store.
#[tokio::test]
async fn a_translate_tool_call_naming_no_library_is_invalid_params_with_the_mounted_names() {
    let fx = Fixture::start().await;
    let client = fx.connect().await;
    let translate_db = bookrack_config::translate_db_in(&fx.root);

    for request in translate_reads().into_iter().chain(translate_writes()) {
        let name = request.name.to_string();
        for library in [None, Some(serde_json::Value::Null), Some("".into())] {
            let mut request = request.clone();
            let arguments = request.arguments.as_mut().expect("tool arguments");
            match &library {
                None => arguments.remove("library"),
                Some(value) => arguments.insert("library".to_owned(), value.clone()),
            };
            let err = client
                .call_tool(request)
                .await
                .expect_err("a call naming no library must be refused");
            let data = rpc_error(err);
            assert_eq!(
                data.code,
                ErrorCode::INVALID_PARAMS,
                "{name} with library {library:?}: {}",
                data.message
            );
            assert_eq!(
                data.message, "this call names no library",
                "{name} with library {library:?}"
            );
            let problem: bookrack_core::ProblemData =
                serde_json::from_value(data.data.expect("data slot filled")).expect("ProblemData");
            let detail = problem.detail.unwrap_or_default();
            assert!(detail.contains("`library`"), "{name}: {detail}");
            let hint = problem.hint.unwrap_or_default();
            for mounted in ["fixture", "second"] {
                assert!(
                    hint.contains(mounted),
                    "{name}: the hint must offer {mounted}: {hint}"
                );
            }
        }
    }
    assert!(
        !translate_db.exists(),
        "a call naming no library must not have created a translation store"
    );

    let _ = client.cancel().await;
    fx.stop().await;
}

/// A `library` selector the registry does not carry is refused with
/// the invalid-library code the control plane answers the same name
/// with.
#[tokio::test]
async fn an_unknown_library_selector_is_invalid_library() {
    let fx = Fixture::start().await;
    let client = fx.connect().await;

    let err = client
        .call_tool(call(
            "library.stats",
            serde_json::json!({ "library": "no-such-library" }),
        ))
        .await
        .expect_err("an unknown library selector must be rejected");
    let data = rpc_error(err);
    assert_eq!(data.code, ErrorCode(INVALID_LIBRARY), "{}", data.message);
    assert!(
        data.message.contains("no-such-library"),
        "the message must name the rejected selector: {}",
        data.message
    );
    // The names that would resolve are the remedy, so they belong in
    // the hint rather than in the summary line.
    let problem: bookrack_core::ProblemData =
        serde_json::from_value(data.data.expect("data slot filled")).expect("ProblemData");
    let hint = problem.hint.expect("an unknown library has a next step");
    for name in ["fixture", "second"] {
        assert!(hint.contains(name), "the hint must offer {name}: {hint}");
    }
    assert!(
        !data.message.contains("available"),
        "the summary states the failure alone: {}",
        data.message
    );

    let _ = client.cancel().await;
    fx.stop().await;
}

/// A library bring-up skipped is refused by name with the reason it
/// was skipped for, whose hint already closes with the command that
/// mounts it, as an invalid library: the agent's input names a library
/// that is registered but not served.
#[tokio::test]
async fn a_library_bring_up_skipped_is_invalid_library_with_the_mount_hint() {
    let fx = Fixture::start().await;
    fx.registry
        .record_unmounted(bookrack_ops::registry::UnmountedLibrary::new(
            "beta",
            "/disk/library/beta",
            bookrack_core::Problem::new("cannot read the catalog")
                .hint("Upgrade bookrack. Then run `bookrack libraries mount beta`."),
        ))
        .expect("record the skipped library");
    let client = fx.connect().await;

    let err = client
        .call_tool(call(
            "library.stats",
            serde_json::json!({ "library": "beta" }),
        ))
        .await
        .expect_err("a skipped library must be refused");
    let data = rpc_error(err);
    assert_eq!(data.code, ErrorCode(INVALID_LIBRARY), "{}", data.message);
    assert!(
        data.message.contains("beta") && data.message.contains("not mounted"),
        "the message names the library and the fact: {}",
        data.message
    );
    let problem: bookrack_core::ProblemData =
        serde_json::from_value(data.data.expect("data slot filled")).expect("ProblemData");
    let hint = problem.hint.expect("a skipped library has a next step");
    assert_eq!(
        hint, "Upgrade bookrack. Then run `bookrack libraries mount beta`.",
        "the skip's own hint travels as it is, the mount command said once"
    );

    let _ = client.cancel().await;
    fx.stop().await;
}

/// `session.info` lists the libraries bring-up skipped beside the ones
/// it mounted, each with its root and three-part reason.
#[tokio::test]
async fn session_info_lists_skipped_libraries_with_their_reason() {
    let fx = Fixture::start().await;
    fx.registry
        .record_unmounted(bookrack_ops::registry::UnmountedLibrary::new(
            "beta",
            "/disk/library/beta",
            bookrack_core::Problem::new("cannot read the catalog")
                .detail("The read failed under /disk/library/beta.")
                .hint("Upgrade bookrack."),
        ))
        .expect("record the skipped library");
    let client = fx.connect().await;

    let body = body_json(
        &client
            .call_tool(call("session.info", serde_json::json!({})))
            .await
            .expect("session.info"),
    );
    let unmounted = body["unmounted"]
        .as_array()
        .unwrap_or_else(|| panic!("session.info carries no unmounted rows: {body}"));
    assert_eq!(unmounted.len(), 1, "{body}");
    let row = &unmounted[0];
    assert_eq!(row["name"], "beta", "{body}");
    assert_eq!(row["data_dir"], "/disk/library/beta", "{body}");
    assert_eq!(
        row["reason"]["summary"], "cannot read the catalog",
        "{body}"
    );
    assert_eq!(row["reason"]["hint"], "Upgrade bookrack.", "{body}");
    assert_eq!(
        row["reason"]["detail"], "The read failed under /disk/library/beta.",
        "{body}"
    );
    assert_eq!(
        body["libraries"].as_array().map(Vec::len),
        Some(2),
        "the mounted rows are unchanged: {body}"
    );

    let _ = client.cancel().await;
    fx.stop().await;
}

/// A client that negotiates protocol version 2026-07-28 sends no
/// `initialize` and is served one request at a time. A tool's refusal
/// of the caller's input reaches it as a JSON-RPC error under HTTP
/// 200: a client that treats a 4xx status as a transport failure never
/// reads the body.
#[tokio::test]
async fn a_per_request_clients_refused_input_arrives_in_band() {
    let fx = Fixture::start().await;

    let body = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": "library.stats",
            "arguments": { "library": "no-such-library" },
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientCapabilities": {}
            }
        }
    });
    let (status, text) = post_raw(
        fx.addr,
        &[
            ("MCP-Protocol-Version", "2026-07-28"),
            ("Mcp-Method", "tools/call"),
            ("Mcp-Name", "library.stats"),
        ],
        body.to_string(),
    )
    .await;
    assert_eq!(status, 200, "a refused input must stay in band: {text}");
    assert!(
        text.contains("-32010") && text.contains("no-such-library"),
        "the body must carry the invalid-library error naming the selector: {text}"
    );

    fx.stop().await;
}

/// A request that is not `initialize` and names no session is
/// answered HTTP 400, the status the streamable-HTTP transport asks of
/// a server that requires a session.
#[tokio::test]
async fn a_session_less_request_that_is_not_initialize_is_bad_request() {
    let fx = Fixture::start().await;

    let body = serde_json::json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" });
    let (status, text) = post_raw(fx.addr, &[], body.to_string()).await;
    assert_eq!(
        status, 400,
        "a session-less request must be refused: {text}"
    );
    assert!(
        text.contains("Session ID is required"),
        "the refusal must name the missing session: {text}"
    );

    fx.stop().await;
}

/// `initialize` advertises the tools capability alone, and a method
/// of a capability left out is answered method-not-found rather than
/// with an empty result a client could read as support.
#[tokio::test]
async fn a_method_of_an_unadvertised_capability_is_method_not_found() {
    use rmcp::model::{ArgumentInfo, CompleteRequestParams, Reference};

    let fx = Fixture::start().await;
    let client = fx.connect().await;

    let capabilities = &client.peer_info().expect("initialize result").capabilities;
    assert!(
        capabilities.tools.is_some(),
        "the tools capability must be advertised: {capabilities:?}"
    );
    assert!(
        capabilities.prompts.is_none()
            && capabilities.resources.is_none()
            && capabilities.completions.is_none(),
        "only the tools capability may be advertised: {capabilities:?}"
    );

    let completion = CompleteRequestParams::new(
        Reference::for_prompt("unadvertised"),
        ArgumentInfo::new("argument", ""),
    );
    let outcomes = [
        ("prompts/list", client.list_prompts(None).await.map(drop)),
        (
            "resources/list",
            client.list_resources(None).await.map(drop),
        ),
        (
            "resources/templates/list",
            client.list_resource_templates(None).await.map(drop),
        ),
        (
            "completion/complete",
            client.complete(completion).await.map(drop),
        ),
    ];
    for (method, outcome) in outcomes {
        let Err(err) = outcome else {
            panic!("{method} must be refused, not answered with an empty result");
        };
        let data = rpc_error(err);
        assert_eq!(
            data.code,
            ErrorCode::METHOD_NOT_FOUND,
            "{method} must be method-not-found: {}",
            data.message
        );
    }

    let tools = client.list_all_tools().await.expect("tools/list");
    assert!(
        tools.iter().any(|tool| tool.name == "library.stats"),
        "tools/list must still list the tools"
    );

    let _ = client.cancel().await;
    fx.stop().await;
}

/// `library.info { library }` reports the identity of the library it
/// was asked about. The counts on the card come from the selected
/// handle, so a card whose root and name came from the bring-up
/// snapshot would describe two libraries at once.
#[tokio::test]
async fn library_info_reports_the_selected_librarys_identity() {
    let fx = Fixture::start().await;
    let client = fx.connect().await;

    let result = client
        .call_tool(call(
            "library.info",
            serde_json::json!({ "library": "second" }),
        ))
        .await
        .expect("library.info for the second library");
    let body = body_json(&result);
    assert_eq!(
        body["library_name"].as_str(),
        Some("second"),
        "the card names another library: {body}"
    );
    assert_eq!(
        body["data_dir"].as_str(),
        Some(fx.second_root.display().to_string().as_str()),
        "the card reports another library's root: {body}"
    );

    // Named back to the first library, the card follows the name.
    let result = client
        .call_tool(call(
            "library.info",
            serde_json::json!({ "library": "fixture" }),
        ))
        .await
        .expect("library.info for the fixture library");
    let body = body_json(&result);
    assert_eq!(body["library_name"].as_str(), Some("fixture"), "{body}");
    assert_eq!(
        body["data_dir"].as_str(),
        Some(fx.root.display().to_string().as_str()),
        "{body}"
    );

    let _ = client.cancel().await;
    fx.stop().await;
}

/// `session.info` lists every mounted library as a row carrying its own
/// root, and names no default anywhere: no row is marked, and the card
/// carries no default name beside the rows.
#[tokio::test]
async fn session_info_rows_carry_each_librarys_root_and_no_default() {
    let fx = Fixture::start().await;
    let client = fx.connect().await;

    let card = body_json(
        &client
            .call_tool(call("session.info", serde_json::json!({})))
            .await
            .expect("session.info"),
    );
    assert!(
        card.get("data_dir").is_none(),
        "the card carries a root outside the library rows: {card}"
    );
    assert!(card.get("default_library").is_none(), "{card}");
    let root = fx.root.display().to_string();
    let second_root = fx.second_root.display().to_string();
    assert_eq!(
        card["libraries"],
        serde_json::json!([
            { "name": "fixture", "data_dir": root },
            { "name": "second", "data_dir": second_root },
        ]),
        "{card}"
    );

    let _ = client.cancel().await;
    fx.stop().await;
}

/// A field outside the editable set is `invalid_params`. The write
/// judges it once it holds the mutex, so the refusal is logged as an
/// `error` row.
#[tokio::test]
async fn metadata_set_with_an_unknown_field_is_invalid_params() {
    let fx = Fixture::start().await;
    let client = fx.connect().await;

    let err = client
        .call_tool(call(
            "library.metadata.set",
            serde_json::json!({
                "library": "fixture",
                "intake_id": fx.intake_id,
                "field": "not_a_field",
                "value": "x",
                "reason": "contract test",
            }),
        ))
        .await
        .expect_err("an unknown metadata field must be rejected");
    let data = rpc_error(err);
    assert_eq!(data.code, ErrorCode::INVALID_PARAMS, "{}", data.message);
    assert!(
        data.message.contains("not_a_field"),
        "the message must name the rejected field: {}",
        data.message
    );
    let calls = Catalog::open_for_write_unbacked(&fx.catalog_db)
        .expect("reopen catalog")
        .tool_calls_for_tool("library.metadata.set")
        .expect("tool calls");
    let logged: Vec<(&str, Option<&str>)> = calls
        .iter()
        .map(|c| (c.status.as_str(), c.error_type.as_deref()))
        .collect();
    assert_eq!(
        logged,
        [("error", Some("unknown_metadata_field"))],
        "a field judged once the write holds the mutex is logged as an error"
    );

    let _ = client.cancel().await;
    fx.stop().await;
}

#[tokio::test]
async fn a_write_tool_against_an_unknown_intake_is_invalid_params() {
    let fx = Fixture::start().await;
    let client = fx.connect().await;

    // No tool arm special-cases this id, so the refusal reaches the
    // shared classifier and must come back as the caller's input.
    let err = client
        .call_tool(call(
            "library.metadata.approve",
            serde_json::json!({
                "library": "fixture",
                "intake_id": 999_999,
                "reason": "contract test",
            }),
        ))
        .await
        .expect_err("approving an unknown intake must be rejected");
    let data = rpc_error(err);
    assert_eq!(data.code, ErrorCode::INVALID_PARAMS, "{}", data.message);
    assert!(
        data.message.contains("999999"),
        "the message must name the rejected id: {}",
        data.message
    );

    let _ = client.cancel().await;
    fx.stop().await;
}

/// A `library.metadata.set` call setting the seeded book's title.
fn set_title(intake_id: i64, value: &str) -> CallToolRequestParams {
    call(
        "library.metadata.set",
        serde_json::json!({
            "library": "fixture",
            "intake_id": intake_id,
            "field": "title",
            "value": value,
            "reason": "contract test",
        }),
    )
}

/// A metadata write takes the daemon's write mutex: while another
/// session holds it the call is refused as retryable and writes
/// nothing; once the session ends the same call lands, attributed to
/// the MCP surface on both the audit row and the call row.
#[tokio::test]
async fn a_metadata_write_is_busy_while_another_write_session_is_open() {
    let fx = Fixture::start().await;
    let client = fx.connect().await;
    let node = PartitionIdx::new(fx.intake_id).root().get();
    let audit_rows = || {
        Catalog::open_for_write_unbacked(&fx.catalog_db)
            .expect("reopen catalog")
            .metadata_audit_for_node(node)
            .expect("audit trail")
    };

    let held = fx
        .registry
        .begin_host_write(Caller::cli(), "fixture", None)
        .expect("hold the write mutex");
    let busy = rpc_error(
        client
            .call_tool(set_title(fx.intake_id, "Set while busy"))
            .await
            .expect_err("the write must wait its turn"),
    );
    assert_eq!(busy.code, ErrorCode(BUSY), "{busy:?}");
    assert_eq!(
        busy.data.as_ref().map(|data| data["retryable"].clone()),
        Some(serde_json::json!(true)),
        "{busy:?}"
    );
    assert!(
        audit_rows().is_empty(),
        "a busy write must not have been written"
    );

    drop(held);
    client
        .call_tool(set_title(fx.intake_id, "Set once free"))
        .await
        .expect("the write goes through once the session ends");
    let rows = audit_rows();
    let update = rows
        .iter()
        .find(|row| row.action == "update")
        .expect("an update row");
    assert_eq!(update.new_value.as_deref(), Some("Set once free"));
    assert_eq!(update.actor_kind.as_str(), "llm");
    assert_eq!(update.actor_detail.as_deref(), Some("mcp"));
    let calls = Catalog::open_for_write_unbacked(&fx.catalog_db)
        .expect("reopen catalog")
        .tool_calls_for_tool("library.metadata.set")
        .expect("tool calls");
    let sources: Vec<&str> = calls.iter().map(|c| c.source.as_str()).collect();
    assert_eq!(sources, ["mcp"], "only the call that ran is recorded");

    let _ = client.cancel().await;
    fx.stop().await;
}

/// A metadata write runs in an exclusive session the host hears start
/// and end, and announces its library in between; a write the op
/// refuses announces nothing.
#[tokio::test]
async fn a_metadata_write_announces_its_library_and_a_refused_one_does_not() {
    let fx = Fixture::start().await;
    let client = fx.connect().await;

    client
        .call_tool(set_title(fx.intake_id, "Announced"))
        .await
        .expect("library.metadata.set");
    assert_eq!(
        fx.changes.take(),
        ["started fixture", "changed fixture", "ended fixture"]
    );

    client
        .call_tool(call(
            "library.metadata.set",
            serde_json::json!({
                "library": "fixture",
                "intake_id": fx.intake_id,
                "field": "not_a_field",
                "value": "x",
                "reason": "contract test",
            }),
        ))
        .await
        .expect_err("an unknown metadata field must be rejected");
    assert_eq!(fx.changes.take(), ["started fixture", "ended fixture"]);

    let _ = client.cancel().await;
    fx.stop().await;
}

/// A `library.metadata.reaudit` call on `intake_id`.
fn reaudit(intake_id: i64) -> CallToolRequestParams {
    call(
        "library.metadata.reaudit",
        serde_json::json!({ "library": "fixture", "intake_id": intake_id }),
    )
}

/// A re-audit grades under the library's own audit data overlay, read
/// when the call arrives: once the overlay names the book's title as a
/// placeholder word, the same re-audit flags one more field.
#[tokio::test]
async fn a_reaudit_grades_under_the_librarys_audit_data_overlay() {
    let fx = Fixture::start().await;
    let client = fx.connect().await;
    let book = fx.seed_audited_book("sha-reaudit-data");
    client
        .call_tool(set_title(book, "Zorblat"))
        .await
        .expect("library.metadata.set");
    client
        .call_tool(reaudit(book))
        .await
        .expect("re-audit under the shipped data");
    let before = fx.last_reaudit_flagged(book);

    fx.write_audit_rule(
        "audit_data.toml",
        "schema_version = 1\n\n[title]\nplaceholder_words = [\"zorblat\"]\n",
    );
    client
        .call_tool(reaudit(book))
        .await
        .expect("re-audit under the overlay");
    assert_eq!(
        fx.last_reaudit_flagged(book),
        before + 1,
        "the overlay's placeholder word must flag the title on re-audit"
    );

    let _ = client.cancel().await;
    fx.stop().await;
}

/// A re-audit grades under the library's own audit profile overlay,
/// read when the call arrives: once the overlay turns the placeholder
/// check off, a title the shipped word list names is flagged no more.
#[tokio::test]
async fn a_reaudit_grades_under_the_librarys_audit_profile_overlay() {
    let fx = Fixture::start().await;
    let client = fx.connect().await;
    let book = fx.seed_audited_book("sha-reaudit-profile");
    client
        .call_tool(set_title(book, "Untitled"))
        .await
        .expect("library.metadata.set");
    client
        .call_tool(reaudit(book))
        .await
        .expect("re-audit under the shipped profile");
    let before = fx.last_reaudit_flagged(book);
    assert!(
        before > 0,
        "a placeholder title must be flagged to begin with"
    );

    fx.write_audit_rule(
        "audit_profile.local.toml",
        "schema_version = 1\n\n[title]\nplaceholder_check = false\n",
    );
    client
        .call_tool(reaudit(book))
        .await
        .expect("re-audit under the overlay");
    assert_eq!(
        fx.last_reaudit_flagged(book),
        before - 1,
        "with the placeholder check off the title must no longer be flagged"
    );

    let _ = client.cancel().await;
    fx.stop().await;
}

#[tokio::test]
async fn search_distinguishes_caller_input_from_environmental_faults() {
    let fx = Fixture::start().await;
    let client = fx.connect().await;

    // A kind outside the documented set is the caller's mistake.
    let err = client
        .call_tool(call(
            "library.search",
            serde_json::json!({ "library": "fixture", "query": "q", "kind": "papers" }),
        ))
        .await
        .expect_err("an unknown kind must be rejected");
    assert_eq!(rpc_error(err).code, ErrorCode::INVALID_PARAMS);

    // A catalog-only handle has no warm search backend: the same tool
    // with valid arguments fails as an internal (environmental) error.
    let err = client
        .call_tool(call(
            "library.search",
            serde_json::json!({ "library": "fixture", "query": "q" }),
        ))
        .await
        .expect_err("search without a backend must fail");
    assert_eq!(rpc_error(err).code, ErrorCode::INTERNAL_ERROR);

    let _ = client.cancel().await;
    fx.stop().await;
}

#[tokio::test]
async fn find_books_filters_on_the_requested_lifecycle_statuses() {
    // Only an embedded book can be recalled by search. Without this
    // filter a client cannot tell a book with nothing to find from one
    // that has not reached the vector store yet.
    let fx = Fixture::start().await;
    let embedded = fx.seed_book("sha-embedded", IntakeStatus::Embedded);
    let _pending = fx.seed_book("sha-pending", IntakeStatus::Pending);
    let client = fx.connect().await;

    let result = client
        .call_tool(call(
            "library.find_books",
            serde_json::json!({ "library": "fixture", "statuses": ["embedded"] }),
        ))
        .await
        .expect("find_books with a status filter");
    let body = body_json(&result);
    let ids: Vec<i64> = body["books"]
        .as_array()
        .expect("books array")
        .iter()
        .map(|b| b["intake_id"].as_i64().expect("intake_id"))
        .collect();
    assert_eq!(
        ids,
        vec![embedded],
        "the status filter did not reach the catalog: {body}"
    );
    assert_eq!(
        body["total"].as_u64(),
        Some(1),
        "`total` counts the unfiltered shelf: {body}"
    );

    let _ = client.cancel().await;
    fx.stop().await;
}

#[tokio::test]
async fn find_books_lists_the_scans_awaiting_text() {
    let fx = Fixture::start().await;
    let open = fx.seed_book("sha-scan-open", IntakeStatus::NeedsOcr);
    let _done = fx.seed_book("sha-scan-done", IntakeStatus::NeedsOcr);
    let text = fx.seed_book("sha-text", IntakeStatus::Embedded);
    Catalog::open_for_write_unbacked(&fx.catalog_db)
        .expect("open catalog")
        .set_derived_from(ItemKind::Book, text, "sha-scan-done")
        .expect("edge");
    let client = fx.connect().await;

    let result = client
        .call_tool(call(
            "library.find_books",
            serde_json::json!({ "library": "fixture", "awaiting_text": true }),
        ))
        .await
        .expect("find_books with awaiting_text");
    let body = body_json(&result);
    let books = body["books"].as_array().expect("books array");
    let ids: Vec<i64> = books
        .iter()
        .map(|b| b["intake_id"].as_i64().expect("intake_id"))
        .collect();
    assert_eq!(ids, vec![open], "only the scan without text: {body}");
    assert_eq!(books[0]["awaiting_text"]["sha256"], "sha-scan-open");

    let _ = client.cancel().await;
    fx.stop().await;
}

#[tokio::test]
async fn find_books_refuses_a_status_no_book_can_be_in() {
    // Dropping an unrecognised status would answer with the whole
    // shelf, which reads as a successful filter that matched
    // everything.
    let fx = Fixture::start().await;
    let client = fx.connect().await;

    let err = client
        .call_tool(call(
            "library.find_books",
            serde_json::json!({ "library": "fixture", "statuses": ["embeded"] }),
        ))
        .await
        .expect_err("a misspelled status must be rejected");
    let data = rpc_error(err);
    assert_eq!(data.code, ErrorCode::INVALID_PARAMS, "{}", data.message);
    assert!(
        data.message.contains("embeded"),
        "the message must name the rejected status: {}",
        data.message
    );
    // The accepted set is the remedy, so it belongs in the hint rather
    // than in the summary line.
    let problem: bookrack_core::ProblemData =
        serde_json::from_value(data.data.expect("data slot filled")).expect("ProblemData");
    let hint = problem.hint.expect("a rejected status has a next step");
    for status in IntakeStatus::ALL {
        assert!(
            hint.contains(status.as_str()),
            "the hint must state the accepted set, missing {}: {hint}",
            status.as_str(),
        );
    }

    let _ = client.cancel().await;
    fx.stop().await;
}

#[tokio::test]
async fn list_metadata_refuses_a_confidence_grade_no_audit_writes() {
    // The two vocabularies this listing filters on are closed sets. A
    // value outside one is refused with what would have been accepted,
    // rather than dropped into an unfiltered listing.
    let fx = Fixture::start().await;
    let client = fx.connect().await;

    let err = client
        .call_tool(call(
            "library.list_metadata",
            serde_json::json!({ "library": "fixture", "confidence_in": ["quite-sure"] }),
        ))
        .await
        .expect_err("a confidence grade outside the audit's set must be rejected");
    let data = rpc_error(err);
    assert_eq!(data.code, ErrorCode::INVALID_PARAMS, "{}", data.message);
    assert!(
        data.message.contains("quite-sure") && data.message.contains("confidence_in"),
        "the refusal must name the parameter and the value: {}",
        data.message
    );
    let problem: bookrack_core::ProblemData =
        serde_json::from_value(data.data.expect("data slot filled")).expect("ProblemData");
    let hint = problem.hint.expect("a refused value has a next step");
    for level in bookrack_catalog::CONFIDENCE_LEVELS {
        assert!(
            hint.contains(level),
            "the hint must state the accepted set, missing {level}: {hint}"
        );
    }

    // The same shape holds for the review-status vocabulary.
    let err = client
        .call_tool(call(
            "library.list_metadata",
            serde_json::json!({ "library": "fixture", "review_status_in": ["maybe"] }),
        ))
        .await
        .expect_err("a review status outside the set must be rejected");
    let data = rpc_error(err);
    assert_eq!(data.code, ErrorCode::INVALID_PARAMS, "{}", data.message);
    assert!(
        data.message.contains("review_status_in"),
        "the refusal must name the parameter: {}",
        data.message
    );

    let _ = client.cancel().await;
    fx.stop().await;
}

/// Twelve finished jobs, the earliest of them failed. Without a filter
/// the failure has scrolled out of the ten-row `recent` window; `state`
/// brings it back with its cause, and the counts still cover the whole
/// queue rather than the filtered rows.
#[tokio::test]
async fn queue_status_filters_on_state_before_capping_recent() {
    let fx = Fixture::start().await;
    fx.seed_queue(
        std::iter::once(finished_job_with(
            0,
            JobState::Failed,
            Some("ingest: extract error: no body blocks"),
            Some(
                bookrack_core::Problem::new("cannot ingest: the extraction produced no body")
                    .hint("Check that the source is not image-only."),
            ),
        ))
        .chain((1..=11).map(|n| finished_job(n, JobState::Done, None))),
    );
    let client = fx.connect().await;

    let body = body_json(
        &client
            .call_tool(call(
                "session.queue_status",
                serde_json::json!({ "state": "failed" }),
            ))
            .await
            .expect("session.queue_status for failed jobs"),
    );
    assert_eq!(
        recent_ids(&body),
        ["job-00"],
        "`state: failed` must list the one failed job, however early it was enqueued: {body}"
    );
    let row = &body["recent"][0];
    assert_eq!(row["state"], "failed", "{body}");
    assert_eq!(
        row["error"], "ingest: extract error: no body blocks",
        "a failed row must say why it failed: {body}"
    );
    assert_eq!(
        row["finished_at"], "2023-11-14T22:13:20Z",
        "a finished row must say when it finished: {body}"
    );
    assert_eq!(
        row["problem"]["hint"], "Check that the source is not image-only.",
        "a classified failure carries its diagnostic: {body}"
    );
    assert_eq!(row["problem"]["retryable"], false, "{body}");
    assert_eq!(
        (body["failed"].as_u64(), body["done"].as_u64()),
        (Some(1), Some(11)),
        "the counts cover the whole queue, not the filtered rows: {body}"
    );

    // Unfiltered, `recent` is the ten newest jobs, newest first, and a
    // job that did not fail carries no error.
    let body = body_json(
        &client
            .call_tool(call("session.queue_status", serde_json::json!({})))
            .await
            .expect("unfiltered session.queue_status"),
    );
    let newest: Vec<String> = (2..=11).rev().map(|n| format!("job-{n:02}")).collect();
    assert_eq!(recent_ids(&body), newest, "{body}");
    assert!(
        body["recent"][0].get("error").is_none(),
        "a done row carries no error field: {body}"
    );
    assert!(
        body["recent"][0].get("problem").is_none(),
        "a done row carries no problem field: {body}"
    );

    let _ = client.cancel().await;
    fx.stop().await;
}

/// More failures than the cap: the filtered list is still capped, and
/// holds the newest failures, newest first.
#[tokio::test]
async fn queue_status_caps_a_filtered_list_at_the_newest_matches() {
    let fx = Fixture::start().await;
    // Even jobs failed, odd jobs done: twelve of each, interleaved, so
    // capping before filtering keeps only five of the failures.
    fx.seed_queue((0..24).map(|n| {
        if n % 2 == 0 {
            finished_job(n, JobState::Failed, Some("ingest: extract error"))
        } else {
            finished_job(n, JobState::Done, None)
        }
    }));
    let client = fx.connect().await;

    let body = body_json(
        &client
            .call_tool(call(
                "session.queue_status",
                serde_json::json!({ "state": "failed" }),
            ))
            .await
            .expect("session.queue_status for failed jobs"),
    );
    let newest_failures: Vec<String> = (4..24)
        .rev()
        .filter(|n| n % 2 == 0)
        .map(|n| format!("job-{n:02}"))
        .collect();
    assert_eq!(
        recent_ids(&body),
        newest_failures,
        "the filtered list must be the ten newest failures: {body}"
    );
    assert_eq!(body["failed"].as_u64(), Some(12), "{body}");

    let _ = client.cancel().await;
    fx.stop().await;
}

#[tokio::test]
async fn queue_status_refuses_a_state_no_job_can_be_in() {
    // Dropping an unrecognised state would answer with the unfiltered
    // window, which reads as "no job in that state" whenever the
    // window happens to hold none.
    let fx = Fixture::start().await;
    let client = fx.connect().await;

    let err = client
        .call_tool(call(
            "session.queue_status",
            serde_json::json!({ "state": "faild" }),
        ))
        .await
        .expect_err("a misspelled state must be rejected");
    let data = rpc_error(err);
    assert_eq!(data.code, ErrorCode::INVALID_PARAMS, "{}", data.message);
    assert!(
        data.message.contains("faild") && data.message.contains("state"),
        "the refusal must name the parameter and the value: {}",
        data.message
    );
    let problem: bookrack_core::ProblemData =
        serde_json::from_value(data.data.expect("data slot filled")).expect("ProblemData");
    let hint = problem.hint.expect("a refused state has a next step");
    for state in JobState::ALL {
        assert!(
            hint.contains(state.as_wire_str()),
            "the hint must state the accepted set, missing {}: {hint}",
            state.as_wire_str()
        );
    }

    // Every state a row reports is accepted, including on an empty
    // queue.
    for state in JobState::ALL {
        let body = body_json(
            &client
                .call_tool(call(
                    "session.queue_status",
                    serde_json::json!({ "state": state.as_wire_str() }),
                ))
                .await
                .unwrap_or_else(|e| panic!("state {} refused: {e:?}", state.as_wire_str())),
        );
        assert_eq!(recent_ids(&body), Vec::<String>::new(), "{body}");
    }

    let _ = client.cancel().await;
    fx.stop().await;
}

/// A failure's text leaves through `recent` as the job recorded it.
#[tokio::test]
async fn queue_status_reports_a_failure_as_recorded() {
    let fx = Fixture::start().await;
    fx.seed_queue([
        finished_job(0, JobState::Done, None),
        finished_job(
            1,
            JobState::Failed,
            Some("ingest: train failed: out of memory"),
        ),
    ]);
    let client = fx.connect().await;

    let body = body_json(
        &client
            .call_tool(call("session.queue_status", serde_json::json!({})))
            .await
            .expect("session.queue_status"),
    );
    assert_eq!(
        body["recent"][0]["error"], "ingest: train failed: out of memory",
        "the newest job failed, and its cause must arrive as recorded: {body}"
    );

    let _ = client.cancel().await;
    fx.stop().await;
}

/// Each recent row names the operation its job runs; a maintenance
/// job reads no file, so its row carries no `path`.
#[tokio::test]
async fn queue_status_names_each_jobs_operation() {
    let fx = Fixture::start().await;
    fx.seed_queue([
        finished_job(0, JobState::Done, None),
        QueueJob {
            kind: ItemKind::Paper,
            op: JobOp::Remove(bookrack_core::queue::RemoveJob {
                intake_id: 7,
                expected_fingerprint: "ab12".to_string(),
            }),
            ..finished_job(1, JobState::Failed, Some("remove: drifted"))
        },
    ]);
    let client = fx.connect().await;

    let body = body_json(
        &client
            .call_tool(call("session.queue_status", serde_json::json!({})))
            .await
            .expect("session.queue_status"),
    );
    let recent = &body["recent"];
    assert_eq!(recent[0]["op"], "remove", "{body}");
    assert!(recent[0].get("path").is_none(), "{body}");
    assert_eq!(recent[1]["op"], "ingest", "{body}");
    assert_eq!(recent[1]["path"], "/srv/books/00.epub", "{body}");

    let _ = client.cancel().await;
    fx.stop().await;
}

/// `session.info` reports the daemon's six identity fields with the
/// values the server was built over, beside the seven fields it has
/// always carried.
#[tokio::test]
async fn session_info_reports_the_daemons_identity() {
    let fx = Fixture::start().await;
    let client = fx.connect().await;
    let body = body_json(
        &client
            .call_tool(call("session.info", serde_json::json!({})))
            .await
            .expect("session.info"),
    );
    let identity = serde_json::to_value(test_identity()).expect("serialize the identity");
    let identity = identity.as_object().expect("an object");
    assert_eq!(
        identity.len(),
        6,
        "the identity gained or lost a field: {identity:?}"
    );
    for (key, value) in identity {
        assert_eq!(
            body.get(key),
            Some(value),
            "session.info disagrees with the daemon's identity on `{key}`: {body}"
        );
    }
    for kept in [
        "uptime_seconds",
        "libraries",
        "unmounted",
        "mcp_addr",
        "ollama_url",
    ] {
        assert!(
            body.get(kept).is_some(),
            "session.info lost `{kept}`: {body}"
        );
    }
    assert_eq!(
        body.as_object().map(|o| o.len()),
        Some(11),
        "session.info carries a field outside the contract: {body}"
    );
}

/// The published tools as pinned: one JSON line per tool — its name,
/// description, and input schema — in name order.
const PINNED_TOOLS: &str = include_str!("fixtures/tool_inputs.jsonl");

/// Every tool publishes exactly the description and input schema
/// pinned for it. A parameter's description is its params type's doc
/// comment, so an edit there changes what a client reads; it fails here
/// until the pin is updated with it, and the failure prints each
/// drifted tool as it is published now, one line per tool.
#[tokio::test]
async fn every_tool_publishes_its_pinned_description_and_input_schema() {
    let fx = Fixture::start().await;
    let client = fx.connect().await;

    let mut published: Vec<serde_json::Value> = client
        .list_all_tools()
        .await
        .expect("tools/list")
        .into_iter()
        .map(|tool| {
            serde_json::json!({
                "name": tool.name,
                "description": tool.description,
                "inputSchema": tool.input_schema,
            })
        })
        .collect();
    published.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    let pinned: Vec<serde_json::Value> = PINNED_TOOLS
        .lines()
        .map(|line| serde_json::from_str(line).expect("a pinned line is JSON"))
        .collect();
    let names = |tools: &[serde_json::Value]| -> Vec<String> {
        tools
            .iter()
            .map(|tool| tool["name"].as_str().expect("a name").to_owned())
            .collect()
    };
    assert_eq!(names(&published), names(&pinned), "the published names");
    let drifted: Vec<String> = published
        .iter()
        .zip(&pinned)
        .filter(|(now, pin)| now != pin)
        .map(|(now, _)| now.to_string())
        .collect();
    assert!(
        drifted.is_empty(),
        "{} tools drifted from the pin; as published now:\n{}",
        drifted.len(),
        drifted.join("\n")
    );

    let _ = client.cancel().await;
    fx.stop().await;
}

/// The tools whose answer is an object, or `null` when the addressed
/// item does not exist.
const NULLABLE_OBJECT_TOOLS: &[&str] = &[
    "library.show_book",
    "library.show_toc",
    "library.read_context",
    "library.read_span",
    "library.show_metadata_audit",
    "library.show_metadata_report",
    "library.show_paper",
    "library.show_paper_toc",
    "library.show_paper_metadata_report",
    "papers.fetch_source",
];

/// The tools whose answer is an array, or an array or `null`.
const ARRAY_TOOLS: &[&str] = &[
    "library.search",
    "library.search_in_book",
    "library.search_in_paper",
    "library.show_audit_trail",
    "library.show_paper_audit_trail",
    "library.show_pipeline_trail",
];

/// The structured content a successful tool call carries, if any.
fn structured(result: &CallToolResult) -> Option<&serde_json::Value> {
    result.structured_content.as_ref()
}

/// A tool whose answer is always an object publishes an object-rooted
/// output schema; a tool whose answer may be `null` or is an array
/// publishes none.
#[tokio::test]
async fn only_the_tools_answering_with_an_object_publish_an_output_schema() {
    let fx = Fixture::start().await;
    let client = fx.connect().await;

    let tools = client.list_all_tools().await.expect("tools/list");
    assert_eq!(tools.len(), 53, "the published tool count");
    let mut with_schema = 0;
    for tool in &tools {
        let name = tool.name.as_ref();
        // A translate tool answers with text alone, whatever the shape
        // of its answer.
        let schemaless = NULLABLE_OBJECT_TOOLS.contains(&name)
            || ARRAY_TOOLS.contains(&name)
            || name.starts_with("translate.");
        match &tool.output_schema {
            Some(schema) => {
                assert!(
                    !schemaless,
                    "{name} may answer with null or an array, yet publishes {schema:?}"
                );
                assert_eq!(
                    schema.get("type"),
                    Some(&serde_json::json!("object")),
                    "{name}'s output schema is not an object root: {schema:?}"
                );
                with_schema += 1;
            }
            None => assert!(
                schemaless,
                "{name} answers with an object but publishes no schema"
            ),
        }
    }
    assert_eq!(
        with_schema, 27,
        "the tools that always answer with an object"
    );

    let _ = client.cancel().await;
    fx.stop().await;
}

/// An object answer arrives twice: as the text block, fields in the
/// order the answer declares them, and as structured content holding
/// the same value. A `null` or array answer arrives as text alone.
#[tokio::test]
async fn an_object_answer_carries_structured_content_and_a_null_or_array_one_does_not() {
    let fx = Fixture::start().await;
    let client = fx.connect().await;

    let stats = client
        .call_tool(call(
            "library.stats",
            serde_json::json!({ "library": "fixture" }),
        ))
        .await
        .expect("library.stats");
    let text = stats.content[0]
        .as_text()
        .expect("a text block")
        .text
        .clone();
    assert!(
        text.starts_with("{\"intake_counts_by_status\":"),
        "the text keeps the declared field order: {text}"
    );
    assert_eq!(
        structured(&stats),
        Some(&body_json(&stats)),
        "the structured content is the text's value"
    );
    let card = client
        .call_tool(call("session.info", serde_json::json!({})))
        .await
        .expect("session.info");
    assert_eq!(structured(&card), Some(&body_json(&card)), "session.info");

    let book = fx.seed_audited_book("sha-structured-report");
    let found = client
        .call_tool(call(
            "library.show_metadata_report",
            serde_json::json!({ "library": "fixture", "intake_id": book }),
        ))
        .await
        .expect("library.show_metadata_report");
    assert!(body_json(&found).is_object(), "{found:?}");
    assert_eq!(structured(&found), Some(&body_json(&found)), "a found book");

    for (tool, arguments) in [
        (
            "library.show_book",
            serde_json::json!({ "library": "fixture", "intake_id": 999_999 }),
        ),
        (
            "library.show_audit_trail",
            serde_json::json!({ "library": "fixture", "intake_id": 999_999 }),
        ),
        (
            "library.show_audit_trail",
            serde_json::json!({ "library": "fixture", "intake_id": fx.intake_id }),
        ),
    ] {
        let result = client
            .call_tool(call(tool, arguments))
            .await
            .unwrap_or_else(|e| panic!("{tool}: {e:?}"));
        let body = body_json(&result);
        assert!(body.is_null() || body.is_array(), "{tool}: {body}");
        assert_eq!(
            structured(&result),
            None,
            "{tool} carries structured content"
        );
    }

    let _ = client.cancel().await;
    fx.stop().await;
}

/// The per-request client of protocol version 2026-07-28 is sent what
/// the SDK would otherwise strip for an older one: the output schemas
/// in the tool list, and structured content only beside an object.
#[tokio::test]
async fn a_per_request_client_sees_output_schemas_and_structured_content_on_objects_only() {
    let fx = Fixture::start().await;
    let headers = |method: &'static str, name: Option<&'static str>| {
        let mut headers = vec![
            ("MCP-Protocol-Version", "2026-07-28"),
            ("Mcp-Method", method),
        ];
        if let Some(name) = name {
            headers.push(("Mcp-Name", name));
        }
        headers
    };
    let meta = serde_json::json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientCapabilities": {}
    });

    let list = serde_json::json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/list",
        "params": { "_meta": meta },
    });
    let (status, text) = post_raw(fx.addr, &headers("tools/list", None), list.to_string()).await;
    assert_eq!(status, 200, "{text}");
    assert_eq!(
        text.matches("\"outputSchema\"").count(),
        27,
        "only the tools that always answer with an object publish a schema: {text}"
    );

    for (tool, arguments, carries) in [
        (
            "library.stats",
            serde_json::json!({ "library": "fixture" }),
            true,
        ),
        (
            "library.show_book",
            serde_json::json!({ "library": "fixture", "intake_id": 999_999 }),
            false,
        ),
        (
            "library.show_pipeline_trail",
            serde_json::json!({ "library": "fixture", "intake_id": 999_999 }),
            false,
        ),
        (
            "library.show_audit_trail",
            serde_json::json!({ "library": "fixture", "intake_id": fx.intake_id }),
            false,
        ),
    ] {
        let body = serde_json::json!({
            "jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": { "name": tool, "arguments": arguments, "_meta": meta },
        });
        let (status, text) = post_raw(
            fx.addr,
            &headers("tools/call", Some(tool)),
            body.to_string(),
        )
        .await;
        assert_eq!(status, 200, "{tool}: {text}");
        assert!(
            text.contains("\"result\"") && !text.contains("\"error\""),
            "{tool} must answer, not fail: {text}"
        );
        assert_eq!(
            text.contains("\"structuredContent\""),
            carries,
            "{tool}: {text}"
        );
    }

    fx.stop().await;
}

/// The book report grades under the library's own audit profile
/// overlay, read when the call arrives, as a re-audit of the book
/// would store it.
#[tokio::test]
async fn the_book_report_grades_under_the_librarys_audit_profile_overlay() {
    let fx = Fixture::start().await;
    let client = fx.connect().await;
    let book = fx.seed_audited_book("sha-report-profile");
    client
        .call_tool(set_title(book, "Untitled"))
        .await
        .expect("library.metadata.set");
    let report = || {
        call(
            "library.show_metadata_report",
            serde_json::json!({ "library": "fixture", "intake_id": book }),
        )
    };
    let title_flags = |body: &serde_json::Value| -> Vec<String> {
        body["fields"]
            .as_array()
            .unwrap_or_else(|| panic!("a report with fields: {body}"))
            .iter()
            .find(|row| row["field"] == "title")
            .unwrap_or_else(|| panic!("a title row: {body}"))["flags"]
            .as_array()
            .expect("a flags array")
            .iter()
            .map(|flag| flag.as_str().expect("a flag string").to_owned())
            .collect()
    };

    let shipped = body_json(&client.call_tool(report()).await.expect("the report"));
    assert!(
        title_flags(&shipped).contains(&"placeholder_value".to_owned()),
        "the shipped profile flags a placeholder title: {shipped}"
    );
    fx.write_audit_rule(
        "audit_profile.local.toml",
        "schema_version = 1\n\n[title]\nplaceholder_check = false\n",
    );
    let overlaid = body_json(&client.call_tool(report()).await.expect("the report"));
    assert!(
        !title_flags(&overlaid).contains(&"placeholder_value".to_owned()),
        "the overlay turns the placeholder check off: {overlaid}"
    );

    let _ = client.cancel().await;
    fx.stop().await;
}

/// Params that do not fit a tool's schema are the caller's input,
/// refused under the tool's name in the words the control plane uses
/// for the same refusal.
#[tokio::test]
async fn params_that_do_not_fit_a_tool_are_invalid_params_under_its_name() {
    let fx = Fixture::start().await;
    let client = fx.connect().await;

    for (tool, arguments) in [
        (
            "library.show_book",
            serde_json::json!({ "library": "fixture", "intake_id": "one" }),
        ),
        ("session.logs_tail", serde_json::json!({ "n": "three" })),
    ] {
        let data = rpc_error(
            client
                .call_tool(call(tool, arguments))
                .await
                .expect_err("params of the wrong type must be refused"),
        );
        assert_eq!(
            data.code,
            ErrorCode::INVALID_PARAMS,
            "{tool}: {}",
            data.message
        );
        assert!(
            data.message.starts_with(&format!("invalid {tool} params:")),
            "{tool}: {}",
            data.message
        );
    }

    let _ = client.cancel().await;
    fx.stop().await;
}

/// A daemon identity for a server no daemon stands behind.
fn test_identity() -> bookrack_core::DaemonIdentity {
    bookrack_core::DaemonIdentity {
        instance_id: "018f0000-0000-7000-8000-000000000000".to_string(),
        version: "0.0.0-test".to_string(),
        pid: 4242,
        runtime_dir: "/run/bookrack-test".to_string(),
        control_sock: None,
        started_at: "2026-01-01T00:00:00+00:00".to_string(),
    }
}

/// An event stream no control-plane client is attached to.
fn test_event_stream() -> bookrack_runtime::control::events::EventStreamHandle {
    use bookrack_runtime::control::events::{DaemonState, DaemonStateFlag, EventStreamHandle};

    EventStreamHandle::new(8, Arc::new(DaemonStateFlag::new(DaemonState::Idle)))
}
