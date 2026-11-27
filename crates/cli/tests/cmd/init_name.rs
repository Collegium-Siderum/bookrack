// SPDX-License-Identifier: Apache-2.0

//! The name `bookrack init` registers a library under, and the roots
//! and names it refuses before it writes anything.
//!
//! Every run passes `--non-interactive --no-smoke` and answers the
//! embed-backend probe with [`EmbedStub`], so a run the wizard does not
//! refuse goes all the way to its writes. A refusal is judged right
//! after the data root and the name are known, ahead of the PDFium
//! step: the root is left without a manifest or a skeleton, and the
//! registry byte for byte as it was.

#![cfg(unix)]

use std::path::{Path, PathBuf};

use bookrack_config::{LibraryKind, MANIFEST_FILENAME, new_manifest, write_manifest};
use bookrack_test_support::{EmbedStub, Sandbox, bookrack_cmd};
use tokio::process::Command;

/// What one `bookrack init` run left behind.
struct Run {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

async fn run_init(sandbox: &Sandbox, args: &[&str]) -> Run {
    let output = Command::from(
        bookrack_cmd!(sandbox)
            .ollama_url(EmbedStub::shared().url())
            .build(),
    )
    .arg("init")
    .args(["--non-interactive", "--no-smoke"])
    .args(args)
    .output()
    .await
    .expect("run bookrack init");
    Run {
        code: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

fn path_arg(path: &Path) -> &str {
    path.to_str().expect("utf-8 sandbox path")
}

/// The registry as text, or the empty string when no file is there.
fn registry_text(sandbox: &Sandbox) -> String {
    std::fs::read_to_string(sandbox.registry_path()).unwrap_or_default()
}

/// A refusal the operator can act on: exit 2, the summary as the first
/// line, a hint, and nothing written. `before` is the registry text the
/// run started from.
fn assert_refused_before_writing(run: &Run, sandbox: &Sandbox, root: &Path, before: &str) {
    assert_eq!(
        run.code,
        Some(2),
        "a refused root or name is operator input\nstdout: {}\nstderr: {}",
        run.stdout,
        run.stderr
    );
    assert!(
        run.stderr
            .lines()
            .any(|l| l.trim_start().starts_with("hint:")),
        "the reporter draws the hint: {}",
        run.stderr
    );
    assert!(
        !run.stdout.contains("[2/5]"),
        "the refusal comes before the PDFium step: {}",
        run.stdout
    );
    for sub in ["sources", "books", "logs", "audit-rules"] {
        assert!(
            !root.join(sub).exists(),
            "the refused run created {sub} under {}",
            root.display()
        );
    }
    assert_eq!(
        registry_text(sandbox),
        before,
        "the refused run rewrote the registry"
    );
}

#[tokio::test]
async fn init_registers_the_library_under_the_name_it_is_given() {
    let sandbox = Sandbox::new();
    let root = sandbox.data_root("shelf");

    let run = run_init(
        &sandbox,
        &["--data-dir", path_arg(&root), "--name", "novels"],
    )
    .await;

    assert_eq!(
        run.code,
        Some(0),
        "stdout: {}\nstderr: {}",
        run.stdout,
        run.stderr
    );
    let entry = bookrack_config::find_library(&sandbox.registry_path(), "novels")
        .expect("read the registry")
        .unwrap_or_else(|| panic!("no entry named novels: {}", registry_text(&sandbox)));
    assert_eq!(entry.data_dir, root);
    let manifest = bookrack_config::load_manifest(&root)
        .expect("read the manifest")
        .expect("init writes a manifest");
    assert_eq!(manifest.name, "novels");
    assert_eq!(entry.uuid.as_deref(), Some(manifest.uuid.as_str()));
    let registry = sandbox.registry_path();
    let registered = format!("Registered \"novels\" in {}", registry.display());
    assert!(
        run.stdout.contains(&registered),
        "the closing screen says where the entry went: {}",
        run.stdout
    );
    assert!(
        run.stdout
            .contains("bookrack ingest --library novels /path/to/book.epub"),
        "the first steps name the library: {}",
        run.stdout
    );
    assert!(
        run.stdout
            .contains("The daemon is not running; it serves the library once started."),
        "no daemon is running, so the screen says when it is served: {}",
        run.stdout
    );
    assert!(
        run.stdout.contains("bookrack run"),
        "no daemon is running, so the first step starts one: {}",
        run.stdout
    );
}

#[tokio::test]
async fn init_names_the_library_after_its_data_root_without_a_name() {
    let sandbox = Sandbox::new();
    let root = sandbox.data_root("shelf");

    let run = run_init(&sandbox, &["--data-dir", path_arg(&root)]).await;

    assert_eq!(
        run.code,
        Some(0),
        "stdout: {}\nstderr: {}",
        run.stdout,
        run.stderr
    );
    let entry = bookrack_config::find_library(&sandbox.registry_path(), "shelf")
        .expect("read the registry")
        .unwrap_or_else(|| panic!("no entry named shelf: {}", registry_text(&sandbox)));
    assert_eq!(entry.data_dir, root);
    assert!(
        bookrack_config::find_library(&sandbox.registry_path(), "default")
            .expect("read the registry")
            .is_none(),
        "{}",
        registry_text(&sandbox)
    );
}

/// The root is named `default`, so the name taken from it is the one
/// the registry already gives to another root.
#[tokio::test]
async fn a_name_another_root_holds_is_refused_before_anything_is_written() {
    let sandbox = Sandbox::new();
    let other = sandbox.data_root("other");
    sandbox.write_registry_entries(&[("default", other.as_path())]);
    let before = registry_text(&sandbox);
    let root = sandbox.data_root("default");

    let run = run_init(&sandbox, &["--data-dir", path_arg(&root)]).await;

    assert_refused_before_writing(&run, &sandbox, &root, &before);
    assert!(
        run.stderr
            .starts_with("bookrack: the name \"default\" already registers another library"),
        "{}",
        run.stderr
    );
    assert!(run.stderr.contains("--name"), "{}", run.stderr);
    assert!(!root.join(MANIFEST_FILENAME).exists());
}

#[tokio::test]
async fn a_root_another_entry_registers_is_refused_before_anything_is_written() {
    let sandbox = Sandbox::new();
    let root = sandbox.data_root("shelf");
    sandbox.write_registry(&format!(
        "[libraries.alpha]\ndata_dir = '{}'\n",
        root.display()
    ));
    let before = registry_text(&sandbox);

    let run = run_init(&sandbox, &["--data-dir", path_arg(&root)]).await;

    assert_refused_before_writing(&run, &sandbox, &root, &before);
    assert!(
        run.stderr.starts_with(&format!(
            "bookrack: {} is already registered as \"alpha\"",
            root.display()
        )),
        "{}",
        run.stderr
    );
    assert!(
        run.stderr.contains("bookrack libraries remove alpha"),
        "{}",
        run.stderr
    );
    assert!(!root.join(MANIFEST_FILENAME).exists());
}

#[tokio::test]
async fn a_root_carrying_a_manifest_is_refused_and_pointed_at_register() {
    let sandbox = Sandbox::new();
    let root = sandbox.data_root("shelf");
    let manifest = new_manifest("shelf", LibraryKind::Prod, None);
    write_manifest(&root, &manifest).expect("write manifest");
    let before = registry_text(&sandbox);

    let run = run_init(&sandbox, &["--data-dir", path_arg(&root)]).await;

    assert_refused_before_writing(&run, &sandbox, &root, &before);
    assert!(
        run.stderr.starts_with(&format!(
            "bookrack: {} is already a bookrack data root",
            root.display()
        )),
        "{}",
        run.stderr
    );
    assert!(
        run.stderr
            .contains(&format!("bookrack libraries register {}", root.display())),
        "{}",
        run.stderr
    );
    let kept = bookrack_config::load_manifest(&root)
        .expect("read the manifest")
        .expect("the manifest stays");
    assert_eq!(kept.uuid, manifest.uuid);
}

/// Library data without a manifest is refused like a manifest is, on
/// either side's catalog, and `--force` no longer lets it through.
#[tokio::test]
async fn a_root_holding_a_catalog_is_refused_with_or_without_force() {
    for (catalog, extra) in [
        ("papers_catalog.db", &[][..]),
        ("catalog.db", &["--force"][..]),
    ] {
        let sandbox = Sandbox::new();
        let root = sandbox.data_root("shelf");
        std::fs::write(root.join(catalog), b"").expect("seed the catalog");
        let before = registry_text(&sandbox);
        let mut args = vec!["--data-dir", path_arg(&root)];
        args.extend_from_slice(extra);

        let run = run_init(&sandbox, &args).await;

        assert_refused_before_writing(&run, &sandbox, &root, &before);
        assert!(
            run.stderr.contains(&format!("{catalog} is present")),
            "{catalog}: {}",
            run.stderr
        );
        assert!(
            run.stderr.contains("bookrack libraries register"),
            "{catalog}: {}",
            run.stderr
        );
        assert!(!root.join(MANIFEST_FILENAME).exists(), "{catalog}");
    }
}

/// `--force` is accepted for a minor release, says it does nothing, and
/// changes nothing about the run.
#[tokio::test]
async fn force_is_deprecated_and_changes_nothing() {
    let sandbox = Sandbox::new();
    let root = sandbox.data_root("shelf");

    let run = run_init(&sandbox, &["--data-dir", path_arg(&root), "--force"]).await;

    assert_eq!(
        run.code,
        Some(0),
        "stdout: {}\nstderr: {}",
        run.stdout,
        run.stderr
    );
    assert!(
        run.stderr
            .contains("warning: `bookrack init --force` is deprecated and has no effect"),
        "{}",
        run.stderr
    );
    assert!(
        bookrack_config::find_library(&sandbox.registry_path(), "shelf")
            .expect("read the registry")
            .is_some()
    );
}

/// A directory name that cannot name a library is refused when it is
/// the one the name would be taken from, with `--name` as the way out.
#[tokio::test]
async fn a_data_root_whose_name_cannot_name_a_library_is_refused() {
    let sandbox = Sandbox::new();
    let root: PathBuf = sandbox.data_root(".shelf");
    let before = registry_text(&sandbox);

    let run = run_init(&sandbox, &["--data-dir", path_arg(&root)]).await;

    assert_refused_before_writing(&run, &sandbox, &root, &before);
    assert!(
        run.stderr
            .starts_with("bookrack: cannot name a library \".shelf\": it starts with '.'"),
        "{}",
        run.stderr
    );
    assert!(run.stderr.contains("--name <name>"), "{}", run.stderr);
    assert!(!root.join(MANIFEST_FILENAME).exists());
}
