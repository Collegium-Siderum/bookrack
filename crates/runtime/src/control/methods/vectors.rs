// SPDX-License-Identifier: Apache-2.0

//! `vectors.{rebuild,reembed,reset,drop}` and
//! `papers.vectors_{rebuild,reembed,reset,drop}` JSON-RPC handlers.
//!
//! Mirrors the CLI subcommand surface. Each write is queued as a
//! maintenance job through
//! [`super::maintenance::enqueue_maintenance_job`] and answers with the
//! job's id; the queue worker runs it, and the job's `result` is the
//! report the write returned, in the same shape for either kind. The
//! control plane never prompts on the caller's behalf: any destructive
//! method that exposes a `yes` parameter rejects requests with
//! `yes = false` up front, before anything is queued. A rebuild naming
//! an index kind the store does not know is refused when it arrives,
//! too.
//!
//! The dry-run leg of `vectors.reembed` is the one read: it goes
//! through [`super::run_dry_run`], takes no write session, and registers
//! the intakes it plans under a fresh `plan_id`. Nothing holds them
//! still between the two RPCs, nor while the job waits its turn. The
//! job re-embeds the pinned set only while every intake in it is still
//! at `Embedded`; otherwise it fails whole before it writes a vector.
//! An intake embedded after the dry run is not in the set and is left
//! alone.
//!
//! Each method keeps its own params type; one body per verb serves both
//! kinds, given the [`ItemKind`] and the method name.

use bookrack_core::ItemKind;
use bookrack_core::queue::{JobOp, VectorsRebuildJob, VectorsReembedJob, VectorsResetJob};
use bookrack_ops::pipeline::{reembed, vectors};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::maintenance::enqueue_maintenance_job;
use super::{MethodContext, parse_params, require_yes, run_dry_run};
use crate::control::error_map::{handler_err, plan_lookup_err, registry_err};
use crate::control::jsonrpc::{INTERNAL_ERROR, INVALID_PARAMS, RpcError};
use crate::control::plan_registry::PlanId;

#[derive(Debug, Default, Deserialize)]
pub struct VectorsRebuildParams {
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    num_partitions: Option<u32>,
    #[serde(default)]
    num_sub_vectors: Option<u32>,
    #[serde(default)]
    num_bits: Option<u32>,
    #[serde(default)]
    nprobes: Option<u32>,
    #[serde(default)]
    refine_factor: Option<u32>,
    /// The library this call acts on.
    library: String,
}

#[derive(Debug, Default, Deserialize)]
pub struct PapersVectorsRebuildParams {
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    num_partitions: Option<u32>,
    #[serde(default)]
    num_sub_vectors: Option<u32>,
    #[serde(default)]
    num_bits: Option<u32>,
    #[serde(default)]
    nprobes: Option<u32>,
    #[serde(default)]
    refine_factor: Option<u32>,
    /// The library this call acts on.
    library: String,
}

/// One index rebuild, as either kind's params resolve to it.
struct RebuildCall {
    library: String,
    ann_kind: Option<String>,
    num_partitions: Option<u32>,
    num_sub_vectors: Option<u32>,
    num_bits: Option<u32>,
    nprobes: Option<u32>,
    refine_factor: Option<u32>,
}

/// `vectors.rebuild`: the book index.
pub async fn rebuild(params: &Option<Value>, ctx: &MethodContext) -> Result<Value, RpcError> {
    let parsed: VectorsRebuildParams = parse_params(params, "vectors.rebuild")?;
    let call = RebuildCall {
        library: parsed.library,
        ann_kind: parsed.kind,
        num_partitions: parsed.num_partitions,
        num_sub_vectors: parsed.num_sub_vectors,
        num_bits: parsed.num_bits,
        nprobes: parsed.nprobes,
        refine_factor: parsed.refine_factor,
    };
    rebuild_kind(ctx, ItemKind::Book, "vectors.rebuild", call).await
}

/// `papers.vectors_rebuild`: the paper index.
pub async fn papers_rebuild(
    params: &Option<Value>,
    ctx: &MethodContext,
) -> Result<Value, RpcError> {
    let parsed: PapersVectorsRebuildParams = parse_params(params, "papers.vectors_rebuild")?;
    let call = RebuildCall {
        library: parsed.library,
        ann_kind: parsed.kind,
        num_partitions: parsed.num_partitions,
        num_sub_vectors: parsed.num_sub_vectors,
        num_bits: parsed.num_bits,
        nprobes: parsed.nprobes,
        refine_factor: parsed.refine_factor,
    };
    rebuild_kind(ctx, ItemKind::Paper, "papers.vectors_rebuild", call).await
}

