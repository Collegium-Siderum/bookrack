// SPDX-License-Identifier: Apache-2.0

//! The index stamps this build writes, for both pipelines, and the
//! reconcile that writes them onto a corpus that carries none.

use bookrack_config::{Config, EmbedConfig};
use bookrack_core::ItemKind;
use bookrack_corpus::{Corpus, CorpusError, IndexIdentity, IndexStamps};
use bookrack_embed::{DIMENSION_PROBE_TEXT, Embedder};
use bookrack_text::{CHUNK_VERSION, NORMALIZE_VERSION};
use eyre::{Context, ContextCompat, Result};
use serde::Serialize;

use crate::pipeline::book::IngestError;
use crate::pipeline::no_corpus;
use crate::pipeline::paper::GleanError;
use crate::reads::view::KindStores;

/// The index stamps this binary builds an index with.
///
/// The single assembly point for "what this build expects": the model
/// and vector width are runtime values the caller supplies, while the
/// chunk and normalize versions are this binary's compiled-in constants.
/// The build-side gate in the embed stage and the serve-side gate in the
/// query facade both compare against the [`IndexStamps`] this returns,
/// for a book store and a papers store alike.
pub fn current_index_stamps(embed_model: impl Into<String>, vector_dim: u32) -> IndexStamps {
    let identity = current_index_identity(embed_model);
    IndexStamps {
        embed_model: identity.embed_model,
        vector_dim,
        chunk_version: identity.chunk_version,
        normalize_version: identity.normalize_version,
    }
}

/// The part of [`current_index_stamps`] known before any vector exists:
/// the configured model and this binary's two algorithm versions.
pub fn current_index_identity(embed_model: impl Into<String>) -> IndexIdentity {
    IndexIdentity {
        embed_model: embed_model.into(),
        chunk_version: CHUNK_VERSION,
        normalize_version: NORMALIZE_VERSION,
    }
}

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
/// build's index stamps onto `kind`'s corpus when it carries none, or
/// check the ones it carries. Returns the stamps the corpus now
/// carries; a corpus stamped with other values fails with the stamp
/// mismatch and is left as it was.
///
/// A corpus failure is carried in `kind`'s pipeline error,
/// [`IngestError`] or [`GleanError`], so its classification names the
/// repair of that pipeline and not the other's.
///
/// `embed` is called once, first, for the model and the client to
/// probe. The probe is the only network call; the corpus write is
/// local.
pub async fn reconcile_stamps<E, F>(
    cfg: &Config,
    kind: ItemKind,
    embed: F,
) -> Result<StampsReconcileReport>
where
    E: Embedder,
    F: FnOnce() -> Result<(EmbedConfig, E)>,
{
    let wording = match kind {
        ItemKind::Book => &BOOK,
        ItemKind::Paper => &PAPER,
        ItemKind::Reference => return Err(no_corpus()),
    };
    let stores = KindStores::from_config(cfg, kind).ok_or_else(no_corpus)?;
    let (embed_cfg, embedder) = embed()?;
    let probe = embedder
        .embed_batch(&[DIMENSION_PROBE_TEXT.to_string()])
        .await
        .context(wording.probe)?;
    let dim = probe
        .first()
        .map(Vec::len)
        .context("embedder returned no vector")?;
    let stamps = current_index_stamps(&embed_cfg.model, dim as u32);
    let corpus = Corpus::open_for_write(&stores.corpus_db)
        .map_err(wording.corpus_error)
        .context(wording.open_corpus)?;
    corpus
        .reconcile_index_stamps(&stamps)
        .map_err(wording.corpus_error)
        .context(wording.reconcile)?;
    Ok(StampsReconcileReport::from(stamps))
}

/// The contexts one kind's reconcile wraps its failures in.
struct Wording {
    /// A failure of the dimension probe.
    probe: &'static str,
    /// A failure to open the corpus.
    open_corpus: &'static str,
    /// A failure to write or check the stamps.
    reconcile: &'static str,
    /// The kind's pipeline error a corpus failure is carried in.
    corpus_error: fn(CorpusError) -> eyre::Report,
}

const BOOK: Wording = Wording {
    probe: "probe embedding dimension",
    open_corpus: "open corpus",
    reconcile: "reconcile index stamps",
    corpus_error: |e| IngestError::Corpus(e).into(),
};

