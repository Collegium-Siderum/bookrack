// SPDX-License-Identifier: Apache-2.0

//! Each library's reranker stage, judged and served per library.
//!
//! A library declaring a reranker takes its backend when it mounts and
//! is served under its own profile's model and window; one whose
//! backend cannot come up is skipped alone, and the daemon serves the
//! rest. The operator-run server here is a `/health` stub inside the
//! test, named through the daemon configuration the runtime is started
//! with: no `llama-server` is ever spawned.

#![cfg(unix)]

use std::path::Path;
use std::sync::Arc;

use bookrack_config::{LibraryKind, ManifestIdentitySeed, set_manifest_index_profile};
use bookrack_runtime::{DaemonRuntime, RuntimeOpts};
use bookrack_test_support::{ProcessEnv, Sandbox, process_env};
use eyre::{Result, eyre};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::common::{connect, join_with_deadline, recv, send};

/// The pinned reranker model: a managed install would fetch it, and the
/// sandbox home holds none.
const MODEL: &str = "Qwen3-Reranker-0.6B";

/// A user profile whose embed section matches what `EmbedStub` reports,
/// carrying `reranker` verbatim as its `[reranker]` section.
fn profile_toml(name: &str, reranker: &str) -> String {
    format!(
        r#"schema_version = 1
name = "{name}"
description = "Test profile."

[embed]
backend = "ollama"
model = "qwen3-embedding:0.6b"
dim = 1024

[ann]
kind = "ivf-pq"
num_partitions = 256
num_sub_vectors = 128
num_bits = 8
nprobes = 16
refine_factor = 10

[reranker]
{reranker}
"#
    )
}

fn no_reranker() -> String {
    "kind = \"none\"".to_string()
}

fn cross_encoder(top_k_out: u32) -> String {
    format!(
        "kind = \"cross-encoder\"\nbackend = \"llama-server\"\nmodel = \"{MODEL}\"\n\
         top_k_in = 50\ntop_k_out = {top_k_out}"
    )
}

/// Register each `(name, profile name, reranker section)` under its own
/// root, with `default` as the registry default, and write the profiles
/// where the daemon resolves user profiles.
fn seed(sandbox: &Sandbox, default: &str, libraries: &[(&str, &str, String)]) {
    let profiles = sandbox.path().join("index-profiles");
    std::fs::create_dir_all(&profiles).expect("profile directory");
    let mut roots = Vec::new();
    for (name, profile, reranker) in libraries {
        std::fs::write(
            profiles.join(format!("{profile}.toml")),
            profile_toml(profile, reranker),
        )
        .expect("write the profile");
        roots.push((*name, sandbox.data_root(&format!("{name}-root"))));
    }
    let entries: Vec<(&str, &Path)> = roots
        .iter()
        .map(|(name, root)| (*name, root.as_path()))
        .collect();
    sandbox.write_registry_entries(Some(default), &entries);
    for ((name, profile, _), (_, root)) in libraries.iter().zip(&roots) {
        set_manifest_index_profile(
            root,
            Some(profile),
            ManifestIdentitySeed {
                name,
                kind: &LibraryKind::Test,
                description: None,
                registered_uuid: None,
            },
        )
        .expect("declare the library's index profile");
    }
}

/// Answer `200 {"status":"ok"}` to every request, standing in for an
/// operator-run rerank server that has its model loaded. Returns its
/// base URL.
async fn ready_rerank_server() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind the rerank stub");
    let port = listener.local_addr().expect("stub address").port();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let mut scratch = [0u8; 4096];
                let _ = socket.read(&mut scratch).await;
                let body = r#"{"status":"ok"}"#;
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
            });
        }
    });
    format!("http://127.0.0.1:{port}")
}

/// Start the daemon under `library`, against `rerank_url` when given.
async fn start(
    runtime_root: &Path,
    library: &str,
    rerank_url: Option<String>,
) -> Result<DaemonRuntime> {
    let mut opts = RuntimeOpts::headless(None, Some(library.to_string()));
    opts.runtime_dir = Some(runtime_root.to_path_buf());
    opts.daemon_config.reranker.url = rerank_url;
    DaemonRuntime::start(opts).await
}

