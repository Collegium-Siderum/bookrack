// SPDX-License-Identifier: Apache-2.0

//! A data root that holds a library and has lost its identity manifest
//! is told apart from a volume that is not connected, and `libraries
//! reissue` writes the manifest back from what the registry caches.
//!
//! * A root holding a catalog with no manifest is refused as a lost
//!   manifest, its hint naming `libraries reissue`; the reissued
//!   manifest carries the uuid the entry cached, and the library mounts.
//! * An entry that caches no uuid gets a new identity, dated by the
//!   first intake.
//! * A library whose vectors were built under a profile no source names
//!   any more is refused as a lost profile reference, not as a stamp
//!   mismatch; `reissue --index-profile` names it back. A reference
//!   the registry still caches, and a default library behind on a
//!   chunk stamp, are not mistaken for one.
//! * A read-only root with no manifest passes the identity check
//!   unverified, and `doctor` says so.
//!
//! The daemon's embed probe is answered by [`EmbedStub`], so no Ollama
//! daemon is required.

#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::time::{Duration, Instant};

use bookrack_config::{MANIFEST_FILENAME, load_manifest, write_manifest};
use bookrack_corpus::{CHUNK_VERSION_KEY, Corpus};
use bookrack_test_support::{DaemonProcess, EmbedStub, Sandbox, bookrack_cmd};

const LIBRARY: &str = "alpha";

/// A user profile on the stub's second model, at the stub's width.
const PROFILE: &str = "alt-flat";

const BOOK_TEXT: &str = "\
Chapter One

The synthetic surveyor counted the synthetic milestones along the
fictional road, and every milestone carried a fictional number.

Chapter Two

On the second day the surveyor measured the fictional river and wrote
the width of every ford into the ledger.
";

const PAPER_TEXT: &str = "\
A Synthetic Survey of Fictional Fords

Abstract. This paper reports how a synthetic surveyor measures the
width of fictional fords.

The first section describes the river in plain terms.

The second section closes with the ledger.
";

