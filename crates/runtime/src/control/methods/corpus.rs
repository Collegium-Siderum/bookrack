// SPDX-License-Identifier: Apache-2.0

//! `corpus.rebuild` and `papers.corpus_rebuild` JSON-RPC handlers.
//!
//! The control plane never prompts on the caller's behalf. A
//! destructive rebuild runs as two RPCs: the first carries
//! `dry_run = true`, the daemon computes the plan, registers it
//! under a freshly minted `plan_id`, and returns the id together
//! with the plan classification; the second carries `yes = true`
//! and `plan_id = <id>`, the daemon consumes the registered plan,
//! and queues a rebuild of the exact pinned target set as a
//! maintenance job through
//! [`super::maintenance::enqueue_maintenance_job`], answering with the
//! job's id. The queue worker runs the job in turn; its `result` is
//! [`execute_reply`].
//!
//! The dry-run leg is a read that takes no write session, and nothing
//! holds the pinned set still between the two RPCs, nor while the job
//! waits its turn. The job checks it again before it writes: every
//! pinned intake must still be in the catalog at a rebuildable status,
//! or the job fails whole with nothing written, and an intake whose
//! envelope is missing or no longer matches its source hash is reported
//! in `missing_envelope` or `mismatched` instead of rebuilt. An intake
//! registered after the dry run is not in the set and is left alone.
//!
//! Each method keeps its own params type; one body serves both kinds,
//! given the [`ItemKind`] and the method name.

use bookrack_core::ItemKind;
use bookrack_core::queue::{CorpusRebuildJob, JobOp};
use bookrack_ops::pipeline::rebuild::{self, ExecuteRebuildOutcome};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::maintenance::enqueue_maintenance_job;
use super::{MethodContext, parse_params, require_yes, run_dry_run};
use crate::control::error_map::{handler_err, plan_lookup_err, registry_err};
use crate::control::jsonrpc::{INTERNAL_ERROR, INVALID_PARAMS, RpcError};
use crate::control::plan_registry::PlanId;

#[derive(Debug, Default, Deserialize)]
pub struct CorpusRebuildParams {
    #[serde(default)]
    include_vectors: bool,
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
pub struct PapersCorpusRebuildParams {
    #[serde(default)]
    include_vectors: bool,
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

/// One rebuild leg, as either kind's params resolve to it.
struct RebuildCall {
    library: String,
    /// The one intake the dry-run leg plans, when named.
    only: Option<i64>,
    include_vectors: bool,
    stale_only: bool,
    dry_run: bool,
    yes: bool,
    plan_id: Option<String>,
}

/// Serialized form of a registered rebuild plan. The pinned set is the
/// dry-run report's `rebuilt` bucket; the include_vectors flag is
/// captured because it shapes the execute leg's sidecar work (stamp vs
/// reembed) and would otherwise need the client to re-send the original
/// params verbatim.
#[derive(Debug, Serialize, Deserialize)]
struct RegisteredRebuildPlan {
    pinned_ids: Vec<i64>,
    include_vectors: bool,
}

/// `corpus.rebuild`: rebuild the book corpus.
pub async fn rebuild(params: &Option<Value>, ctx: &MethodContext) -> Result<Value, RpcError> {
    let parsed: CorpusRebuildParams = parse_params(params, "corpus.rebuild")?;
    let call = RebuildCall {
        library: parsed.library,
        only: parsed.book,
        include_vectors: parsed.include_vectors,
        stale_only: parsed.stale_only,
        dry_run: parsed.dry_run,
        yes: parsed.yes,
        plan_id: parsed.plan_id,
    };
    rebuild_kind(ctx, ItemKind::Book, "corpus.rebuild", call).await
}

/// `papers.corpus_rebuild`: rebuild the paper corpus.
pub async fn papers_rebuild(
    params: &Option<Value>,
    ctx: &MethodContext,
) -> Result<Value, RpcError> {
    let parsed: PapersCorpusRebuildParams = parse_params(params, "papers.corpus_rebuild")?;
    let call = RebuildCall {
        library: parsed.library,
        only: parsed.paper,
        include_vectors: parsed.include_vectors,
        stale_only: parsed.stale_only,
        dry_run: parsed.dry_run,
        yes: parsed.yes,
        plan_id: parsed.plan_id,
    };
    rebuild_kind(ctx, ItemKind::Paper, "papers.corpus_rebuild", call).await
}

async fn rebuild_kind(
    ctx: &MethodContext,
    kind: ItemKind,
    method: &'static str,
    call: RebuildCall,
) -> Result<Value, RpcError> {
    require_yes(method, call.yes, call.dry_run)?;

    if call.dry_run {
        return rebuild_dry_run(ctx, kind, method, call).await;
    }
    match call.plan_id {
        Some(id) => run_execute_from_plan(ctx, kind, method, id, call.library.as_str()).await,
        None => Err(RpcError::new(
            INVALID_PARAMS,
            format!(
                "{method}: plan_id required on execute; call with dry_run=true first and \
                 present the returned plan_id"
            ),
        )),
    }
}

async fn rebuild_dry_run(
    ctx: &MethodContext,
    kind: ItemKind,
    method: &'static str,
    call: RebuildCall,
) -> Result<Value, RpcError> {
    let handle = ctx
        .registry
        .get(call.library.as_str())
        .map_err(registry_err)?;
    let cfg = handle.cfg_arc();
    let library_name = handle.name().to_string();
    let registry = ctx.plan_registry.clone();
    let include_vectors = call.include_vectors;
    let only = call.only;
    let stale_only = call.stale_only;
    run_dry_run(&handle, async move || {
        let report = rebuild::plan_rebuild(&cfg, kind, only, stale_only)
            .map_err(|e| handler_err(method, e))?;
        let registered = RegisteredRebuildPlan {
            pinned_ids: report.rebuilt.clone(),
            include_vectors,
        };
        let plan_id = registry
            .register(method, library_name, &registered)
            .map_err(|e| RpcError::new(INTERNAL_ERROR, format!("register plan: {e}")))?;
        Ok(json!({
            "plan_id": plan_id.as_str(),
            "rebuilt": report.rebuilt,
            "missing_envelope": report.missing_envelope,
            "mismatched": report.mismatched,
            "failed": report
                .failed
                .iter()
                .map(|(id, err)| json!({ "intake_id": id, "error": err }))
                .collect::<Vec<_>>(),
        }))
    })
    .await
}

async fn run_execute_from_plan(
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
        let plan: RegisteredRebuildPlan = serde_json::from_slice(&payload)
            .map_err(|e| RpcError::new(INTERNAL_ERROR, format!("decode plan payload: {e}")))?;
        Ok(JobOp::CorpusRebuild(CorpusRebuildJob {
            pinned_ids: plan.pinned_ids,
            include_vectors: plan.include_vectors,
        }))
    })
}

