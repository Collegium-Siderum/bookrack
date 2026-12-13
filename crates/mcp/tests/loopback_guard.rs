// SPDX-License-Identifier: Apache-2.0

//! The MCP listener answers only requests addressed to this machine's
//! loopback interface at the port it holds, from no browser origin but
//! its own.
//!
//! A page whose host name an attacker re-points at `127.0.0.1` (DNS
//! rebinding) reaches the listener as a same-origin request: the
//! socket is loopback, but the `Host` header carries the attacker's
//! name. A cross-origin page reaches it with its own `Origin`. Both
//! checks cover every route the listener mounts — the MCP service and
//! the `/session/logs` stream alike — so the tests drive the real
//! `bookrack_mcp::serve` over a raw socket, where the headers are
//! whatever the test writes.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bookrack_config::Config;
use bookrack_core::queue::QueueState;
use bookrack_embed::OllamaEmbedClient;
use bookrack_mcp::ProcessEndpoints;
use bookrack_obs::LogStreamHandle;
use bookrack_ops::Ops;
use bookrack_ops::registry::{LibraryHandle, LibraryRegistry};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::broadcast;
use tokio::time::timeout;

/// A running listener on an ephemeral loopback port.
struct Listener {
    addr: SocketAddr,
    shutdown_tx: broadcast::Sender<()>,
    server: tokio::task::JoinHandle<eyre::Result<()>>,
}

impl Listener {
    async fn start() -> Listener {
        let socket = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind ephemeral port");
        let addr = socket.local_addr().expect("local addr");
        let (shutdown_tx, shutdown_rx) = broadcast::channel::<()>(4);
        let serve_tx = shutdown_tx.clone();
        let server = tokio::spawn(async move {
            bookrack_mcp::serve(
                stub_registry(),
                ProcessEndpoints {
                    mcp_addr: addr.to_string(),
                    ollama_url: "http://127.0.0.1:1".to_string(),
                },
                Instant::now(),
                test_identity(),
                LogStreamHandle::default(),
                Arc::new(Mutex::new(QueueState::default())),
                serve_tx,
                test_event_stream(),
                socket,
                shutdown_rx,
            )
            .await
        });
        Listener {
            addr,
            shutdown_tx,
            server,
        }
    }

    fn port(&self) -> u16 {
        self.addr.port()
    }

    async fn stop(self) {
        let _ = self.shutdown_tx.send(());
        let _ = timeout(Duration::from_secs(5), self.server).await;
    }

    /// The status code the listener answers `request` with. Only the
    /// status line is read: `/session/logs` and an accepted
    /// `initialize` both answer with a stream that stays open.
    async fn status(&self, request: &Request) -> u16 {
        let mut stream = TcpStream::connect(self.addr).await.expect("connect");
        stream
            .write_all(request.render().as_bytes())
            .await
            .expect("write request");
        let mut head = Vec::new();
        let read = timeout(Duration::from_secs(5), async {
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n") {
                if stream.read(&mut byte).await.expect("read response") == 0 {
                    break;
                }
                head.push(byte[0]);
            }
        })
        .await;
        assert!(read.is_ok(), "no status line within 5s for {request:?}");
        let line = String::from_utf8_lossy(&head);
        line.split(' ')
            .nth(1)
            .and_then(|code| code.parse().ok())
            .unwrap_or_else(|| panic!("not an HTTP status line: {line:?} for {request:?}"))
    }
}

/// One raw HTTP/1.1 request, with the two headers under test written
/// verbatim or left out.
#[derive(Debug, Clone)]
struct Request {
    route: Route,
    host: Option<String>,
    origin: Option<String>,
}

#[derive(Debug, Clone, Copy)]
enum Route {
    /// `GET /session/logs`, the SSE log stream.
    Logs,
    /// `POST /mcp` carrying an `initialize` request.
    Initialize,
}

impl Request {
    fn new(route: Route, host: &str) -> Request {
        Request {
            route,
            host: Some(host.to_string()),
            origin: None,
        }
    }

    fn without_host(route: Route) -> Request {
        Request {
            route,
            host: None,
            origin: None,
        }
    }

    fn origin(mut self, origin: &str) -> Request {
        self.origin = Some(origin.to_string());
        self
    }

