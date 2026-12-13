// SPDX-License-Identifier: Apache-2.0

//! Vector reset: drop a kind's chunks table and re-derive its vectors
//! with the current embedder model, from the corpus node tree.
//!
//! Unlike [`reembed_all`](crate::pipeline::reembed::reembed_all), which
//! reuses the chunk text already in the chunks table, a reset is the
//! legitimate path through a model swap: the table is dropped before
//! being rebuilt at the new vector dimension. The catalog and the
//! corpus node tree are preserved; chunking re-runs against the
//! existing nodes.
//!
//! The destructive steps (clear the stamps, drop the chunks table,
//! demote the catalog) run once on a call that does not resume. The
//! build phase then re-chunks and re-embeds every intake at `Extracted`
//! and promotes each back to `Embedded`. A failure mid-build leaves the
//! finished intakes at `Embedded` and the failing one at `Extracted`,
//! so a resumed reset continues without redoing the destructive steps.
//!
//! The reset is written once for books and papers. Each kind keeps its
//! own pipeline error, [`IngestError`] or [`GleanError`], which callers
//! and the error classifier read to tell one kind's failure from the
//! other's. What else differs between the kinds — the chunks an item's
//! tree plans, what becomes of an item that plans none, the trail rows'
//! actor, metrics, and failure text, the names in `pipeline_runs` and in
//! an error chain — is held by `KindReset`, implemented on the two error
//! types. The public entry points take the kind as an [`ItemKind`] and
//! report a failure as an [`eyre::Report`] whose chain holds the kind's
//! error.

use std::fmt;
use std::future::Future;
use std::path::Path;
use std::time::Instant;

use bookrack_catalog::{Catalog, CatalogError, IntakeStatus};
use bookrack_config::{Config, EmbedConfig};
use bookrack_core::{ItemKind, PartitionIdx, error_chain};
use bookrack_corpus::{Corpus, CorpusError};
use bookrack_embed::Embedder;
use bookrack_text::{ChunkLeaf, ChunkParams, ChunkPlan, plan_chunks};
use bookrack_vectors::{ChunkStore, VectorsError};
use eyre::{Context, Result};
use serde::Serialize;

use crate::pipeline::book::{IngestError, maintenance_run_id, plan_book_chunks};
use crate::pipeline::common::embed::{EmbedRunReport, EmbedSource, EmbedStageError, embed_chunks};
use crate::pipeline::common::trail::audit_as;
use crate::pipeline::no_vector_store;
use crate::pipeline::paper::{GleanError, abstract_anchor};
use crate::pipeline_runs::{close_run, open_run};
use crate::reads::view::KindStores;

/// What one [`reset_and_rechunk`] call produced.
#[derive(Debug, Clone, Default)]
pub struct ResetReport {
    /// Intakes brought back to `Embedded` under the new model. A paper
    /// with no abstract leaf counts here with no rows written.
    pub intakes_reembedded: usize,
    /// Total chunk rows written across all re-embedded intakes.
    pub chunks_written: usize,
    /// Intakes left at `Extracted` with nothing re-chunked: a book whose
    /// corpus tree carried no prose leaves, a paper with no corpus tree
    /// at all. A follow-up can pick them up once the tree is repaired.
    pub skipped_empty: Vec<i64>,
}

/// What one reset pass re-embedded.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct VectorsResetReport {
    /// Whether the pass continued an interrupted reset instead of
    /// starting a fresh one.
    pub resumed: bool,
    /// Intakes this pass re-embedded.
    pub intakes_reembedded: usize,
    /// Chunk rows this pass wrote.
    pub chunks_written: usize,
    /// Intakes this pass found nothing to chunk in; they stay at
    /// `Extracted`.
    pub skipped_empty: Vec<i64>,
}

/// Context a vector reset attaches to a failure of the reset itself, as
/// opposed to the setup ahead of it — opening the stores, resolving the
/// embedding configuration — naming the stage it stopped in. The error
/// classifier reads it to name the rerun that stage calls for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResetInterrupted {
    /// Stopped while clearing the side, before any item waited at
    /// `Extracted`: only the whole reset again finishes it.
    WhileClearing,
    /// Stopped while re-embedding: a resumed reset continues it.
    WhileRebuilding,
}

impl From<ResetStage> for ResetInterrupted {
    fn from(stage: ResetStage) -> Self {
        match stage {
            ResetStage::Clearing => ResetInterrupted::WhileClearing,
            ResetStage::Rebuilding => ResetInterrupted::WhileRebuilding,
        }
    }
}

impl fmt::Display for ResetInterrupted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            ResetInterrupted::WhileClearing => "reset stopped while clearing the library",
            ResetInterrupted::WhileRebuilding => "reset did not finish",
        })
    }
}

/// The stage of a vector reset a failure stopped it in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResetStage {
    /// Clearing the side: its index stamps, its chunks table and the
    /// table's sidecar, and the items put back from `Embedded` to
    /// `Extracted`. A stop here can leave the side cleared in part with
    /// no item waiting at `Extracted`, so only the whole reset again
    /// finishes it.
    Clearing,
    /// Re-chunking and re-embedding the items at `Extracted`. Each item
    /// finished is back at `Embedded` and the rest still wait, so a
    /// resumed reset continues where this one stopped.
    Rebuilding,
}

impl ResetStage {
    /// The failure `error` is when it stops a reset at this stage.
    fn failed<E: std::error::Error + 'static>(self, error: E) -> ResetFailed<E> {
        ResetFailed { stage: self, error }
    }
}

impl fmt::Display for ResetStage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            ResetStage::Clearing => "clearing",
            ResetStage::Rebuilding => "rebuilding",
        })
    }
}

/// A vector reset that failed, with the stage it stopped in.
#[derive(Debug, thiserror::Error)]
#[error("vector reset stopped while {stage}")]
struct ResetFailed<E: std::error::Error + 'static> {
    /// The stage the reset stopped in.
    stage: ResetStage,
    /// What stopped it.
    #[source]
    error: E,
}