fn profile_toml() -> String {
    format!(
        "schema_version = 1\n\
         name = \"{PROFILE}\"\n\
         description = \"The stub's second model with an exhaustive scan.\"\n\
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
         kind = \"none\"\n",
        model = EmbedStub::ALTERNATE_MODEL,
        dim = EmbedStub::DIMENSION,
    )
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn utf8(path: &Path) -> &str {
    path.to_str().expect("utf-8 path")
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

/// One library, `alpha`, registered at a root carrying its manifest,
/// with the stub's second model available as a user profile.
struct World {
    sandbox: Sandbox,
    root: PathBuf,
}

impl World {
    fn new() -> World {
        let sandbox = Sandbox::new();
        let root = sandbox.data_root(LIBRARY);
        let registry = sandbox.write_registry_entries(&[(LIBRARY, root.as_path())]);
        let profiles = registry
            .parent()
            .expect("the registry has a parent")
            .join("index-profiles");
        std::fs::create_dir_all(&profiles).expect("create the user profile directory");
        World { sandbox, root }
    }

    fn profile_path(&self) -> PathBuf {
        self.sandbox
            .registry_path()
            .parent()
            .expect("the registry has a parent")
            .join("index-profiles")
            .join(format!("{PROFILE}.toml"))
    }

    fn define_profile(&self) {
        std::fs::write(self.profile_path(), profile_toml()).expect("write the user profile");
    }

    fn manifest_path(&self) -> PathBuf {
        self.root.join(MANIFEST_FILENAME)
    }

    fn remove_manifest(&self) {
        std::fs::remove_file(self.manifest_path()).expect("remove the manifest");
    }

    fn entry(&self) -> bookrack_config::LibraryEntry {
        bookrack_config::find_library(&self.sandbox.registry_path(), LIBRARY)
            .expect("read the registry")
            .expect("alpha is registered")
    }

    fn run(&self, args: &[&str]) -> Output {
        bookrack_cmd!(&self.sandbox)
            .ollama_url(EmbedStub::shared().url())
            .build()
            .args(args)
            .stdin(Stdio::null())
            .output()
            .expect("run bookrack")
    }

    /// Run `bookrack` off the test's own thread, so a daemon the test
    /// started keeps being driven while the child runs.
    async fn run_async(&self, args: &[&str]) -> Output {
        tokio::process::Command::from(
            bookrack_cmd!(&self.sandbox)
                .ollama_url(EmbedStub::shared().url())
                .build(),
        )
        .args(args)
        .stdin(Stdio::null())
        .output()
        .await
        .expect("run bookrack")
    }

    /// Start a daemon mounting every registry entry it can.
    async fn start_daemon(&self) -> DaemonProcess {
        let mut cmd = tokio::process::Command::from(
            bookrack_cmd!(&self.sandbox)
                .ollama_url(EmbedStub::shared().url())
                .build(),
        );
        cmd.arg("run");
        DaemonProcess::spawn(cmd)
            .expect("spawn bookrack run")
            .wait_ready(&self.sandbox.tty_lock_path(), Duration::from_secs(30))
            .await
            .expect("bookrack run did not become ready")
    }

    /// Submit `args` against alpha until the daemon accepts it and the
    /// job succeeds.
    async fn submit(&self, args: &[&str]) {
        let deadline = Instant::now() + Duration::from_secs(60);
        let mut full = vec!["--library", LIBRARY];
        full.extend_from_slice(args);
        loop {
            let out = self.run_async(&full).await;
            if out.status.code() == Some(0) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "the fixture submission {args:?} never succeeded: {}",
                text(&out.stderr)
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    async fn ingest_book(&self) {
        let book = self.sandbox.path().join("synthetic-survey.txt");
        std::fs::write(&book, BOOK_TEXT).expect("write the synthetic book");
        self.submit(&["ingest", utf8(&book)]).await;
    }

    async fn glean_paper(&self) {
        let paper = self.sandbox.path().join("synthetic-paper.txt");
        std::fs::write(&paper, PAPER_TEXT).expect("write the synthetic paper");
        self.submit(&["glean", utf8(&paper)]).await;
    }

    /// Alpha holding vectors built under [`PROFILE`] on the side `fill`
    /// writes, with the daemon stopped and every source of the profile
    /// reference cleared: the reference is lost, the vectors are not.
    async fn built_under_a_forgotten_profile(&self, fill: Side) {
        self.define_profile();
        let out = self.run(&[
            "libraries",
            "config",
            LIBRARY,
            &format!("index_profile={PROFILE}"),
        ]);
        assert_exit(&out, 0, "point alpha at the profile");
        let daemon = self.start_daemon().await;
        match fill {
            Side::Books => self.ingest_book().await,
            Side::Papers => self.glean_paper().await,
        }
        daemon
            .stop(Duration::from_secs(10))
            .await
            .expect("daemon stops on SIGTERM");
        let out = self.run(&["libraries", "config", LIBRARY, "--unset", "index_profile"]);
        assert_exit(&out, 0, "clear the profile reference");
        assert_eq!(
            self.entry().index_profile,
            None,
            "the registry still caches it"
        );
        let manifest = load_manifest(&self.root)
            .expect("read the manifest")
            .expect("alpha carries a manifest");
        assert_eq!(manifest.index_profile, None, "the manifest still names it");
    }

    /// The reason a call naming alpha is refused with, as the daemon
    /// words it.
    async fn refusal(&self) -> String {
        let out = self
            .run_async(&["libraries", "info", "--name", LIBRARY])
            .await;
        assert_exit(&out, 2, "a call naming an unmounted library");
        text(&out.stderr)
    }

    async fn served(&self) -> Vec<String> {
        let out = self.run_async(&["rpc", "call", "daemon.status"]).await;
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
}

#[derive(Debug, Clone, Copy)]
enum Side {
    Books,
    Papers,
}

/// A root that holds a catalog and no manifest is the library with its
/// manifest gone: the daemon names `libraries reissue`, the reissued
/// manifest carries the identity the registry cached, and the library
/// then mounts.
#[tokio::test]
async fn a_lost_manifest_is_reissued_from_the_registry_and_the_library_mounts() {
    let world = World::new();
    let cached = world.entry();
    bookrack_catalog::Catalog::open_for_write_unbacked(&world.root.join("catalog.db"))
        .expect("create alpha's catalog");
    world.remove_manifest();
    let daemon = world.start_daemon().await;

    let refused = world.refusal().await;
    let reissue = world.run_async(&["libraries", "reissue", LIBRARY]).await;
    let manifest = load_manifest(&world.root).expect("read the manifest");
    let mount = world.run_async(&["libraries", "mount", LIBRARY]).await;
    let served = world.served().await;
    daemon
        .stop(Duration::from_secs(10))
        .await
        .expect("daemon stops on SIGTERM");

    assert!(
        refused.contains("its identity manifest is missing"),
        "a root holding a catalog is not an unconnected volume: {refused}"
    );
    assert!(
        refused.contains("bookrack libraries reissue alpha"),
        "the refusal names the reissue: {refused}"
    );
    assert!(
        !refused.contains("--repoint"),
        "a lost manifest is not a move: {refused}"
    );
    assert_exit(&reissue, 0, "libraries reissue");
    let manifest = manifest.expect("the reissue wrote a manifest");
    assert_eq!(Some(manifest.uuid.as_str()), cached.uuid.as_deref());
    assert_eq!(manifest.created_at, cached.created_at);
    assert_eq!(manifest.name, LIBRARY);
    let stdout = text(&reissue.stdout);
    assert!(
        stdout.contains(utf8(&world.manifest_path())),
        "the reissue names the file it wrote: {stdout}"
    );
    assert!(
        stdout.contains("bookrack libraries mount alpha"),
        "a running daemon serves it after the mount: {stdout}"
    );
    assert_exit(&mount, 0, "libraries mount after the reissue");
    assert_eq!(served, [LIBRARY]);
}

/// An entry that caches no uuid gets a new identity, dated by the first
/// intake, and the registry caches what the manifest now records.
#[tokio::test]
async fn an_entry_with_no_cached_identity_is_reissued_a_new_one_dated_by_its_first_intake() {
    let world = World::new();
    let daemon = world.start_daemon().await;
    world.ingest_book().await;
    daemon
        .stop(Duration::from_secs(10))
        .await
        .expect("daemon stops on SIGTERM");
    let first_intake = bookrack_catalog::Catalog::open_read_only(&world.root.join("catalog.db"))
        .expect("open alpha's catalog")
        .intakes_head(1)
        .expect("read the first intake")
        .pop()
        .expect("alpha holds an intake")
        .intake_at;
    let old = world.entry().uuid.expect("the fixture caches a uuid");
    let registry = std::fs::read_to_string(world.sandbox.registry_path()).expect("read registry");
    let stripped: String = registry
        .lines()
        .filter(|line| !line.starts_with("uuid") && !line.starts_with("created_at"))
        .map(|line| format!("{line}\n"))
        .collect();
    std::fs::write(world.sandbox.registry_path(), stripped).expect("strip the cached identity");
    world.remove_manifest();

    let asked = world.run(&["libraries", "reissue", LIBRARY]);
    let asked_wrote = world.manifest_path().exists();
    let out = world.run(&["libraries", "reissue", LIBRARY, "--yes"]);

    assert_exit(&asked, 2, "minting a new identity with no answer on stdin");
    assert!(
        text(&asked.stderr).contains("--yes"),
        "the refusal names --yes: {}",
        text(&asked.stderr)
    );
    assert!(!asked_wrote, "an unanswered question wrote a manifest");
    assert_exit(&out, 0, "libraries reissue --yes with no cached uuid");
    let manifest = load_manifest(&world.root)
        .expect("read the manifest")
        .expect("the reissue wrote a manifest");
    assert_ne!(manifest.uuid, old, "nothing cached the old uuid to restore");
    assert_eq!(manifest.created_at.as_deref(), Some(first_intake.as_str()));
    assert_eq!(
        manifest.index_profile, None,
        "a default library names no profile"
    );
    let entry = world.entry();
    assert_eq!(entry.uuid.as_deref(), Some(manifest.uuid.as_str()));
    assert_eq!(entry.created_at, manifest.created_at);
    assert!(
        text(&out.stdout).contains("new identity"),
        "the reissue says the identity is new: {}",
        text(&out.stdout)
    );
}

/// A root that carries its manifest has nothing to reissue, and a
/// library the daemon serves is refused before its root is touched.
#[tokio::test]
async fn a_root_carrying_its_manifest_or_a_served_library_is_refused() {
    let world = World::new();
    let before = std::fs::read(world.manifest_path()).expect("read the manifest");

    let offline = world.run(&["libraries", "reissue", LIBRARY]);
    let daemon = world.start_daemon().await;
    let served = world.run_async(&["libraries", "reissue", LIBRARY]).await;
    daemon
        .stop(Duration::from_secs(10))
        .await
        .expect("daemon stops on SIGTERM");

    assert_exit(&offline, 2, "reissue over a manifest");
    assert!(
        text(&offline.stderr).contains("carries an identity manifest"),
        "{}",
        text(&offline.stderr)
    );
    assert_exit(&served, 2, "reissue of a served library");
    assert!(
        text(&served.stderr).contains("bookrack libraries unmount alpha"),
        "{}",
        text(&served.stderr)
    );
    assert_eq!(
        std::fs::read(world.manifest_path()).expect("read the manifest"),
        before,
        "a refused reissue rewrote the manifest"
    );
}

/// Book vectors built under a profile nothing names any more: the
/// daemon refuses the library as a lost reference, naming the one
/// profile that matches the stored vectors, and `reissue
/// --index-profile` brings it back.
#[tokio::test]
async fn a_lost_profile_reference_on_the_book_side_is_named_back() {
    lost_profile_reference_is_named_back(Side::Books).await;
}

/// The same on the paper side, in a library with no book vectors.
#[tokio::test]
async fn a_lost_profile_reference_on_the_paper_side_is_named_back() {
    lost_profile_reference_is_named_back(Side::Papers).await;
}

async fn lost_profile_reference_is_named_back(side: Side) {
    let world = World::new();
    world.built_under_a_forgotten_profile(side).await;
    let daemon = world.start_daemon().await;

    let refused = world.refusal().await;
    let reissue = world
        .run_async(&["libraries", "reissue", LIBRARY, "--index-profile", PROFILE])
        .await;
    let mount = world.run_async(&["libraries", "mount", LIBRARY]).await;
    let served = world.served().await;
    daemon
        .stop(Duration::from_secs(10))
        .await
        .expect("daemon stops on SIGTERM");

    assert!(
        refused.contains("index profile"),
        "{side:?}: the refusal names the lost reference: {refused}"
    );
    assert!(
        refused.contains(&format!(
            "bookrack libraries reissue alpha --index-profile {PROFILE}"
        )),
        "{side:?}: the hint names the matching profile: {refused}"
    );
    assert!(
        !refused.contains("vectors reset") && !refused.contains("stamps reconcile"),
        "{side:?}: a lost reference is not rebuilt away: {refused}"
    );
    assert_exit(&reissue, 0, "reissue --index-profile");
    let manifest = load_manifest(&world.root)
        .expect("read the manifest")
        .expect("alpha carries a manifest");
    assert_eq!(manifest.index_profile.as_deref(), Some(PROFILE));
    assert_eq!(world.entry().index_profile.as_deref(), Some(PROFILE));
    assert_exit(&mount, 0, "mount after the reference is named back");
    assert_eq!(served, [LIBRARY]);
}

/// With the manifest gone too, the reissue matches the stored vectors
/// to the one profile that defines their model and width; with no
/// profile defining them it names the flag instead of guessing.
#[tokio::test]
async fn a_reissue_infers_the_profile_the_vectors_match_and_refuses_to_guess() {
    let world = World::new();
    world.built_under_a_forgotten_profile(Side::Books).await;
    world.remove_manifest();
    std::fs::remove_file(world.profile_path()).expect("forget the profile definition");

    let unmatched = world.run(&["libraries", "reissue", LIBRARY]);
    let after_unmatched = world.manifest_path().exists();
    world.define_profile();
    let matched = world.run(&["libraries", "reissue", LIBRARY]);

    assert_exit(
        &unmatched,
        2,
        "reissue with no profile matching the vectors",
    );
    assert!(
        text(&unmatched.stderr).contains("--index-profile <name>"),
        "{}",
        text(&unmatched.stderr)
    );
    assert!(!after_unmatched, "a refused reissue wrote a manifest");
    assert_exit(&matched, 0, "reissue with one profile matching the vectors");
    let manifest = load_manifest(&world.root)
        .expect("read the manifest")
        .expect("the reissue wrote a manifest");
    assert_eq!(manifest.index_profile.as_deref(), Some(PROFILE));
}

/// A reference the registry still caches resolves as it always did:
/// losing it from the manifest alone is no lost reference.
#[tokio::test]
async fn a_reference_the_registry_still_caches_mounts_as_before() {
    let world = World::new();
    world.define_profile();
    let out = world.run(&[
        "libraries",
        "config",
        LIBRARY,
        &format!("index_profile={PROFILE}"),
    ]);
    assert_exit(&out, 0, "point alpha at the profile");
    let daemon = world.start_daemon().await;
    world.ingest_book().await;
    daemon
        .stop(Duration::from_secs(10))
        .await
        .expect("daemon stops on SIGTERM");
    let mut manifest = load_manifest(&world.root)
        .expect("read the manifest")
        .expect("alpha carries a manifest");
    manifest.index_profile = None;
    write_manifest(&world.root, &manifest).expect("drop the manifest's reference");

    let daemon = world.start_daemon().await;
    let served = world.served().await;
    daemon
        .stop(Duration::from_secs(10))
        .await
        .expect("daemon stops on SIGTERM");

    assert_eq!(served, [LIBRARY]);
}

/// A default library whose chunk stamp is behind this build is a stamp
/// mismatch, as before: its vectors were built under the default model,
/// and the repair re-chunks them.
#[tokio::test]
async fn a_default_library_behind_on_a_chunk_stamp_is_still_a_stamp_mismatch() {
    let world = World::new();
    let daemon = world.start_daemon().await;
    world.ingest_book().await;
    daemon
        .stop(Duration::from_secs(10))
        .await
        .expect("daemon stops on SIGTERM");
    Corpus::open_for_write(&world.root.join("corpus.db"))
        .expect("open the books corpus")
        .meta_set(CHUNK_VERSION_KEY, "0")
        .expect("put the chunk stamp behind");

    let daemon = world.start_daemon().await;
    let refused = world.refusal().await;
    daemon
        .stop(Duration::from_secs(10))
        .await
        .expect("daemon stops on SIGTERM");

    assert!(
        refused.contains("vectors reset"),
        "a stale chunk stamp keeps the stamp repair: {refused}"
    );
    assert!(
        !refused.contains("stamps reconcile"),
        "the repair is not a command that refuses the same stamp: {refused}"
    );
    assert!(
        !refused.contains("libraries reissue"),
        "a default library has no reference to lose: {refused}"
    );
}

/// A root the process cannot write to, holding a catalog and no
/// manifest, is not refused for its identity; `doctor` reports the
/// identity as unverified.
#[test]
fn a_read_only_root_without_its_manifest_is_reported_unverified() {
    let world = World::new();
    bookrack_catalog::Catalog::open_for_write_unbacked(&world.root.join("catalog.db"))
        .expect("create alpha's catalog");
    world.remove_manifest();
    std::fs::set_permissions(&world.root, std::fs::Permissions::from_mode(0o555))
        .expect("make alpha's root read-only");

    let out = world.run(&["--library", LIBRARY, "doctor", "--json"]);
    let edit = world.run(&["libraries", "config", LIBRARY, "search.top_k=8"]);

    std::fs::set_permissions(&world.root, std::fs::Permissions::from_mode(0o755))
        .expect("make alpha's root writable again");
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "doctor --json did not print a report ({e}): {}",
            text(&out.stderr)
        )
    });
    let rows = report["rows"].as_array().cloned().unwrap_or_default();
    let identity = rows
        .iter()
        .find(|row| row["label"] == "identity")
        .unwrap_or_else(|| panic!("no identity row: {report}"));
    assert_eq!(identity["value"], "unverified", "{identity}");
    assert_eq!(identity["status"], "warn", "{identity}");
    assert!(
        !text(&edit.stderr).contains("identity manifest"),
        "a read-only root is not refused for its identity: {}",
        text(&edit.stderr)
    );
}
