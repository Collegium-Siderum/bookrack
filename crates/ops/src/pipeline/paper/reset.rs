// SPDX-License-Identifier: Apache-2.0

//! Paper-side reset+rechunk. Peer of `crate::pipeline::book::reset` for the
//! paper pipeline: drops the chunks table, demotes every `Embedded`
//! paper intake to `Extracted`, then re-chunks the abstract leaf of
//! each one under the current [`bookrack_text::CHUNK_VERSION`] and re-embeds it under
//! the active embedder. A paper with no abstract leaf is brought back to
//! `Embedded` with no rows, as its glean left it.

// Parallel implementation: pipeline-reset.

use std::path::Path;
use std::time::Instant;

use bookrack_catalog::{Catalog, IntakeStatus};
use bookrack_config::EmbedConfig;
use bookrack_core::{ItemKind, PartitionIdx};
use bookrack_corpus::Corpus;
use bookrack_embed::Embedder;
use bookrack_vectors::ChunkStore;

use bookrack_text::{ChunkLeaf, plan_chunks};

use crate::pipeline::common::embed::{EmbedSource, embed_chunks};
use crate::pipeline::common::reset::{ResetFailed, ResetStage};
use crate::pipeline::common::trail::audit_as;
use crate::pipeline::paper::{ChunkParams, GleanError, Result, abstract_anchor, new_run_id};

/// What one [`reset_and_rechunk`] call produced.
#[derive(Debug, Clone, Default)]
pub struct ResetReport {
    /// Intakes brought back to `Embedded` under the new model. A paper
    /// with no abstract leaf counts here with no rows written.
    pub intakes_reembedded: usize,
    /// Total chunk rows written across all re-embedded intakes.
    pub chunks_written: usize,
    /// Intakes with no corpus tree to re-chunk from. Their catalog
    /// status is left at `Extracted` so a follow-up can pick them up.
    pub skipped_empty: Vec<i64>,
}

/// Drop `lancedb_papers`'s chunks table, demote every `Embedded`
/// paper intake to `Extracted`, then re-chunk and re-embed each from
/// its abstract leaf in `papers_corpus`.
///
/// The abstract leaf is recognised by its anchor, not by its position:
/// a paper with no abstract starts its tree with body text at the same
/// position. Such a paper plans no chunks and ends at `Embedded` with
/// no rows, the state `glean_paper` leaves it in. Only an intake with
/// no tree at all is left at `Extracted`.
///
/// On `resume = false`:
///   1. clears the corpus `index_meta` stamps,
///   2. drops the LanceDB chunks table and removes the
///      `vectors_meta.json` sidecar,
///   3. demotes every `Embedded` intake to `Extracted`,
///   4. enters the build phase.
///
/// On `resume = true` the destructive steps 1-3 are skipped. The build
/// phase picks whatever `Extracted` intakes remain, meant for the case
/// where an earlier reset was interrupted mid-build.
///
/// A failure names the stage it stopped in. One while clearing (steps
/// 1-3) can leave the side cleared in part with no intake at
/// `Extracted`, so only a call with `resume = false` finishes it; one
/// while rebuilding is finished by a call with `resume = true`.
pub async fn reset_and_rechunk<E: Embedder>(
    catalog: &Catalog,
    corpus: &mut Corpus,
    lancedb_dir: &Path,
    embedder: &E,
    cfg: &EmbedConfig,
    resume: bool,
) -> std::result::Result<ResetReport, ResetFailed<GleanError>> {
    if !resume {
        clear(catalog, corpus, lancedb_dir)
            .await
            .map_err(|e| ResetStage::Clearing.failed(e))?;
    }
    rebuild(catalog, corpus, lancedb_dir, embedder, cfg)
        .await
        .map_err(|e| ResetStage::Rebuilding.failed(e))
}

/// Steps 1-3 of [`reset_and_rechunk`]: clear the stamps, drop the
/// chunks table and its sidecar, and demote every `Embedded` intake.
async fn clear(catalog: &Catalog, corpus: &Corpus, lancedb_dir: &Path) -> Result<()> {
    corpus.clear_index_stamps()?;
    ChunkStore::drop_chunks_table(lancedb_dir).await?;
    let embedded: Vec<i64> = catalog
        .intakes_with_status(bookrack_core::ItemKind::Paper, IntakeStatus::Embedded)?
        .into_iter()
        .map(|i| i.intake_id)
        .collect();
    for id in embedded {
        catalog.set_intake_status(ItemKind::Paper, id, IntakeStatus::Extracted)?;
    }
    Ok(())
}