async fn stop(runtime: DaemonRuntime) -> Result<()> {
    let shutdown_tx = runtime.shutdown_tx.clone();
    let foreground = tokio::task::spawn_blocking(|| -> Result<()> { Ok(()) });
    let _ = shutdown_tx.send(());
    runtime.run_until_shutdown(None, foreground).await
}

/// The registry default declares a reranker whose model is not
/// installed. The daemon still comes up: that library is skipped with a
/// reason that names the installer, and the library without a reranker
/// is served.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_library_whose_reranker_cannot_start_is_skipped_and_the_rest_serve() -> Result<()> {
    let sandbox = process_env(ProcessEnv::daemon());
    seed(
        sandbox,
        "beta",
        &[
            ("alpha", "plain", no_reranker()),
            ("beta", "reranked", cross_encoder(10)),
        ],
    );
    let runtime_root = tempfile::tempdir()?;

    let runtime = start(runtime_root.path(), "alpha", None)
        .await
        .map_err(|err| eyre!("a reranker that cannot start refused bring-up: {err:#}"))?;

    assert!(
        runtime.registry.get(Some("alpha")).is_ok(),
        "the library without a reranker is served"
    );
    let skipped = runtime.registry.unmounted()?;
    let beta = skipped
        .iter()
        .find(|library| library.name() == "beta")
        .ok_or_else(|| eyre!("beta must be skipped, recorded: {skipped:?}"))?;
    let reason = beta.reason();
    assert_eq!(
        reason.summary, "cannot mount library \"beta\"",
        "{reason:?}"
    );
    assert!(!reason.data.retryable, "{reason:?}");
    let detail = reason.data.detail.as_deref().unwrap_or_default();
    assert!(
        detail.contains("reranked") && detail.contains(MODEL),
        "the detail names the profile and the model: {reason:?}"
    );
    let hint = reason.data.hint.as_deref().unwrap_or_default();
    assert!(
        hint.contains("bookrack setup reranker")
            && hint.ends_with("Then run `bookrack libraries mount beta`."),
        "the hint names the installer, then the mount: {reason:?}"
    );

    stop(runtime).await
}

/// A library with a reranker and one without are served side by side,
/// each under its own declaration.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn libraries_with_and_without_a_reranker_mount_together() -> Result<()> {
    let sandbox = process_env(ProcessEnv::daemon());
    seed(
        sandbox,
        "alpha",
        &[
            ("alpha", "plain", no_reranker()),
            ("beta", "reranked", cross_encoder(10)),
        ],
    );
    let runtime_root = tempfile::tempdir()?;
    let url = ready_rerank_server().await;

    let runtime = start(runtime_root.path(), "alpha", Some(url)).await?;

    let unmounted = runtime.registry.unmounted()?;
    assert!(
        unmounted.is_empty(),
        "both libraries are served, yet some were skipped: {unmounted:?}"
    );
    let alpha = runtime.registry.get(Some("alpha"))?;
    let beta = runtime.registry.get(Some("beta"))?;
    assert!(
        alpha.ops().rerank_stage().is_none(),
        "alpha declares no reranker and is served with none"
    );
    let stage = beta
        .ops()
        .rerank_stage()
        .ok_or_else(|| eyre!("beta declares a reranker and is served with none"))?;
    assert_eq!(stage.top_k_out, 10);

    stop(runtime).await
}