const PAPER: Wording = Wording {
    probe: "probe papers embedding dimension",
    open_corpus: "open papers corpus",
    reconcile: "reconcile papers index stamps",
    corpus_error: |e| GleanError::Corpus(e).into(),
};

#[cfg(test)]
mod tests {
    use std::future::Future;

    use bookrack_corpus::{CHUNK_VERSION_KEY, EMBED_MODEL_KEY, VECTOR_DIM_KEY};
    use bookrack_embed::Result as EmbedResult;

    use super::*;
    use crate::pipeline::test_roots::{empty_root, store_files};

    /// An embedder answering every text with one vector `width` wide.
    struct Fake {
        width: usize,
    }

    impl Embedder for Fake {
        fn embed_batch(
            &self,
            texts: &[String],
        ) -> impl Future<Output = EmbedResult<Vec<Vec<f32>>>> + Send {
            let vectors = vec![vec![0.5f32; self.width]; texts.len()];
            std::future::ready(Ok(vectors))
        }
    }

    /// An embedder answering a batch with no vector at all.
    struct Silent;

    impl Embedder for Silent {
        fn embed_batch(
            &self,
            _texts: &[String],
        ) -> impl Future<Output = EmbedResult<Vec<Vec<f32>>>> + Send {
            std::future::ready(Ok(Vec::new()))
        }
    }

    /// An embedder whose backend cannot be reached.
    struct Offline;

    impl Embedder for Offline {
        fn embed_batch(
            &self,
            _texts: &[String],
        ) -> impl Future<Output = EmbedResult<Vec<Vec<f32>>>> + Send {
            std::future::ready(Err(bookrack_embed::EmbedError::Unreachable(
                "test embedder offline".to_string(),
            )))
        }
    }

    fn embed_cfg(model: &str) -> EmbedConfig {
        EmbedConfig {
            model: model.to_string(),
            ..EmbedConfig::default()
        }
    }

    /// The reconcile stamps the corpus of the kind it names, with the
    /// width the probe answered, and leaves the other kind's corpus
    /// uncreated.
    #[tokio::test]
    async fn reconcile_stamps_only_the_kinds_corpus() {
        for (kind, other) in [
            (ItemKind::Book, ItemKind::Paper),
            (ItemKind::Paper, ItemKind::Book),
        ] {
            let (tmp, cfg) = empty_root();

            let report =
                reconcile_stamps(&cfg, kind, || Ok((embed_cfg("fake-1"), Fake { width: 4 })))
                    .await
                    .expect("reconcile");

            assert_eq!(report.vector_dim, 4, "{kind:?}");
            assert_eq!(report.embed_model, "fake-1", "{kind:?}");
            let own = KindStores::from_config(&cfg, kind).expect("stores");
            let corpus = Corpus::open_read_only(&own.corpus_db).expect("the kind's corpus");
            assert_eq!(
                corpus.meta_get(EMBED_MODEL_KEY).expect("stamp"),
                Some("fake-1".to_string()),
                "{kind:?}"
            );
            assert_eq!(
                corpus.meta_get(VECTOR_DIM_KEY).expect("stamp"),
                Some("4".to_string()),
                "{kind:?}"
            );
            assert_eq!(
                corpus.meta_get(CHUNK_VERSION_KEY).expect("stamp"),
                Some(report.chunk_version.to_string()),
                "{kind:?}"
            );
            let theirs = KindStores::from_config(&cfg, other).expect("stores");
            assert!(
                !theirs.corpus_db.exists(),
                "{kind:?}: the reconcile created {:?}",
                store_files(tmp.path())
            );
        }
    }

    /// A probe the backend does not answer fails before any corpus is
    /// opened, under the context that names the kind's probe.
    #[tokio::test]
    async fn a_failed_probe_names_the_kinds_probe_and_creates_no_store() {
        for (kind, context) in [
            (ItemKind::Book, "probe embedding dimension"),
            (ItemKind::Paper, "probe papers embedding dimension"),
        ] {
            let (tmp, cfg) = empty_root();

            let err = reconcile_stamps(&cfg, kind, || Ok((embed_cfg("fake-1"), Offline)))
                .await
                .expect_err("an unreachable backend has no width to stamp");

            assert_eq!(err.to_string(), context, "{kind:?}: {err:#}");
            assert!(
                err.chain()
                    .any(|cause| cause.downcast_ref::<bookrack_embed::EmbedError>().is_some()),
                "{kind:?}: {err:#}"
            );
            assert!(
                store_files(tmp.path()).is_empty(),
                "{kind:?}: a failed probe created {:?}",
                store_files(tmp.path())
            );
        }
    }

