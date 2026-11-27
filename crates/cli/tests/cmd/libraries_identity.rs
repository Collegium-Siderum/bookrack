// SPDX-License-Identifier: Apache-2.0

//! `libraries add` and `libraries register` judge a root by its
//! identity, not by the path it was typed as.
//!
//! * The same root under another spelling (a symlink) is the library
//!   already registered there, not a clash.
//! * A name the registry gives to another root is never rewritten in
//!   place: the same identity there is a uuid clash, offered as a move
//!   (`--repoint`) or a copy (`--new-uuid` under another name), and any
//!   other identity, or none to compare, is a name clash refused before
//!   a manifest is written or re-minted.
//! * `--repoint` moves an entry to a root carrying the uuid it caches,
//!   and refuses every other root, and a library a running daemon
//!   serves.
//! * `--mount` asks a running daemon to serve what was registered; the
//!   lines `add`, `register`, and `remove` print about a running daemon
//!   follow what the daemon says it serves.
//!
//! The commands each refusal names are run as printed. The daemon's
//! embed probe is answered by [`EmbedStub`], so no Ollama daemon is
//! required.

#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::time::Duration;

use bookrack_test_support::{DaemonProcess, EmbedStub, Sandbox, bookrack_cmd};

fn run(sandbox: &Sandbox, args: &[&str]) -> Output {
    bookrack_cmd!(sandbox)
        .ollama_url(EmbedStub::shared().url())
        .build()
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("run bookrack")
}

