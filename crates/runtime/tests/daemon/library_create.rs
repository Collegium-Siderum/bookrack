// SPDX-License-Identifier: Apache-2.0

//! `library.create`: a running daemon creates a library at a new root,
//! registers it, and serves it on the same call.
//!
//! The daemon comes up serving nothing, so every library a test sees
//! is one the call made. Each refusal is judged before anything is
//! written: the root is left without a manifest or a skeleton, and the
//! registry byte for byte as it was.
//!
//! The embedder probe each mount performs is answered by
//! `bookrack_test_support::EmbedStub`, so no Ollama daemon is required.

#![cfg(unix)]

use std::path::Path;

use bookrack_config::{LibraryKind, MANIFEST_FILENAME, new_manifest, write_manifest};
use bookrack_runtime::{DaemonRuntime, RuntimeOpts};
use bookrack_session::RootLock;
use bookrack_test_support::{ProcessEnv, Sandbox, process_env};
use eyre::{Result, eyre};
use serde_json::{Value, json};

use crate::common::{Reader, Writer, connect, join_with_deadline, recv, send};

/// The subdirectories a created data root carries.
const SKELETON: [&str; 4] = ["sources", "books", "logs", "audit-rules"];

/// JSON-RPC `invalid params`, the code a refused creation answers with.
const INVALID_PARAMS: i64 = -32602;

fn world() -> &'static Sandbox {
    process_env(ProcessEnv::daemon())
}

/// Start a headless daemon serving no library.
async fn start(runtime_root: &Path) -> Result<DaemonRuntime> {
    let mut opts = RuntimeOpts::headless(None);
    opts.runtime_dir = Some(runtime_root.to_path_buf());
    DaemonRuntime::start(opts).await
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
    recv(reader).await
}

/// The registry as text, or the empty string when no file is there.
fn registry_text(sandbox: &Sandbox) -> String {
    std::fs::read_to_string(sandbox.registry_path()).unwrap_or_default()
}

/// Nothing a creation writes is under `root`.
fn assert_root_untouched(root: &Path) {
    for sub in SKELETON.iter().copied().chain([MANIFEST_FILENAME]) {
        assert!(
            !root.join(sub).exists(),
            "the refused call created {sub} under {}",
            root.display()
        );
    }
}

/// A creation the call answers with: a library at a root nothing held,
/// registered under the name it was given, its manifest and its entry
/// carrying one identity, and served before the reply.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn library_create_registers_a_new_library_and_serves_it() -> Result<()> {
    let sandbox = world();
    sandbox.write_registry("");
    let root = sandbox.path().join("roots").join("novels-root");
    let runtime_root = tempfile::tempdir()?;
    let runtime = start(runtime_root.path()).await?;

    let sock = runtime.control_sock.path.clone();
    let registry = sandbox.registry_path();
    let target = root.clone();
    let repl_handle = tokio::task::spawn_blocking(|| -> Result<()> { Ok(()) });
    let driver = tokio::spawn(async move {
        let (mut reader, mut w) = connect(&sock).await?;
        let reply = call(
            &mut reader,
            &mut w,
            1,
            "library.create",
            json!({ "name": "novels", "root": target }),
        )
        .await?;
        let result = &reply["result"];
        assert!(reply.get("error").is_none(), "{reply}");
        assert_eq!(result["name"], "novels", "{reply}");
        assert_eq!(result["data_dir"], json!(target), "{reply}");
        assert_eq!(result["registry"], json!(registry), "{reply}");
        assert_eq!(result["mounted"], true, "{reply}");
        assert!(result.get("reason").is_none(), "{reply}");

        let manifest = bookrack_config::load_manifest(&target)?
            .ok_or_else(|| eyre!("the call wrote no manifest under {}", target.display()))?;
        assert_eq!(manifest.name, "novels");
        assert_eq!(manifest.kind, LibraryKind::Prod);
        assert_eq!(result["uuid"], json!(manifest.uuid), "{reply}");
        let entry = bookrack_config::find_library(&registry, "novels")?
            .ok_or_else(|| eyre!("the call registered no novels entry"))?;
        assert_eq!(entry.data_dir, target);
        assert_eq!(entry.uuid.as_deref(), Some(manifest.uuid.as_str()));
        assert!(entry.mount_at_start, "a created library mounts at start");
        for sub in SKELETON {
            assert!(target.join(sub).is_dir(), "no {sub} under the new root");
        }

        let status = call(&mut reader, &mut w, 2, "daemon.status", Value::Null).await?;
        let served: Vec<&str> = status["result"]["served"]
            .as_array()
            .map(|rows| rows.iter().filter_map(|row| row["name"].as_str()).collect())
            .unwrap_or_default();
        assert_eq!(served, ["novels"], "{status}");
        let search = call(
            &mut reader,
            &mut w,
            3,
            "library.search",
            json!({ "library": "novels", "query": "anything" }),
        )
        .await?;
        assert!(
            search.get("error").is_none(),
            "a call naming the new library is answered: {search}"
        );

        let _ = call(&mut reader, &mut w, 99, "daemon.shutdown", Value::Null).await?;
        Ok::<(), eyre::Report>(())
    });
    join_with_deadline(runtime, repl_handle, driver).await
}

