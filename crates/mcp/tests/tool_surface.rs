// SPDX-License-Identifier: Apache-2.0

//! Pins the published MCP tool surface.
//!
//! `bookrack_mcp::list_tools()` is what the daemon hands to the
//! control plane for `daemon.mcp_tools`, and what an agent client sees
//! over `tools/list`. Tool names are a compatibility surface: renaming
//! or removing one breaks every client keyed on the old name, and
//! adding one widens what an agent may do without an operator in the
//! loop. This file holds the list as two hand-written literals — the
//! read bucket and the write bucket — and requires that their union be
//! exactly the live set. A new tool therefore fails this test until it
//! is filed into one of the two buckets, which is the moment the
//! version discipline (a tool-surface change is a minor bump) applies.
//!
//! The buckets are the ones `docs/control-plane.md` documents under
//! *MCP tool surface*; `table_parity.rs` holds that list to the live
//! set.

mod common;

use std::collections::BTreeSet;

use common::declared_tools;

/// Tools on the read side of the storage axis: they open no write
/// session and open the library's stores read-only. Not free of side
/// effects: the book and paper reads record each call in
/// `mcp_tool_calls`, and a search appends a `retrieval_calls` row.
const READ_TOOLS: &[&str] = &[
    "library.categories",
    "library.find_books",
    "library.find_papers",
    "library.info",
    "library.list_metadata",
    "library.list_papers",
    "library.list_pending_reviews",
    "library.list_books",
    "library.read_context",
    "library.read_span",
    "library.search",
    "library.search_in_book",
    "library.search_in_paper",
    "library.show_audit_trail",
    "library.show_book",
    "library.show_metadata_audit",
    "library.show_metadata_report",
    "library.list_paper_metadata",
    "library.list_paper_pending_reviews",
    "library.show_paper",
    "library.show_paper_audit_trail",
    "library.show_paper_metadata_report",
    "library.show_paper_toc",
    "library.show_pipeline_trail",
    "library.show_toc",
    "library.stats",
    "library.vectors_status",
    "papers.fetch_source",
    "reference.lookup",
    "session.info",
    "session.logs_tail",
    "session.queue_status",
    "translate.fetch_segment",
    "translate.list_pending",
    "translate.tm_search",
];

/// Tools on the write side: they write the library's stores through a
/// write session, or end the daemon.
const WRITE_TOOLS: &[&str] = &[
    "library.metadata.ack",
    "library.metadata.approve",
    "library.metadata.clear",
    "library.metadata.contributor_add",
    "library.metadata.contributor_remove",
    "library.metadata.reaudit",
    "library.metadata.reject",
    "library.metadata.set",
    "library.metadata.void",
    "reference.overlay_set",
    "session.shutdown",
    "translate.glossary_propose",
    "translate.import",
    "translate.plan",
    "translate.propose",
    "translate.resegment",
    "translate.seal",
    "translate.tm_rebuild",
];

fn published() -> BTreeSet<String> {
    bookrack_mcp::list_tools()
        .into_iter()
        .map(|tool| tool.name)
        .collect()
}

#[test]
fn the_published_tool_set_is_exactly_the_documented_read_and_write_buckets() {
    let read: BTreeSet<String> = READ_TOOLS.iter().map(|s| s.to_string()).collect();
    let write: BTreeSet<String> = WRITE_TOOLS.iter().map(|s| s.to_string()).collect();
    assert_eq!(
        read.len(),
        READ_TOOLS.len(),
        "READ_TOOLS holds a duplicate name"
    );
    assert_eq!(
        write.len(),
        WRITE_TOOLS.len(),
        "WRITE_TOOLS holds a duplicate name"
    );
    let overlap: Vec<&String> = read.intersection(&write).collect();
    assert!(
        overlap.is_empty(),
        "a tool is filed as both read and write: {overlap:?}"
    );

    let expected: BTreeSet<String> = read.union(&write).cloned().collect();
    let actual = published();
    let added: Vec<&String> = actual.difference(&expected).collect();
    let removed: Vec<&String> = expected.difference(&actual).collect();
    assert!(
        added.is_empty() && removed.is_empty(),
        "MCP tool surface changed — this is a minor version bump. \
         File each new name into READ_TOOLS or WRITE_TOOLS here and \
         update the *MCP tool surface* section of docs/control-plane.md. \
         Newly published: {added:?}; no longer published: {removed:?}"
    );
}