/// Drop `kind`'s chunks table, demote every `Embedded` intake of the
/// kind to `Extracted`, then re-chunk and re-embed each from the corpus
/// node tree.
///
/// On `resume = false`:
///   1. clears the corpus `index_meta` stamps;
///   2. drops the LanceDB chunks table and removes the
///      `vectors_meta.json` sidecar;
///   3. demotes every `Embedded` intake to `Extracted`;
///   4. enters the build phase.
///
/// On `resume = true` the destructive steps 1-3 are skipped. The build
/// phase picks whatever `Extracted` intakes remain — meant for the case
/// where an earlier reset was interrupted mid-build.
///
/// A book is re-chunked from its tree's prose leaves; a book whose tree
/// has none plans no chunks and stays at `Extracted`. A paper is
/// re-chunked from its abstract leaf, recognised by its anchor, not by
/// its position: a paper with no abstract starts its tree with body
/// text at the same position. Such a paper plans no chunks and ends at
/// `Embedded` with no rows, the state its glean leaves it in. Only a
/// paper with no tree at all is left at `Extracted`.
///
/// Per-intake failures abort the run. Successful intakes up to that
/// point keep their `Embedded` status; the failing intake stays at
/// `Extracted`.
///
/// A failure carries [`ResetInterrupted`] above the kind's own pipeline
/// error, naming the stage it stopped in. One while clearing (steps
/// 1-3) can leave the side cleared in part with no intake at
/// `Extracted`, so only a call with `resume = false` finishes it; one
/// while rebuilding is finished by a call with `resume = true`.
pub async fn reset_and_rechunk<E: Embedder>(
    kind: ItemKind,
    catalog: &Catalog,
    corpus: &Corpus,
    lancedb_dir: &Path,
    embedder: &E,
    cfg: &EmbedConfig,
    resume: bool,
) -> Result<ResetReport> {
    match kind {
        ItemKind::Book => {
            pass::<IngestError, E>(catalog, corpus, lancedb_dir, embedder, cfg, resume)
                .await
                .map_err(interrupted)
        }
        ItemKind::Paper => {
            pass::<GleanError, E>(catalog, corpus, lancedb_dir, embedder, cfg, resume)
                .await
                .map_err(interrupted)
        }
        ItemKind::Reference => Err(no_vector_store()),
    }
}

/// Run `bookrack vectors reset` or `bookrack papers vectors reset`:
/// drop `kind`'s chunks table, clear its corpus stamps, and re-embed
/// every intake of the kind as [`reset_and_rechunk`] does. The old
/// vectors are unrecoverable. The caller confirms; this function does
/// not ask.
///
/// `embed` is awaited once for the model and the client to embed with,
/// before any store is opened, so a refusal there — a declared
/// dimension the backend does not produce — changes nothing. The kind's
/// catalog and corpus are then opened for writing, and the reset is
/// registered in `pipeline_runs` and that row closed with its outcome.
///
/// With `resume`, continue a reset that stopped partway: the
/// destructive steps are skipped and the intakes still at `Extracted`
/// are re-embedded. A resume with none at `Extracted` does nothing,
/// does not call `embed`, registers no run, and reports zero.
///
/// A failure of the reset itself carries [`ResetInterrupted`], naming
/// the stage it stopped in; a failure while setting it up does not.
pub async fn execute_reset<E, F, Fut>(
    cfg: &Config,
    kind: ItemKind,
    resume: bool,
    embed: F,
) -> Result<VectorsResetReport>
where
    E: Embedder,
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<(EmbedConfig, E)>>,
{
    match kind {
        ItemKind::Book => execute::<IngestError, E, F, Fut>(cfg, resume, embed).await,
        ItemKind::Paper => execute::<GleanError, E, F, Fut>(cfg, resume, embed).await,
        ItemKind::Reference => Err(no_vector_store()),
    }
}

/// What the reset does its own way for one kind, implemented on the
/// kind's pipeline error.
trait KindReset:
    std::error::Error
    + Send
    + Sync
    + 'static
    + From<CatalogError>
    + From<CorpusError>
    + From<VectorsError>
    + From<EmbedStageError>
{
    /// The kind whose intakes the reset re-embeds.
    const KIND: ItemKind;
    /// The `actor_detail` of the reset's trail rows, and the prefix of
    /// the run id one reset writes them under.
    const TRAIL_ACTOR: &'static str;
    /// Whether an item whose tree plans no chunks stays at `Extracted`,
    /// listed in [`ResetReport::skipped_empty`], rather than ending at
    /// `Embedded` with no rows.
    const EMPTY_PLAN_STAYS_EXTRACTED: bool;
    /// The kind's names in `pipeline_runs` and in an error chain.
    const LABELS: Labels;

    /// The chunks the tree of intake `intake_id` plans, or `None` when
    /// the intake has no tree to re-chunk from.
    fn plan_item_chunks(
        corpus: &Corpus,
        intake_id: i64,
        params: &ChunkParams,
    ) -> std::result::Result<Option<Vec<ChunkPlan>>, Self>;
    /// The `metric_summary` of the trail row a re-embedded intake
    /// leaves.
    fn trail_metrics(run: &EmbedRunReport) -> String;
}

/// What one kind's reset is called in `pipeline_runs` and in an error
/// chain.
struct Labels {
    /// The command the reset registers its run under.
    run_command: &'static str,
    /// The context of a failure to open the catalog.
    open_catalog: &'static str,
    /// The context of a failure to open the corpus.
    open_corpus: &'static str,
    /// The context of a failure to count the intakes at `Extracted`.
    count_extracted: &'static str,
}

/// A book is re-chunked from its tree's prose leaves. With none, it
/// stays at `Extracted`: its ingest refuses a tree without prose, so a
/// book at `Embedded` with no rows is a state nothing else produces. Its
/// trail is written as `reset`, with the embed run's batch and character
/// counts.
impl KindReset for IngestError {
    const KIND: ItemKind = ItemKind::Book;
    const TRAIL_ACTOR: &'static str = "reset";
    const EMPTY_PLAN_STAYS_EXTRACTED: bool = true;
    const LABELS: Labels = Labels {
        run_command: "reset",
        open_catalog: "open catalog",
        open_corpus: "open corpus",
        count_extracted: "count extracted intakes",
    };

    fn plan_item_chunks(
        corpus: &Corpus,
        intake_id: i64,
        params: &ChunkParams,
    ) -> std::result::Result<Option<Vec<ChunkPlan>>, Self> {
        plan_book_chunks(corpus, PartitionIdx::new(intake_id).root(), params).map(Some)
    }

    fn trail_metrics(run: &EmbedRunReport) -> String {
        format!(
            r#"{{"chunks":{},"batches":{},"shrink_events":{},"chars":{},"reused":{}}}"#,
            run.chunks_written, run.batches, run.shrink_events, run.total_chars, run.chunks_reused
        )
    }
}

