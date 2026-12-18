// SPDX-License-Identifier: Apache-2.0

//! `reference.lookup` answers alike on both surfaces.
//!
//! The MCP tool is driven through a real streamable-HTTP client; the
//! control-plane method of the same name through the runtime's
//! `dispatch`, over the same registry. The pinned contracts:
//!
//! * for one library and one set of parameters the two surfaces return
//!   byte-equal bodies — a direct hit, the latin-form fallback, a
//!   followed redirect, a `fields` projection and a `min_severity`
//!   filter — and, when they fail, the same error code;
//! * a library with no reference store answers no hits from the tool;
//! * a reference store at a schema newer than this build is
//!   `state unusable` from the `reference.overlay_set` tool as it is
//!   from the lookup tool, with the same summary, and the overlay is not
//!   written;
//! * the overlay tool is answered busy and retryable while another
//!   write session holds the write mutex, and writes nothing;
//! * only an overlay call that held the write mutex is logged in
//!   `mcp_tool_calls`: one refused before it leaves no row.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bookrack_catalog::Catalog;
use bookrack_config::{Config, DaemonConfig, DaemonFlags, EnvSnapshot};
use bookrack_core::queue::QueueState;
use bookrack_embed::OllamaEmbedClient;
use bookrack_mcp::ProcessEndpoints;
use bookrack_obs::LogStreamHandle;
use bookrack_ops::registry::{LibraryHandle, LibraryRegistry};
use bookrack_ops::{Caller, Ops};
use bookrack_refs::{NewBook, NewEntry, Refs};
use bookrack_runtime::control::jsonrpc::{BUSY, INVALID_PARAMS, Request, STATE_UNUSABLE};
use bookrack_runtime::control::methods::{DispatchOutcome, MethodContext, dispatch};
use bookrack_runtime::control::plan_registry::PlanRegistry;
use bookrack_runtime::control::{DaemonState, DaemonStateFlag, EventStreamHandle};
use bookrack_test_support::{ProcessEnv, process_env};
use rmcp::ServiceExt;
use rmcp::model::{CallToolRequestParams, CallToolResult, ErrorCode, JsonObject};
use rmcp::service::{RoleClient, RunningService, ServiceError};
use rmcp::transport::StreamableHttpClientTransport;
use serde_json::{Value, json};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::broadcast;
use tokio::time::timeout;

struct Fixture {
    _tmp: tempfile::TempDir,
    /// Root of `with`, the library that carries a reference store.
    with_root: PathBuf,
    /// Root of `without`, the library that starts with no reference
    /// store.
    without_root: PathBuf,
    registry: Arc<LibraryRegistry<OllamaEmbedClient>>,
    queue_state: Arc<Mutex<QueueState>>,
    addr: SocketAddr,
    shutdown_tx: broadcast::Sender<()>,
    server: tokio::task::JoinHandle<eyre::Result<()>>,
}