    /// A probe answered with no vector fails before any corpus is
    /// opened.
    #[tokio::test]
    async fn a_probe_with_no_vector_creates_no_store() {
        for kind in [ItemKind::Book, ItemKind::Paper] {
            let (tmp, cfg) = empty_root();

            let err = reconcile_stamps(&cfg, kind, || Ok((embed_cfg("fake-1"), Silent)))
                .await
                .expect_err("a probe with no vector has no width to stamp");

            assert!(
                err.to_string().contains("embedder returned no vector"),
                "{kind:?}: {err:#}"
            );
            assert!(
                store_files(tmp.path()).is_empty(),
                "{kind:?}: a failed probe created {:?}",
                store_files(tmp.path())
            );
        }
    }

    /// A reconcile refused by the kind's corpus — stamped under another
    /// chunk version, or written at another schema — is classified with
    /// the repair of that kind's pipeline, and not the other kind's.
    #[tokio::test]
    async fn a_refused_reconcile_names_its_own_kinds_repair() {
        for (kind, reset, other_reset, rebuild, other_rebuild) in [
            (
                ItemKind::Book,
                "`bookrack vectors reset --library <name>`",
                "`bookrack papers vectors reset",
                "`bookrack corpus rebuild --library <name>`",
                "`bookrack papers corpus rebuild",
            ),
            (
                ItemKind::Paper,
                "`bookrack papers vectors reset --library <name>`",
                "`bookrack vectors reset",
                "`bookrack papers corpus rebuild --library <name>`",
                "`bookrack corpus rebuild",
            ),
        ] {
            for (key, value, own, other) in [
                (CHUNK_VERSION_KEY, "0", reset, other_reset),
                ("schema_version", "999", rebuild, other_rebuild),
            ] {
                let (_tmp, cfg) = empty_root();
                let fake = || Ok((embed_cfg("fake-1"), Fake { width: 4 }));
                reconcile_stamps(&cfg, kind, fake)
                    .await
                    .expect("stamp the corpus");
                let corpus_db = KindStores::from_config(&cfg, kind)
                    .expect("stores")
                    .corpus_db;
                Corpus::open_for_write(&corpus_db)
                    .expect("open the corpus")
                    .meta_set(key, value)
                    .expect("move the stamp");

                let err = reconcile_stamps(&cfg, kind, fake)
                    .await
                    .expect_err("the corpus refuses the reconcile");

                let classified = crate::error_class::classify_report(&err)
                    .unwrap_or_else(|| panic!("{kind:?} {key}: unclassified: {err:#}"));
                let hint = classified.problem.data.hint.unwrap_or_default();
                assert!(
                    hint.contains(own) && !hint.contains(other),
                    "{kind:?} {key}: the hint names another kind's repair: {hint}"
                );
            }
        }
    }

    #[test]
    fn current_index_stamps_carries_the_pinned_chunk_and_normalize_versions() {
        let stamps = current_index_stamps("qwen3-embedding:0.6b", 1024);
        assert_eq!(stamps.embed_model, "qwen3-embedding:0.6b");
        assert_eq!(stamps.vector_dim, 1024);
        // Literal values, not the constants the function copies: the
        // stamps drive index invalidation, so a version bump must fail
        // here and be acknowledged by updating the pinned numbers.
        assert_eq!(stamps.chunk_version, 1);
        assert_eq!(stamps.normalize_version, 1);
    }

    #[test]
    fn current_index_identity_carries_the_pinned_chunk_and_normalize_versions() {
        let identity = current_index_identity("qwen3-embedding:0.6b");
        assert_eq!(identity.embed_model, "qwen3-embedding:0.6b");
        assert_eq!(identity.chunk_version, 1);
        assert_eq!(identity.normalize_version, 1);
    }
}
