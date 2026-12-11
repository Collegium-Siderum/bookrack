// SPDX-License-Identifier: Apache-2.0

//! `stamps.reconcile` and `papers.stamps_reconcile` JSON-RPC handlers.
//!
//! One body serves both kinds, given the [`ItemKind`] and the method
//! name; both methods take the same params.

use bookrack_core::ItemKind;
use bookrack_ops::pipeline::common::stamps::reconcile_stamps;
use serde::Deserialize;
use serde_json::Value;

use super::{MethodContext, ok_reply, parse_params, run_write};
use crate::control::error_map::handler_err;
use crate::control::error_map::registry_err;
use crate::control::jsonrpc::RpcError;
use crate::embed_helpers::effective_embedder;

/// Which library's stamps to reconcile.
#[derive(Debug, Default, Deserialize)]
pub struct ReconcileParams {
    /// The library this call acts on.
    library: String,
}

/// `stamps.reconcile`: the book corpus.
pub async fn reconcile(params: &Option<Value>, ctx: &MethodContext) -> Result<Value, RpcError> {
    let parsed: ReconcileParams = parse_params(params, "stamps.reconcile")?;
    reconcile_kind(ctx, ItemKind::Book, "stamps.reconcile", parsed.library).await
}

/// `papers.stamps_reconcile`: the paper corpus.
pub async fn papers_reconcile(
    params: &Option<Value>,
    ctx: &MethodContext,
) -> Result<Value, RpcError> {
    let parsed: ReconcileParams = parse_params(params, "papers.stamps.reconcile")?;
    reconcile_kind(
        ctx,
        ItemKind::Paper,
        "papers.stamps_reconcile",
        parsed.library,
    )
    .await
}

async fn reconcile_kind(
    ctx: &MethodContext,
    kind: ItemKind,
    method: &'static str,
    library: String,
) -> Result<Value, RpcError> {
    let handle = ctx.registry.get(library.as_str()).map_err(registry_err)?;
    let cfg = handle.cfg_arc();
    let daemon = std::sync::Arc::clone(&ctx.daemon_config);
    run_write(ctx, &handle, async move |_session| {
        let report = reconcile_stamps(&cfg, kind, || effective_embedder(&cfg, &daemon))
            .await
            .map_err(|e| handler_err(method, e))?;
        ok_reply(&report)
    })
    .await
}

routed_params!(ReconcileParams);

#[cfg(test)]
mod tests {
    use super::*;
    use bookrack_config::Config;
    use bookrack_corpus::{
        CHUNK_VERSION_KEY, Corpus, EMBED_MODEL_KEY, NORMALIZE_VERSION_KEY, VECTOR_DIM_KEY,
    };
    use bookrack_ops::reads::view::KindStores;
    use bookrack_test_support::EmbedStub;

    use crate::cmd::test_fixtures::daemon_at;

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