/// A paper is re-chunked from its abstract leaf. Without one, it ends
/// at `Embedded` with no rows, as its glean leaves a paper with no
/// abstract; only a paper with no tree at all stays at `Extracted`. Its
/// trail is written as `glean-reset`, with the chunk counts only.
impl KindReset for GleanError {
    const KIND: ItemKind = ItemKind::Paper;
    const TRAIL_ACTOR: &'static str = "glean-reset";
    const EMPTY_PLAN_STAYS_EXTRACTED: bool = false;
    const LABELS: Labels = Labels {
        run_command: "papers_reset",
        open_catalog: "open papers catalog",
        open_corpus: "open papers corpus",
        count_extracted: "count extracted paper intakes",
    };

    fn plan_item_chunks(
        corpus: &Corpus,
        intake_id: i64,
        params: &ChunkParams,
    ) -> std::result::Result<Option<Vec<ChunkPlan>>, Self> {
        let work_root = PartitionIdx::new(intake_id).root();
        if corpus.get_node(work_root)?.is_none() {
            return Ok(None);
        }
        // The abstract leaf, when the paper has one, is the leaf at toc
        // position 0 and carries the abstract anchor. A first leaf
        // without that anchor is body text, a heading, or a caption of
        // a paper with no abstract: it plans no chunks.
        let anchor = abstract_anchor(intake_id);
        let leaves = corpus.leaves_in_doc_span(work_root, 0, 0, 1)?;
        Ok(Some(match leaves.first() {
            Some(leaf) if leaf.stable_anchor.as_deref() == Some(anchor.as_str()) => plan_chunks(
                &[ChunkLeaf {
                    node_id: leaf.node_id,
                    parent_id: None,
                    text: leaf.text_content.as_deref().unwrap_or_default(),
                }],
                params,
            ),
            _ => Vec::new(),
        }))
    }

    fn trail_metrics(run: &EmbedRunReport) -> String {
        format!(
            r#"{{"chunks":{},"reused":{}}}"#,
            run.chunks_written, run.chunks_reused
        )
    }
}

/// The failure a reset that stopped partway reports: the kind's error,
/// with the stage it stopped in as context above it.
fn interrupted<K: KindReset>(failed: ResetFailed<K>) -> eyre::Report {
    eyre::Report::new(failed.error).wrap_err(ResetInterrupted::from(failed.stage))
}

/// The stores `cfg`'s data root holds for `K`'s kind.
fn stores_of<K: KindReset>(cfg: &Config) -> Result<KindStores> {
    KindStores::from_config(cfg, K::KIND).ok_or_else(no_vector_store)
}

/// [`execute_reset`] for `K`'s kind.
async fn execute<K, E, F, Fut>(cfg: &Config, resume: bool, embed: F) -> Result<VectorsResetReport>
where
    K: KindReset,
    E: Embedder,
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<(EmbedConfig, E)>>,
{
    let stores = stores_of::<K>(cfg)?;
    if resume && !has_extracted_intakes::<K>(&stores.catalog_db)? {
        return Ok(VectorsResetReport {
            resumed: true,
            ..VectorsResetReport::default()
        });
    }
    let (embed_cfg, embedder) = embed().await?;
    let catalog = Catalog::open_for_write(&stores.catalog_db, &cfg.backup_dir())
        .context(K::LABELS.open_catalog)?;
    let corpus = Corpus::open_for_write(&stores.corpus_db).context(K::LABELS.open_corpus)?;
    let run = open_run(
        &catalog,
        &stores.catalog_db,
        K::LABELS.run_command,
        cfg.data_dir().to_str(),
    );
    let outcome = pass::<K, E>(
        &catalog,
        &corpus,
        &stores.lancedb_dir,
        &embedder,
        &embed_cfg,
        resume,
    )
    .await;
    close_run(&catalog, run, outcome.is_ok());
    // A stop while rebuilding leaves finished intakes at Embedded and the
    // failing one at Extracted, so a resume continues where it stopped; a
    // stop while clearing leaves none waiting, so only a whole reset does.
    let report = outcome.map_err(interrupted)?;
    Ok(VectorsResetReport {
        resumed: resume,
        intakes_reembedded: report.intakes_reembedded,
        chunks_written: report.chunks_written,
        skipped_empty: report.skipped_empty,
    })
}

/// Whether any of `K`'s intakes is still at `Extracted`, read without
/// creating or migrating the catalog. A root with no catalog has none.
fn has_extracted_intakes<K: KindReset>(catalog_db: &Path) -> Result<bool> {
    let Some(catalog) = Catalog::open(catalog_db).context(K::LABELS.open_catalog)? else {
        return Ok(false);
    };
    Ok(!catalog
        .intakes_with_status(K::KIND, IntakeStatus::Extracted)
        .context(K::LABELS.count_extracted)?
        .is_empty())
}

/// [`reset_and_rechunk`] for `K`'s kind.
async fn pass<K: KindReset, E: Embedder>(
    catalog: &Catalog,
    corpus: &Corpus,
    lancedb_dir: &Path,
    embedder: &E,
    cfg: &EmbedConfig,
    resume: bool,
) -> std::result::Result<ResetReport, ResetFailed<K>> {
    if !resume {
        clear::<K>(catalog, corpus, lancedb_dir)
            .await
            .map_err(|e| ResetStage::Clearing.failed(e))?;
    }
    rebuild::<K, E>(catalog, corpus, lancedb_dir, embedder, cfg)
        .await
        .map_err(|e| ResetStage::Rebuilding.failed(e))
}

/// Steps 1-3 of [`reset_and_rechunk`]: clear the stamps, drop the
/// chunks table and its sidecar, and demote every `Embedded` intake.
async fn clear<K: KindReset>(
    catalog: &Catalog,
    corpus: &Corpus,
    lancedb_dir: &Path,
) -> std::result::Result<(), K> {
    corpus.clear_index_stamps()?;
    ChunkStore::drop_chunks_table(lancedb_dir).await?;
    let embedded: Vec<i64> = catalog
        .intakes_with_status(K::KIND, IntakeStatus::Embedded)?
        .into_iter()
        .map(|i| i.intake_id)
        .collect();
    for id in embedded {
        catalog.set_intake_status(K::KIND, id, IntakeStatus::Extracted)?;
    }
    Ok(())
}