/// Step 4 of [`reset_and_rechunk`]: re-chunk and re-embed every intake
/// at `Extracted`.
async fn rebuild<E: Embedder>(
    catalog: &Catalog,
    corpus: &Corpus,
    lancedb_dir: &Path,
    embedder: &E,
    cfg: &EmbedConfig,
) -> Result<ResetReport> {
    let mut report = ResetReport::default();
    let targets =
        catalog.intakes_with_status(bookrack_core::ItemKind::Paper, IntakeStatus::Extracted)?;
    let chunk_params = ChunkParams::default();
    let run_id = new_run_id("reset");

    for intake in targets {
        let intake_id = intake.intake_id;
        let sha = intake.source_sha256.as_str();
        let work_root = PartitionIdx::new(intake_id).root();
        let work_root_raw = work_root.get();

        // With no tree there is nothing to re-chunk from: the intake
        // stays at `Extracted` for a follow-up once the tree is rebuilt.
        if corpus.get_node(work_root)?.is_none() {
            report.skipped_empty.push(intake_id);
            continue;
        }

        let started = Instant::now();
        // The abstract leaf, when the paper has one, is the leaf at toc
        // position 0 and carries the abstract anchor. A first leaf
        // without that anchor is body text, a heading, or a caption of
        // a paper with no abstract: it plans no chunks, and the paper
        // ends at `Embedded` with no rows, as `glean_paper` leaves it.
        let anchor = abstract_anchor(intake_id);
        let leaves = corpus.leaves_in_doc_span(work_root, 0, 0, 1)?;
        let plans = match leaves.first() {
            Some(leaf) if leaf.stable_anchor.as_deref() == Some(anchor.as_str()) => plan_chunks(
                &[ChunkLeaf {
                    node_id: leaf.node_id,
                    parent_id: None,
                    text: leaf.text_content.as_deref().unwrap_or_default(),
                }],
                &chunk_params,
            ),
            _ => Vec::new(),
        };
        audit_as(
            catalog,
            "glean-reset",
            &run_id,
            sha,
            Some(work_root_raw),
            "chunk",
            "chunk",
            "ok",
            started,
            Some(format!(r#"{{"chunks":{}}}"#, plans.len())),
            None,
        );

        // An empty plan list returns an empty run without touching a
        // store, so a paper with no abstract is audited as its glean was.
        let started = Instant::now();
        let embed_run = match embed_chunks(
            &plans,
            EmbedSource::Recompute,
            embedder,
            corpus,
            lancedb_dir,
            cfg,
        )
        .await
        .map_err(GleanError::from)
        {
            Ok(run) => run,
            Err(e) => {
                audit_as(
                    catalog,
                    "glean-reset",
                    &run_id,
                    sha,
                    Some(work_root_raw),
                    "embed",
                    "embed",
                    "fail",
                    started,
                    None,
                    Some(&e.to_string()),
                );
                return Err(e);
            }
        };
        audit_as(
            catalog,
            "glean-reset",
            &run_id,
            sha,
            Some(work_root_raw),
            "embed",
            "embed",
            "ok",
            started,
            Some(format!(
                r#"{{"chunks":{},"reused":{}}}"#,
                embed_run.chunks_written, embed_run.chunks_reused
            )),
            None,
        );
        // The item's state names the model its rows are now under, so a
        // resubmit under that model is judged up to date.
        catalog.record_reembedded(work_root_raw, &cfg.model, &catalog.now_iso()?)?;
        catalog.set_intake_status(ItemKind::Paper, intake_id, IntakeStatus::Embedded)?;
        report.intakes_reembedded += 1;
        report.chunks_written += embed_run.chunks_written;
    }

    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Future;

    use bookrack_catalog::NewIntake;
    use bookrack_corpus::{EMBED_MODEL_KEY, VECTOR_DIM_KEY};
    use bookrack_embed::{EmbedError, Result as EmbedResult};
    use bookrack_extract::{Block, BlockKind};
    use bookrack_vectors::ChunkReader;

    use crate::pipeline::paper::{GleanError, build_structure};

    /// A fake embedder returning constant vectors of `dim` length whose
    /// second slot carries `generation`, so tests can tell rewrites
    /// apart from leftovers.
    struct Fake {
        dim: usize,
        generation: u8,
    }

    impl Embedder for Fake {
        fn embed_batch(
            &self,
            texts: &[String],
        ) -> impl Future<Output = EmbedResult<Vec<Vec<f32>>>> + Send {
            let n = texts.len();
            let dim = self.dim;
            let generation = self.generation;
            async move {
                Ok((0..n)
                    .map(|_| {
                        let mut v = vec![0.25f32; dim];
                        v[1] = generation as f32;
                        v
                    })
                    .collect())
            }
        }
    }

    /// A fake embedder that always fails, forcing the abort path.
    struct Offline;

    impl Embedder for Offline {
        fn embed_batch(
            &self,
            _texts: &[String],
        ) -> impl Future<Output = EmbedResult<Vec<Vec<f32>>>> + Send {
            std::future::ready(Err(EmbedError::Unreachable(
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

    const ABSTRACT: &str = "Synthetic abstract prose, long enough for the \
         chunk planner to emit at least one span for the embed step.";

    const BODY: &str = "Synthetic body prose opening a paper that carries no \
         abstract, long enough for the chunk planner to emit a span.";

    /// Seed one paper intake to `Embedded` through the production write
    /// path: real structure build, real chunk plan, real embed+write.
    async fn seed_embedded(
        catalog: &mut Catalog,
        corpus: &mut Corpus,
        lancedb_dir: &Path,
        sha: &str,
        dim: usize,
    ) -> i64 {
        let intake_id = catalog
            .register_intake(
                ItemKind::Paper,
                &NewIntake::new(sha.to_string()).format("pdf".to_string()),
            )
            .expect("register")
            .intake()
            .intake_id;
        let result =
            build_structure(corpus, intake_id, Some(ABSTRACT.to_string()), &[]).expect("structure");
        let leaf_id = result.leaf_node_id.expect("abstract leaf");
        let plans = plan_chunks(
            &[ChunkLeaf {
                node_id: leaf_id,
                parent_id: None,
                text: ABSTRACT,
            }],
            &ChunkParams::default(),
        );
        assert!(!plans.is_empty(), "seed needs at least one chunk plan");
        let written = embed_chunks(
            &plans,
            EmbedSource::Recompute,
            &Fake { dim, generation: 1 },
            corpus,
            lancedb_dir,
            &embed_cfg("old-model"),
        )
        .await
        .expect("embed")
        .chunks_written;
        assert!(written > 0);
        catalog
            .set_intake_status(ItemKind::Paper, intake_id, IntakeStatus::Embedded)
            .expect("status");
        intake_id
    }

    async fn partition_tags(lancedb_dir: &Path, intake_id: i64) -> Vec<f32> {
        let store = ChunkReader::open(lancedb_dir)
            .await
            .expect("open reader")
            .expect("chunks table");
        store
            .scan_partition(PartitionIdx::new(intake_id))
            .await
            .expect("scan")
            .iter()
            .map(|row| row.vector[1])
            .collect()
    }

    fn status_of(catalog: &Catalog, intake_id: i64) -> IntakeStatus {
        catalog
            .intake_by_id(intake_id)
            .expect("by id")
            .expect("row")
            .status
    }

    #[tokio::test]
    async fn reset_swaps_the_stamps_demotes_and_rebuilds_to_embedded() {
        const OLD_DIM: usize = 4;
        const NEW_DIM: usize = 8;
        let dir = tempfile::tempdir().expect("tempdir");
        let mut corpus = Corpus::open_in_memory().expect("corpus");
        let mut catalog = Catalog::open_in_memory().expect("catalog");
        let a = seed_embedded(&mut catalog, &mut corpus, dir.path(), "sha-a", OLD_DIM).await;
        let b = seed_embedded(&mut catalog, &mut corpus, dir.path(), "sha-b", OLD_DIM).await;
        assert_eq!(
            corpus.meta_get(VECTOR_DIM_KEY).expect("get"),
            Some(OLD_DIM.to_string())
        );

        let report = reset_and_rechunk(
            &catalog,
            &mut corpus,
            dir.path(),
            &Fake {
                dim: NEW_DIM,
                generation: 9,
            },
            &embed_cfg("new-model"),
            false,
        )
        .await
        .expect("reset");

        assert_eq!(report.intakes_reembedded, 2);
        assert!(report.chunks_written > 0);
        assert!(report.skipped_empty.is_empty());
        // Stamps reflect the new model and dimension.
        assert_eq!(
            corpus.meta_get(EMBED_MODEL_KEY).expect("get"),
            Some("new-model".to_string())
        );
        assert_eq!(
            corpus.meta_get(VECTOR_DIM_KEY).expect("get"),
            Some(NEW_DIM.to_string())
        );
        // The rows were rewritten under the new generation and every
        // intake landed back at Embedded.
        for id in [a, b] {
            assert!(
                partition_tags(dir.path(), id)
                    .await
                    .iter()
                    .all(|&t| t == 9.0)
            );
            assert_eq!(status_of(&catalog, id), IntakeStatus::Embedded);
        }
    }

    #[tokio::test]
    async fn reset_aborts_on_embed_failure_and_resume_finishes_the_run() {
        const DIM: usize = 4;
        let dir = tempfile::tempdir().expect("tempdir");
        let mut corpus = Corpus::open_in_memory().expect("corpus");
        let mut catalog = Catalog::open_in_memory().expect("catalog");
        let a = seed_embedded(&mut catalog, &mut corpus, dir.path(), "sha-a", DIM).await;
        let b = seed_embedded(&mut catalog, &mut corpus, dir.path(), "sha-b", DIM).await;

        let err = reset_and_rechunk(
            &catalog,
            &mut corpus,
            dir.path(),
            &Offline,
            &embed_cfg("new-model"),
            false,
        )
        .await
        .expect_err("offline embedder must abort the build phase");
        assert!(matches!(err.error, GleanError::Embed(_)), "got {err:?}");
        assert_eq!(err.stage, ResetStage::Rebuilding, "{err:?}");
        // The destructive legs ran before the abort: both intakes sit
        // demoted at Extracted.
        assert_eq!(status_of(&catalog, a), IntakeStatus::Extracted);
        assert_eq!(status_of(&catalog, b), IntakeStatus::Extracted);

        // Resume finishes the interrupted run without re-dropping.
        let report = reset_and_rechunk(
            &catalog,
            &mut corpus,
            dir.path(),
            &Fake {
                dim: DIM,
                generation: 5,
            },
            &embed_cfg("new-model"),
            true,
        )
        .await
        .expect("resume");
        assert_eq!(report.intakes_reembedded, 2);
        for id in [a, b] {
            assert!(
                partition_tags(dir.path(), id)
                    .await
                    .iter()
                    .all(|&t| t == 5.0)
            );
            assert_eq!(status_of(&catalog, id), IntakeStatus::Embedded);
        }
    }

    #[tokio::test]
    async fn resume_on_a_clean_library_is_a_noop() {
        const DIM: usize = 4;
        let dir = tempfile::tempdir().expect("tempdir");
        let mut corpus = Corpus::open_in_memory().expect("corpus");
        let mut catalog = Catalog::open_in_memory().expect("catalog");
        let a = seed_embedded(&mut catalog, &mut corpus, dir.path(), "sha-a", DIM).await;

        let report = reset_and_rechunk(
            &catalog,
            &mut corpus,
            dir.path(),
            &Fake {
                dim: DIM,
                generation: 5,
            },
            &embed_cfg("old-model"),
            true,
        )
        .await
        .expect("resume");

        // Nothing was Extracted, so nothing rebuilt — and the
        // destructive steps 1-3 were skipped: stamps, table, vectors,
        // and status all still carry the seeded state.
        assert_eq!(report.intakes_reembedded, 0);
        assert_eq!(report.chunks_written, 0);
        assert!(report.skipped_empty.is_empty());
        assert_eq!(
            corpus.meta_get(EMBED_MODEL_KEY).expect("get"),
            Some("old-model".to_string())
        );
        assert!(
            partition_tags(dir.path(), a)
                .await
                .iter()
                .all(|&t| t == 1.0)
        );
        assert_eq!(status_of(&catalog, a), IntakeStatus::Embedded);
    }

    /// Seed one paper intake whose glean found no abstract, through the
    /// production tree builder, and leave it where `glean_paper` leaves
    /// such a paper: `Embedded`, with no chunk rows.
    fn seed_without_abstract(
        catalog: &mut Catalog,
        corpus: &mut Corpus,
        sha: &str,
        blocks: &[Block],
    ) -> i64 {
        let intake_id = catalog
            .register_intake(
                ItemKind::Paper,
                &NewIntake::new(sha.to_string()).format("pdf".to_string()),
            )
            .expect("register")
            .intake()
            .intake_id;
        let result = build_structure(corpus, intake_id, None, blocks).expect("structure");
        assert!(result.leaf_node_id.is_none(), "the seed has no abstract");
        catalog
            .set_intake_status(ItemKind::Paper, intake_id, IntakeStatus::Embedded)
            .expect("status");
        intake_id
    }

    fn block(kind: BlockKind, text: &str) -> Block {
        Block {
            kind,
            text: text.to_string(),
            source_unit: 0,
            style: None,
        }
    }

    /// Reset a library holding one paper with an abstract and one
    /// without, and return the second one's id with the report.
    async fn reset_beside_a_paper_without_an_abstract(
        blocks: &[Block],
    ) -> (tempfile::TempDir, Catalog, i64, ResetReport) {
        const DIM: usize = 4;
        let dir = tempfile::tempdir().expect("tempdir");
        let mut corpus = Corpus::open_in_memory().expect("corpus");
        let mut catalog = Catalog::open_in_memory().expect("catalog");
        seed_embedded(&mut catalog, &mut corpus, dir.path(), "sha-a", DIM).await;
        let bare = seed_without_abstract(&mut catalog, &mut corpus, "sha-bare", blocks);

        let report = reset_and_rechunk(
            &catalog,
            &mut corpus,
            dir.path(),
            &Fake {
                dim: DIM,
                generation: 9,
            },
            &embed_cfg("new-model"),
            false,
        )
        .await
        .expect("reset");
        (dir, catalog, bare, report)
    }

    /// Without an abstract, the body's first paragraph sits at toc
    /// position 0. The reset leaves it unembedded, as the glean did.
    #[tokio::test]
    async fn a_paper_without_an_abstract_whose_first_leaf_is_a_paragraph_gets_no_rows() {
        let blocks = [
            block(BlockKind::Body, BODY),
            block(BlockKind::Body, "A second body paragraph."),
        ];
        let (dir, catalog, bare, report) = reset_beside_a_paper_without_an_abstract(&blocks).await;

        assert!(
            partition_tags(dir.path(), bare).await.is_empty(),
            "a paper without an abstract had its first body paragraph embedded as one"
        );
        assert_eq!(status_of(&catalog, bare), IntakeStatus::Embedded);
        assert!(report.skipped_empty.is_empty(), "{report:?}");
        assert_eq!(report.intakes_reembedded, 2, "{report:?}");
    }

    /// Without an abstract, a paper whose first leaf is a heading ends
    /// the reset at `Embedded` with no rows, as the glean left it.
    #[tokio::test]
    async fn a_paper_without_an_abstract_whose_first_leaf_is_a_heading_ends_embedded() {
        let blocks = [
            block(BlockKind::Heading { level: 1 }, "1. Introduction"),
            block(BlockKind::Body, BODY),
        ];
        let (dir, catalog, bare, report) = reset_beside_a_paper_without_an_abstract(&blocks).await;

        assert_eq!(
            status_of(&catalog, bare),
            IntakeStatus::Embedded,
            "a paper without an abstract was left behind by the reset: {report:?}"
        );
        assert!(partition_tags(dir.path(), bare).await.is_empty());
        assert!(report.skipped_empty.is_empty(), "{report:?}");
    }

    #[tokio::test]
    async fn an_intake_without_a_corpus_tree_is_skipped_and_left_extracted() {
        const DIM: usize = 4;
        let dir = tempfile::tempdir().expect("tempdir");
        let mut corpus = Corpus::open_in_memory().expect("corpus");
        let mut catalog = Catalog::open_in_memory().expect("catalog");
        // One healthy seed so the chunks table exists.
        let healthy = seed_embedded(&mut catalog, &mut corpus, dir.path(), "sha-a", DIM).await;
        // One Extracted intake with no corpus tree at all.
        let bare = catalog
            .register_intake(
                ItemKind::Paper,
                &NewIntake::new("sha-bare".to_string()).format("pdf".to_string()),
            )
            .expect("register")
            .intake()
            .intake_id;
        catalog
            .set_intake_status(ItemKind::Paper, bare, IntakeStatus::Extracted)
            .expect("status");

        let report = reset_and_rechunk(
            &catalog,
            &mut corpus,
            dir.path(),
            &Fake {
                dim: DIM,
                generation: 5,
            },
            &embed_cfg("old-model"),
            true,
        )
        .await
        .expect("resume");

        assert_eq!(report.skipped_empty, vec![bare]);
        assert_eq!(report.intakes_reembedded, 0);
        // The skipped intake stays Extracted for a follow-up; the
        // healthy one was untouched by the resume run.
        assert_eq!(status_of(&catalog, bare), IntakeStatus::Extracted);
        assert_eq!(status_of(&catalog, healthy), IntakeStatus::Embedded);
    }
}