/// Each refusal names what is wrong with the input, carries a next
/// step, and writes nothing: a root holding a library, a name another
/// root holds, a root inside an application bundle, a relative root, a
/// name that breaks the rule, and an index profile that does not
/// resolve.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn library_create_refuses_what_it_cannot_create_before_writing() -> Result<()> {
    let sandbox = world();
    let alpha = sandbox.data_root("alpha-root");
    sandbox.write_registry_entries(&[("alpha", alpha.as_path())]);
    let shelf = sandbox.data_root("shelf");
    write_manifest(&shelf, &new_manifest("shelf", LibraryKind::Prod, None))?;
    let fresh = sandbox.path().join("roots").join("fresh");
    let bundle = sandbox
        .path()
        .join("Applications")
        .join("Bookrack.app")
        .join("data");
    let before = registry_text(sandbox);
    let runtime_root = tempfile::tempdir()?;
    let runtime = start(runtime_root.path()).await?;

    let cases: Vec<(&str, Value, &str, &str)> = vec![
        (
            "a root holding a manifest",
            json!({ "name": "shelf", "root": shelf }),
            "is already a bookrack data root",
            "bookrack libraries register",
        ),
        (
            "a name another root holds",
            json!({ "name": "alpha", "root": fresh }),
            "the name \"alpha\" already registers another library",
            "another name",
        ),
        (
            "a root inside an application bundle",
            json!({ "name": "bundled", "root": bundle }),
            "inside the application bundle",
            "outside the bundle",
        ),
        (
            "a relative root",
            json!({ "name": "relative", "root": "roots/relative" }),
            "relative",
            "absolute",
        ),
        (
            "a name that breaks the rule",
            json!({ "name": ".hidden", "root": fresh }),
            "cannot name a library \".hidden\"",
            "another name",
        ),
        (
            "an index profile that does not resolve",
            json!({ "name": "profiled", "root": fresh, "index_profile": "ghost-profile" }),
            "ghost-profile",
            "index-profile list",
        ),
    ];

    let sock = runtime.control_sock.path.clone();
    let (fresh_root, shelf_root, bundle_root) = (fresh.clone(), shelf.clone(), bundle.clone());
    let repl_handle = tokio::task::spawn_blocking(|| -> Result<()> { Ok(()) });
    let driver = tokio::spawn(async move {
        let (mut reader, mut w) = connect(&sock).await?;
        for (id, (case, params, summary, hint)) in (1u64..).zip(cases) {
            let reply = call(&mut reader, &mut w, id, "library.create", params).await?;
            let error = &reply["error"];
            assert_eq!(error["code"], INVALID_PARAMS, "{case}: {reply}");
            let message = error["message"].as_str().unwrap_or_default();
            assert!(message.contains(summary), "{case}: {reply}");
            let next = error["data"]["hint"].as_str().unwrap_or_default();
            assert!(next.contains(hint), "{case}: {reply}");
        }
        let status = call(&mut reader, &mut w, 98, "daemon.status", Value::Null).await?;
        let served: Vec<&str> = status["result"]["served"]
            .as_array()
            .map(|rows| rows.iter().filter_map(|row| row["name"].as_str()).collect())
            .unwrap_or_default();
        assert_eq!(
            served,
            ["alpha"],
            "a refused call serves nothing new: {status}"
        );
        let _ = call(&mut reader, &mut w, 99, "daemon.shutdown", Value::Null).await?;
        Ok::<(), eyre::Report>(())
    });
    join_with_deadline(runtime, repl_handle, driver).await?;

    assert_eq!(
        registry_text(sandbox),
        before,
        "a refused call rewrote the registry"
    );
    assert_root_untouched(&fresh_root);
    assert_root_untouched(&bundle_root);
    for sub in SKELETON {
        assert!(
            !shelf_root.join(sub).exists(),
            "the refused call wrote {sub}"
        );
    }
    Ok(())
}

