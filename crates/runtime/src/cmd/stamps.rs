// SPDX-License-Identifier: Apache-2.0

//! `bookrack stamps reconcile` — write this build's index stamps onto
//! a corpus that carries none, or confirm the ones it carries. A corpus
//! stamped with other values is refused and left as it was.

// Parallel implementation: runtime-cmd-stamps.

use bookrack_config::Config;
use bookrack_corpus::{Corpus, IndexStamps};
use eyre::{Context, ContextCompat, Result};
use serde::Serialize;

use crate::embed_helpers::embedder;

/// The index stamps a reconcile wrote onto the corpus.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StampsReconcileReport {
    /// The embedding model the stamps name.
    pub embed_model: String,
    /// The vector width the live embedder answered with.
    pub vector_dim: u32,
    /// The chunking-behaviour version this build plans with.
    pub chunk_version: u32,
    /// The normalization version this build hashes with.
    pub normalize_version: u32,
}

impl From<IndexStamps> for StampsReconcileReport {
    fn from(stamps: IndexStamps) -> Self {
        StampsReconcileReport {
            embed_model: stamps.embed_model,
            vector_dim: stamps.vector_dim,
            chunk_version: stamps.chunk_version,
            normalize_version: stamps.normalize_version,
        }
    }
}

/// Probe the live embedder for its vector width, then write this
/// build's index stamps onto a book corpus that carries none, or check
/// the ones it carries. Returns the stamps the corpus now carries; a
/// corpus stamped with other values fails with the stamp mismatch.
pub async fn reconcile(
    cfg: &Config,
    daemon: &bookrack_config::DaemonConfig,
) -> Result<StampsReconcileReport> {
    let embed_cfg = crate::profile::effective_embed_config(cfg, daemon)?;
    let embedder = embedder(&embed_cfg)?;
    // Probe the embedder once for its current vector dimension. The
    // probe is the only network call this command makes; the corpus
    // write happens locally.
    let probe = embedder
        .embed_batch(&[bookrack_embed::DIMENSION_PROBE_TEXT.to_string()])
        .await
        .context("probe embedding dimension")?;
    let dim = probe
        .first()
        .map(Vec::len)
        .context("embedder returned no vector")?;
    let stamps =
        bookrack_ops::pipeline::common::stamps::current_index_stamps(&embed_cfg.model, dim as u32);
    let corpus = Corpus::open_for_write(&cfg.corpus_db()).context("open corpus")?;
    corpus
        .reconcile_index_stamps(&stamps)
        .context("reconcile index stamps")?;
    Ok(StampsReconcileReport::from(stamps))
}

#[cfg(test)]
mod tests {
    use super::*;
    use bookrack_corpus::{
        CHUNK_VERSION_KEY, EMBED_MODEL_KEY, NORMALIZE_VERSION_KEY, VECTOR_DIM_KEY,
    };
    use bookrack_test_support::EmbedStub;

    /// The report is what landed on the corpus: each field reads back
    /// from the stamp it names, and the width is the one the embedder
    /// answered the probe with.
    #[tokio::test]
    async fn reconcile_reports_the_stamps_it_wrote() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cfg = Config::new(dir.path().to_path_buf());
        Corpus::open_for_write(&cfg.corpus_db()).expect("seed corpus");

        let report = reconcile(
            &cfg,
            &crate::cmd::test_fixtures::daemon_at(EmbedStub::shared().url()),
        )
        .await
        .expect("reconcile");

        assert_eq!(report.vector_dim as usize, EmbedStub::DIMENSION);
        let corpus = Corpus::open_for_write(&cfg.corpus_db()).expect("reopen corpus");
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

    /// A book corpus stamped under another chunk version is checked
    /// before anything is written: the reconcile answers with the stamp
    /// mismatch and leaves the stamp as it was.
    #[tokio::test]
    async fn reconcile_refuses_a_corpus_stamped_under_another_chunk_version() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cfg = Config::new(dir.path().to_path_buf());
        let daemon = crate::cmd::test_fixtures::daemon_at(EmbedStub::shared().url());
        reconcile(&cfg, &daemon).await.expect("stamp the corpus");
        Corpus::open_for_write(&cfg.corpus_db())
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
        let corpus = Corpus::open_for_write(&cfg.corpus_db()).expect("reopen the corpus");
        assert_eq!(
            corpus.meta_get(CHUNK_VERSION_KEY).expect("read the stamp"),
            Some("0".to_string())
        );
    }
}