impl Fixture {
    /// Two libraries on two roots: `with` carries a seeded reference
    /// store, `without` has none. `serve` is booted over both.
    async fn start() -> Fixture {
        let sandbox = process_env(ProcessEnv::isolated());
        let tmp = tempfile::tempdir().expect("tempdir");
        let with_root = tmp.path().join("with-root");
        let without_root = tmp.path().join("without-root");
        for dir in [&with_root, &without_root] {
            std::fs::create_dir_all(dir).expect("library root");
        }
        let (with_cfg, without_cfg) = {
            static REGISTRY: Mutex<()> = Mutex::new(());
            let _guard = REGISTRY.lock().expect("registry lock");
            sandbox.write_registry_entries(&[
                ("with", with_root.as_path()),
                ("without", without_root.as_path()),
            ]);
            (resolve("with"), resolve("without"))
        };
        seed(&with_cfg.reference_db());

        let registry = LibraryRegistry::from_handles([
            handle("with", with_cfg),
            handle("without", without_cfg),
        ]);

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local addr");
        let (shutdown_tx, shutdown_rx) = broadcast::channel::<()>(4);
        let queue_state = Arc::new(Mutex::new(QueueState::default()));
        let serve_tx = shutdown_tx.clone();
        let serve_registry = registry.clone();
        let serve_queue = queue_state.clone();
        let endpoints = ProcessEndpoints {
            mcp_addr: addr.to_string(),
            ollama_url: "http://127.0.0.1:1".to_string(),
        };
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
            with_root,
            without_root,
            registry,
            queue_state,
            addr,
            shutdown_tx,
            server,
        }
    }

    async fn connect(&self) -> RunningService<RoleClient, ()> {
        let transport =
            StreamableHttpClientTransport::from_uri(format!("http://{}/mcp", self.addr));
        ().serve(transport).await.expect("mcp client handshake")
    }

    /// A control-plane method context over the registry `serve` is
    /// answering on, the shape the daemon dispatches with.
    fn method_context(&self) -> MethodContext {
        let state = Arc::new(DaemonStateFlag::new(DaemonState::Idle));
        MethodContext {
            registry: self.registry.clone(),
            mcp_addr: self.addr.to_string(),
            queue_state: self.queue_state.clone(),
            queue_state_path: self.with_root.join("queue.json"),
            event_stream: EventStreamHandle::new(8, state),
            shutdown_tx: self.shutdown_tx.clone(),
            identity: test_identity(),
            config_snapshot: Arc::default(),
            daemon_config: Arc::new(bookrack_config::DaemonConfig::resolve(
                &bookrack_config::EnvSnapshot::default(),
                &bookrack_config::DaemonFlags::default(),
            )),
            mcp_tools: Arc::new(Vec::new()),
            queue_worker_enabled: false,
            rerank_slots: None,
            control_socket: None,
            queue_paused: Arc::new(AtomicBool::new(false)),
            log_stream: LogStreamHandle::new(8, 8),
            plan_registry: Arc::new(PlanRegistry::new()),
            mounter: None,
        }
    }

    /// `reference.lookup` over the control plane, through the router.
    async fn control_plane(&self, params: Value) -> Result<Value, (i32, String)> {
        let req = Request {
            jsonrpc: "2.0".to_string(),
            id: Some(json!(1)),
            method: "reference.lookup".to_string(),
            params: Some(params),
        };
        match dispatch(&req, &self.method_context()).await {
            Ok(DispatchOutcome::Result(value)) => Ok(value),
            Ok(DispatchOutcome::Shutdown(_)) => panic!("a read method asked to shut down"),
            Err(e) => Err((e.code, e.message)),
        }
    }

    /// Stamp the `with` store with a `user_version` this build does not
    /// read.
    fn stamp_newer_schema(&self) {
        let conn = bookrack_dbkit::open_production(&self.with_root.join("reference.db"))
            .expect("open reference.db");
        conn.pragma_update(None, "user_version", bookrack_refs::TARGET_VERSION + 1)
            .expect("stamp the version");
    }

    async fn stop(self) {
        let _ = self.shutdown_tx.send(());
        let _ = timeout(Duration::from_secs(5), self.server).await;
    }
}

fn resolve(name: &str) -> Arc<Config> {
    Arc::new(
        Config::resolve(
            name,
            &DaemonConfig::resolve(&EnvSnapshot::capture(), &DaemonFlags::default()),
        )
        .expect("resolve a registered library"),
    )
}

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

fn book(slug: &str, rank: i64) -> NewBook {
    NewBook {
        book_slug: slug.to_string(),
        schema_name: "name_translation".to_string(),
        schema_version: 1,
        parser_version: "0.1.0".to_string(),
        title_zh: format!("book {slug}"),
        title_en: None,
        edition: None,
        publisher: None,
        year: None,
        isbn: None,
        authority_rank: rank,
        built_at: "2026-06-25T00:00:00Z".to_string(),
        intake_id: None,
    }
}

fn entry(slug: &str, key: &str, payload: Value, flags: &[&str]) -> NewEntry {
    NewEntry {
        book_slug: slug.to_string(),
        entry_key: key.to_string(),
        headword: key.to_string(),
        aliases: vec![],
        payload,
        fts_text: key.to_string(),
        source: json!({ "book_slug": slug, "page": 1, "sheet": 1 }),
        quality_flags: flags.iter().map(|f| f.to_string()).collect(),
    }
}