/// A library created and not mounted is still created: the reply says
/// why it is not served, and so does the daemon's unmounted record,
/// which a call naming it reads.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_created_library_that_cannot_mount_is_registered_and_recorded() -> Result<()> {
    let sandbox = world();
    sandbox.write_registry("");
    let root = sandbox.data_root("held-root");
    let _held = RootLock::acquire(&root, std::process::id(), "test")?;
    let runtime_root = tempfile::tempdir()?;
    let runtime = start(runtime_root.path()).await?;

    let sock = runtime.control_sock.path.clone();
    let registry = sandbox.registry_path();
    let target = root.clone();
    let repl_handle = tokio::task::spawn_blocking(|| -> Result<()> { Ok(()) });
    let driver = tokio::spawn(async move {
        let (mut reader, mut w) = connect(&sock).await?;
        let reply = call(
            &mut reader,
            &mut w,
            1,
            "library.create",
            json!({ "name": "held", "root": target }),
        )
        .await?;
        assert!(
            reply.get("error").is_none(),
            "a mount failure is not a creation failure: {reply}"
        );
        let result = &reply["result"];
        assert_eq!(result["mounted"], false, "{reply}");
        let reason = result["reason"]["summary"].as_str().unwrap_or_default();
        assert!(!reason.is_empty(), "the reply says why: {reply}");
        let hint = result["reason"]["hint"].as_str().unwrap_or_default();
        assert!(
            hint.contains("bookrack libraries mount held"),
            "the reason closes with the mount: {reply}"
        );
        assert!(
            bookrack_config::find_library(&registry, "held")?.is_some(),
            "the library is registered"
        );

        let status = call(&mut reader, &mut w, 2, "daemon.status", Value::Null).await?;
        let row = status["result"]["unmounted"]
            .as_array()
            .and_then(|rows| rows.iter().find(|row| row["name"] == "held"))
            .ok_or_else(|| eyre!("held is not among the unmounted: {status}"))?;
        assert_eq!(row["reason"]["summary"], json!(reason), "{status}");

        let _ = call(&mut reader, &mut w, 99, "daemon.shutdown", Value::Null).await?;
        Ok::<(), eyre::Report>(())
    });
    join_with_deadline(runtime, repl_handle, driver).await
}

/// The registry entry `name` in the registry at `registry`, with the
/// fields that differ by nature between two creations — the root, and
/// the identity and the creation time, which must be set — cleared.
fn entry_shape(registry: &Path, name: &str) -> Result<bookrack_config::LibraryEntry> {
    let mut entry = bookrack_config::find_library(registry, name)?
        .ok_or_else(|| eyre!("no {name} entry in {}", registry.display()))?;
    assert!(entry.uuid.take().is_some(), "the entry caches no uuid");
    assert!(
        entry.created_at.take().is_some(),
        "the entry caches no creation time"
    );
    entry.data_dir = std::path::PathBuf::new();
    Ok(entry)
}

