// SPDX-License-Identifier: Apache-2.0

//! `remove` and `papers.remove` JSON-RPC handlers.
//!
//! Drives the two-step pinned protocol for item removal. The dry-run
//! leg is a read that takes no write session: it computes the plan and
//! registers the intake and the plan's fingerprint under a fresh
//! `plan_id`. The execute leg presents the `plan_id` and queues the
//! removal as a maintenance job through
//! [`super::maintenance::enqueue_maintenance_job`], answering with the
//! job's id. Nothing holds the intake still between the two RPCs, nor
//! while the job waits its turn. When the queue worker runs it, the job
//! derives the plan again against the stores as they are, and removes
//! the intake only while the fingerprint still matches — the intake's
//! status and source hash, its corpus nodes and vector rows, its
//! envelope and whether it is on disk (a paper's source PDF too), and
//! the count of every catalog row the removal deletes. An intake that is
//! gone, or whose fingerprint moved, fails the job with
//! `PLAN_TARGET_DRIFTED` before anything is deleted. The job's `result`
//! is [`execute_reply`].
//!
//! One body serves both kinds, given the [`ItemKind`] and the method
//! name; both methods take the same params.

use bookrack_core::ItemKind;
use bookrack_core::queue::{JobOp, RemoveJob};
use bookrack_ops::pipeline::remove::{ItemRemovalCounts, RemoveOutcome, RemoveTarget, plan_remove};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::maintenance::enqueue_maintenance_job;
use super::{MethodContext, require_yes, run_dry_run};
use crate::control::error_map::{handler_err, plan_lookup_err, registry_err};
use crate::control::jsonrpc::{INTERNAL_ERROR, INVALID_PARAMS, RpcError};
use crate::control::plan_registry::PlanId;

#[derive(Debug, Default, Deserialize)]
pub struct RemoveParams {
    #[serde(default)]
    intake_id: Option<i64>,
    #[serde(default)]
    sha: Option<String>,
    #[serde(default)]
    dry_run: bool,
    #[serde(default)]
    yes: bool,
    /// Returned by the dry-run leg and presented by the execute leg
    /// to commit the exact intake the operator confirmed. Required
    /// on execute; the call returns INVALID_PARAMS when this is absent.
    #[serde(default)]
    plan_id: Option<String>,
    /// The library this call acts on.
    library: String,
}

/// Serialized form of a registered removal plan. The `fingerprint`
/// pins the targeted state observed at dry-run time so the execute
/// leg can reject a drifted target instead of deleting under an
/// unconfirmed payload.
#[derive(Debug, Serialize, Deserialize)]
struct RegisteredRemovePlan {
    intake_id: i64,
    fingerprint: String,
}

/// `remove`: remove a book.
pub async fn run(params: &Option<Value>, ctx: &MethodContext) -> Result<Value, RpcError> {
    run_kind(params, ctx, ItemKind::Book, "remove").await
}

/// `papers.remove`: remove a paper.
pub async fn papers_run(params: &Option<Value>, ctx: &MethodContext) -> Result<Value, RpcError> {
    run_kind(params, ctx, ItemKind::Paper, "papers.remove").await
}

async fn run_kind(
    params: &Option<Value>,
    ctx: &MethodContext,
    kind: ItemKind,
    method: &'static str,
) -> Result<Value, RpcError> {
    let parsed: RemoveParams = match params {
        Some(v) if !v.is_null() => serde_json::from_value(v.clone())
            .map_err(|e| RpcError::new(INVALID_PARAMS, format!("invalid {method} params: {e}")))?,
        _ => {
            return Err(RpcError::new(
                INVALID_PARAMS,
                format!("missing {method} params"),
            ));
        }
    };

    if parsed.dry_run {
        if parsed.intake_id.is_none() && parsed.sha.is_none() {
            return Err(RpcError::new(
                INVALID_PARAMS,
                format!("{method}: pass intake_id or sha"),
            ));
        }
        return remove_dry_run(ctx, kind, method, parsed).await;
    }
    match parsed.plan_id.as_deref() {
        Some(id) => {
            require_yes(method, parsed.yes, false)?;
            remove_execute_from_plan(ctx, kind, method, id.to_string(), parsed.library.as_str())
                .await
        }
        None => Err(RpcError::new(
            INVALID_PARAMS,
            format!(
                "{method}: plan_id required on execute; call with dry_run=true first and \
                 present the returned plan_id"
            ),
        )),
    }
}

