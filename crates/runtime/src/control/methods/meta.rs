// SPDX-License-Identifier: Apache-2.0

//! `daemon.methods` and `daemon.mcp_tools` — runtime reflection for
//! `bookrack rpc list` and any client that wants to enumerate what is
//! callable on this daemon.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::MethodContext;

/// One row in the `daemon.methods` response.
#[derive(Debug, Clone, Serialize)]
pub struct MethodSignature {
    pub name: &'static str,
    /// What the method does to the library's stores and the daemon's
    /// persistent state: `"read"` opens no write session and opens the
    /// stores read-only, though it may append bookkeeping rows and
    /// write its own artifacts; `"write"` writes the stores, the queue,
    /// the served set, or the daemon's lifecycle; `"stream"` holds the
    /// connection open for notifications. Whether it touches the host's
    /// files is [`Self::locations`].
    pub kind: &'static str,
    /// `true` iff a host that spawns no queue worker refuses the method
    /// with `-32002 not_ready` before it runs. Not every such method
    /// runs on the worker: some run synchronously on the control plane,
    /// alongside whatever job the worker is running.
    pub queue_bound: bool,
    /// How an explicit library selection reaches the method:
    /// `"routed"` — it takes one, under [`Self::library_key`];
    /// `"process"` — it describes the process rather than a library,
    /// so a selection is meaningless but harmless; `"unrouted"` — it
    /// answers about the daemon or about every library at once, so a
    /// selection naming one library cannot be honoured and a client
    /// must refuse rather than drop it.
    pub selection: &'static str,
    /// The params key that names the library, for `selection ==
    /// "routed"`. `"library"` everywhere but `library.info`, whose own
    /// `name` parameter predates the shared spelling.
    pub library_key: Option<&'static str>,
    /// The params keys through which the caller names host paths, and
    /// whether the method reads or writes at each. Always present: an
    /// empty array for a method that takes none.
    pub locations: &'static [bookrack_ops::methods::HostLocation],
}

/// One row in the `daemon.mcp_tools` response. Populated at daemon
/// startup from the live MCP server so the runtime crate does not
/// take a direct dependency on rmcp.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpToolInfo {
    pub name: String,
    pub description: String,
}

pub fn methods(_ctx: &MethodContext) -> Value {
    json!({ "methods": super::method_signatures() })
}

pub fn mcp_tools(ctx: &MethodContext) -> Value {
    let tools: &Vec<McpToolInfo> = ctx.mcp_tools.as_ref();
    json!({ "tools": tools })
}

pub fn methods_rpc(
    _params: &Option<Value>,
    ctx: &MethodContext,
) -> Result<Value, crate::control::jsonrpc::RpcError> {
    Ok(methods(ctx))
}