async fn rebuild_kind(
    ctx: &MethodContext,
    kind: ItemKind,
    method: &'static str,
    call: RebuildCall,
) -> Result<Value, RpcError> {
    let handle = ctx
        .registry
        .get(call.library.as_str())
        .map_err(registry_err)?;
    if let Some(ann_kind) = call.ann_kind.as_deref() {
        vectors::parse_ann_kind(ann_kind).map_err(|e| handler_err(method, e))?;
    }
    enqueue_maintenance_job(ctx, handle.name(), kind, method, || {
        Ok(JobOp::VectorsRebuild(VectorsRebuildJob {
            index_kind: call.ann_kind,
            num_partitions: call.num_partitions,
            num_sub_vectors: call.num_sub_vectors,
            num_bits: call.num_bits,
            nprobes: call.nprobes,
            refine_factor: call.refine_factor,
        }))
    })
}

#[derive(Debug, Default, Deserialize)]
pub struct VectorsReembedParams {
    #[serde(default)]
    book: Option<i64>,
    #[serde(default)]
    stale_only: bool,
    #[serde(default)]
    dry_run: bool,
    #[serde(default)]
    yes: bool,
    /// Returned by the dry-run leg and presented by the execute leg
    /// to commit the exact plan the operator confirmed. Required on
    /// execute; the call returns INVALID_PARAMS when this is absent.
    #[serde(default)]
    plan_id: Option<String>,
    /// The library this call acts on.
    library: String,
}

#[derive(Debug, Default, Deserialize)]
pub struct PapersVectorsReembedParams {
    #[serde(default)]
    paper: Option<i64>,
    #[serde(default)]
    stale_only: bool,
    #[serde(default)]
    dry_run: bool,
    #[serde(default)]
    yes: bool,
    /// Returned by the dry-run leg and presented by the execute leg
    /// to commit the exact plan the operator confirmed. Required on
    /// execute; the call returns INVALID_PARAMS when this is absent.
    #[serde(default)]
    plan_id: Option<String>,
    /// The library this call acts on.
    library: String,
}

/// One re-embed leg, as either kind's params resolve to it.
struct ReembedCall {
    library: String,
    /// The one intake the dry-run leg plans, when named.
    only: Option<i64>,
    stale_only: bool,
    dry_run: bool,
    yes: bool,
    plan_id: Option<String>,
}

/// Serialized form of a registered re-embed plan. The pinned set is the
/// dry-run plan's intake-id sequence.
#[derive(Debug, Serialize, Deserialize)]
struct RegisteredReembedPlan {
    pinned_ids: Vec<i64>,
}

/// `vectors.reembed`: re-embed books.
pub async fn reembed(params: &Option<Value>, ctx: &MethodContext) -> Result<Value, RpcError> {
    let parsed: VectorsReembedParams = parse_params(params, "vectors.reembed")?;
    let call = ReembedCall {
        library: parsed.library,
        only: parsed.book,
        stale_only: parsed.stale_only,
        dry_run: parsed.dry_run,
        yes: parsed.yes,
        plan_id: parsed.plan_id,
    };
    reembed_kind(ctx, ItemKind::Book, "vectors.reembed", call).await
}

/// `papers.vectors_reembed`: re-embed papers.
pub async fn papers_reembed(
    params: &Option<Value>,
    ctx: &MethodContext,
) -> Result<Value, RpcError> {
    let parsed: PapersVectorsReembedParams = parse_params(params, "papers.vectors_reembed")?;
    let call = ReembedCall {
        library: parsed.library,
        only: parsed.paper,
        stale_only: parsed.stale_only,
        dry_run: parsed.dry_run,
        yes: parsed.yes,
        plan_id: parsed.plan_id,
    };
    reembed_kind(ctx, ItemKind::Paper, "papers.vectors_reembed", call).await
}

async fn reembed_kind(
    ctx: &MethodContext,
    kind: ItemKind,
    method: &'static str,
    call: ReembedCall,
) -> Result<Value, RpcError> {
    require_yes(method, call.yes, call.dry_run)?;

    if call.dry_run {
        return reembed_dry_run(ctx, kind, method, call).await;
    }
    match call.plan_id {
        Some(id) => reembed_execute_from_plan(ctx, kind, method, id, call.library.as_str()).await,
        None => Err(RpcError::new(
            INVALID_PARAMS,
            format!(
                "{method}: plan_id required on execute; call with dry_run=true first and \
                 present the returned plan_id"
            ),
        )),
    }
}