async fn remove_dry_run(
    ctx: &MethodContext,
    kind: ItemKind,
    method: &'static str,
    parsed: RemoveParams,
) -> Result<Value, RpcError> {
    let handle = ctx
        .registry
        .get(parsed.library.as_str())
        .map_err(registry_err)?;
    let cfg = handle.cfg_arc();
    let library_name = handle.name().to_string();
    let registry = ctx.plan_registry.clone();
    let target = RemoveTarget {
        intake_id: parsed.intake_id,
        sha: parsed.sha,
    };
    run_dry_run(&handle, async move || {
        let plan = plan_remove(&cfg, kind, &target)
            .await
            .map_err(|e| handler_err(method, e))?;
        let fingerprint = plan.fingerprint();
        let registered = RegisteredRemovePlan {
            intake_id: plan.intake.intake_id,
            fingerprint,
        };
        let plan_id = registry
            .register(method, library_name, &registered)
            .map_err(|e| RpcError::new(INTERNAL_ERROR, format!("register plan: {e}")))?;
        let mut reply = json!({
            "plan_id": plan_id.as_str(),
            "intake_id": plan.intake.intake_id,
            "source_sha256": plan.intake.source_sha256,
            "status": plan.intake.status.as_str(),
            "corpus_nodes": plan.corpus_nodes,
            "vector_rows": plan.vector_rows,
            "envelope_path": plan.envelope_path,
            "envelope_exists": plan.envelope_exists,
            "catalog_counts": serialize_counts(&plan.counts),
        });
        if let Some(pdf) = &plan.source_pdf {
            reply["source_pdf_path"] = json!(pdf.path);
            reply["source_pdf_exists"] = json!(pdf.exists);
        }
        Ok(reply)
    })
    .await
}

async fn remove_execute_from_plan(
    ctx: &MethodContext,
    kind: ItemKind,
    method: &'static str,
    plan_id: String,
    library: &str,
) -> Result<Value, RpcError> {
    // Resolve the target before the plan: the plan registry scopes an
    // id to the library it was minted against, and that comparison is
    // only meaningful against the library this call names.
    let handle = ctx.registry.get(library).map_err(registry_err)?;
    enqueue_maintenance_job(ctx, handle.name(), kind, method, || {
        let payload = ctx
            .plan_registry
            .take(&PlanId::from(plan_id), method, handle.name())
            .map_err(plan_lookup_err)?;
        let plan: RegisteredRemovePlan = serde_json::from_slice(&payload)
            .map_err(|e| RpcError::new(INTERNAL_ERROR, format!("decode plan payload: {e}")))?;
        Ok(JobOp::Remove(RemoveJob {
            intake_id: plan.intake_id,
            expected_fingerprint: plan.fingerprint,
        }))
    })
}

/// What a finished removal job records as its `result`, before the
/// library is named: the intake it removed, its source hash, whether
/// its `intake` row was still there to delete, and the catalog rows it
/// deleted, by table.
pub(super) fn execute_reply(outcome: &RemoveOutcome) -> Value {
    json!({
        "intake_id": outcome.intake_id,
        "source_sha256": outcome.source_sha256,
        "intake_row_existed": outcome.intake_row_existed,
        "catalog_deleted": serialize_counts(&outcome.catalog_deleted),
    })
}

fn serialize_counts(c: &ItemRemovalCounts) -> Value {
    json!({
        "total": c.total(),
        "book_state": c.book_state,
        "publication_attrs": c.node_publication_attrs,
        "overrides": c.node_overrides,
        "contributors": c.node_contributors,
        "categories": c.node_categories,
        "reviews": c.node_reviews,
        "role_takeovers": c.node_role_takeovers,
        "paper_audit": c.node_paper_audit,
        "toc_edits": c.toc_edits,
    })
}

routed_params!(RemoveParams);
