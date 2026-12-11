// SPDX-License-Identifier: Apache-2.0

//! The per-item pipeline-audit trail (`item_pipeline_audit`) both
//! pipelines and their maintenance passes append to, and the per-item
//! pipeline state (`item_state`) both pipelines keep beside it.

use std::time::Instant;

use bookrack_catalog::{ActorKind, Catalog, NewItemPipelineAudit, NewItemState};

/// Append one pipeline-audit row, best-effort: the audit trail is
/// observability, so a failure to record it is logged with its stage
/// and swallowed rather than failing the operation it describes.
///
/// `actor_detail` names the entry point that drove the stage
/// (`ingest`, `glean`, `reset`, `reembed`, `reaudit`, ...), so a trail
/// reader can tell a first run from a later maintenance pass without
/// decoding the run-id prefix. `root_id` is the item's root node, when
/// the stage has one.
// The arguments are the row's columns one for one; a struct would move
// the same field list into a literal at every call site.
#[allow(clippy::too_many_arguments)]
pub(crate) fn audit_as(
    catalog: &Catalog,
    actor_detail: &str,
    run_id: &str,
    source_sha: &str,
    root_id: Option<i64>,
    stage: &str,
    sub_step: &str,
    outcome: &str,
    started: Instant,
    metric_summary: Option<String>,
    error_message: Option<&str>,
) {
    let mut row = NewItemPipelineAudit::new(stage, sub_step, outcome, run_id, ActorKind::Pipeline);
    row.book_root_id = root_id;
    row.source_sha256 = Some(source_sha.to_string());
    row.metric_summary = metric_summary;
    row.error_message = error_message.map(str::to_string);
    row.duration_ms = Some(started.elapsed().as_millis() as i64);
    row.actor_detail = Some(actor_detail.to_string());
    if let Err(e) = catalog.record_pipeline_audit(&row) {
        tracing::warn!(error = %e, stage, "failed to record pipeline audit row");
    }
}

/// Upsert an item's pipeline state, best-effort for the same reason as
/// [`audit_as`]: on a failure path, a state that cannot be written must
/// not take the place of the failure it records.
pub(crate) fn set_state(catalog: &Catalog, state: NewItemState) {
    if let Err(e) = catalog.upsert_book_state(&state) {
        tracing::warn!(error = %e, "failed to update item state");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(catalog: &Catalog, stage: &str) {
        audit_as(
            catalog,
            "reaudit",
            "run-1",
            "sha-1",
            Some(7),
            stage,
            "audit",
            "ok",
            Instant::now(),
            Some("{}".to_string()),
            Some("a cause"),
        );
    }

    /// The row carries each argument in its own column, under the
    /// pipeline actor.
    #[test]
    fn a_row_carries_each_argument_in_its_column() {
        let catalog = Catalog::open_in_memory().expect("catalog");
        record(&catalog, "metadata");
        let rows = catalog.pipeline_audit_for_run("run-1").expect("rows");
        assert_eq!(rows.len(), 1, "{rows:?}");
        let row = &rows[0];
        assert_eq!(row.actor_detail.as_deref(), Some("reaudit"));
        assert_eq!(row.actor_kind, ActorKind::Pipeline);
        assert_eq!(row.book_root_id, Some(7));
        assert_eq!(
            (
                row.stage.as_str(),
                row.sub_step.as_str(),
                row.outcome.as_str()
            ),
            ("metadata", "audit", "ok")
        );
        assert_eq!(row.metric_summary.as_deref(), Some("{}"));
        assert_eq!(row.error_message.as_deref(), Some("a cause"));
        assert!(row.duration_ms.is_some(), "{row:?}");
    }

    /// A row the catalog refuses does not fail the caller: it is logged
    /// as a warning naming the stage it was for.
    #[test]
    fn a_row_the_catalog_refuses_is_logged_with_its_stage() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = dir.path().join("catalog.db");
        drop(Catalog::open_for_write_unbacked(&db).expect("seed catalog"));
        let read_only = Catalog::open_read_only(&db).expect("read-only catalog");

        let events = crate::log_capture::logged(
            module_path!()
                .strip_suffix("::tests")
                .expect("the module's tests"),
            || {
                record(&read_only, "metadata");
            },
        );

        let warnings: Vec<_> = events.iter().filter(|e| e["level"] == "WARN").collect();
        assert_eq!(warnings.len(), 1, "{events:#?}");
        assert_eq!(warnings[0]["fields"]["stage"], "metadata", "{events:#?}");
    }
}