/// The report of a rebuild's execute leg, as its job's `result` reads:
/// the plan's classification, and the stamp or the re-embed that
/// followed it.
pub(super) fn execute_reply(o: &ExecuteRebuildOutcome) -> Value {
    let mut v = json!({
        "rebuilt": o.report.rebuilt,
        "missing_envelope": o.report.missing_envelope,
        "mismatched": o.report.mismatched,
        "failed": o.report
            .failed
            .iter()
            .map(|(id, err)| json!({ "intake_id": id, "error": err }))
            .collect::<Vec<_>>(),
    });
    if let Some(stamped) = o.stamped_from_existing_chunks {
        v["stamped_from_existing_chunks"] = json!(stamped);
    }
    if let Some(re) = &o.reembed {
        v["reembedded_intakes"] = json!(re.intakes);
        v["reembedded_chunks"] = json!(re.chunks_written);
    }
    v
}

routed_params!(CorpusRebuildParams, PapersCorpusRebuildParams);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn params_round_trip_with_plan_id() {
        let parsed: CorpusRebuildParams = serde_json::from_value(json!({
            "include_vectors": true,
            "book": 7,
            "stale_only": true,
            "yes": true,
            "plan_id": "plan_abc",
            "library": "alpha",
        }))
        .unwrap();
        assert!(parsed.include_vectors);
        assert_eq!(parsed.book, Some(7));
        assert!(parsed.stale_only);
        assert!(parsed.yes);
        assert!(!parsed.dry_run);
        assert_eq!(parsed.plan_id.as_deref(), Some("plan_abc"));
    }

    #[test]
    fn papers_params_round_trip_with_plan_id() {
        let parsed: PapersCorpusRebuildParams = serde_json::from_value(json!({
            "include_vectors": true,
            "paper": 7,
            "stale_only": true,
            "yes": true,
            "plan_id": "plan_abc",
            "library": "alpha",
        }))
        .unwrap();
        assert!(parsed.include_vectors);
        assert_eq!(parsed.paper, Some(7));
        assert!(parsed.stale_only);
        assert!(parsed.yes);
        assert!(!parsed.dry_run);
        assert_eq!(parsed.plan_id.as_deref(), Some("plan_abc"));
    }

    #[test]
    fn params_default_to_dry_run_false_and_plan_id_none() {
        let parsed: CorpusRebuildParams =
            serde_json::from_value(json!({ "library": "alpha" })).unwrap();
        assert!(!parsed.dry_run);
        assert!(parsed.plan_id.is_none());
        let parsed: PapersCorpusRebuildParams =
            serde_json::from_value(json!({ "library": "alpha" })).unwrap();
        assert!(!parsed.dry_run);
        assert!(parsed.plan_id.is_none());
    }

    /// The execute leg's report carries the plan's buckets, then the
    /// stamp written from the stored chunks or, with `include_vectors`,
    /// the re-embed's counts, and never both.
    #[test]
    fn an_execute_reply_carries_the_stamp_or_the_reembed_that_followed() {
        let report = rebuild::RebuildReport {
            rebuilt: vec![1, 2],
            missing_envelope: vec![3],
            mismatched: vec![4],
            failed: vec![(5, "unreadable".to_string())],
        };
        let stamped = execute_reply(&ExecuteRebuildOutcome {
            report: report.clone(),
            stamped_from_existing_chunks: Some(true),
            reembed: None,
        });
        assert_eq!(
            stamped,
            json!({
                "rebuilt": [1, 2],
                "missing_envelope": [3],
                "mismatched": [4],
                "failed": [{ "intake_id": 5, "error": "unreadable" }],
                "stamped_from_existing_chunks": true,
            })
        );
        let reembedded = execute_reply(&ExecuteRebuildOutcome {
            report,
            stamped_from_existing_chunks: None,
            reembed: Some(rebuild::ReembedSummary {
                intakes: 2,
                chunks_written: 9,
            }),
        });
        assert_eq!(reembedded["reembedded_intakes"], json!(2), "{reembedded}");
        assert_eq!(reembedded["reembedded_chunks"], json!(9), "{reembedded}");
        assert!(
            reembedded.get("stamped_from_existing_chunks").is_none(),
            "{reembedded}"
        );
    }

    #[test]
    fn registered_plan_serde_round_trip() {
        let p = RegisteredRebuildPlan {
            pinned_ids: vec![1, 2, 3],
            include_vectors: true,
        };
        let bytes = serde_json::to_vec(&p).unwrap();
        let back: RegisteredRebuildPlan = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(back.pinned_ids, vec![1, 2, 3]);
        assert!(back.include_vectors);
    }
}