/// Two books. `smith` is in both, with a payload wide enough to
/// project and a warn-severity flag on one side only; `jones` redirects
/// to `smith` in `book_a`; `ashgrovewren` is reachable from its
/// headword through the latin fallback.
fn seed(path: &Path) {
    let refs =
        Refs::open_for_write(path, &path.with_file_name("backup")).expect("create reference.db");
    refs.upsert_book(&book("book_a", 10)).unwrap();
    refs.upsert_book(&book("book_b", 5)).unwrap();
    refs.upsert_entry(&entry(
        "book_a",
        "smith",
        json!({ "country": "UK", "bio_annotation": "a" }),
        &[],
    ))
    .unwrap();
    refs.upsert_entry(&entry(
        "book_b",
        "smith",
        json!({ "country": "GB", "bio_annotation": "b" }),
        &["pair_mismatch"],
    ))
    .unwrap();
    refs.upsert_entry(&entry(
        "book_a",
        "jones",
        json!({ "redirect_to": "smith" }),
        &[],
    ))
    .unwrap();
    refs.upsert_entry(&entry(
        "book_a",
        "ashgrovewren",
        json!({ "country": "UK" }),
        &[],
    ))
    .unwrap();
}

fn call(name: &'static str, arguments: Value) -> CallToolRequestParams {
    let arguments: JsonObject = arguments
        .as_object()
        .cloned()
        .expect("tool arguments are a JSON object");
    CallToolRequestParams::new(name).with_arguments(arguments)
}

fn body_json(result: &CallToolResult) -> Value {
    assert_ne!(
        result.is_error,
        Some(true),
        "tool reported an error: {result:?}"
    );
    assert_eq!(result.content.len(), 1, "one text block: {result:?}");
    let text = result.content[0]
        .as_text()
        .expect("a text content block")
        .text
        .clone();
    serde_json::from_str(&text).expect("tool body is JSON")
}

fn rpc_error(err: ServiceError) -> rmcp::model::ErrorData {
    match err {
        ServiceError::McpError(data) => data,
        other => panic!("expected an MCP error, got {other:?}"),
    }
}

#[tokio::test]
async fn the_control_plane_and_mcp_answer_a_lookup_alike() {
    let fx = Fixture::start().await;
    let client = fx.connect().await;

    let successes = [
        (
            "a direct hit",
            json!({ "library": "with", "book": "book_a", "entry_key": "smith" }),
        ),
        (
            "the latin fallback",
            json!({ "library": "with", "book": "book_a", "entry_key": "Ashgrove, Wren" }),
        ),
        (
            "a followed redirect",
            json!({ "library": "with", "book": "book_a", "entry_key": "jones" }),
        ),
        (
            "a fields projection",
            json!({ "library": "with", "book": "*", "entry_key": "smith", "fields": ["country"] }),
        ),
        (
            "a severity filter",
            json!({ "library": "with", "book": "*", "entry_key": "smith", "min_severity": "warn" }),
        ),
    ];
    for (case, params) in successes {
        let over_mcp = body_json(
            &client
                .call_tool(call("reference.lookup", params.clone()))
                .await
                .unwrap_or_else(|e| panic!("{case}: the tool answers: {e:?}")),
        );
        let over_rpc = fx
            .control_plane(params)
            .await
            .unwrap_or_else(|e| panic!("{case}: the method answers: {e:?}"));
        assert_eq!(over_mcp, over_rpc, "{case}: the two surfaces answer alike");
        assert!(
            !over_mcp["hits"].as_array().expect("hits").is_empty(),
            "{case}: the case is a hit"
        );
    }

    let bad = json!({ "library": "with", "book": "", "entry_key": "smith" });
    let over_mcp = rpc_error(
        client
            .call_tool(call("reference.lookup", bad.clone()))
            .await
            .expect_err("an empty book is refused"),
    );
    let (code, _) = fx
        .control_plane(bad)
        .await
        .expect_err("an empty book is refused");
    assert_eq!(over_mcp.code, ErrorCode(code));
    assert_eq!(code, INVALID_PARAMS);

    fx.stamp_newer_schema();
    let params = json!({ "library": "with", "book": "book_a", "entry_key": "smith" });
    let over_mcp = rpc_error(
        client
            .call_tool(call("reference.lookup", params.clone()))
            .await
            .expect_err("a newer schema is refused"),
    );
    let (code, _) = fx
        .control_plane(params)
        .await
        .expect_err("a newer schema is refused");
    assert_eq!(over_mcp.code, ErrorCode(code));
    assert_eq!(code, STATE_UNUSABLE);

    client.cancel().await.expect("client shutdown");
    fx.stop().await;
}