    fn render(&self) -> String {
        let mut headers = String::new();
        if let Some(host) = &self.host {
            headers.push_str(&format!("Host: {host}\r\n"));
        }
        if let Some(origin) = &self.origin {
            headers.push_str(&format!("Origin: {origin}\r\n"));
        }
        match self.route {
            Route::Logs => {
                format!("GET /session/logs HTTP/1.1\r\n{headers}Accept: text/event-stream\r\n\r\n")
            }
            Route::Initialize => {
                let body = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"probe","version":"0"}}}"#;
                format!(
                    "POST /mcp HTTP/1.1\r\n{headers}\
                     Content-Type: application/json\r\n\
                     Accept: application/json, text/event-stream\r\n\
                     Content-Length: {}\r\n\r\n{body}",
                    body.len()
                )
            }
        }
    }
}

/// Every request in `cases` against the status it must get; the
/// mismatches are reported together, so one run shows the whole rule.
async fn assert_statuses(listener: &Listener, cases: &[(Request, u16)]) {
    let mut wrong = Vec::new();
    for (request, expected) in cases {
        let got = listener.status(request).await;
        if got != *expected {
            wrong.push(format!(
                "{:?} host={:?} origin={:?}: expected {expected}, got {got}",
                request.route, request.host, request.origin
            ));
        }
    }
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}

#[tokio::test]
async fn a_rebound_host_cannot_open_the_log_stream() {
    let listener = Listener::start().await;
    let port = listener.port();

    assert_statuses(
        &listener,
        &[(
            Request::new(Route::Logs, &format!("evil.example:{port}")),
            403,
        )],
    )
    .await;

    listener.stop().await;
}

#[tokio::test]
async fn a_rebound_host_cannot_reach_the_mcp_service() {
    let listener = Listener::start().await;
    let port = listener.port();

    assert_statuses(
        &listener,
        &[(
            Request::new(Route::Initialize, &format!("evil.example:{port}")),
            403,
        )],
    )
    .await;

    listener.stop().await;
}

#[tokio::test]
async fn a_foreign_origin_is_refused_on_every_route() {
    let listener = Listener::start().await;
    let port = listener.port();
    let host = format!("127.0.0.1:{port}");

    assert_statuses(
        &listener,
        &[
            (
                Request::new(Route::Logs, &host).origin("http://evil.example"),
                403,
            ),
            (
                Request::new(Route::Initialize, &host).origin("http://evil.example"),
                403,
            ),
        ],
    )
    .await;

    listener.stop().await;
}

/// The host is `localhost` or a loopback address literal, and the port
/// is the one the socket holds. Anything a browser could have resolved
/// through a name an attacker controls is refused, as is `0.0.0.0`,
/// which some browsers route to this machine.
#[tokio::test]
async fn host_must_name_loopback_at_the_bound_port() {
    let listener = Listener::start().await;
    let port = listener.port();
    let other = port.wrapping_add(1);

    let mut cases = Vec::new();
    for host in [
        format!("127.0.0.1:{port}"),
        format!("localhost:{port}"),
        format!("LocalHost:{port}"),
        format!("[::1]:{port}"),
    ] {
        cases.push((Request::new(Route::Logs, &host), 200));
    }
    for host in [
        format!("evil.example:{port}"),
        format!("localhost.evil.example:{port}"),
        format!("127.0.0.1.nip.io:{port}"),
        format!("0.0.0.0:{port}"),
        format!("[::]:{port}"),
        format!("192.0.2.1:{port}"),
        format!("127.0.0.1:{other}"),
        format!("localhost:{other}"),
        "localhost".to_string(),
        "127.0.0.1".to_string(),
        format!("user@127.0.0.1:{port}"),
        format!("[::1:{port}"),
        String::new(),
    ] {
        cases.push((Request::new(Route::Logs, &host), 403));
    }
    cases.push((Request::without_host(Route::Logs), 400));

    assert_statuses(&listener, &cases).await;
    listener.stop().await;
}

/// No `Origin` is a client that is not a browser, and passes. A browser
/// page passes only when it was served by this listener: `http`, a
/// loopback host, the bound port.
#[tokio::test]
async fn origin_must_be_this_listener() {
    let listener = Listener::start().await;
    let port = listener.port();
    let other = port.wrapping_add(1);
    let host = format!("127.0.0.1:{port}");

    let mut cases = vec![(Request::new(Route::Logs, &host), 200)];
    for origin in [
        format!("http://127.0.0.1:{port}"),
        format!("http://localhost:{port}"),
        format!("http://[::1]:{port}"),
    ] {
        cases.push((Request::new(Route::Logs, &host).origin(&origin), 200));
    }
    for origin in [
        "null".to_string(),
        format!("http://evil.example:{port}"),
        format!("http://localhost.evil.example:{port}"),
        format!("https://127.0.0.1:{port}"),
        format!("http://127.0.0.1:{other}"),
        format!("http://0.0.0.0:{port}"),
        format!("http://127.0.0.1:{port}/"),
        format!("127.0.0.1:{port}"),
        String::new(),
    ] {
        cases.push((Request::new(Route::Logs, &host).origin(&origin), 403));
    }

    assert_statuses(&listener, &cases).await;
    listener.stop().await;
}

