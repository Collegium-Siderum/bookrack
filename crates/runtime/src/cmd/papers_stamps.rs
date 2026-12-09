// SPDX-License-Identifier: Apache-2.0

//! `bookrack papers stamps reconcile` — write this build's index stamps
//! onto a `papers_corpus.db` that carries none, or confirm the ones it
//! carries. Peer of [`crate::cmd::stamps`] for the paper pipeline.

// Parallel implementation: runtime-cmd-stamps.

use bookrack_config::Config;
use bookrack_corpus::Corpus;
use eyre::{Context, ContextCompat, Result};

use crate::cmd::stamps::StampsReconcileReport;
use crate::embed_helpers::embedder;

/// Probe the live embedder for its vector width, then write the paper
/// pipeline's index stamps onto a `papers_corpus.db` that carries none,
/// or check the ones it carries. Returns the stamps the corpus now
/// carries; a corpus stamped with other values fails with the stamp
/// mismatch.
pub async fn reconcile(
    cfg: &Config,
    daemon: &bookrack_config::DaemonConfig,
) -> Result<StampsReconcileReport> {
    let embed_cfg = crate::profile::effective_embed_config(cfg, daemon)?;
    let embedder = embedder(&embed_cfg)?;
    let probe = embedder
        .embed_batch(&[bookrack_embed::DIMENSION_PROBE_TEXT.to_string()])
        .await
        .context("probe papers embedding dimension")?;
    let dim = probe
        .first()
        .map(Vec::len)
        .context("embedder returned no vector")?;
    let stamps =
        bookrack_ops::pipeline::common::stamps::current_index_stamps(&embed_cfg.model, dim as u32);
    let corpus = Corpus::open_for_write(&cfg.papers_corpus_db()).context("open papers corpus")?;
    corpus
        .reconcile_index_stamps(&stamps)
        .context("reconcile papers index stamps")?;
    Ok(StampsReconcileReport::from(stamps))
}

#[cfg(test)]
mod tests {
    use super::*;
    use bookrack_corpus::{
        CHUNK_VERSION_KEY, EMBED_MODEL_KEY, NORMALIZE_VERSION_KEY, VECTOR_DIM_KEY,
    };
    use bookrack_test_support::EmbedStub;

    /// The paper-side report reads back from `papers_corpus.db`, not
    /// from the book corpus.
    #[tokio::test]
    async fn reconcile_reports_the_stamps_it_wrote_on_the_paper_corpus() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cfg = Config::new(dir.path().to_path_buf());
        Corpus::open_for_write(&cfg.papers_corpus_db()).expect("seed paper corpus");

        let report = reconcile(
            &cfg,
            &crate::cmd::test_fixtures::daemon_at(EmbedStub::shared().url()),
        )
        .await
        .expect("reconcile");

        assert_eq!(report.vector_dim as usize, EmbedStub::DIMENSION);
        let corpus = Corpus::open_for_write(&cfg.papers_corpus_db()).expect("reopen paper corpus");
        let stamp = |key: &str| corpus.meta_get(key).expect("read stamp");
        assert_eq!(stamp(EMBED_MODEL_KEY), Some(report.embed_model.clone()));
        assert_eq!(stamp(VECTOR_DIM_KEY), Some(report.vector_dim.to_string()));
        assert_eq!(
            stamp(CHUNK_VERSION_KEY),
            Some(report.chunk_version.to_string())
        );
        assert_eq!(
            stamp(NORMALIZE_VERSION_KEY),
            Some(report.normalize_version.to_string())
        );
    }

    /// A paper corpus stamped under another chunk version is checked
    /// before anything is written: the reconcile answers with the stamp
    /// mismatch and leaves the stamp as it was.
    #[tokio::test]
    async fn reconcile_refuses_a_corpus_stamped_under_another_chunk_version() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cfg = Config::new(dir.path().to_path_buf());
        let daemon = crate::cmd::test_fixtures::daemon_at(EmbedStub::shared().url());
        reconcile(&cfg, &daemon).await.expect("stamp the corpus");
        Corpus::open_for_write(&cfg.papers_corpus_db())
            .expect("open the corpus")
            .meta_set(CHUNK_VERSION_KEY, "0")
            .expect("move the chunk stamp");

        let err = reconcile(&cfg, &daemon)
            .await
            .expect_err("a stamped corpus is checked before it is written");

        assert!(
            err.chain().any(|cause| matches!(
                cause.downcast_ref::<bookrack_corpus::CorpusError>(),
                Some(bookrack_corpus::CorpusError::IndexStampMismatch { key, .. })
                    if *key == CHUNK_VERSION_KEY
            )),
            "{err:#}"
        );
        let corpus = Corpus::open_for_write(&cfg.papers_corpus_db()).expect("reopen the corpus");
        assert_eq!(
            corpus.meta_get(CHUNK_VERSION_KEY).expect("read the stamp"),
            Some("0".to_string())
        );
    }
}