/// The manifest under `root`, with the identity and the creation time,
/// which must be set, cleared.
fn manifest_shape(root: &Path) -> Result<bookrack_config::LibraryManifest> {
    let mut manifest = bookrack_config::load_manifest(root)?
        .ok_or_else(|| eyre!("no manifest under {}", root.display()))?;
    assert!(!manifest.uuid.is_empty(), "the manifest carries no uuid");
    manifest.uuid.clear();
    assert!(
        manifest.created_at.take().is_some(),
        "the manifest carries no creation time"
    );
    Ok(manifest)
}

/// The raw text of the registry entry `name`: its header and the keys
/// written under it, without their values.
fn entry_keys(registry: &Path, name: &str) -> Result<Vec<String>> {
    let text = std::fs::read_to_string(registry)?;
    let header = format!("[libraries.{name}]");
    let keys = text
        .lines()
        .skip_while(|line| line.trim() != header)
        .skip(1)
        .take_while(|line| !line.trim_start().starts_with('['))
        .filter_map(|line| line.split_once('=').map(|(key, _)| key.trim().to_string()))
        .collect::<Vec<String>>();
    if keys.is_empty() {
        return Err(eyre!("no keys under {header} in {text}"));
    }
    Ok(keys)
}

/// A library created with no daemon and one a daemon creates from the
/// same parameters are the same library but for their identity and
/// their creation time: one creation, two callers.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_library_created_offline_is_the_one_the_daemon_creates() -> Result<()> {
    let sandbox = world();
    sandbox.write_registry("");
    let online = sandbox.path().join("roots").join("online");
    let runtime_root = tempfile::tempdir()?;
    let runtime = start(runtime_root.path()).await?;

    let sock = runtime.control_sock.path.clone();
    let target = online.clone();
    let repl_handle = tokio::task::spawn_blocking(|| -> Result<()> { Ok(()) });
    let driver = tokio::spawn(async move {
        let (mut reader, mut w) = connect(&sock).await?;
        let reply = call(
            &mut reader,
            &mut w,
            1,
            "library.create",
            json!({ "name": "novels", "root": target }),
        )
        .await?;
        assert_eq!(reply["result"]["mounted"], true, "{reply}");
        let _ = call(&mut reader, &mut w, 99, "daemon.shutdown", Value::Null).await?;
        Ok::<(), eyre::Report>(())
    });
    join_with_deadline(runtime, repl_handle, driver).await?;

    let elsewhere = tempfile::tempdir()?;
    let offline_registry = elsewhere.path().join("registry.toml");
    let offline = elsewhere.path().join("offline");
    let spec = bookrack_runtime::library_create::CreateSpec {
        name: "novels".to_string(),
        root: offline.clone(),
        kind: LibraryKind::Prod,
        index_profile: None,
    };
    bookrack_runtime::library_create::create_library(&spec, &offline_registry)?;

    assert_eq!(manifest_shape(&offline)?, manifest_shape(&online)?);
    assert_eq!(
        entry_shape(&offline_registry, "novels")?,
        entry_shape(&sandbox.registry_path(), "novels")?
    );
    assert_eq!(
        entry_keys(&offline_registry, "novels")?,
        entry_keys(&sandbox.registry_path(), "novels")?,
        "the two entries write the same keys"
    );
    let listing = |root: &Path| -> Result<Vec<String>> {
        let mut names = std::fs::read_dir(root)?
            .map(|entry| entry.map(|e| e.file_name().to_string_lossy().into_owned()))
            .collect::<std::io::Result<Vec<String>>>()?;
        // The daemon holds the root's lock while it serves it; the lock
        // file is the daemon's, not the creation's.
        names.retain(|name| name != ".bookrack.lock");
        names.sort();
        Ok(names)
    };
    assert_eq!(listing(&offline)?, listing(&online)?);
    Ok(())
}