/// Step 4 of [`reset_and_rechunk`]: re-chunk and re-embed every intake
/// at `Extracted`.
async fn rebuild<K: KindReset, E: Embedder>(
    catalog: &Catalog,
    corpus: &Corpus,
    lancedb_dir: &Path,
    embedder: &E,
    cfg: &EmbedConfig,
) -> std::result::Result<ResetReport, K> {
    let mut report = ResetReport::default();
    let targets = catalog.intakes_with_status(K::KIND, IntakeStatus::Extracted)?;
    let chunk_params = ChunkParams::default();
    let run_id = maintenance_run_id(K::TRAIL_ACTOR);

    for intake in targets {
        let intake_id = intake.intake_id;
        let sha = intake.source_sha256.as_str();
        let root_raw = PartitionIdx::new(intake_id).root().get();

        let started = Instant::now();
        let plans = match K::plan_item_chunks(corpus, intake_id, &chunk_params) {
            Ok(Some(plans)) => plans,
            // With no tree there is nothing to re-chunk from: the intake
            // stays at `Extracted` for a follow-up once the tree is
            // rebuilt.
            Ok(None) => {
                report.skipped_empty.push(intake_id);
                continue;
            }
            Err(e) => {
                audit_as(
                    catalog,
                    K::TRAIL_ACTOR,
                    &run_id,
                    sha,
                    Some(root_raw),
                    "chunk",
                    "chunk",
                    "fail",
                    started,
                    None,
                    Some(&error_chain(&e)),
                );
                return Err(e);
            }
        };
        audit_as(
            catalog,
            K::TRAIL_ACTOR,
            &run_id,
            sha,
            Some(root_raw),
            "chunk",
            "chunk",
            "ok",
            started,
            Some(format!(r#"{{"chunks":{}}}"#, plans.len())),
            None,
        );
        if plans.is_empty() && K::EMPTY_PLAN_STAYS_EXTRACTED {
            // Left at Extracted so a future repair-then-resume can pick
            // it up, and reported rather than silently swallowed.
            report.skipped_empty.push(intake_id);
            continue;
        }

        // An empty plan list returns an empty run without touching a
        // store, so an item that plans no chunks is audited as its first
        // pass through the pipeline was.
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
        .map_err(K::from)
        {
            Ok(run) => run,
            Err(e) => {
                audit_as(
                    catalog,
                    K::TRAIL_ACTOR,
                    &run_id,
                    sha,
                    Some(root_raw),
                    "embed",
                    "embed",
                    "fail",
                    started,
                    None,
                    Some(&error_chain(&e)),
                );
                return Err(e);
            }
        };
        audit_as(
            catalog,
            K::TRAIL_ACTOR,
            &run_id,
            sha,
            Some(root_raw),
            "embed",
            "embed",
            "ok",
            started,
            Some(K::trail_metrics(&embed_run)),
            None,
        );
        // The item's state names the model its rows are now under, so a
        // resubmit under that model is judged up to date.
        catalog.record_reembedded(root_raw, &cfg.model, &catalog.now_iso()?)?;
        catalog.set_intake_status(K::KIND, intake_id, IntakeStatus::Embedded)?;
        report.intakes_reembedded += 1;
        report.chunks_written += embed_run.chunks_written;
    }

    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::cell::Cell;
    use std::path::PathBuf;

    use bookrack_catalog::NewIntake;
    use bookrack_corpus::{EMBED_MODEL_KEY, VECTOR_DIM_KEY};
    use bookrack_embed::{EmbedError, Result as EmbedResult};
    use bookrack_extract::{Block, BlockKind};
    use bookrack_vectors::ChunkReader;

    use crate::pipeline::book::{IngestParams, ingest_book};
    use crate::pipeline::paper::{GleanParams, build_structure, glean_paper};
    use crate::pipeline::test_roots::{empty_root, runs, store_files};

    /// One kind's fixture for the tests both kinds run, with what the
    /// kind writes written out by hand.
    trait Fixture: KindReset + std::fmt::Debug {
        /// Seed `count` intakes of this kind at `Embedded` through the
        /// kind's own write path, under the model `old-model` and at
        /// vector width `dim`, with tag `1.0`.
        async fn seed(
            catalog: &mut Catalog,
            corpus: &mut Corpus,
            dir: &Path,
            lancedb_dir: &Path,
            count: usize,
            dim: usize,
        ) -> Vec<i64>;
        /// Write a source file of this kind under `dir`.
        fn write_source(dir: &Path) -> PathBuf;
        /// Submit `file` through the kind's pipeline entry point, under
        /// the default parameters with the embed model `model` when
        /// given: whether it was a no-op, and the intake it landed on.
        async fn submit(
            file: &Path,
            corpus: &mut Corpus,
            catalog: &mut Catalog,
            dir: &Path,
            model: Option<&str>,
        ) -> (bool, i64);
        /// A new intake of this kind, registered under `sha`.
        fn new_intake(sha: String) -> NewIntake;
        /// The `actor_detail` of the kind's trail rows.
        fn trail_actor() -> &'static str;
        /// The run-id prefix of the kind's trail rows.
        fn trail_prefix() -> &'static str;
        /// The keys of the kind's ok embed trail row's `metric_summary`.
        fn metric_keys() -> &'static [&'static str];
        /// The command the kind's reset registers its run under.
        fn run_command() -> &'static str;
        /// Whether `self` is the embedder's own failure.
        fn is_embed_failure(&self) -> bool;
    }

    impl Fixture for IngestError {
        async fn seed(
            catalog: &mut Catalog,
            corpus: &mut Corpus,
            dir: &Path,
            lancedb_dir: &Path,
            count: usize,
            dim: usize,
        ) -> Vec<i64> {
            let books_dir = dir.join("books");
            std::fs::create_dir_all(&books_dir).expect("books dir");
            let mut params = IngestParams::default();
            params.embed.model = "old-model".to_string();
            let mut ids = Vec::new();
            for i in 0..count {
                let file = write_book(dir, &format!("book{i}"));
                let report = ingest_book(
                    &file,
                    corpus,
                    catalog,
                    lancedb_dir,
                    &books_dir,
                    &Fake { dim, tag: 1.0 },
                    &params,
                )
                .await
                .expect("ingest book");
                assert!(report.chunks_written > 0, "seed needs non-empty chunks");
                ids.push(report.intake_id);
            }
            ids
        }
        fn write_source(dir: &Path) -> PathBuf {
            write_book(dir, "resubmitted")
        }
        async fn submit(
            file: &Path,
            corpus: &mut Corpus,
            catalog: &mut Catalog,
            dir: &Path,
            model: Option<&str>,
        ) -> (bool, i64) {
            let mut params = IngestParams::default();
            if let Some(model) = model {
                params.embed.model = model.to_string();
            }
            let report = ingest_book(
                file,
                corpus,
                catalog,
                dir,
                dir,
                &Fake { dim: 8, tag: 1.0 },
                &params,
            )
            .await
            .expect("ingest");
            (report.no_op, report.intake_id)
        }
        fn new_intake(sha: String) -> NewIntake {
            NewIntake::new(sha).format("txt").byte_size(1)
        }
        fn trail_actor() -> &'static str {
            "reset"
        }
        fn trail_prefix() -> &'static str {
            "reset-"
        }
        fn metric_keys() -> &'static [&'static str] {
            &["batches", "chars", "chunks", "reused", "shrink_events"]
        }
        fn run_command() -> &'static str {
            "reset"
        }
        fn is_embed_failure(&self) -> bool {
            matches!(self, IngestError::Embed(_))
        }
    }

    impl Fixture for GleanError {
        async fn seed(
            catalog: &mut Catalog,
            corpus: &mut Corpus,
            _dir: &Path,
            lancedb_dir: &Path,
            count: usize,
            dim: usize,
        ) -> Vec<i64> {
            let mut ids = Vec::new();
            for i in 0..count {
                ids.push(seed_paper(catalog, corpus, lancedb_dir, &format!("sha-{i}"), dim).await);
            }
            ids
        }
        fn write_source(dir: &Path) -> PathBuf {
            let path = dir.join("paper.txt");
            std::fs::write(&path, PAPER).expect("write paper");
            path
        }
        async fn submit(
            file: &Path,
            corpus: &mut Corpus,
            catalog: &mut Catalog,
            dir: &Path,
            model: Option<&str>,
        ) -> (bool, i64) {
            let mut params = GleanParams::default();
            if let Some(model) = model {
                params.embed.model = model.to_string();
            }
            let report = glean_paper(
                file,
                corpus,
                catalog,
                dir,
                &dir.join("papers"),
                &Fake { dim: 8, tag: 1.0 },
                &params,
            )
            .await
            .expect("glean");
            (report.no_op, report.intake_id)
        }
        fn new_intake(sha: String) -> NewIntake {
            NewIntake::new(sha).format("pdf".to_string())
        }
        fn trail_actor() -> &'static str {
            "glean-reset"
        }
        fn trail_prefix() -> &'static str {
            "glean-reset-"
        }
        fn metric_keys() -> &'static [&'static str] {
            &["chunks", "reused"]
        }
        fn run_command() -> &'static str {
            "papers_reset"
        }
        fn is_embed_failure(&self) -> bool {
            matches!(self, GleanError::Embed(_))
        }
    }

    /// A fake embedder returning constant vectors of `dim` length whose
    /// second slot carries `tag`, so tests can tell rewrites apart from
    /// leftovers.
    struct Fake {
        dim: usize,
        tag: f32,
    }

    impl Embedder for Fake {
        fn embed_batch(
            &self,
            texts: &[String],
        ) -> impl Future<Output = bookrack_embed::Result<Vec<Vec<f32>>>> + Send {
            let (dim, tag, n) = (self.dim, self.tag, texts.len());
            async move {
                Ok((0..n)
                    .map(|_| {
                        let mut v = vec![0.25f32; dim];
                        v[1] = tag;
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

    /// The `error_message` an [`Offline`] failure leaves on either
    /// kind's trail: the whole cause chain, down to the backend's words.
    const OFFLINE_TRAIL_ERROR: &str = "embed error: Ollama unreachable: test embedder offline";

    fn embed_cfg(model: &str) -> EmbedConfig {
        EmbedConfig {
            model: model.to_string(),
            ..EmbedConfig::default()
        }
    }

    /// Write a tiny plain-text book under `dir`; each non-blank line
    /// becomes a block when extracted.
    fn write_book(dir: &Path, basename: &str) -> PathBuf {
        let path = dir.join(format!("{basename}.txt"));
        std::fs::write(
            &path,
            format!(
                "First paragraph of {basename} talking about distinct prose.\n\
                 Second paragraph of {basename} continuing the small sample.\n\
                 Third paragraph of {basename} rounding out the test text.\n"
            ),
        )
        .expect("write sample");
        path
    }

    const PAPER: &str = "A Synthetic Paper\n\n\
        Abstract. This synthetic paper reports how a resubmitted source is judged \
        against the stamps its library carries, in enough words to be an abstract.\n\n\
        The first section describes the method in plain terms.\n";

    const ABSTRACT: &str = "Synthetic abstract prose, long enough for the \
         chunk planner to emit at least one span for the embed step.";

    const BODY: &str = "Synthetic body prose opening a paper that carries no \
         abstract, long enough for the chunk planner to emit a span.";

    /// Seed one paper intake to `Embedded` through the production write
    /// path: real structure build, real chunk plan, real embed and write.
    async fn seed_paper(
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
            &Fake { dim, tag: 1.0 },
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

    /// One library in memory with its vector store on disk.
    struct Library {
        dir: tempfile::TempDir,
        lancedb_dir: PathBuf,
        corpus: Corpus,
        catalog: Catalog,
    }

    impl Library {
        fn new() -> Library {
            let dir = tempfile::tempdir().expect("tempdir");
            Library {
                lancedb_dir: dir.path().join("lancedb"),
                corpus: Corpus::open_in_memory().expect("corpus"),
                catalog: Catalog::open_in_memory().expect("catalog"),
                dir,
            }
        }

        /// A library whose corpus is the file [`Self::corpus_db`], so a
        /// second connection can reach under the corpus's own reads.
        fn with_corpus_on_disk() -> Library {
            let dir = tempfile::tempdir().expect("tempdir");
            Library {
                lancedb_dir: dir.path().join("lancedb"),
                corpus: Corpus::open_for_write(&dir.path().join("corpus.db")).expect("corpus"),
                catalog: Catalog::open_in_memory().expect("catalog"),
                dir,
            }
        }

        fn corpus_db(&self) -> PathBuf {
            self.dir.path().join("corpus.db")
        }

        async fn seed<K: Fixture>(&mut self, count: usize, dim: usize) -> Vec<i64> {
            K::seed(
                &mut self.catalog,
                &mut self.corpus,
                self.dir.path(),
                &self.lancedb_dir,
                count,
                dim,
            )
            .await
        }

        async fn reset<K: Fixture, E: Embedder>(
            &self,
            embedder: &E,
            model: &str,
            resume: bool,
        ) -> std::result::Result<ResetReport, ResetFailed<K>> {
            pass::<K, E>(
                &self.catalog,
                &self.corpus,
                &self.lancedb_dir,
                embedder,
                &embed_cfg(model),
                resume,
            )
            .await
        }

        fn status(&self, intake_id: i64) -> IntakeStatus {
            self.catalog
                .intake_by_id(intake_id)
                .expect("by id")
                .expect("intake row")
                .status
        }

        async fn tags(&self, intake_id: i64) -> Vec<f32> {
            ChunkReader::open(&self.lancedb_dir)
                .await
                .expect("open reader")
                .expect("chunks table")
                .scan_partition(PartitionIdx::new(intake_id))
                .await
                .expect("scan")
                .iter()
                .map(|row| row.vector[1])
                .collect()
        }

        fn trail(&self, intake_id: i64) -> Vec<bookrack_catalog::ItemPipelineAudit> {
            self.catalog
                .pipeline_audit_for_book(PartitionIdx::new(intake_id).root().get())
                .expect("trail")
        }
    }

    /// The keys of a `metric_summary`, sorted.
    fn metric_keys(summary: Option<&str>) -> Vec<String> {
        let value: serde_json::Value =
            serde_json::from_str(summary.expect("a metric summary")).expect("json");
        let mut keys: Vec<String> = value
            .as_object()
            .expect("an object")
            .keys()
            .cloned()
            .collect();
        keys.sort();
        keys
    }

    #[tokio::test]
    async fn reset_swaps_the_index_stamps_and_table_dim() {
        swaps_the_index_stamps_and_table_dim::<IngestError>().await;
        swaps_the_index_stamps_and_table_dim::<GleanError>().await;
    }

    async fn swaps_the_index_stamps_and_table_dim<K: Fixture>() {
        const OLD_DIM: usize = 8;
        const NEW_DIM: usize = 16;
        let mut lib = Library::new();
        let intake_ids = lib.seed::<K>(2, OLD_DIM).await;

        // Pre-state: old stamps + old-dim chunks + every intake Embedded.
        assert_eq!(
            lib.corpus.meta_get(VECTOR_DIM_KEY).expect("get"),
            Some(OLD_DIM.to_string())
        );

        let report = lib
            .reset::<K, _>(
                &Fake {
                    dim: NEW_DIM,
                    tag: 9.0,
                },
                "new-model",
                false,
            )
            .await
            .expect("reset");

        assert_eq!(report.intakes_reembedded, intake_ids.len());
        assert!(report.chunks_written > 0);
        assert!(report.skipped_empty.is_empty());

        // Stamps reflect the new model + new dim.
        assert_eq!(
            lib.corpus.meta_get(EMBED_MODEL_KEY).expect("get"),
            Some("new-model".to_string())
        );
        assert_eq!(
            lib.corpus.meta_get(VECTOR_DIM_KEY).expect("get"),
            Some(NEW_DIM.to_string())
        );

        // The on-disk table is at the new dim.
        let store = ChunkReader::open(&lib.lancedb_dir)
            .await
            .expect("open reader")
            .expect("table must exist after reset");
        assert_eq!(store.dimension(), NEW_DIM);

        // The rows were rewritten under the new generation and every
        // intake landed back at Embedded.
        for id in intake_ids {
            assert!(lib.tags(id).await.iter().all(|&t| t == 9.0));
            assert_eq!(lib.status(id), IntakeStatus::Embedded);
        }
    }

    #[tokio::test]
    async fn reset_aborts_on_embed_failure_and_resume_finishes_the_run() {
        aborts_on_embed_failure_and_resume_finishes_the_run::<IngestError>().await;
        aborts_on_embed_failure_and_resume_finishes_the_run::<GleanError>().await;
    }

    async fn aborts_on_embed_failure_and_resume_finishes_the_run<K: Fixture>() {
        const OLD_DIM: usize = 8;
        const NEW_DIM: usize = 16;
        let mut lib = Library::new();
        let intake_ids = lib.seed::<K>(2, OLD_DIM).await;

        let err = lib
            .reset::<K, _>(&Offline, "new-model", false)
            .await
            .expect_err("offline embedder must fail mid-build");
        assert!(
            err.error.is_embed_failure(),
            "expected embed error, got {err:?}"
        );
        assert_eq!(err.stage, ResetStage::Rebuilding, "{err:?}");
        // Reported up, the failure names the stage it stopped in above
        // its cause.
        let report = interrupted::<K>(err);
        assert_eq!(
            report.downcast_ref::<ResetInterrupted>(),
            Some(&ResetInterrupted::WhileRebuilding),
            "{report:?}"
        );
        let chain = error_chain(report.as_ref());
        assert!(
            chain.starts_with("reset did not finish: "),
            "{:?}: {chain}",
            K::KIND
        );

        // After failure: stamps cleared, table dropped, every intake
        // back to Extracted (the first intake's embed didn't even probe
        // a dim because the embedder failed before any commit).
        assert_eq!(lib.corpus.meta_get(EMBED_MODEL_KEY).expect("get"), None);
        assert!(
            ChunkReader::open(&lib.lancedb_dir)
                .await
                .expect("open reader")
                .is_none()
        );
        for id in &intake_ids {
            assert_eq!(lib.status(*id), IntakeStatus::Extracted);
        }

        // The aborted run recorded its embed failure on the trail, in
        // the kind's own words.
        let failed: Vec<_> = intake_ids
            .iter()
            .filter_map(|id| {
                lib.trail(*id)
                    .pop()
                    .filter(|r| r.stage == "embed" && r.outcome == "fail")
            })
            .collect();
        assert_eq!(
            failed.len(),
            1,
            "exactly the aborting intake records a fail row"
        );
        assert_eq!(
            failed[0].error_message.as_deref(),
            Some(OFFLINE_TRAIL_ERROR),
            "{:?}",
            K::KIND
        );

        // Resume with a healthy embedder finishes the work without
        // re-doing the destructive steps.
        let report = lib
            .reset::<K, _>(
                &Fake {
                    dim: NEW_DIM,
                    tag: 5.0,
                },
                "new-model",
                true,
            )
            .await
            .expect("resume succeeds");
        assert_eq!(report.intakes_reembedded, intake_ids.len());
        assert_eq!(
            lib.corpus.meta_get(VECTOR_DIM_KEY).expect("get"),
            Some(NEW_DIM.to_string())
        );
        for id in intake_ids {
            assert_eq!(lib.status(id), IntakeStatus::Embedded);
            assert!(lib.tags(id).await.iter().all(|&t| t == 5.0));

            // The resume appended an embed-ok row, so the trail's last
            // line agrees with the intake's Embedded status.
            let last = lib.trail(id).pop().expect("trail rows");
            assert_eq!(last.stage, "embed");
            assert_eq!(last.outcome, "ok");
            assert_eq!(last.actor_detail.as_deref(), Some(K::trail_actor()));
            assert!(last.pipeline_run_id.starts_with(K::trail_prefix()));
            assert_eq!(
                metric_keys(last.metric_summary.as_deref()),
                K::metric_keys(),
                "{:?}",
                K::KIND
            );
        }
    }

    /// A chunk plan that cannot read the item's tree stops the reset, and
    /// the item's trail records the failure with its whole cause chain.
    #[tokio::test]
    async fn a_chunk_plan_that_cannot_read_the_tree_leaves_a_fail_row() {
        chunk_plan_that_cannot_read_the_tree_leaves_a_fail_row::<IngestError>().await;
        chunk_plan_that_cannot_read_the_tree_leaves_a_fail_row::<GleanError>().await;
    }

    async fn chunk_plan_that_cannot_read_the_tree_leaves_a_fail_row<K: Fixture>() {
        const DIM: usize = 4;
        let mut lib = Library::with_corpus_on_disk();
        let id = lib.seed::<K>(1, DIM).await[0];
        // A root node whose type no build of the corpus knows: every read
        // of the item's tree fails to decode it.
        let changed = bookrack_dbkit::open_production(&lib.corpus_db())
            .expect("second connection")
            .execute(
                "UPDATE nodes SET node_type = 'unheard-of' WHERE node_id = ?1",
                [PartitionIdx::new(id).root().get()],
            )
            .expect("rewrite the root's type");
        assert_eq!(changed, 1);

        let err = lib
            .reset::<K, _>(&Fake { dim: DIM, tag: 5.0 }, "old-model", false)
            .await
            .expect_err("a tree that cannot be read cannot be re-chunked");
        assert_eq!(err.stage, ResetStage::Rebuilding, "{:?}", K::KIND);
        const DECODE_FAILURE: &str = r#"unrecognized value "unheard-of""#;
        assert!(
            error_chain(&err.error).contains(DECODE_FAILURE),
            "{:?}: {err:?}",
            K::KIND
        );
        assert_eq!(lib.status(id), IntakeStatus::Extracted, "{:?}", K::KIND);

        let row = lib
            .trail(id)
            .pop()
            .unwrap_or_else(|| panic!("{:?}: the failed chunk plan left no trail row", K::KIND));
        assert_eq!(
            (
                row.stage.as_str(),
                row.sub_step.as_str(),
                row.outcome.as_str()
            ),
            ("chunk", "chunk", "fail"),
            "{:?}",
            K::KIND
        );
        assert_eq!(row.actor_detail.as_deref(), Some(K::trail_actor()));
        assert!(row.pipeline_run_id.starts_with(K::trail_prefix()));
        let message = row.error_message.as_deref().expect("an error message");
        assert!(message.contains(DECODE_FAILURE), "{:?}: {message}", K::KIND);
    }

    #[tokio::test]
    async fn resume_on_an_already_clean_library_is_a_noop() {
        resume_on_a_clean_library_is_a_noop::<IngestError>().await;
        resume_on_a_clean_library_is_a_noop::<GleanError>().await;
    }

    async fn resume_on_a_clean_library_is_a_noop<K: Fixture>() {
        const DIM: usize = 8;
        let mut lib = Library::new();
        let ids = lib.seed::<K>(1, DIM).await;

        let report = lib
            .reset::<K, _>(&Fake { dim: DIM, tag: 5.0 }, "same-model", true)
            .await
            .expect("resume noop");

        // Nothing was Extracted, so nothing rebuilt — and the
        // destructive steps 1-3 were skipped: stamps, table, vectors,
        // and status all still carry the seeded state.
        assert_eq!(report.intakes_reembedded, 0);
        assert_eq!(report.chunks_written, 0);
        assert!(report.skipped_empty.is_empty());
        assert_eq!(
            lib.corpus.meta_get(EMBED_MODEL_KEY).expect("get"),
            Some("old-model".to_string())
        );
        assert!(lib.tags(ids[0]).await.iter().all(|&t| t == 1.0));
        assert_eq!(lib.status(ids[0]), IntakeStatus::Embedded);
    }

    #[tokio::test]
    async fn an_intake_without_a_corpus_tree_is_skipped_and_left_extracted() {
        without_a_corpus_tree_is_skipped_and_left_extracted::<IngestError>().await;
        without_a_corpus_tree_is_skipped_and_left_extracted::<GleanError>().await;
    }

    async fn without_a_corpus_tree_is_skipped_and_left_extracted<K: Fixture>() {
        const DIM: usize = 4;
        let mut lib = Library::new();
        // One healthy seed so the chunks table exists.
        let healthy = lib.seed::<K>(1, DIM).await[0];
        // One Extracted intake with no corpus tree at all.
        let bare = lib
            .catalog
            .register_intake(K::KIND, &K::new_intake("sha-bare".to_string()))
            .expect("register")
            .intake()
            .intake_id;
        lib.catalog
            .set_intake_status(K::KIND, bare, IntakeStatus::Extracted)
            .expect("status");

        let report = lib
            .reset::<K, _>(&Fake { dim: DIM, tag: 5.0 }, "old-model", true)
            .await
            .expect("resume");

        assert_eq!(report.skipped_empty, vec![bare], "{:?}", K::KIND);
        assert_eq!(report.intakes_reembedded, 0);
        // The skipped intake stays Extracted for a follow-up; the
        // healthy one was untouched by the resume run.
        assert_eq!(lib.status(bare), IntakeStatus::Extracted);
        assert_eq!(lib.status(healthy), IntakeStatus::Embedded);
    }

    /// A reset re-embeds every item under the model it is given, so a
    /// resubmit under that model finds the item up to date.
    #[tokio::test]
    async fn a_resubmit_under_the_model_a_reset_used_is_a_noop() {
        resubmit_under_the_model_a_reset_used_is_a_noop::<IngestError>().await;
        resubmit_under_the_model_a_reset_used_is_a_noop::<GleanError>().await;
    }

    async fn resubmit_under_the_model_a_reset_used_is_a_noop<K: Fixture>() {
        let mut lib = Library::new();
        let dir = lib.dir.path().to_path_buf();
        let file = K::write_source(&dir);
        let (_, first) = K::submit(&file, &mut lib.corpus, &mut lib.catalog, &dir, None).await;

        reset_and_rechunk(
            K::KIND,
            &lib.catalog,
            &lib.corpus,
            &dir,
            &Fake { dim: 8, tag: 1.0 },
            &embed_cfg("another-model"),
            false,
        )
        .await
        .expect("reset");
        let (no_op, second) = K::submit(
            &file,
            &mut lib.corpus,
            &mut lib.catalog,
            &dir,
            Some("another-model"),
        )
        .await;

        assert!(
            no_op,
            "{:?}: an item the reset re-embedded under another-model ran again under it",
            K::KIND
        );
        assert_eq!(second, first);
    }

    /// Seed one paper intake whose glean found no abstract, through the
    /// production tree builder, and leave it where `glean_paper` leaves
    /// such a paper: `Embedded`, with no chunk rows.
    fn seed_without_abstract(catalog: &mut Catalog, corpus: &mut Corpus, blocks: &[Block]) -> i64 {
        let intake_id = catalog
            .register_intake(
                ItemKind::Paper,
                &NewIntake::new("sha-bare".to_string()).format("pdf".to_string()),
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
    ) -> (Library, i64, ResetReport) {
        const DIM: usize = 4;
        let mut lib = Library::new();
        lib.seed::<GleanError>(1, DIM).await;
        let bare = seed_without_abstract(&mut lib.catalog, &mut lib.corpus, blocks);

        let report = reset_and_rechunk(
            ItemKind::Paper,
            &lib.catalog,
            &lib.corpus,
            &lib.lancedb_dir,
            &Fake { dim: DIM, tag: 9.0 },
            &embed_cfg("new-model"),
            false,
        )
        .await
        .expect("reset");
        (lib, bare, report)
    }

    /// Without an abstract, the body's first paragraph sits at toc
    /// position 0. The reset leaves it unembedded, as the glean did.
    #[tokio::test]
    async fn a_paper_without_an_abstract_whose_first_leaf_is_a_paragraph_gets_no_rows() {
        let blocks = [
            block(BlockKind::Body, BODY),
            block(BlockKind::Body, "A second body paragraph."),
        ];
        let (lib, bare, report) = reset_beside_a_paper_without_an_abstract(&blocks).await;

        assert!(
            lib.tags(bare).await.is_empty(),
            "a paper without an abstract had its first body paragraph embedded as one"
        );
        assert_eq!(lib.status(bare), IntakeStatus::Embedded);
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
        let (lib, bare, report) = reset_beside_a_paper_without_an_abstract(&blocks).await;

        assert_eq!(
            lib.status(bare),
            IntakeStatus::Embedded,
            "a paper without an abstract was left behind by the reset: {report:?}"
        );
        assert!(lib.tags(bare).await.is_empty());
        assert!(report.skipped_empty.is_empty(), "{report:?}");
    }

    /// The stores `kind` keeps under `cfg`'s root, created empty.
    fn seed_stores(cfg: &Config, kind: ItemKind) {
        let stores = KindStores::from_config(cfg, kind).expect("a kind with stores");
        // The seed handles are released by falling out of the statement.
        Catalog::open_for_write_unbacked(&stores.catalog_db).expect("seed catalog");
        Corpus::open_for_write(&stores.corpus_db).expect("seed corpus");
    }

    /// An embedder for `execute_reset` that records that it was asked
    /// for.
    fn embedder_noting(
        asked: &Cell<bool>,
    ) -> impl FnOnce() -> std::future::Ready<Result<(EmbedConfig, Fake)>> + '_ {
        move || {
            asked.set(true);
            std::future::ready(Ok((embed_cfg("fake-1"), Fake { dim: 4, tag: 1.0 })))
        }
    }

    /// A whole-library pass registers one run row on the kind's own
    /// catalog, under the kind's own command name, and closes it with a
    /// terminal status, so `bookrack runs list` shows that the pass
    /// happened and tells a paper reset from a book one. An empty
    /// library still counts as a pass: the run is about the invocation,
    /// not about how many items it touched.
    #[tokio::test]
    async fn reset_registers_and_closes_one_run() {
        registers_and_closes_one_run::<IngestError>().await;
        registers_and_closes_one_run::<GleanError>().await;
    }

    async fn registers_and_closes_one_run<K: Fixture>() {
        let (_tmp, cfg) = empty_root();
        seed_stores(&cfg, K::KIND);
        let asked = Cell::new(false);

        let report = execute_reset(&cfg, K::KIND, false, embedder_noting(&asked))
            .await
            .expect("reset succeeds on an empty library");

        assert_eq!(report, VectorsResetReport::default());
        assert_eq!(
            runs(&cfg, K::KIND),
            vec![(K::run_command().to_string(), Some("ok".to_string()))]
        );
        assert!(asked.get(), "{:?}: the reset resolved no embedder", K::KIND);
        let other = match K::KIND {
            ItemKind::Book => ItemKind::Paper,
            _ => ItemKind::Book,
        };
        let other_catalog = KindStores::from_config(&cfg, other)
            .expect("a kind with stores")
            .catalog_db;
        assert!(
            !other_catalog.exists() || runs(&cfg, other).is_empty(),
            "{:?}: the other kind's catalog carries a run row",
            K::KIND,
        );
    }

    /// A resume with nothing at `Extracted` is not a pass: it reports
    /// that it resumed and did nothing, and leaves no run row.
    #[tokio::test]
    async fn a_resume_with_nothing_to_resume_reports_zero_and_registers_nothing() {
        for kind in [ItemKind::Book, ItemKind::Paper] {
            let (_tmp, cfg) = empty_root();
            seed_stores(&cfg, kind);
            let asked = Cell::new(false);

            let report = execute_reset(&cfg, kind, true, embedder_noting(&asked))
                .await
                .expect("resume");

            assert_eq!(
                report,
                VectorsResetReport {
                    resumed: true,
                    ..VectorsResetReport::default()
                }
            );
            assert!(
                runs(&cfg, kind).is_empty(),
                "{kind:?}: {:?}",
                runs(&cfg, kind)
            );
            assert!(
                !asked.get(),
                "{kind:?}: a resume with nothing to resume resolved an embedder"
            );
        }
    }

    #[tokio::test]
    async fn a_resume_on_an_empty_root_reports_zero_and_creates_no_store() {
        for kind in [ItemKind::Book, ItemKind::Paper] {
            let (tmp, cfg) = empty_root();
            let asked = Cell::new(false);

            let report = execute_reset(&cfg, kind, true, embedder_noting(&asked))
                .await
                .expect("resume on an empty root");

            assert_eq!(
                report,
                VectorsResetReport {
                    resumed: true,
                    ..VectorsResetReport::default()
                }
            );
            assert!(
                store_files(tmp.path()).is_empty(),
                "{kind:?}: a resume with nothing to resume created {:?}",
                store_files(tmp.path()),
            );
            assert!(
                !asked.get(),
                "{kind:?}: a resume with nothing to resume resolved an embedder"
            );
        }
    }
}