/// The checks do not shut out the clients the listener exists for: an
/// MCP client on this machine, by either loopback name, with or without
/// a same-origin `Origin`.
#[tokio::test]
async fn a_loopback_client_still_initializes() {
    let listener = Listener::start().await;
    let port = listener.port();

    assert_statuses(
        &listener,
        &[
            (
                Request::new(Route::Initialize, &format!("127.0.0.1:{port}")),
                200,
            ),
            (
                Request::new(Route::Initialize, &format!("localhost:{port}"))
                    .origin(&format!("http://localhost:{port}")),
                200,
            ),
        ],
    )
    .await;

    listener.stop().await;
}

/// A refusal is logged once, with the header that was refused as the
/// text the client sent. A header the request did not carry is left
/// out rather than written as a placeholder.
#[tokio::test]
async fn a_refusal_is_logged_with_its_headers_as_text() {
    let recorder = Recorder::default();
    let _guard = tracing::subscriber::set_default(recorder.clone());
    let listener = Listener::start().await;
    let port = listener.port();

    let rebound = format!("evil.example:{port}");
    let loopback = format!("127.0.0.1:{port}");
    assert_statuses(
        &listener,
        &[
            (Request::new(Route::Logs, &rebound), 403),
            (
                Request::new(Route::Logs, &loopback).origin("http://evil.example"),
                403,
            ),
        ],
    )
    .await;
    listener.stop().await;

    let refusals = recorder.refusals();
    let expected = vec![
        BTreeMap::from([("host".to_string(), rebound)]),
        BTreeMap::from([
            ("host".to_string(), loopback),
            ("origin".to_string(), "http://evil.example".to_string()),
        ]),
    ];
    let headers: Vec<BTreeMap<String, String>> = refusals
        .iter()
        .map(|fields| {
            fields
                .iter()
                .filter(|(name, _)| *name != "message")
                .map(|(name, value)| (name.clone(), value.clone()))
                .collect()
        })
        .collect();
    assert_eq!(headers, expected, "refusals as logged: {refusals:?}");
}

/// A subscriber that keeps the fields of every event the admission
/// check emits, each rendered the way a text or JSON log writes it.
#[derive(Clone, Default)]
struct Recorder(Arc<Mutex<Vec<BTreeMap<String, String>>>>);

impl Recorder {
    fn refusals(&self) -> Vec<BTreeMap<String, String>> {
        self.0.lock().expect("recorder lock").clone()
    }
}

impl tracing::Subscriber for Recorder {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        if event.metadata().target() != "bookrack_mcp::loopback_guard" {
            return;
        }
        let mut fields = Fields::default();
        event.record(&mut fields);
        self.0.lock().expect("recorder lock").push(fields.0);
    }

    fn enter(&self, _: &tracing::span::Id) {}

    fn exit(&self, _: &tracing::span::Id) {}
}

#[derive(Default)]
struct Fields(BTreeMap<String, String>);

impl tracing::field::Visit for Fields {
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        self.0.insert(field.name().to_string(), value.to_string());
    }

    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        self.0
            .insert(field.name().to_string(), format!("{value:?}"));
    }
}

/// A registry over one catalog-only handle whose store paths point
/// into the OS temp dir and are never created or opened.
fn stub_registry() -> Arc<LibraryRegistry<OllamaEmbedClient>> {
    let root = std::env::temp_dir().join("bookrack-mcp-loopback-stub");
    let cfg = Arc::new(Config::new(root));
    let ops = Ops::<OllamaEmbedClient>::catalog_only(
        cfg.corpus_db(),
        cfg.catalog_db(),
        &cfg.lancedb_dir(),
        cfg.books_dir(),
        cfg.backup_dir(),
    );
    LibraryRegistry::single(LibraryHandle::new("loopback-stub", cfg, ops))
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