/// Two libraries on one reranker model with different windows: each is
/// reranked to its own profile's window, not to one library's for both.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn each_library_reranks_with_its_own_window() -> Result<()> {
    let sandbox = process_env(ProcessEnv::daemon());
    seed(
        sandbox,
        "alpha",
        &[
            ("alpha", "wide", cross_encoder(10)),
            ("beta", "narrow", cross_encoder(3)),
        ],
    );
    let runtime_root = tempfile::tempdir()?;
    let url = ready_rerank_server().await;

    let runtime = start(runtime_root.path(), "alpha", Some(url)).await?;

    let unmounted = runtime.registry.unmounted()?;
    assert!(
        unmounted.is_empty(),
        "one model serves both windows, yet some were skipped: {unmounted:?}"
    );
    for (name, top_k_out) in [("alpha", 10), ("beta", 3)] {
        let handle = runtime.registry.get(Some(name))?;
        let stage = handle
            .ops()
            .rerank_stage()
            .ok_or_else(|| eyre!("{name} is served with no reranker"))?;
        assert_eq!(
            stage.top_k_out, top_k_out,
            "{name} is reranked to another library's window"
        );
    }

    stop(runtime).await
}

/// A library that takes its backend and then fails to open gives the
/// backend back, at bring-up and on a runtime mount alike: nothing is
/// left holding a slot for a library that is not served.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_library_that_fails_to_open_after_taking_its_backend_gives_it_back() -> Result<()> {
    let sandbox = process_env(ProcessEnv::daemon());
    seed(
        sandbox,
        "alpha",
        &[
            ("alpha", "plain", no_reranker()),
            ("beta", "reranked", cross_encoder(10)),
        ],
    );
    std::fs::write(
        sandbox.data_root("beta-root").join("catalog.db"),
        b"this is not a database",
    )?;
    let runtime_root = tempfile::tempdir()?;
    let url = ready_rerank_server().await;

    let runtime = start(runtime_root.path(), "alpha", Some(url)).await?;

    let skipped = runtime.registry.unmounted()?;
    assert!(
        skipped.iter().any(|library| library.name() == "beta"),
        "beta cannot open and is skipped: {skipped:?}"
    );
    let held = runtime.rerank_slots.backends().await;
    assert!(
        held.is_empty(),
        "bring-up left a backend held for a library it skipped: {held:?}"
    );

    let mounter = runtime
        .method_context
        .mounter
        .clone()
        .ok_or_else(|| eyre!("the daemon carries a mounter"))?;
    let refused = mounter.mount("beta").await;
    assert!(refused.is_err(), "beta still cannot open");
    let held = runtime.rerank_slots.backends().await;
    assert!(
        held.is_empty(),
        "a refused mount left a backend held: {held:?}"
    );

    stop(runtime).await
}

/// `library.unmount` gives the library's hold on its backend back
/// before it replies, so a mount that follows it finds the slot free.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unmount_gives_the_library_backend_back_before_it_replies() -> Result<()> {
    let sandbox = process_env(ProcessEnv::daemon());
    seed(
        sandbox,
        "alpha",
        &[
            ("alpha", "plain", no_reranker()),
            ("beta", "reranked", cross_encoder(10)),
        ],
    );
    let runtime_root = tempfile::tempdir()?;
    let url = ready_rerank_server().await;
    let runtime = start(runtime_root.path(), "alpha", Some(url)).await?;
    let slots = Arc::clone(&runtime.rerank_slots);
    let held = slots.backends().await;
    assert_eq!(held.len(), 1, "beta holds its backend: {held:?}");
    assert_eq!(held[0].holders, ["beta"]);

    let sock = runtime.control_sock.path.clone();
    let foreground = tokio::task::spawn_blocking(|| -> Result<()> { Ok(()) });
    let driver = tokio::spawn(async move {
        let (mut reader, mut writer) = connect(&sock).await?;
        send(
            &mut writer,
            r#"{"jsonrpc":"2.0","id":1,"method":"library.unmount","params":{"name":"beta"}}"#,
        )
        .await?;
        let resp = recv(&mut reader).await?;
        assert!(resp["error"].is_null(), "unmount was refused: {resp}");
        let held = slots.backends().await;
        assert!(
            held.is_empty(),
            "the unmount replied with beta's backend still held: {held:?}"
        );

        send(
            &mut writer,
            r#"{"jsonrpc":"2.0","id":99,"method":"daemon.shutdown"}"#,
        )
        .await?;
        let _ = recv(&mut reader).await?;
        Ok::<(), eyre::Report>(())
    });
    join_with_deadline(runtime, foreground, driver).await
}
