// SPDX-License-Identifier: Apache-2.0

//! End-to-end coverage for the `retrieval show` weak-recall advisory:
//! the threshold it judges against comes from the target library's own
//! `config.toml`, and from nowhere else.
//!
//! The whole chain is offline — `retrieval` needs no daemon, no
//! embedder, and no vector store — so the test seeds one sidecar row
//! into a real `catalog.db` and drives the installed binary against it.

#![cfg(unix)]

use std::process::Stdio;

use bookrack_catalog::{Catalog, NewMcpToolCall, NewRetrievalCall};
use bookrack_test_support::{Sandbox, bookrack_cmd};
use eyre::Result;

/// The library every test here reads, registered at the sandbox's data
/// root.
const LIBRARY: &str = "main";

/// Run `retrieval show <call_id>` against [`LIBRARY`], returning stdout.
///
/// The threshold variable needs no explicit removal: the builder sweeps
/// every `BOOKRACK_*` name it did not set, so a knob invented after
/// this test was written is cut off without anyone remembering to
/// name it.
fn show(sandbox: &Sandbox, call_id: i64) -> Result<String> {
    let out = bookrack_cmd!(sandbox)
        .library(LIBRARY)
        .build()
        .args(["retrieval", "show", &call_id.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()?;
    assert_eq!(
        out.status.code(),
        Some(0),
        "retrieval show should succeed offline; stderr={:?}",
        String::from_utf8_lossy(&out.stderr),
    );
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

#[test]
fn retrieval_show_reads_the_weak_threshold_from_the_target_library() -> Result<()> {
    let sandbox = Sandbox::new();
    let root = sandbox.name_data_dir(LIBRARY);
    let config = root.join("config.toml");

    // One recorded call, one hit at 0.62 -- between the two thresholds
    // the test drives, so the verdict can only come from the file.
    let call_id = {
        let catalog = Catalog::open_for_write_unbacked(&root.join("catalog.db"))?;
        catalog.record_tool_call_with_retrieval(
            &NewMcpToolCall::new("mcp", "library.search", "ok"),
            Some(&NewRetrievalCall {
                fingerprint: "deadbeefcafef00d".to_string(),
                top_k: 10,
                query_text: Some("what is a monad".to_string()),
                hits: vec![("p-alpha".to_string(), 0.62)],
            }),
        )?
    };

    // A threshold above the hit: the recall set is not weak.
    std::fs::write(&config, "[search]\nweak_threshold = 0.9\n")?;
    let lenient = show(&sandbox, call_id)?;
    assert!(
        lenient.contains("0.6200"),
        "the hit should render: {lenient}"
    );
    assert!(
        !lenient.contains("weak recall:"),
        "0.62 is below a 0.9 threshold: {lenient}"
    );

    // The same call, the same hit, a stricter threshold in the same
    // file: now the whole set is weak, and the line names 0.5000.
    std::fs::write(&config, "[search]\nweak_threshold = 0.5\n")?;
    let strict = show(&sandbox, call_id)?;
    assert!(
        strict.contains("weak recall:") && strict.contains("0.5000"),
        "0.62 is at or above a 0.5 threshold: {strict}"
    );

    Ok(())
}

/// The threshold is the library's own: a variable an earlier release
/// read cannot move it, and the report says the variable is retired.
#[test]
fn the_environment_cannot_move_a_library_threshold() -> Result<()> {
    let sandbox = Sandbox::new();
    let root = sandbox.name_data_dir(LIBRARY);
    let call_id = {
        let catalog = Catalog::open_for_write_unbacked(&root.join("catalog.db"))?;
        catalog.record_tool_call_with_retrieval(
            &NewMcpToolCall::new("mcp", "library.search", "ok"),
            Some(&NewRetrievalCall {
                fingerprint: "deadbeefcafef00d".to_string(),
                top_k: 10,
                query_text: Some("what is a monad".to_string()),
                hits: vec![("p-alpha".to_string(), 0.62)],
            }),
        )?
    };
    std::fs::write(root.join("config.toml"), "[search]\nweak_threshold = 0.5\n")?;

    let shown = bookrack_cmd!(&sandbox)
        .library(LIBRARY)
        .extra_env("BOOKRACK_SEARCH_WEAK_THRESHOLD", "0.9")
        .build()
        .args(["retrieval", "show", &call_id.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()?;
    let text = String::from_utf8_lossy(&shown.stdout);
    assert!(
        text.contains("weak recall:") && text.contains("0.5000"),
        "the variable moved a threshold the library's file sets: {text}"
    );

    let effective = bookrack_cmd!(&sandbox)
        .library(LIBRARY)
        .extra_env("BOOKRACK_SEARCH_WEAK_THRESHOLD", "0.9")
        .build()
        .args(["--json", "config", "effective"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()?;
    let report: serde_json::Value = serde_json::from_slice(&effective.stdout)?;
    let retired: Vec<&str> = report["retired_variables"]
        .as_array()
        .expect("retired_variables is an array")
        .iter()
        .filter_map(|var| var["key"].as_str())
        .collect();
    assert_eq!(retired, ["BOOKRACK_SEARCH_WEAK_THRESHOLD"], "{report}");
    Ok(())
}