/// Run `bookrack` off the async test's own thread, so a daemon the test
/// started keeps being driven while the child runs.
async fn run_async(sandbox: &Sandbox, args: &[&str]) -> Output {
    tokio::process::Command::from(
        bookrack_cmd!(sandbox)
            .ollama_url(EmbedStub::shared().url())
            .build(),
    )
    .args(args)
    .stdin(Stdio::null())
    .output()
    .await
    .expect("run bookrack")
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn assert_exit(out: &Output, code: i32, what: &str) {
    assert_eq!(
        out.status.code(),
        Some(code),
        "{what}: stdout={} stderr={}",
        text(&out.stdout),
        text(&out.stderr)
    );
}

fn utf8(path: &Path) -> &str {
    path.to_str().expect("utf-8 path")
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

fn manifest_path(root: &Path) -> PathBuf {
    root.join(bookrack_config::MANIFEST_FILENAME)
}

/// A registry naming `alpha` at a root carrying its manifest, and a
/// second root, `elsewhere/alpha-copy`, carrying a byte-for-byte copy
/// of that manifest — the library copied, or moved, to a new path.
struct CopiedRoot {
    sandbox: Sandbox,
    alpha: PathBuf,
    copy: PathBuf,
}

impl CopiedRoot {
    fn new() -> CopiedRoot {
        let sandbox = Sandbox::new();
        let alpha = sandbox.data_root("alpha-root");
        sandbox.write_registry_entries(&[("alpha", alpha.as_path())]);
        let copy = sandbox.path().join("elsewhere").join("alpha-copy");
        std::fs::create_dir_all(&copy).expect("create the copy's root");
        std::fs::copy(manifest_path(&alpha), manifest_path(&copy)).expect("copy the manifest");
        CopiedRoot {
            sandbox,
            alpha,
            copy,
        }
    }

    fn registry(&self) -> PathBuf {
        self.sandbox.registry_path()
    }

    fn uuid(&self) -> String {
        bookrack_config::load_manifest(&self.alpha)
            .expect("read alpha's manifest")
            .expect("alpha carries a manifest")
            .uuid
    }

    fn entry(&self, name: &str) -> Option<bookrack_config::LibraryEntry> {
        bookrack_config::find_library(&self.registry(), name).expect("read the registry")
    }
}

#[test]
fn adding_a_copy_under_the_name_it_carries_is_refused_with_a_move_and_a_copy() {
    let world = CopiedRoot::new();
    let before = read(&world.registry());
    let copy = utf8(&world.copy);

    let out = run(&world.sandbox, &["libraries", "add", "alpha", copy]);

    assert_exit(&out, 2, "a uuid clash with no answer on stdin");
    let stderr = text(&out.stderr);
    let move_it = format!("bookrack libraries add alpha {copy} --repoint");
    let copy_it = format!("bookrack libraries add <another-name> {copy} --new-uuid");
    assert!(stderr.contains(&move_it), "no move command: {stderr}");
    assert!(stderr.contains(&copy_it), "no copy command: {stderr}");
    assert_eq!(
        read(&world.registry()),
        before,
        "a refused add rewrote the registry"
    );
}

#[test]
fn the_move_a_uuid_clash_names_runs_as_printed() {
    let world = CopiedRoot::new();
    let copy = utf8(&world.copy);
    let out = run(&world.sandbox, &["libraries", "add", "alpha", copy]);
    assert_exit(&out, 2, "a uuid clash with no answer on stdin");
    let move_it = format!("bookrack libraries add alpha {copy} --repoint");
    assert!(
        text(&out.stderr).contains(&move_it),
        "no move command: {}",
        text(&out.stderr)
    );

    let out = run(
        &world.sandbox,
        &["libraries", "add", "alpha", copy, "--repoint"],
    );

    assert_exit(&out, 0, "the move command");
    let entry = world.entry("alpha").expect("alpha stays registered");
    assert_eq!(entry.data_dir, world.copy);
    assert_eq!(entry.uuid.as_deref(), Some(world.uuid().as_str()));
}

#[test]
fn the_copy_a_uuid_clash_names_runs_as_printed() {
    let world = CopiedRoot::new();
    let copy = utf8(&world.copy);
    let out = run(&world.sandbox, &["libraries", "add", "alpha", copy]);
    assert_exit(&out, 2, "a uuid clash with no answer on stdin");
    let copy_it = format!("bookrack libraries add <another-name> {copy} --new-uuid");
    assert!(
        text(&out.stderr).contains(&copy_it),
        "no copy command: {}",
        text(&out.stderr)
    );

    let out = run(
        &world.sandbox,
        &["libraries", "add", "alpha-copy", copy, "--new-uuid"],
    );

    assert_exit(&out, 0, "the copy command");
    let original = world.uuid();
    let entry = world.entry("alpha-copy").expect("the copy is registered");
    assert_eq!(entry.data_dir, world.copy);
    let reminted = bookrack_config::load_manifest(&world.copy)
        .expect("read the copy's manifest")
        .expect("the copy carries a manifest")
        .uuid;
    assert_ne!(reminted, original, "the copy kept the original's identity");
    assert_eq!(entry.uuid.as_deref(), Some(reminted.as_str()));
    let alpha = world.entry("alpha").expect("alpha stays registered");
    assert_eq!(alpha.data_dir, world.alpha);
    assert_eq!(alpha.uuid.as_deref(), Some(original.as_str()));
}

#[test]
fn registering_a_copy_under_its_derived_name_names_the_register_forms() {
    let world = CopiedRoot::new();
    let before = read(&world.registry());
    let copy = utf8(&world.copy);

    let out = run(&world.sandbox, &["libraries", "register", copy]);

    assert_exit(&out, 2, "a uuid clash with no answer on stdin");
    let stderr = text(&out.stderr);
    let move_it = format!("bookrack libraries add alpha {copy} --repoint");
    let copy_it = format!("bookrack libraries register {copy} --new-uuid --name <alias>");
    assert!(stderr.contains(&move_it), "no move command: {stderr}");
    assert!(stderr.contains(&copy_it), "no copy command: {stderr}");
    assert_eq!(read(&world.registry()), before);

    let out = run(
        &world.sandbox,
        &[
            "libraries",
            "register",
            copy,
            "--new-uuid",
            "--name",
            "alpha-copy",
        ],
    );
    assert_exit(&out, 0, "the copy command");
    assert!(world.entry("alpha-copy").is_some());
}

#[test]
fn repoint_moves_the_entry_and_keeps_every_other_key() {
    let world = CopiedRoot::new();
    let registry = world.registry();
    let mut seeded = read(&registry);
    seeded.push_str("retention = \"keep\"\n");
    std::fs::write(&registry, seeded).expect("seed an unknown key");
    let before = world.entry("alpha").expect("alpha is registered");

    let out = run(
        &world.sandbox,
        &["libraries", "add", "alpha", utf8(&world.copy), "--repoint"],
    );

    assert_exit(&out, 0, "--repoint to a root carrying the same uuid");
    let after = world.entry("alpha").expect("alpha stays registered");
    assert_eq!(after.data_dir, world.copy);
    assert_eq!(after.uuid, before.uuid);
    assert_eq!(after.kind, before.kind);
    assert_eq!(after.created_at, before.created_at);
    assert!(
        read(&registry).contains("retention = \"keep\""),
        "the move dropped a key it does not know: {}",
        read(&registry)
    );
}

#[test]
fn repoint_refuses_a_root_carrying_another_identity() {
    let world = CopiedRoot::new();
    let fresh = bookrack_config::new_manifest("alpha", bookrack_config::LibraryKind::Prod, None);
    bookrack_config::write_manifest(&world.copy, &fresh).expect("give the copy its own uuid");
    let before = read(&world.registry());

    let out = run(
        &world.sandbox,
        &["libraries", "add", "alpha", utf8(&world.copy), "--repoint"],
    );

    assert_exit(&out, 2, "--repoint to another identity");
    let stderr = text(&out.stderr);
    assert!(
        stderr.contains("records another uuid"),
        "the refusal does not say which condition failed: {stderr}"
    );
    assert_eq!(read(&world.registry()), before);
}

/// Answering `move` to a uuid clash under another name moves the entry
/// that carries the uuid, as `add <that name> <path> --repoint` does,
/// `mount_at_start` flag included; no entry is added under the name
/// that was typed.
#[tokio::test]
async fn answering_move_to_a_clash_moves_the_entry_as_repoint_does() {
    use tokio::io::AsyncWriteExt;

    let world = CopiedRoot::new();
    let mut child = tokio::process::Command::from(bookrack_cmd!(&world.sandbox).build())
        .args([
            "libraries",
            "add",
            "other",
            utf8(&world.copy),
            "--no-mount-at-start",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn bookrack");
    child
        .stdin
        .take()
        .expect("piped stdin")
        .write_all(b"move\n")
        .await
        .expect("answer the prompt");
    let out = child.wait_with_output().await.expect("wait for bookrack");

    assert_exit(&out, 0, "a clash answered with move");
    let alpha = world.entry("alpha").expect("alpha stays registered");
    assert_eq!(alpha.data_dir, world.copy);
    assert!(
        !alpha.mount_at_start,
        "the move dropped the mount_at_start flag the add named"
    );
    assert!(
        world.entry("other").is_none(),
        "the typed name was registered too"
    );
}

/// A root the registry already records under another name is one
/// library, not a copy: the refusal names the entry it is registered
/// as, and offers no `--new-uuid`, which would take the identity that
/// entry caches away from it.
#[test]
fn a_root_registered_under_another_name_is_refused_as_already_registered() {
    let world = CopiedRoot::new();
    let before = read(&world.registry());
    let manifest_before = std::fs::read(manifest_path(&world.alpha)).expect("read the manifest");

    let out = run(
        &world.sandbox,
        &["libraries", "add", "other", utf8(&world.alpha)],
    );

    assert_exit(&out, 2, "a second name for a registered root");
    let stderr = text(&out.stderr);
    assert!(
        stderr.contains("is already registered as \"alpha\""),
        "{stderr}"
    );
    assert!(
        !stderr.contains("--new-uuid"),
        "the refusal offers to re-mint a registered library's identity: {stderr}"
    );
    assert_eq!(read(&world.registry()), before);
    assert_eq!(
        std::fs::read(manifest_path(&world.alpha)).expect("read the manifest"),
        manifest_before
    );
}

/// `--new-uuid` does not make a second name for a registered root
/// legal: re-minting the root's uuid would leave the entry that
/// already registers it caching an identity the root no longer
/// carries.
#[test]
fn new_uuid_on_a_root_registered_under_another_name_leaves_its_identity_alone() {
    let world = CopiedRoot::new();
    let before = read(&world.registry());
    let manifest_before = std::fs::read(manifest_path(&world.alpha)).expect("read the manifest");

    let out = run(
        &world.sandbox,
        &[
            "libraries",
            "register",
            utf8(&world.alpha),
            "--new-uuid",
            "--name",
            "other",
        ],
    );

    assert_exit(&out, 2, "a second name for a registered root, re-minted");
    let stderr = text(&out.stderr);
    assert!(
        stderr.contains("is already registered as \"alpha\""),
        "{stderr}"
    );
    assert_eq!(read(&world.registry()), before);
    assert_eq!(
        std::fs::read(manifest_path(&world.alpha)).expect("read the manifest"),
        manifest_before,
        "the refusal re-minted a registered library's identity"
    );
}

/// A scan that finds a root already registered under another name says
/// so, rather than calling it an identity clash.
#[test]
fn a_scan_names_a_root_registered_under_another_name_as_registered() {
    let sandbox = Sandbox::new();
    let root = sandbox.data_root("shelf");
    bookrack_config::write_manifest(
        &root,
        &bookrack_config::new_manifest("shelf", bookrack_config::LibraryKind::Prod, None),
    )
    .expect("write the manifest");
    sandbox.write_registry_entries(&[("alias", root.as_path())]);
    let before = read(&sandbox.registry_path());
    let parent = root.parent().expect("roots/").to_path_buf();

    let out = run(
        &sandbox,
        &["libraries", "scan", utf8(&parent), "--register"],
    );

    assert_exit(&out, 0, "scan --register");
    let stderr = text(&out.stderr);
    assert!(
        stderr.contains(&format!(
            "{} skipped: already registered as 'alias'",
            root.display()
        )),
        "{stderr}"
    );
    assert!(!stderr.contains("identity"), "{stderr}");
    assert_eq!(read(&sandbox.registry_path()), before);
}

#[test]
fn repoint_refuses_an_entry_with_no_cached_uuid_and_a_name_not_registered() {
    let world = CopiedRoot::new();
    world.sandbox.write_registry(&format!(
        "[libraries.alpha]\ndata_dir = \"{}\"\nkind = \"prod\"\n",
        world.alpha.display()
    ));
    let before = read(&world.registry());
    let copy = utf8(&world.copy);

    let out = run(
        &world.sandbox,
        &["libraries", "add", "alpha", copy, "--repoint"],
    );
    assert_exit(&out, 2, "--repoint with no cached uuid");
    assert!(
        text(&out.stderr).contains("caches no uuid"),
        "the refusal does not say which condition failed: {}",
        text(&out.stderr)
    );

    let out = run(
        &world.sandbox,
        &["libraries", "add", "ghost", copy, "--repoint"],
    );
    assert_exit(&out, 2, "--repoint of a name not registered");
    assert!(
        text(&out.stderr).contains("cannot repoint library \"ghost\""),
        "{}",
        text(&out.stderr)
    );
    assert_eq!(read(&world.registry()), before);
}

#[test]
fn a_taken_name_with_no_identity_to_compare_is_refused_before_a_manifest_is_written() {
    let sandbox = Sandbox::new();
    let first = sandbox.data_root("first-root");
    sandbox.write_registry(&format!(
        "[libraries.lib]\ndata_dir = \"{}\"\nkind = \"prod\"\n",
        first.display()
    ));
    let before = read(&sandbox.registry_path());
    let second = sandbox.data_root("second-root");

    let out = run(
        &sandbox,
        &["libraries", "add", "lib", utf8(&second), "--yes"],
    );

    assert_exit(&out, 2, "a name another root holds");
    assert!(
        text(&out.stderr).contains("the name \"lib\" already registers another library"),
        "{}",
        text(&out.stderr)
    );
    assert!(
        !manifest_path(&second).exists(),
        "a manifest was written to a root the add refused"
    );
    assert_eq!(read(&sandbox.registry_path()), before);
}

#[test]
fn new_uuid_on_a_taken_name_is_refused_before_the_manifest_is_reminted() {
    let world = CopiedRoot::new();
    let manifest_before = std::fs::read(manifest_path(&world.copy)).expect("read the manifest");
    let before = read(&world.registry());

    let out = run(
        &world.sandbox,
        &["libraries", "add", "alpha", utf8(&world.copy), "--new-uuid"],
    );

    assert_exit(&out, 2, "--new-uuid under a name another root holds");
    assert!(
        text(&out.stderr).contains("the name \"alpha\" already registers another library"),
        "{}",
        text(&out.stderr)
    );
    assert_eq!(
        std::fs::read(manifest_path(&world.copy)).expect("read the manifest"),
        manifest_before,
        "the manifest was re-minted before the name was judged"
    );
    assert_eq!(read(&world.registry()), before);
}

#[test]
fn the_same_root_through_a_symlink_is_the_library_already_registered() {
    let sandbox = Sandbox::new();
    let alpha = sandbox.data_root("alpha");
    sandbox.write_registry_entries(&[("alpha", alpha.as_path())]);
    let link = sandbox.path().join("alpha-link");
    std::os::unix::fs::symlink(&alpha, &link).expect("link the root");

    let out = run(&sandbox, &["libraries", "register", utf8(&link)]);

    assert_exit(&out, 0, "a second spelling of a registered root");
    let entry = bookrack_config::find_library(&sandbox.registry_path(), "alpha")
        .expect("read the registry")
        .expect("alpha stays registered");
    assert_eq!(
        entry.data_dir, alpha,
        "re-registering through another spelling rewrote the entry's path"
    );
}

#[test]
fn an_entry_an_earlier_build_named_outside_the_rule_is_updated_at_its_own_root() {
    let sandbox = Sandbox::new();
    let root = sandbox.data_root("shelf");
    sandbox.write_registry_entries(&[("my lib", root.as_path())]);
    let root = utf8(&root);

    let out = run(
        &sandbox,
        &["libraries", "add", "my lib", root, "--no-mount-at-start"],
    );

    assert_exit(&out, 0, "a re-add at the entry's own root");
    let entry = bookrack_config::find_library(&sandbox.registry_path(), "my lib")
        .expect("read the registry")
        .expect("the entry stays");
    assert!(!entry.mount_at_start);

    let elsewhere = sandbox.data_root("elsewhere");
    let out = run(
        &sandbox,
        &["libraries", "add", "my lib", utf8(&elsewhere), "--yes"],
    );
    assert_exit(&out, 2, "the same name at another root");
    assert!(
        text(&out.stderr).contains("cannot name a library \"my lib\""),
        "the rule still holds for a root the entry does not name: {}",
        text(&out.stderr)
    );
}

#[test]
fn with_no_daemon_the_registry_verbs_claim_nothing_about_one() {
    let sandbox = Sandbox::new();
    let alpha = sandbox.data_root("alpha");
    sandbox.write_registry_entries(&[("alpha", alpha.as_path())]);
    let beta = sandbox.data_root("beta");

    let out = run(
        &sandbox,
        &["libraries", "add", "beta", utf8(&beta), "--yes"],
    );
    assert_exit(&out, 0, "libraries add");
    assert!(
        !text(&out.stdout).contains("running daemon"),
        "no daemon is running, and add says what one does: {}",
        text(&out.stdout)
    );

    let out = run(&sandbox, &["libraries", "remove", "alpha"]);
    assert_exit(&out, 0, "libraries remove");
    assert!(
        !text(&out.stdout).contains("keeps serving"),
        "no daemon is running, and remove says one keeps serving the library: {}",
        text(&out.stdout)
    );
}

#[test]
fn mount_with_no_daemon_says_when_the_library_is_served() {
    let sandbox = Sandbox::new();
    sandbox.write_registry("");
    let on = sandbox.data_root("on");
    let off = sandbox.data_root("off");

    let out = run(
        &sandbox,
        &["libraries", "add", "on", utf8(&on), "--mount", "--yes"],
    );
    assert_exit(&out, 0, "add --mount with no daemon");
    assert!(
        text(&out.stdout)
            .contains("the daemon is not running; the library mounts at the next start"),
        "{}",
        text(&out.stdout)
    );

    let out = run(
        &sandbox,
        &[
            "libraries",
            "add",
            "off",
            utf8(&off),
            "--mount",
            "--no-mount-at-start",
            "--yes",
        ],
    );
    assert_exit(&out, 0, "add --mount --no-mount-at-start with no daemon");
    assert!(
        text(&out.stdout).contains("bookrack libraries mount off"),
        "an entry a start leaves out is mounted by hand: {}",
        text(&out.stdout)
    );
}

/// Start a daemon on `sandbox`'s registry, every entry mounted.
async fn start_daemon(sandbox: &Sandbox) -> DaemonProcess {
    let mut cmd = tokio::process::Command::from(
        bookrack_cmd!(sandbox)
            .ollama_url(EmbedStub::shared().url())
            .build(),
    );
    cmd.arg("run");
    DaemonProcess::spawn(cmd)
        .expect("spawn bookrack run")
        .wait_ready(&sandbox.tty_lock_path(), Duration::from_secs(20))
        .await
        .expect("bookrack run did not become ready")
}

/// The names `daemon.status` lists as served.
async fn served(sandbox: &Sandbox) -> Vec<String> {
    let out = run_async(sandbox, &["rpc", "call", "daemon.status"]).await;
    let status: serde_json::Value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("daemon.status is not JSON ({e}): {out:?}"));
    status["served"]
        .as_array()
        .map(|rows| {
            rows.iter()
                .filter_map(|row| row["name"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

#[tokio::test]
async fn mount_with_a_daemon_running_serves_what_add_registered() {
    let sandbox = Sandbox::new();
    sandbox.write_registry("");
    let daemon = start_daemon(&sandbox).await;
    let fresh = sandbox.data_root("fresh");
    let plain = sandbox.data_root("plain");

    let mounted = run_async(
        &sandbox,
        &[
            "libraries",
            "add",
            "fresh",
            utf8(&fresh),
            "--mount",
            "--yes",
        ],
    )
    .await;
    let unmounted = run_async(
        &sandbox,
        &["libraries", "add", "plain", utf8(&plain), "--yes"],
    )
    .await;
    let served_now = served(&sandbox).await;
    daemon
        .stop(Duration::from_secs(5))
        .await
        .expect("daemon stops on SIGTERM");

    assert_exit(&mounted, 0, "add --mount with a daemon running");
    assert!(
        text(&mounted.stdout).contains("the running daemon serves it now"),
        "{}",
        text(&mounted.stdout)
    );
    assert_exit(&unmounted, 0, "add with a daemon running");
    assert!(
        text(&unmounted.stdout).contains("bookrack libraries mount plain"),
        "a running daemon does not serve a library add did not mount: {}",
        text(&unmounted.stdout)
    );
    assert_eq!(served_now, ["fresh"]);
}

#[tokio::test]
async fn a_library_the_daemon_serves_is_not_repointed_and_outlives_its_entry() {
    let world = CopiedRoot::new();
    let daemon = start_daemon(&world.sandbox).await;
    let before = read(&world.registry());

    let repoint = run_async(
        &world.sandbox,
        &["libraries", "add", "alpha", utf8(&world.copy), "--repoint"],
    )
    .await;
    let after_repoint = read(&world.registry());
    let remove = run_async(&world.sandbox, &["libraries", "remove", "alpha"]).await;
    daemon
        .stop(Duration::from_secs(5))
        .await
        .expect("daemon stops on SIGTERM");

    assert_exit(&repoint, 2, "--repoint of a served library");
    assert!(
        text(&repoint.stderr).contains("bookrack libraries unmount alpha"),
        "the refusal names the unmount: {}",
        text(&repoint.stderr)
    );
    assert_eq!(
        after_repoint, before,
        "a refused repoint rewrote the registry"
    );
    assert_exit(&remove, 0, "libraries remove of a served library");
    assert!(
        text(&remove.stdout).contains("keeps serving it until 'bookrack libraries unmount alpha'"),
        "{}",
        text(&remove.stdout)
    );
}