pub fn mcp_tools_rpc(
    _params: &Option<Value>,
    ctx: &MethodContext,
) -> Result<Value, crate::control::jsonrpc::RpcError> {
    Ok(mcp_tools(ctx))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use bookrack_ops::methods::{LocationAccess, host_path_keys_in_schema};

    use super::super::{HOST_LOCATION_SCHEMAS, HOST_METHODS, locations_for, method_signatures};
    use super::*;

    /// `daemon.methods` carries every row's host locations as an array
    /// of `{ key, access }`, empty for a method naming no host path, and
    /// `locations_for` answers the same by name. No location is the
    /// library key, and the seven methods that take host paths are the
    /// ones the reference lists.
    #[tokio::test]
    async fn location_declarations_are_exposed_and_well_formed() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = super::super::test_method_context(dir.path(), None);
        let value = methods(&ctx);
        let mut taken: Vec<(String, Vec<(String, String)>)> = Vec::new();
        for row in value["methods"].as_array().expect("methods array") {
            let name = row["name"].as_str().expect("name");
            let wire: Vec<(String, String)> = row["locations"]
                .as_array()
                .unwrap_or_else(|| panic!("{name} carries no locations array: {row}"))
                .iter()
                .map(|at| {
                    let field = |key: &str| {
                        at[key]
                            .as_str()
                            .unwrap_or_else(|| panic!("{name}: {key} in {at}"))
                            .to_owned()
                    };
                    (field("key"), field("access"))
                })
                .collect();
            let declared: Vec<(String, String)> = locations_for(name)
                .iter()
                .map(|at| {
                    let access = match at.access {
                        LocationAccess::Read => "read",
                        LocationAccess::Write => "write",
                    };
                    (at.key.to_owned(), access.to_owned())
                })
                .collect();
            assert_eq!(wire, declared, "{name}");
            for (key, _) in &wire {
                assert_ne!(Some(key.as_str()), row["library_key"].as_str(), "{name}");
            }
            if !wire.is_empty() {
                taken.push((name.to_owned(), wire));
            }
        }
        let at = |key: &str, access: &str| (key.to_owned(), access.to_owned());
        assert_eq!(
            taken,
            [
                ("library.create".to_owned(), vec![at("root", "write")]),
                ("library.fork".to_owned(), vec![at("data_dir", "write")]),
                (
                    "ingest.submit".to_owned(),
                    vec![
                        at("paths", "read"),
                        at("rule", "read"),
                        at("source", "read")
                    ],
                ),
                ("glean.submit".to_owned(), vec![at("paths", "read")]),
                (
                    "dryrun".to_owned(),
                    vec![at("path", "read"), at("out", "write")],
                ),
                (
                    "papers.dryrun".to_owned(),
                    vec![at("path", "read"), at("out", "write")],
                ),
                ("diagnose.run".to_owned(), vec![at("out", "write")]),
            ]
        );
        assert!(locations_for("library.no_such_method").is_empty());
    }

    /// A host row that declares locations declares exactly the host
    /// paths its params schema carries, each key once; a row declaring
    /// none names no params type to read them from.
    #[test]
    fn host_location_schemas_match_declared_locations() {
        let mut located = 0;
        for (name, locations, schema) in HOST_LOCATION_SCHEMAS {
            let Some(schema) = schema else {
                assert!(locations.is_empty(), "{name}: {locations:?}");
                continue;
            };
            let declared: Vec<&str> = locations.iter().map(|at| at.key).collect();
            let keys: BTreeSet<String> = declared.iter().map(|key| key.to_string()).collect();
            assert!(!declared.is_empty(), "{name} declares no location");
            assert_eq!(keys.len(), declared.len(), "{name}: {declared:?}");
            assert_eq!(
                host_path_keys_in_schema(&schema()),
                keys,
                "{name}: the params carry other host paths than the row declares"
            );
            located += 1;
        }
        assert!(located > 0, "no host row declares a location");
    }

    /// The `daemon.methods` response lists every row of both tables,
    /// the host's first, under its registered name.
    #[tokio::test]
    async fn daemon_methods_enumerates_the_whole_registry() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = super::super::test_method_context(dir.path(), None);
        let value = methods(&ctx);
        let names: Vec<&str> = value["methods"]
            .as_array()
            .expect("methods array")
            .iter()
            .map(|row| row["name"].as_str().expect("name"))
            .collect();
        let expected: Vec<&str> = HOST_METHODS
            .iter()
            .map(|sig| sig.name)
            .chain(
                bookrack_ops::methods::LIBRARY_METHODS
                    .iter()
                    .map(|spec| spec.name),
            )
            .collect();
        assert_eq!(names, expected);
    }

    #[test]
    fn registry_names_are_unique() {
        let mut names: Vec<&str> = method_signatures().iter().map(|m| m.name).collect();
        names.sort_unstable();
        for pair in names.windows(2) {
            assert_ne!(
                pair[0], pair[1],
                "method {} appears twice in the registry",
                pair[0]
            );
        }
    }

    #[test]
    fn library_read_proxy_methods_are_registered() {
        for name in [
            "library.stats",
            "library.categories",
            "library.list_books",
            "library.find_books",
            "library.show_book",
            "library.show_toc",
            "library.read_context",
            "library.read_span",
            "library.show_metadata_audit",
            "library.show_metadata_report",
            "library.list_metadata",
            "library.list_pending_reviews",
            "library.show_audit_trail",
            "library.show_pipeline_trail",
            "library.search",
            "library.search_in_book",
            "library.list_papers",
            "library.find_papers",
            "library.show_paper",
            "library.show_paper_toc",
            "library.search_in_paper",
            "papers.export_csl",
            "library.vectors_status",
            "reference.lookup",
        ] {
            let entry = method_signatures()
                .iter()
                .find(|m| m.name == name)
                .unwrap_or_else(|| panic!("library read proxy {name} is not a method"));
            assert_eq!(
                entry.kind, "read",
                "{name} should be classified as a read method"
            );
        }
    }

    /// A name is served by one table only: a host row shadowing an ops
    /// table row would never be reached, since the table is asked first.
    #[test]
    fn no_method_is_declared_by_both_tables() {
        for sig in HOST_METHODS {
            assert!(
                bookrack_ops::methods::library_method(sig.name).is_none(),
                "{} is declared by the host and by the ops table",
                sig.name
            );
        }
    }

    /// The reference book's overlay edit is a control-plane write,
    /// selected by `library`, served without a queue worker.
    #[test]
    fn the_overlay_edit_is_a_routed_write() {
        let entry = method_signatures()
            .iter()
            .find(|m| m.name == "reference.overlay_set")
            .expect("reference.overlay_set is a method");
        assert_eq!(entry.kind, "write");
        assert_eq!(entry.selection, "routed");
        assert_eq!(entry.library_key, Some("library"));
        assert!(!entry.queue_bound);
    }

    #[test]
    fn registry_kinds_are_known() {
        for sig in method_signatures() {
            assert!(
                matches!(sig.kind, "read" | "write" | "stream"),
                "method {} has unknown kind {:?}",
                sig.name,
                sig.kind
            );
        }
    }

    #[test]
    fn papers_maintenance_methods_are_registered_as_writes() {
        for name in [
            "papers.corpus_rebuild",
            "papers.vectors_rebuild",
            "papers.vectors_reembed",
            "papers.vectors_reset",
            "papers.vectors_drop",
            "papers.stamps_reconcile",
            "papers.dryrun",
        ] {
            let entry = method_signatures()
                .iter()
                .find(|m| m.name == name)
                .unwrap_or_else(|| panic!("paper maintenance method {name} is not a method"));
            assert_eq!(
                entry.kind, "write",
                "{name} should be classified as a write method"
            );
        }
    }

    #[test]
    fn papers_maintenance_methods_are_queue_bound() {
        for name in [
            "papers.corpus_rebuild",
            "papers.vectors_rebuild",
            "papers.vectors_reembed",
            "papers.vectors_reset",
            "papers.vectors_drop",
            "papers.stamps_reconcile",
            "papers.dryrun",
        ] {
            assert!(
                super::super::is_queue_bound_method(name),
                "{name} must be queue-bound so a host without a queue worker short-circuits it"
            );
        }
    }
}