/// The two buckets are the storage class the tables declare: a library
/// method's `access`, a session tool's own. A tool filed into the other
/// bucket, or a table row whose declaration moves, is caught here.
#[test]
fn the_read_and_write_buckets_agree_with_the_method_tables() {
    use bookrack_ops::methods::AccessKind;

    let bucket = |names: &[&str]| -> BTreeSet<String> {
        names.iter().map(|name| name.to_string()).collect()
    };
    assert_eq!(declared_tools(AccessKind::Read), bucket(READ_TOOLS));
    assert_eq!(declared_tools(AccessKind::Write), bucket(WRITE_TOOLS));
}

#[test]
fn the_write_bucket_holds_eighteen_tools() {
    // `docs/control-plane.md` states the count in prose; pin it so the
    // prose cannot drift silently past a bucket edit that happens to
    // keep the union test green.
    let actual = published();
    let write_count = WRITE_TOOLS
        .iter()
        .filter(|name| actual.contains(**name))
        .count();
    assert_eq!(
        write_count, 18,
        "docs/control-plane.md documents eighteen MCP write tools"
    );
}

#[test]
fn every_published_tool_carries_a_description() {
    // The description is the only guidance an agent client gets before
    // deciding to call a tool; an empty one on a write tool means an
    // unannotated mutation.
    let missing: Vec<String> = bookrack_mcp::list_tools()
        .into_iter()
        .filter(|tool| tool.description.trim().is_empty())
        .map(|tool| tool.name)
        .collect();
    assert!(missing.is_empty(), "tools with no description: {missing:?}");
}

#[test]
fn the_logs_tail_description_states_the_bounds_the_server_applies() {
    // A description that quotes a number restates a constant, and a
    // restatement drifts. An agent client reads this text instead of
    // the inventory `bookrack config fixed` prints, so it is held to
    // the values the handler actually applies.
    let tool = bookrack_mcp::list_tools()
        .into_iter()
        .find(|tool| tool.name == "session.logs_tail")
        .expect("session.logs_tail is a published tool");

    for bound in [
        bookrack_obs::stream::TAIL_REQUEST_DEFAULT,
        bookrack_obs::stream::TAIL_REQUEST_MAX,
    ] {
        assert!(
            tool.description.contains(&bound.to_string()),
            "the description does not state {bound}, so an agent reads a bound the \
             server does not apply: {}",
            tool.description
        );
    }
}

#[test]
fn every_method_a_description_names_is_a_published_tool() {
    // An agent client reads the description as a list of things it can
    // do next. A control-plane method MCP does not carry is not one of
    // them, so a description that names one points the client at a
    // call it cannot make. Only dotted names are scanned: an undotted
    // one (`status`, `ping`) cannot be told apart from the English word.
    let tools = bookrack_mcp::list_tools();
    let published: BTreeSet<&str> = tools.iter().map(|tool| tool.name.as_str()).collect();
    let control_plane: BTreeSet<&str> = bookrack_runtime::control::methods::method_signatures()
        .iter()
        .map(|signature| signature.name)
        .filter(|name| name.contains('.'))
        .collect();

    let mut references = 0;
    let mut unreachable = Vec::new();
    for tool in &tools {
        let words = tool
            .description
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '.'))
            .map(|word| word.trim_end_matches('.'));
        for word in words.filter(|word| control_plane.contains(word)) {
            references += 1;
            if !published.contains(word) {
                unreachable.push(format!("{} names {word}", tool.name));
            }
        }
    }
    assert!(
        references > 0,
        "no description names a control-plane method, so the scan matched nothing"
    );
    assert!(
        unreachable.is_empty(),
        "a tool description names a control-plane method MCP does not publish: \
         {unreachable:?}"
    );
}

#[test]
fn every_metadata_write_tool_names_its_reason_requirement() {
    // Each `library.metadata.*` write records an audit row carrying an
    // operator-supplied reason. A client picks the tool from the
    // description alone, so the requirement has to be stated there.
    let tools = bookrack_mcp::list_tools();
    for name in WRITE_TOOLS
        .iter()
        .filter(|n| n.starts_with("library.metadata."))
    {
        let tool = tools
            .iter()
            .find(|t| t.name == *name)
            .unwrap_or_else(|| panic!("{name} is not published"));
        assert!(
            tool.description.contains("reason") || tool.description.contains("audit"),
            "{name}'s description does not mention the recorded reason: {}",
            tool.description
        );
    }
}