async fn reembed_dry_run(
    ctx: &MethodContext,
    kind: ItemKind,
    method: &'static str,
    call: ReembedCall,
) -> Result<Value, RpcError> {
    let handle = ctx
        .registry
        .get(call.library.as_str())
        .map_err(registry_err)?;
    let cfg = handle.cfg_arc();
    let library_name = handle.name().to_string();
    let registry = ctx.plan_registry.clone();
    let only = call.only;
    let stale_only = call.stale_only;
    run_dry_run(&handle, async move || {
        let plans = reembed::plan_reembed(&cfg, kind, only, stale_only)
            .await
            .map_err(|e| handler_err(method, e))?;
        let registered = RegisteredReembedPlan {
            pinned_ids: plans.iter().map(|p| p.intake_id).collect(),
        };
        let plan_id = registry
            .register(method, library_name, &registered)
            .map_err(|e| RpcError::new(INTERNAL_ERROR, format!("register plan: {e}")))?;
        Ok(json!({
            "plan_id": plan_id.as_str(),
            "plans": plans
                .iter()
                .map(|p| json!({
                    "intake_id": p.intake_id,
                    "partition": p.partition.get(),
                    "chunk_count": p.chunk_count,
                    "total_chars": p.total_chars,
                }))
                .collect::<Vec<_>>(),
        }))
    })
    .await
}

async fn reembed_execute_from_plan(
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
        let plan: RegisteredReembedPlan = serde_json::from_slice(&payload)
            .map_err(|e| RpcError::new(INTERNAL_ERROR, format!("decode plan payload: {e}")))?;
        Ok(JobOp::VectorsReembed(VectorsReembedJob {
            pinned_ids: plan.pinned_ids,
        }))
    })
}

#[derive(Debug, Default, Deserialize)]
pub struct VectorsResetParams {
    #[serde(default)]
    yes: bool,
    #[serde(default)]
    resume: bool,
    /// The library this call acts on.
    library: String,
}

#[derive(Debug, Default, Deserialize)]
pub struct PapersVectorsResetParams {
    #[serde(default)]
    yes: bool,
    #[serde(default)]
    resume: bool,
    /// The library this call acts on.
    library: String,
}

/// `vectors.reset`: reset the book vectors.
pub async fn reset(params: &Option<Value>, ctx: &MethodContext) -> Result<Value, RpcError> {
    let parsed: VectorsResetParams = parse_params(params, "vectors.reset")?;
    reset_kind(
        ctx,
        ItemKind::Book,
        "vectors.reset",
        parsed.library,
        parsed.yes,
        parsed.resume,
    )
    .await
}

/// `papers.vectors_reset`: reset the paper vectors.
pub async fn papers_reset(params: &Option<Value>, ctx: &MethodContext) -> Result<Value, RpcError> {
    let parsed: PapersVectorsResetParams = parse_params(params, "papers.vectors_reset")?;
    reset_kind(
        ctx,
        ItemKind::Paper,
        "papers.vectors_reset",
        parsed.library,
        parsed.yes,
        parsed.resume,
    )
    .await
}

async fn reset_kind(
    ctx: &MethodContext,
    kind: ItemKind,
    method: &'static str,
    library: String,
    yes: bool,
    resume: bool,
) -> Result<Value, RpcError> {
    require_yes(method, yes, resume)?;
    let handle = ctx.registry.get(library.as_str()).map_err(registry_err)?;
    enqueue_maintenance_job(ctx, handle.name(), kind, method, || {
        Ok(JobOp::VectorsReset(VectorsResetJob { resume }))
    })
}

#[derive(Debug, Default, Deserialize)]
pub struct VectorsDropParams {
    #[serde(default)]
    yes: bool,
    /// The library this call acts on.
    library: String,
}

#[derive(Debug, Default, Deserialize)]
pub struct PapersVectorsDropParams {
    #[serde(default)]
    yes: bool,
    /// The library this call acts on.
    library: String,
}

/// `vectors.drop`: drop the book index.
pub async fn drop_index(params: &Option<Value>, ctx: &MethodContext) -> Result<Value, RpcError> {
    let parsed: VectorsDropParams = parse_params(params, "vectors.drop")?;
    drop_kind(
        ctx,
        ItemKind::Book,
        "vectors.drop",
        parsed.library,
        parsed.yes,
    )
    .await
}

/// `papers.vectors_drop`: drop the paper index.
pub async fn papers_drop(params: &Option<Value>, ctx: &MethodContext) -> Result<Value, RpcError> {
    let parsed: PapersVectorsDropParams = parse_params(params, "papers.vectors_drop")?;
    drop_kind(
        ctx,
        ItemKind::Paper,
        "papers.vectors_drop",
        parsed.library,
        parsed.yes,
    )
    .await
}

async fn drop_kind(
    ctx: &MethodContext,
    kind: ItemKind,
    method: &'static str,
    library: String,
    yes: bool,
) -> Result<Value, RpcError> {
    require_yes(method, yes, false)?;
    let handle = ctx.registry.get(library.as_str()).map_err(registry_err)?;
    enqueue_maintenance_job(ctx, handle.name(), kind, method, || Ok(JobOp::VectorsDrop))
}

routed_params!(
    VectorsRebuildParams,
    VectorsReembedParams,
    VectorsResetParams,
    VectorsDropParams,
    PapersVectorsRebuildParams,
    PapersVectorsReembedParams,
    PapersVectorsResetParams,
    PapersVectorsDropParams,
);
