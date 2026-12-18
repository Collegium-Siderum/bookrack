// SPDX-License-Identifier: Apache-2.0

//! `stamps.reconcile` and `papers.stamps_reconcile` JSON-RPC handlers.
//!
//! The call does not run the reconcile: it queues it as a maintenance
//! job on the library's side through
//! [`super::maintenance::enqueue_maintenance_job`] and answers with the
//! job's id. The queue worker runs the job in turn, and its `result` is
//! the [`StampsReconcileReport`] the reconcile returned.
//!
//! One body serves both kinds, given the [`ItemKind`] and the method
//! name; both methods take the same params.
//!
//! [`StampsReconcileReport`]: bookrack_ops::pipeline::common::stamps::StampsReconcileReport

use bookrack_core::ItemKind;
use bookrack_core::queue::JobOp;
use serde::Deserialize;
use serde_json::Value;

use super::maintenance::enqueue_maintenance_job;
use super::{MethodContext, parse_params};
use crate::control::error_map::registry_err;
use crate::control::jsonrpc::RpcError;

/// Which library's stamps to reconcile.
#[derive(Debug, Default, Deserialize)]
pub struct ReconcileParams {
    /// The library this call acts on.
    library: String,
}

/// `stamps.reconcile`: the book corpus.
pub async fn reconcile(params: &Option<Value>, ctx: &MethodContext) -> Result<Value, RpcError> {
    reconcile_kind(params, ctx, ItemKind::Book, "stamps.reconcile").await
}

/// `papers.stamps_reconcile`: the paper corpus.
pub async fn papers_reconcile(
    params: &Option<Value>,
    ctx: &MethodContext,
) -> Result<Value, RpcError> {
    reconcile_kind(params, ctx, ItemKind::Paper, "papers.stamps_reconcile").await
}

/// The body both methods share. `method` is the name the call was
/// served as; a params refusal and a refusal to queue are worded with
/// it.
async fn reconcile_kind(
    params: &Option<Value>,
    ctx: &MethodContext,
    kind: ItemKind,
    method: &'static str,
) -> Result<Value, RpcError> {
    let ReconcileParams { library } = parse_params(params, method)?;
    let handle = ctx.registry.get(library.as_str()).map_err(registry_err)?;
    enqueue_maintenance_job(ctx, handle.name(), kind, method, || {
        Ok(JobOp::StampsReconcile)
    })
}

routed_params!(ReconcileParams);

#[cfg(test)]
mod tests {
    use super::*;
    use bookrack_config::Config;
    use bookrack_corpus::{
        CHUNK_VERSION_KEY, Corpus, EMBED_MODEL_KEY, NORMALIZE_VERSION_KEY, VECTOR_DIM_KEY,
    };
    use bookrack_ops::pipeline::common::stamps::reconcile_stamps;
    use bookrack_ops::reads::view::KindStores;
    use bookrack_test_support::EmbedStub;

    use crate::cmd::test_fixtures::daemon_at;
    use crate::embed_helpers::effective_embedder;

    /// The report is what landed on the kind's corpus: each field reads
    /// back from the stamp it names, and the width is the one the
    /// embedder answered the probe with.
    #[tokio::test]
    async fn reconcile_reports_the_stamps_it_wrote() {
        for kind in [ItemKind::Book, ItemKind::Paper] {
            let dir = tempfile::tempdir().expect("tempdir");
            let cfg = Config::new(dir.path().to_path_buf());
            let corpus_db = KindStores::from_config(&cfg, kind)
                .expect("a kind with stores")
                .corpus_db;
            Corpus::open_for_write(&corpus_db).expect("seed corpus");
            let daemon = daemon_at(EmbedStub::shared().url());

            let report = reconcile_stamps(&cfg, kind, || effective_embedder(&cfg, &daemon))
                .await
                .expect("reconcile");

            assert_eq!(report.vector_dim as usize, EmbedStub::DIMENSION, "{kind:?}");
            let corpus = Corpus::open_for_write(&corpus_db).expect("reopen corpus");
            let stamp = |key: &str| corpus.meta_get(key).expect("read stamp");
            assert_eq!(
                stamp(EMBED_MODEL_KEY),
                Some(report.embed_model.clone()),
                "{kind:?}"
            );
            assert_eq!(
                stamp(VECTOR_DIM_KEY),
                Some(report.vector_dim.to_string()),
                "{kind:?}"
            );
            assert_eq!(
                stamp(CHUNK_VERSION_KEY),
                Some(report.chunk_version.to_string()),
                "{kind:?}"
            );
            assert_eq!(
                stamp(NORMALIZE_VERSION_KEY),
                Some(report.normalize_version.to_string()),
                "{kind:?}"
            );
        }
    }

    /// A corpus stamped under another chunk version is checked before
    /// anything is written: the reconcile answers with the stamp
    /// mismatch and leaves the stamp as it was.
    #[tokio::test]
    async fn reconcile_refuses_a_corpus_stamped_under_another_chunk_version() {
        for kind in [ItemKind::Book, ItemKind::Paper] {
            let dir = tempfile::tempdir().expect("tempdir");
            let cfg = Config::new(dir.path().to_path_buf());
            let corpus_db = KindStores::from_config(&cfg, kind)
                .expect("a kind with stores")
                .corpus_db;
            let daemon = daemon_at(EmbedStub::shared().url());
            reconcile_stamps(&cfg, kind, || effective_embedder(&cfg, &daemon))
                .await
                .expect("stamp the corpus");
            Corpus::open_for_write(&corpus_db)
                .expect("open the corpus")
                .meta_set(CHUNK_VERSION_KEY, "0")
                .expect("move the chunk stamp");

            let err = reconcile_stamps(&cfg, kind, || effective_embedder(&cfg, &daemon))
                .await
                .expect_err("a stamped corpus is checked before it is written");

            assert!(
                err.chain().any(|cause| matches!(
                    cause.downcast_ref::<bookrack_corpus::CorpusError>(),
                    Some(bookrack_corpus::CorpusError::IndexStampMismatch { key, .. })
                        if *key == CHUNK_VERSION_KEY
                )),
                "{kind:?}: {err:#}"
            );
            let corpus = Corpus::open_for_write(&corpus_db).expect("reopen the corpus");
            assert_eq!(
                corpus.meta_get(CHUNK_VERSION_KEY).expect("read the stamp"),
                Some("0".to_string()),
                "{kind:?}"
            );
        }
    }
}
