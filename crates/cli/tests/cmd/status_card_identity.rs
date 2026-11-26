// SPDX-License-Identifier: Apache-2.0

//! `bookrack status` reports the libraries a daemon serves and names no
//! one of them as its own; a library's counts are read by naming it.
//!
//! The card lists every served library with its own root and carries no
//! library's counts: a card about the daemon cannot say whose counts
//! they would be. `libraries info --name` answers for the library it
//! names. What makes the count half discriminate is the difference:
//! `alpha` holds one ready book and `beta` none, so a reply that answered
//! for the registry default whatever was named fails here.
//!
//! The embedder probe on the daemon's startup path is answered by
//! [`EmbedStub`], so no Ollama daemon is required.

#![cfg(unix)]

use std::time::Duration;

use bookrack_catalog::{Catalog, NewItemState};
use bookrack_test_support::{DaemonProcess, EmbedStub, Sandbox, bookrack_cmd};
use serde_json::Value;
use tokio::process::Command;

async fn json_of(sandbox: &Sandbox, args: &[&str]) -> Value {
    let output = Command::from(bookrack_cmd!(sandbox).build())
        .args(args)
        .output()
        .await
        .expect("run bookrack");
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(
        output.status.success(),
        "{args:?}: status={:?} stderr={}",
        output.status,
        String::from_utf8_lossy(&output.stderr),
    );
    serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("{args:?} is not JSON ({e}): {stdout}"))
}

#[tokio::test]
async fn the_card_lists_the_served_libraries_and_counts_come_from_the_one_named() {
    let sandbox = Sandbox::new();
    let alpha = sandbox.data_root("alpha-root");
    let beta = sandbox.data_root("beta-root");
    // Both roots carry a catalog, so the two libraries differ in their
    // counts alone rather than in whether a store is there at all.
    let catalog = Catalog::open_for_write_unbacked(&alpha.join("catalog.db"))
        .expect("open the alpha catalog");
    catalog
        .upsert_book_state(&NewItemState::new(1, 1, "ready"))
        .expect("record a ready book in alpha");
    drop(catalog);
    drop(
        Catalog::open_for_write_unbacked(&beta.join("catalog.db")).expect("open the beta catalog"),
    );
    // `alpha` is the registry default.
    sandbox.write_registry_entries(
        Some("alpha"),
        &[("alpha", alpha.as_path()), ("beta", beta.as_path())],
    );

    let lock_path = sandbox.tty_lock_path();
    let mut daemon_cmd = Command::from(
        bookrack_cmd!(&sandbox)
            .ollama_url(EmbedStub::shared().url())
            .build(),
    );
    daemon_cmd.arg("run");
    let daemon = DaemonProcess::spawn(daemon_cmd)
        .expect("spawn bookrack run")
        .wait_ready(&lock_path, Duration::from_secs(20))
        .await
        .expect("bookrack run did not become ready");

    let card = json_of(&sandbox, &["--json", "status"]).await;
    let library = card["library"]
        .as_object()
        .unwrap_or_else(|| panic!("the card has no library section: {card}"));
    for single in ["name", "data_dir", "chunks", "books_ready", "disk"] {
        assert!(
            !library.contains_key(single),
            "the card carries one library's `{single}`: {card}"
        );
    }
    let served = card["library"]["served"]
        .as_array()
        .unwrap_or_else(|| panic!("the card lists no served set: {card}"));
    let rows: Vec<(&str, &str)> = served
        .iter()
        .map(|row| {
            (
                row["name"].as_str().unwrap_or_default(),
                row["data_dir"].as_str().unwrap_or_default(),
            )
        })
        .collect();
    let (alpha_root, beta_root) = (alpha.display().to_string(), beta.display().to_string());
    assert_eq!(
        rows,
        [("alpha", alpha_root.as_str()), ("beta", beta_root.as_str())],
        "each served library with its own root: {card}"
    );

    for (name, ready) in [("alpha", 1), ("beta", 0)] {
        let info = json_of(&sandbox, &["--json", "libraries", "info", "--name", name]).await;
        assert_eq!(
            info["ready_book_count"], ready,
            "the counts are the named library's, not the registry default's: {info}"
        );
    }

    daemon
        .stop(Duration::from_secs(5))
        .await
        .expect("daemon stops on SIGTERM");
}