#[tokio::test]
async fn a_library_without_reference_books_answers_no_hits() {
    let fx = Fixture::start().await;
    let client = fx.connect().await;

    let body = body_json(
        &client
            .call_tool(call(
                "reference.lookup",
                json!({ "library": "without", "book": "book_a", "entry_key": "smith" }),
            ))
            .await
            .expect("a library without a store still answers"),
    );
    assert_eq!(body["entry_key"], "smith");
    assert_eq!(body["hits"], json!([]));
    assert_eq!(body["primary_by_authority"], Value::Null);

    client.cancel().await.expect("client shutdown");
    fx.stop().await;
}

#[tokio::test]
async fn a_newer_store_is_unusable_to_the_overlay_as_to_the_lookup() {
    let fx = Fixture::start().await;
    let client = fx.connect().await;
    fx.stamp_newer_schema();

    let overlay = rpc_error(
        client
            .call_tool(call(
                "reference.overlay_set",
                json!({
                    "library": "with",
                    "book_slug": "book_a",
                    "entry_key": "smith",
                    "overlay": { "country": "United Kingdom" },
                    "reason": "test",
                }),
            ))
            .await
            .expect_err("the overlay cannot open a newer store"),
    );
    assert_eq!(overlay.code, ErrorCode(STATE_UNUSABLE), "{overlay:?}");
    assert_eq!(
        overlay.message, "cannot read the reference store",
        "{overlay:?}"
    );
    let data = overlay.data.clone().expect("detail and hint");
    assert!(
        data["detail"]
            .as_str()
            .is_some_and(|d| d.contains(&format!("schema {}", bookrack_refs::TARGET_VERSION + 1))),
        "{overlay:?}"
    );
    let version: i64 = bookrack_dbkit::open_production(&fx.with_root.join("reference.db"))
        .expect("open reference.db")
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .expect("user_version");
    assert_eq!(
        version,
        bookrack_refs::TARGET_VERSION + 1,
        "the refused overlay must not have migrated the store"
    );

    let lookup = rpc_error(
        client
            .call_tool(call(
                "reference.lookup",
                json!({ "library": "with", "book": "book_a", "entry_key": "smith" }),
            ))
            .await
            .expect_err("the lookup cannot open a newer store"),
    );
    assert_eq!(lookup.code, ErrorCode(STATE_UNUSABLE), "{lookup:?}");

    client.cancel().await.expect("client shutdown");
    fx.stop().await;
}

/// The overlay call a test sends to `library`, with `overlay` as its
/// payload.
fn overlay_call(library: &str, overlay: Value) -> CallToolRequestParams {
    call(
        "reference.overlay_set",
        json!({
            "library": library,
            "book_slug": "book_a",
            "entry_key": "smith",
            "overlay": overlay,
            "reason": "test",
        }),
    )
}

/// The snapshots of the reference store under `root`.
fn reference_snapshots(root: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(root.join("backup")) else {
        return Vec::new();
    };
    entries
        .map(|entry| {
            entry
                .expect("read the backup directory")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .filter(|name| name.starts_with("reference-") && name.ends_with(".bak"))
        .collect()
}

/// The `country` the control plane's lookup reads for `smith` of
/// `book_a` in `with`.
async fn smith_country(fx: &Fixture) -> Value {
    let body = fx
        .control_plane(json!({ "library": "with", "book": "book_a", "entry_key": "smith" }))
        .await
        .expect("lookup");
    body["hits"][0]["payload"]["country"].clone()
}

/// While another write session holds the write mutex, the overlay tool
/// is answered busy and retryable and writes nothing; once the session
/// ends, the same call goes through.
#[tokio::test]
async fn overlay_set_is_busy_while_another_write_session_is_open() {
    let fx = Fixture::start().await;
    let client = fx.connect().await;

    let held = fx
        .registry
        .begin_host_write(Caller::cli(), "with", None)
        .expect("hold the write mutex");
    let busy = rpc_error(
        client
            .call_tool(overlay_call("with", json!({ "country": "United Kingdom" })))
            .await
            .expect_err("the overlay must wait its turn"),
    );
    assert_eq!(busy.code, ErrorCode(BUSY), "{busy:?}");
    assert_eq!(
        busy.data.as_ref().map(|data| data["retryable"].clone()),
        Some(json!(true)),
        "{busy:?}"
    );
    assert_eq!(
        smith_country(&fx).await,
        json!("UK"),
        "a busy overlay must not have been written"
    );

    drop(held);
    client
        .call_tool(overlay_call("with", json!({ "country": "United Kingdom" })))
        .await
        .expect("the overlay goes through once the session ends");
    assert_eq!(smith_country(&fx).await, json!("United Kingdom"));

    client.cancel().await.expect("client shutdown");
    fx.stop().await;
}

/// An overlay whose arguments are refused is refused before the store
/// is opened: a library with no reference store still has none.
#[tokio::test]
async fn a_refused_overlay_argument_leaves_no_store_behind() {
    let fx = Fixture::start().await;
    let client = fx.connect().await;
    let store = fx.without_root.join("reference.db");

    for (label, overlay) in [
        ("not an object", json!("United Kingdom")),
        (
            "a key outside the property catalog",
            json!({ "random_key": "value" }),
        ),
    ] {
        let refused = rpc_error(
            client
                .call_tool(overlay_call("without", overlay))
                .await
                .expect_err("the overlay must be refused"),
        );
        assert_eq!(
            refused.code,
            ErrorCode(INVALID_PARAMS),
            "{label}: {refused:?}"
        );
        assert!(
            !store.exists(),
            "{label}: a refused argument created {}",
            store.display()
        );
    }

    client.cancel().await.expect("client shutdown");
    fx.stop().await;
}

/// A file at the store's path that is not a database is an internal
/// error whose message carries the cause.
#[tokio::test]
async fn an_overlay_on_a_file_that_is_no_store_reports_the_cause() {
    let fx = Fixture::start().await;
    let client = fx.connect().await;
    std::fs::write(
        fx.without_root.join("reference.db"),
        b"this is not a sqlite database, only some text",
    )
    .expect("write a foreign file");

    let failed = rpc_error(
        client
            .call_tool(overlay_call(
                "without",
                json!({ "country": "United Kingdom" }),
            ))
            .await
            .expect_err("a foreign file cannot be opened"),
    );
    assert_eq!(failed.code, ErrorCode::INTERNAL_ERROR, "{failed:?}");
    assert!(
        failed.message.contains("reference.db database error")
            && failed.message.contains("file is not a database"),
        "the message names the store and carries the cause: {failed:?}"
    );
    assert_eq!(
        failed.data,
        Some(json!({ "retryable": false })),
        "{failed:?}"
    );

    client.cancel().await.expect("client shutdown");
    fx.stop().await;
}

/// The `(status, source)` of each `reference.overlay_set` row in the
/// tool-call log of the catalog at `catalog_db`, oldest first.
fn overlay_log(catalog_db: &Path) -> Vec<(String, String)> {
    Catalog::open_for_write_unbacked(catalog_db)
        .expect("open the catalog")
        .tool_calls_for_tool("reference.overlay_set")
        .expect("read the tool-call log")
        .into_iter()
        .map(|row| (row.status, row.source))
        .collect()
}

/// Only an overlay call that held the write mutex is logged. A call
/// refused before it — params that do not fit the tool, an overlay the
/// tool refuses, a busy mutex — leaves no row in `mcp_tool_calls`;
/// one that failed in its session leaves an `error` row, and one that
/// landed an `ok` row.
#[tokio::test]
async fn only_an_overlay_call_that_held_the_write_mutex_is_logged() {
    let fx = Fixture::start().await;
    let client = fx.connect().await;
    let catalog_db = fx.without_root.join("catalog.db");
    Catalog::open_for_write_unbacked(&catalog_db).expect("create the catalog");
    let store = fx.without_root.join("reference.db");
    let landing = || overlay_call("without", json!({ "country": "United Kingdom" }));

    let no_reason = call(
        "reference.overlay_set",
        json!({
            "library": "without",
            "book_slug": "book_a",
            "entry_key": "smith",
            "overlay": { "country": "United Kingdom" },
        }),
    );
    for (label, refused_call) in [
        ("params without a reason", no_reason),
        (
            "an overlay that is not an object",
            overlay_call("without", json!("United Kingdom")),
        ),
        (
            "a key outside the property catalog",
            overlay_call("without", json!({ "random_key": "value" })),
        ),
    ] {
        let refused = rpc_error(
            client
                .call_tool(refused_call)
                .await
                .expect_err("the overlay must be refused"),
        );
        assert_eq!(
            refused.code,
            ErrorCode(INVALID_PARAMS),
            "{label}: {refused:?}"
        );
    }
    let held = fx
        .registry
        .begin_host_write(Caller::cli(), "without", None)
        .expect("hold the write mutex");
    let busy = rpc_error(
        client
            .call_tool(landing())
            .await
            .expect_err("the overlay must wait its turn"),
    );
    assert_eq!(busy.code, ErrorCode(BUSY), "{busy:?}");
    drop(held);
    assert_eq!(
        overlay_log(&catalog_db),
        [],
        "a call refused before it held the write mutex was logged"
    );

    std::fs::write(&store, b"this is not a sqlite database").expect("write a foreign file");
    let failed = rpc_error(
        client
            .call_tool(landing())
            .await
            .expect_err("a foreign file cannot be opened"),
    );
    assert_eq!(failed.code, ErrorCode::INTERNAL_ERROR, "{failed:?}");
    std::fs::remove_file(&store).expect("remove the foreign file");
    client
        .call_tool(landing())
        .await
        .expect("the overlay is written");

    let mcp = String::from("mcp");
    assert_eq!(
        overlay_log(&catalog_db),
        [("error".to_string(), mcp.clone()), ("ok".to_string(), mcp)],
        "the calls that held the write mutex are each logged once"
    );

    client.cancel().await.expect("client shutdown");
    fx.stop().await;
}

/// An overlay written to a store an earlier release left behind
/// migrates it, after a snapshot into the library's backup directory.
#[tokio::test]
async fn an_overlay_on_a_store_behind_this_build_snapshots_it_before_migrating() {
    use bookrack_refs::{TARGET_VERSION, fixtures};
    let fx = Fixture::start().await;
    let client = fx.connect().await;
    let store = fx.without_root.join("reference.db");
    fixtures::create_at_version(&store, TARGET_VERSION - 1);

    client
        .call_tool(overlay_call(
            "without",
            json!({ "country": "United Kingdom" }),
        ))
        .await
        .expect("the overlay is written");

    assert_eq!(fixtures::user_version(&store), TARGET_VERSION);
    let snapshots = reference_snapshots(&fx.without_root);
    assert_eq!(snapshots.len(), 1, "one snapshot: {snapshots:?}");
    assert!(
        snapshots[0].ends_with(&format!("-from-v{}.bak", TARGET_VERSION - 1)),
        "{snapshots:?}"
    );

    client.cancel().await.expect("client shutdown");
    fx.stop().await;
}

/// A store stamped for a newer reader is unusable to the overlay as it
/// is to the lookup, and the reply says which reader it needs.
#[tokio::test]
async fn a_store_stamped_for_a_newer_reader_is_unusable_to_the_overlay_as_to_the_lookup() {
    let fx = Fixture::start().await;
    let client = fx.connect().await;
    let required = bookrack_dbkit::READER_VERSION + 1;
    bookrack_dbkit::open_production(&fx.with_root.join("reference.db"))
        .expect("open reference.db")
        .execute(
            "UPDATE reference_meta SET value = ?1 WHERE key = 'min_reader_version'",
            [required.to_string()],
        )
        .expect("raise the reader stamp");

    let overlay = rpc_error(
        client
            .call_tool(overlay_call("with", json!({ "country": "United Kingdom" })))
            .await
            .expect_err("the overlay cannot open the store"),
    );
    let lookup = rpc_error(
        client
            .call_tool(call(
                "reference.lookup",
                json!({ "library": "with", "book": "book_a", "entry_key": "smith" }),
            ))
            .await
            .expect_err("the lookup cannot open the store"),
    );
    for (surface, err) in [("overlay", &overlay), ("lookup", &lookup)] {
        assert_eq!(err.code, ErrorCode(STATE_UNUSABLE), "{surface}: {err:?}");
        let data = err.data.clone().expect("detail and hint");
        assert!(
            data["detail"]
                .as_str()
                .is_some_and(|d| d.contains(&format!("reader version {required}"))),
            "{surface}: {err:?}"
        );
    }
    assert_eq!(overlay.message, lookup.message);

    client.cancel().await.expect("client shutdown");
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
