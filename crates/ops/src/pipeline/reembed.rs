// SPDX-License-Identifier: Apache-2.0

//! Re-embed: rebuild a kind's dense store from the chunks already on
//! disk, without re-extracting or re-chunking any source file.
//!
//! Each item's chunk rows are read back with
//! [`ChunkReader::scan_partition`], mapped to [`ChunkPlan`]s by dropping
//! the vector column, and fed back through [`embed_chunks`]. That owns
//! the delete-then-append, churn, and cold-start ANN decisions and the
//! index-stamp check, so a re-embed meets a stamp mismatch as an ingest
//! or a glean does. The corpus node tree is not touched.
//!
//! The pass is written once for books and papers. Each kind keeps its
//! own pipeline error, [`IngestError`] or [`GleanError`], which callers
//! and the error classifier read to tell one kind's failure from the
//! other's. What else differs between the kinds — the refusal of an
//! intake that is not `Embedded`, the trail rows' actor, metrics, and
//! failure text, the names in `pipeline_runs` and in an error chain — is
//! held by `KindReembed`, implemented on the two error types. The public
//! entry points take the kind as an [`ItemKind`] and report a failure as
//! an [`eyre::Report`] whose chain holds the kind's error.

use std::collections::HashSet;
use std::path::Path;
use std::time::Instant;

use bookrack_catalog::{Catalog, CatalogError, Intake, IntakeStatus};
use bookrack_config::{Config, EmbedConfig};
use bookrack_core::{ItemKind, PartitionIdx, error_chain};
use bookrack_corpus::Corpus;
use bookrack_embed::Embedder;
use bookrack_extract::EXTRACTOR_VERSION;
use bookrack_text::ChunkPlan;
use bookrack_vectors::{ChunkReader, ChunkRow, VectorsError};
use eyre::{Context, Result};

use crate::pipeline::book::{IngestError, maintenance_run_id};
use crate::pipeline::common::embed::{EmbedRunReport, EmbedSource, EmbedStageError, embed_chunks};
use crate::pipeline::common::trail::audit_as;
use crate::pipeline::no_vector_store;
use crate::pipeline::paper::GleanError;
use crate::pipeline_runs::{close_run, open_run};
use crate::reads::view::KindStores;

/// A planned per-item re-embed: what the pass would do to this
/// `intake_id`.
#[derive(Debug, Clone)]
pub struct ReembedPlan {
    pub intake_id: i64,
    pub partition: PartitionIdx,
    pub chunk_count: usize,
    pub total_chars: usize,
}

/// What the pass produced for one intake.
#[derive(Debug, Clone)]
pub struct ReembedOutcome {
    pub intake_id: i64,
    pub embed_run: EmbedRunReport,
}

/// What one pass produced.
#[derive(Debug, Clone, Default)]
pub struct ReembedReport {
    pub intakes: Vec<ReembedOutcome>,
    /// Intakes the pass skipped because their partition held no chunks
    /// (e.g. an aborted prior embed). Not an error.
    pub skipped_empty: Vec<i64>,
}

/// Plan a re-embed of `kind`'s intakes without writing anything: one
/// [`ReembedPlan`] for each intake at [`IntakeStatus::Embedded`] whose
/// partition holds chunks, or for `only` when set. The intake ids are
/// the set a later [`execute_reembed_from_plan`] pins to.
///
/// The catalog is read through its read-only door. With no catalog on
/// disk the plan is empty, unless `only` names an intake, which is then
/// reported as unknown. The target set is resolved before the chunks
/// table is looked at, so an unknown id is reported whether or not the
/// table exists; with no table on disk the plan is empty.
///
/// When `stale_only` is true the target set is restricted to intakes
/// whose stored `extractor_version` does not equal this binary's
/// [`EXTRACTOR_VERSION`] — the filter [`reembed_all`] applies, so the
/// plan and the pass agree.
pub async fn plan_reembed(
    cfg: &Config,
    kind: ItemKind,
    only: Option<i64>,
    stale_only: bool,
) -> Result<Vec<ReembedPlan>> {
    match kind {
        ItemKind::Book => plan_on_disk::<IngestError>(cfg, only, stale_only).await,
        ItemKind::Paper => plan_on_disk::<GleanError>(cfg, only, stale_only).await,
        ItemKind::Reference => Err(no_vector_store()),
    }
}

/// Re-embed `kind`'s intakes in `pinned_ids`, the set an earlier
/// [`plan_reembed`] returned. Strict: every id must still resolve to an
/// intake at [`IntakeStatus::Embedded`], else the pass aborts before it
/// writes a vector.
///
/// Opens the kind's catalog and corpus for writing and checks the
/// pinned set against the catalog. Only then does it call `embed` once
/// for the model and the client to embed with, register the pass in
/// `pipeline_runs`, and close that row with the pass's outcome: a
/// pinned set the catalog refuses returns before `embed` is called and
/// registers no run.
///
/// An empty `pinned_ids` returns an empty report before any of that: no
/// store is opened or created, `embed` is not called, and no run is
/// registered.
pub async fn execute_reembed_from_plan<E, F>(
    cfg: &Config,
    kind: ItemKind,
    pinned_ids: &[i64],
    embed: F,
) -> Result<ReembedReport>
where
    E: Embedder,
    F: FnOnce() -> Result<(EmbedConfig, E)>,
{
    match kind {
        ItemKind::Book => execute_pinned::<IngestError, E, F>(cfg, pinned_ids, embed).await,
        ItemKind::Paper => execute_pinned::<GleanError, E, F>(cfg, pinned_ids, embed).await,
        ItemKind::Reference => Err(no_vector_store()),
    }
}

/// Re-embed `kind`'s intakes at [`IntakeStatus::Embedded`], or just
/// `only` when set. A failure on one intake aborts the pass, once a
/// trail row records it, so the caller sees the first error as it was.
///
/// When `stale_only` is true the target set is further restricted to
/// intakes whose stored `extractor_version` does not equal this
/// binary's [`EXTRACTOR_VERSION`]; combines with `only` by
/// intersection.
///
/// When `only_ids` is `Some`, the target set is exactly that list —
/// `only` and `stale_only` are ignored. Each id must resolve to an
/// intake at [`IntakeStatus::Embedded`]: an unknown id aborts with the
/// kind's unknown-intake error, a known one elsewhere with its refusal
/// of an intake it cannot re-embed. Used by destructive RPCs to pin the
/// execute leg to the dry-run leg's confirmed set.
///
/// Every re-embedded intake gets an `embed` trail row, and one pass
/// writes them all under one run id. Its `item_state` row then records
/// `cfg`'s model and the time of the re-embed, through
/// [`Catalog::record_reembedded`], which leaves the rest of the row as
/// it was. An intake whose partition held no chunks gets neither and is
/// listed in [`ReembedReport::skipped_empty`].
// The target selectors are three independent arguments; a struct would
// carry the same three fields into every call.
#[allow(clippy::too_many_arguments)]
pub async fn reembed_all<E: Embedder>(
    kind: ItemKind,
    catalog: &Catalog,
    corpus: &Corpus,
    lancedb_dir: &Path,
    cfg: &EmbedConfig,
    embedder: &E,
    only: Option<i64>,
    only_ids: Option<&[i64]>,
    stale_only: bool,
) -> Result<ReembedReport> {
    match kind {
        ItemKind::Book => Ok(pass::<IngestError, E>(
            catalog,
            corpus,
            lancedb_dir,
            cfg,
            embedder,
            only,
            only_ids,
            stale_only,
        )
        .await?),
        ItemKind::Paper => Ok(pass::<GleanError, E>(
            catalog,
            corpus,
            lancedb_dir,
            cfg,
            embedder,
            only,
            only_ids,
            stale_only,
        )
        .await?),
        ItemKind::Reference => Err(no_vector_store()),
    }
}

/// Re-embed one of `kind`'s intakes: read its rows back, drop their
/// vectors, and run [`embed_chunks`] on the resulting [`ChunkPlan`]s.
///
/// An empty partition, or no chunks table on disk, returns a zeroed
/// report and creates nothing; a caller may treat that as a skip.
pub async fn reembed_item<E: Embedder>(
    kind: ItemKind,
    intake_id: i64,
    embedder: &E,
    corpus: &Corpus,
    lancedb_dir: &Path,
    cfg: &EmbedConfig,
) -> Result<EmbedRunReport> {
    match kind {
        ItemKind::Book => {
            Ok(
                reembed_one::<IngestError, E>(intake_id, embedder, corpus, lancedb_dir, cfg)
                    .await?,
            )
        }
        ItemKind::Paper => {
            Ok(reembed_one::<GleanError, E>(intake_id, embedder, corpus, lancedb_dir, cfg).await?)
        }
        ItemKind::Reference => Err(no_vector_store()),
    }
}

/// What the pass does its own way for one kind, implemented on the
/// kind's pipeline error.
trait KindReembed:
    std::error::Error
    + Send
    + Sync
    + 'static
    + From<CatalogError>
    + From<VectorsError>
    + From<EmbedStageError>
{
    /// The kind whose intakes the pass re-embeds.
    const KIND: ItemKind;
    /// The `actor_detail` of the pass's trail rows, and the prefix of
    /// the run id one pass writes them under.
    const TRAIL_ACTOR: &'static str;
    /// The kind's names in `pipeline_runs` and in an error chain.
    const LABELS: Labels;

    /// The refusal of an id the catalog does not hold.
    fn unknown_intake(id: i64) -> Self;
    /// The refusal of an intake that is not at `Embedded`.
    fn not_embedded(id: i64) -> Self;
    /// The `metric_summary` of the trail row a re-embedded intake
    /// leaves.
    fn trail_metrics(run: &EmbedRunReport) -> String;
}

/// What one kind's pass is called in `pipeline_runs` and in an error
/// chain.
struct Labels {
    /// The command the execute leg registers its run under.
    run_command: &'static str,
    /// The context of a failure to open the catalog.
    open_catalog: &'static str,
    /// The context of a failure to open the corpus.
    open_corpus: &'static str,
    /// The context of a failure to plan.
    plan: &'static str,
    /// The context of a failure of the pass.
    pass: &'static str,
}

/// A book's pass writes its trail as `reembed`, with the embed run's
/// batch and character counts.
impl KindReembed for IngestError {
    const KIND: ItemKind = ItemKind::Book;
    const TRAIL_ACTOR: &'static str = "reembed";
    const LABELS: Labels = Labels {
        run_command: "reembed",
        open_catalog: "open catalog",
        open_corpus: "open corpus",
        plan: "plan reembed",
        pass: "reembed_all",
    };

    fn unknown_intake(id: i64) -> Self {
        IngestError::UnknownIntake(id)
    }

    fn not_embedded(id: i64) -> Self {
        IngestError::IntakeNotEmbedded(id)
    }

    fn trail_metrics(run: &EmbedRunReport) -> String {
        format!(
            r#"{{"chunks":{},"batches":{},"shrink_events":{},"chars":{},"reused":{}}}"#,
            run.chunks_written, run.batches, run.shrink_events, run.total_chars, run.chunks_reused
        )
    }
}

/// A paper's pass writes its trail as `glean-reembed`, with the chunk
/// counts only.
impl KindReembed for GleanError {
    const KIND: ItemKind = ItemKind::Paper;
    const TRAIL_ACTOR: &'static str = "glean-reembed";
    const LABELS: Labels = Labels {
        run_command: "papers_reembed",
        open_catalog: "open papers catalog",
        open_corpus: "open papers corpus",
        plan: "plan papers reembed",
        pass: "papers reembed_all",
    };

    fn unknown_intake(id: i64) -> Self {
        GleanError::UnknownIntake(id)
    }

    fn not_embedded(id: i64) -> Self {
        GleanError::IntakeNotRebuildable(id)
    }

    fn trail_metrics(run: &EmbedRunReport) -> String {
        format!(
            r#"{{"chunks":{},"reused":{}}}"#,
            run.chunks_written, run.chunks_reused
        )
    }
}

/// The stores `cfg`'s data root holds for `K`'s kind.
fn stores_of<K: KindReembed>(cfg: &Config) -> Result<KindStores> {
    KindStores::from_config(cfg, K::KIND).ok_or_else(no_vector_store)
}

async fn plan_on_disk<K: KindReembed>(
    cfg: &Config,
    only: Option<i64>,
    stale_only: bool,
) -> Result<Vec<ReembedPlan>> {
    let stores = stores_of::<K>(cfg)?;
    let Some(catalog) = Catalog::open(&stores.catalog_db).context(K::LABELS.open_catalog)? else {
        return match only {
            Some(id) => Err(K::unknown_intake(id)).context(K::LABELS.plan),
            None => Ok(Vec::new()),
        };
    };
    plan::<K>(&catalog, &stores.lancedb_dir, only, None, stale_only)
        .await
        .context(K::LABELS.plan)
}

async fn execute_pinned<K, E, F>(
    cfg: &Config,
    pinned_ids: &[i64],
    embed: F,
) -> Result<ReembedReport>
where
    K: KindReembed,
    E: Embedder,
    F: FnOnce() -> Result<(EmbedConfig, E)>,
{
    if pinned_ids.is_empty() {
        return Ok(ReembedReport::default());
    }
    let stores = stores_of::<K>(cfg)?;
    let catalog = Catalog::open_for_write(&stores.catalog_db, &cfg.backup_dir())
        .context(K::LABELS.open_catalog)?;
    let corpus = Corpus::open_for_write(&stores.corpus_db).context(K::LABELS.open_corpus)?;
    let targets = collect_pinned_targets::<K>(&catalog, pinned_ids).context(K::LABELS.pass)?;
    let (embed_cfg, embedder) = embed()?;
    let run = open_run(
        &catalog,
        &stores.catalog_db,
        K::LABELS.run_command,
        cfg.data_dir().to_str(),
    );
    let result = reembed_targets::<K, E>(
        &catalog,
        &corpus,
        &stores.lancedb_dir,
        &embed_cfg,
        &embedder,
        targets,
    )
    .await
    .context(K::LABELS.pass);
    close_run(&catalog, run, result.is_ok());
    result
}

/// [`plan_reembed`] against an open catalog, with the target selectors
/// of [`reembed_all`].
async fn plan<K: KindReembed>(
    catalog: &Catalog,
    lancedb_dir: &Path,
    only: Option<i64>,
    only_ids: Option<&[i64]>,
    stale_only: bool,
) -> std::result::Result<Vec<ReembedPlan>, K> {
    let targets = targets::<K>(catalog, only, only_ids, stale_only)?;
    let mut plans = Vec::new();
    if targets.is_empty() {
        return Ok(plans);
    }
    let Some(store) = ChunkReader::open(lancedb_dir).await? else {
        return Ok(plans);
    };
    for intake in targets {
        let intake_id = intake.intake_id;
        let partition = PartitionIdx::new(intake_id);
        let rows = store.scan_partition(partition).await?;
        if rows.is_empty() {
            continue;
        }
        let total_chars = rows.iter().map(|r| r.text.chars().count()).sum();
        plans.push(ReembedPlan {
            intake_id,
            partition,
            chunk_count: rows.len(),
            total_chars,
        });
    }
    Ok(plans)
}

/// [`reembed_all`] for `K`'s kind.
// The target selectors are three independent arguments; a struct would
// carry the same three fields into every call.
#[allow(clippy::too_many_arguments)]
async fn pass<K: KindReembed, E: Embedder>(
    catalog: &Catalog,
    corpus: &Corpus,
    lancedb_dir: &Path,
    cfg: &EmbedConfig,
    embedder: &E,
    only: Option<i64>,
    only_ids: Option<&[i64]>,
    stale_only: bool,
) -> std::result::Result<ReembedReport, K> {
    let targets = targets::<K>(catalog, only, only_ids, stale_only)?;
    reembed_targets::<K, E>(catalog, corpus, lancedb_dir, cfg, embedder, targets).await
}

/// Re-embed `targets` in order, under one run id, stopping at the first
/// intake that fails once a trail row records it.
async fn reembed_targets<K: KindReembed, E: Embedder>(
    catalog: &Catalog,
    corpus: &Corpus,
    lancedb_dir: &Path,
    cfg: &EmbedConfig,
    embedder: &E,
    targets: Vec<Intake>,
) -> std::result::Result<ReembedReport, K> {
    let run_id = maintenance_run_id(K::TRAIL_ACTOR);
    let mut report = ReembedReport::default();
    for intake in targets {
        let intake_id = intake.intake_id;
        let sha = intake.source_sha256.as_str();
        let root_raw = PartitionIdx::new(intake_id).root().get();
        let started = Instant::now();
        let embed_run =
            match reembed_one::<K, E>(intake_id, embedder, corpus, lancedb_dir, cfg).await {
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
        if embed_run.chunks_written == 0 {
            report.skipped_empty.push(intake_id);
            continue;
        }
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
        catalog.record_reembedded(root_raw, &cfg.model, &catalog.now_iso()?)?;
        report.intakes.push(ReembedOutcome {
            intake_id,
            embed_run,
        });
    }
    Ok(report)
}

/// [`reembed_item`] for `K`'s kind.
async fn reembed_one<K: KindReembed, E: Embedder>(
    intake_id: i64,
    embedder: &E,
    corpus: &Corpus,
    lancedb_dir: &Path,
    cfg: &EmbedConfig,
) -> std::result::Result<EmbedRunReport, K> {
    let plans = read_chunk_plans(lancedb_dir, PartitionIdx::new(intake_id)).await?;
    if plans.is_empty() {
        return Ok(EmbedRunReport::default());
    }
    Ok(embed_chunks(
        &plans,
        EmbedSource::Recompute,
        embedder,
        corpus,
        lancedb_dir,
        cfg,
    )
    .await?)
}

/// The intakes a plan or a pass visits: exactly `only_ids` when set,
/// else every intake at `Embedded` or just `only`, narrowed to the
/// stale ones when `stale_only` is set.
fn targets<K: KindReembed>(
    catalog: &Catalog,
    only: Option<i64>,
    only_ids: Option<&[i64]>,
    stale_only: bool,
) -> std::result::Result<Vec<Intake>, K> {
    if let Some(ids) = only_ids {
        return collect_pinned_targets::<K>(catalog, ids);
    }
    let mut targets = collect_targets::<K>(catalog, only)?;
    if stale_only {
        let stale: HashSet<i64> = catalog
            .stale_partitions(K::KIND, EXTRACTOR_VERSION)?
            .into_iter()
            .collect();
        targets.retain(|intake| stale.contains(&intake.intake_id));
    }
    Ok(targets)
}

fn collect_targets<K: KindReembed>(
    catalog: &Catalog,
    only: Option<i64>,
) -> std::result::Result<Vec<Intake>, K> {
    Ok(match only {
        Some(id) => {
            let intake = catalog
                .intake_by_id(id)?
                .ok_or_else(|| K::unknown_intake(id))?;
            if intake.status != IntakeStatus::Embedded {
                return Err(K::not_embedded(id));
            }
            vec![intake]
        }
        None => catalog.intakes_with_status(K::KIND, IntakeStatus::Embedded)?,
    })
}

fn collect_pinned_targets<K: KindReembed>(
    catalog: &Catalog,
    ids: &[i64],
) -> std::result::Result<Vec<Intake>, K> {
    ids.iter()
        .map(|&id| {
            let intake = catalog
                .intake_by_id(id)?
                .ok_or_else(|| K::unknown_intake(id))?;
            if intake.status != IntakeStatus::Embedded {
                return Err(K::not_embedded(id));
            }
            Ok(intake)
        })
        .collect()
}

/// Scan the partition and drop the vector column. With no chunks table
/// on disk there is nothing to read and none is created.
async fn read_chunk_plans(
    lancedb_dir: &Path,
    partition: PartitionIdx,
) -> std::result::Result<Vec<ChunkPlan>, VectorsError> {
    let Some(store) = ChunkReader::open(lancedb_dir).await? else {
        return Ok(Vec::new());
    };
    let rows = store.scan_partition(partition).await?;
    Ok(rows.into_iter().map(row_to_plan).collect())
}

fn row_to_plan(row: ChunkRow) -> ChunkPlan {
    ChunkPlan {
        start_node_id: row.start_node_id,
        start_char_offset: row.start_char_offset,
        end_node_id: row.end_node_id,
        end_char_offset: row.end_char_offset,
        text: row.text,
        norm_chunk_sha256: row.norm_chunk_sha256,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Future;

    use bookrack_catalog::{ItemState, NewIntake, NewItemState};
    use bookrack_embed::{EmbedError, Result as EmbedResult};
    use bookrack_vectors::ChunkStore;

    use crate::pipeline::common::stamps::current_index_stamps;
    use crate::pipeline::test_roots::{empty_root, runs, store_files};

    /// One kind's fixture for the tests both kinds run, with what the
    /// kind writes and refuses written out by hand.
    trait Fixture: KindReembed + std::fmt::Debug {
        /// A new intake of this kind, registered under `sha`.
        fn new_intake(sha: String) -> NewIntake;
        /// The `actor_detail` of the kind's trail rows.
        fn trail_actor() -> &'static str;
        /// The run-id prefix of the kind's trail rows.
        fn trail_prefix() -> &'static str;
        /// The keys of the kind's ok trail row's `metric_summary`.
        fn metric_keys() -> &'static [&'static str];
        /// The command the kind's execute leg registers its run under.
        fn run_command() -> &'static str;
        /// The id `self` refuses as unknown, when it is that refusal.
        fn unknown_id(&self) -> Option<i64>;
        /// The id `self` refuses as not re-embeddable, when it is that
        /// refusal.
        fn not_embedded_id(&self) -> Option<i64>;
        /// Whether `self` is the embedder's own failure.
        fn is_embed_failure(&self) -> bool;
    }

    impl Fixture for IngestError {
        fn new_intake(sha: String) -> NewIntake {
            NewIntake::new(sha).format("txt").byte_size(1)
        }
        fn trail_actor() -> &'static str {
            "reembed"
        }
        fn trail_prefix() -> &'static str {
            "reembed-"
        }
        fn metric_keys() -> &'static [&'static str] {
            &["batches", "chars", "chunks", "reused", "shrink_events"]
        }
        fn run_command() -> &'static str {
            "reembed"
        }
        fn unknown_id(&self) -> Option<i64> {
            match self {
                IngestError::UnknownIntake(id) => Some(*id),
                _ => None,
            }
        }
        fn not_embedded_id(&self) -> Option<i64> {
            match self {
                IngestError::IntakeNotEmbedded(id) => Some(*id),
                _ => None,
            }
        }
        fn is_embed_failure(&self) -> bool {
            matches!(self, IngestError::Embed(_))
        }
    }

    impl Fixture for GleanError {
        fn new_intake(sha: String) -> NewIntake {
            NewIntake::new(sha).format("pdf".to_string())
        }
        fn trail_actor() -> &'static str {
            "glean-reembed"
        }
        fn trail_prefix() -> &'static str {
            "glean-reembed-"
        }
        fn metric_keys() -> &'static [&'static str] {
            &["chunks", "reused"]
        }
        fn run_command() -> &'static str {
            "papers_reembed"
        }
        fn unknown_id(&self) -> Option<i64> {
            match self {
                GleanError::UnknownIntake(id) => Some(*id),
                _ => None,
            }
        }
        fn not_embedded_id(&self) -> Option<i64> {
            match self {
                GleanError::IntakeNotRebuildable(id) => Some(*id),
                _ => None,
            }
        }
        fn is_embed_failure(&self) -> bool {
            matches!(self, GleanError::Embed(_))
        }
    }

    /// A toy embedder whose vector encodes its call generation, so a
    /// test can prove the vectors changed.
    struct Fake {
        generation: u8,
    }

    impl Embedder for Fake {
        fn embed_batch(
            &self,
            texts: &[String],
        ) -> impl Future<Output = EmbedResult<Vec<Vec<f32>>>> + Send {
            let n = texts.len();
            let generation = self.generation;
            async move {
                Ok((0..n)
                    .map(|_| {
                        let mut v = vec![0.0f32; 4];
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

    /// The `error_message` an [`Offline`] failure leaves on either
    /// kind's trail: the whole cause chain, down to the backend's words.
    const OFFLINE_TRAIL_ERROR: &str = "embed error: Ollama unreachable: test embedder offline";

    fn fake_row(intake_id: i64, offset: i64, text: &str) -> ChunkRow {
        let node = PartitionIdx::new(intake_id)
            .node_id(offset)
            .expect("offset in range");
        ChunkRow {
            vector: vec![1.0, 0.0, 0.0, 0.0],
            text: text.to_string(),
            start_node_id: node,
            start_char_offset: 0,
            end_node_id: node,
            end_char_offset: text.len() as i32,
            norm_chunk_sha256: format!("sha-p{intake_id}-o{offset}"),
        }
    }

    async fn seed_partition(lancedb_dir: &Path, intake_id: i64, count: usize) {
        let store = ChunkStore::open_for_write(lancedb_dir, 4)
            .await
            .expect("open");
        let rows: Vec<ChunkRow> = (0..count as i64)
            .map(|o| fake_row(intake_id, o + 1, &format!("chunk {intake_id}-{o}")))
            .collect();
        store.append(&rows).await.expect("seed");
    }

    fn seed_catalog_embedded<K: Fixture>(catalog: &mut Catalog, intake_ids: &[i64]) {
        for &id in intake_ids {
            let reg = catalog
                .register_intake(K::KIND, &K::new_intake(format!("sha-{id}")))
                .expect("register");
            assert_eq!(reg.intake().intake_id, id);
            catalog
                .set_intake_status(K::KIND, id, IntakeStatus::Embedded)
                .expect("status");
        }
    }

    fn stamp_corpus(corpus: &mut Corpus, model: &str, dim: u32) {
        let stamps = current_index_stamps(model, dim);
        corpus.reconcile_index_stamps(&stamps).expect("reconcile");
    }

    fn embed_cfg(model: &str) -> EmbedConfig {
        EmbedConfig {
            model: model.to_string(),
            ..EmbedConfig::default()
        }
    }

    async fn partition_tags(lancedb_dir: &Path, intake_id: i64) -> Vec<f32> {
        let store = ChunkStore::open_for_write(lancedb_dir, 4)
            .await
            .expect("open");
        store
            .scan_partition(PartitionIdx::new(intake_id))
            .await
            .expect("scan")
            .iter()
            .map(|row| row.vector[1])
            .collect()
    }

    #[tokio::test]
    async fn plan_reembed_lists_only_embedded_intakes_with_chunks() {
        lists_only_embedded_intakes_with_chunks::<IngestError>().await;
        lists_only_embedded_intakes_with_chunks::<GleanError>().await;
    }

    async fn lists_only_embedded_intakes_with_chunks<K: Fixture>() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut catalog = Catalog::open_in_memory().expect("catalog");
        seed_catalog_embedded::<K>(&mut catalog, &[1, 2]);
        seed_partition(dir.path(), 1, 3).await;
        // Partition 2 left empty: planner skips it.

        let plans = plan::<K>(&catalog, dir.path(), None, None, false)
            .await
            .expect("plan");
        assert_eq!(plans.len(), 1);
        assert_eq!(plans[0].intake_id, 1);
        assert_eq!(plans[0].chunk_count, 3);
    }

    #[tokio::test]
    async fn plan_reembed_respects_stale_only() {
        respects_stale_only::<IngestError>().await;
        respects_stale_only::<GleanError>().await;
    }

    async fn respects_stale_only<K: Fixture>() {
        // Both intakes carry chunks, but only one has a stale
        // extractor_version. With `stale_only = true` the plan must
        // match what `reembed_all(stale_only = true)` will actually run.
        let dir = tempfile::tempdir().expect("tempdir");
        let mut catalog = Catalog::open_in_memory().expect("catalog");
        seed_catalog_embedded::<K>(&mut catalog, &[1, 2]);
        seed_partition(dir.path(), 1, 3).await;
        seed_partition(dir.path(), 2, 2).await;
        // Pin intake 1 at the current `EXTRACTOR_VERSION` so the
        // default-zero state cannot be mistaken for stale, then mark
        // intake 2 stale by stamping a version below it.
        catalog
            .set_extraction(K::KIND, 1, "fake", EXTRACTOR_VERSION)
            .expect("pin extractor_version on intake 1");
        catalog
            .set_extraction(K::KIND, 2, "fake", EXTRACTOR_VERSION.saturating_sub(1))
            .expect("override extractor_version on intake 2");

        let full = plan::<K>(&catalog, dir.path(), None, None, false)
            .await
            .expect("plan full");
        assert_eq!(full.len(), 2);

        let stale = plan::<K>(&catalog, dir.path(), None, None, true)
            .await
            .expect("plan stale");
        assert_eq!(stale.len(), 1);
        assert_eq!(stale[0].intake_id, 2);
    }

    #[tokio::test]
    async fn plan_reembed_aborts_on_unknown_and_non_embedded_pinned_ids() {
        aborts_on_unknown_and_non_embedded_pinned_ids::<IngestError>().await;
        aborts_on_unknown_and_non_embedded_pinned_ids::<GleanError>().await;
    }

    async fn aborts_on_unknown_and_non_embedded_pinned_ids<K: Fixture>() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut catalog = Catalog::open_in_memory().expect("catalog");
        seed_catalog_embedded::<K>(&mut catalog, &[1]);
        seed_partition(dir.path(), 1, 3).await;

        let err = plan::<K>(&catalog, dir.path(), None, Some(&[1, 9_999]), false)
            .await
            .expect_err("an unknown pinned id must abort");
        assert_eq!(err.unknown_id(), Some(9_999), "got {err:?}");

        // A known id outside `Embedded` aborts too.
        let pending = catalog
            .register_intake(K::KIND, &K::new_intake("sha-pending".to_string()))
            .expect("register")
            .intake()
            .intake_id;
        let err = plan::<K>(&catalog, dir.path(), None, Some(&[1, pending]), false)
            .await
            .expect_err("a non-embedded pinned id must abort");
        assert_eq!(err.not_embedded_id(), Some(pending), "got {err:?}");
    }

    #[tokio::test]
    async fn reembed_item_replaces_vectors_in_place() {
        replaces_vectors_in_place::<IngestError>().await;
        replaces_vectors_in_place::<GleanError>().await;
    }

    async fn replaces_vectors_in_place<K: Fixture>() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut corpus = Corpus::open_in_memory().expect("corpus");
        let mut catalog = Catalog::open_in_memory().expect("catalog");
        stamp_corpus(&mut corpus, "fake-1", 4);
        seed_catalog_embedded::<K>(&mut catalog, &[1]);
        seed_partition(dir.path(), 1, 5).await;

        let before = ChunkStore::open_for_write(dir.path(), 4)
            .await
            .expect("open")
            .count_rows()
            .await
            .expect("count");
        assert_eq!(before, 5);

        let cfg = embed_cfg("fake-1");
        let report = reembed_one::<K, _>(1, &Fake { generation: 7 }, &corpus, dir.path(), &cfg)
            .await
            .expect("reembed");
        assert_eq!(report.chunks_written, 5);

        let store = ChunkStore::open_for_write(dir.path(), 4)
            .await
            .expect("open");
        assert_eq!(store.count_rows().await.expect("count"), 5);
        let rows = store
            .scan_partition(PartitionIdx::new(1))
            .await
            .expect("scan");
        for row in &rows {
            // Generation byte landed in slot 1 — proves the rows were
            // rewritten rather than left untouched.
            assert_eq!(row.vector[1], 7.0);
        }
    }

    #[tokio::test]
    async fn reembed_all_visits_every_embedded_intake() {
        visits_every_embedded_intake::<IngestError>().await;
        visits_every_embedded_intake::<GleanError>().await;
    }

    async fn visits_every_embedded_intake<K: Fixture>() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut corpus = Corpus::open_in_memory().expect("corpus");
        let mut catalog = Catalog::open_in_memory().expect("catalog");
        stamp_corpus(&mut corpus, "fake-1", 4);
        seed_catalog_embedded::<K>(&mut catalog, &[1, 2, 3]);
        seed_partition(dir.path(), 1, 2).await;
        seed_partition(dir.path(), 2, 4).await;
        // intake 3 has no chunks: should land in skipped_empty.

        let cfg = embed_cfg("fake-1");
        let report = pass::<K, _>(
            &catalog,
            &corpus,
            dir.path(),
            &cfg,
            &Fake { generation: 9 },
            None,
            None,
            false,
        )
        .await
        .expect("reembed_all");

        assert_eq!(report.intakes.len(), 2);

        // Each reembedded item gets an embed-ok trail row; the whole
        // pass shares one run id. The chunkless intake records nothing.
        let mut run_ids = std::collections::HashSet::new();
        for (id, chunks) in [(1, 2), (2, 4)] {
            let rows = catalog
                .pipeline_audit_for_book(PartitionIdx::new(id).root().get())
                .expect("trail");
            let last = rows.last().expect("trail rows");
            assert_eq!(last.stage, "embed");
            assert_eq!(last.outcome, "ok");
            assert_eq!(last.actor_detail.as_deref(), Some(K::trail_actor()));
            assert!(last.pipeline_run_id.starts_with(K::trail_prefix()));
            run_ids.insert(last.pipeline_run_id.clone());

            let metrics: serde_json::Map<String, serde_json::Value> = serde_json::from_str(
                last.metric_summary
                    .as_deref()
                    .expect("an ok row carries metrics"),
            )
            .expect("metrics are a JSON object");
            let mut keys: Vec<&str> = metrics.keys().map(String::as_str).collect();
            keys.sort_unstable();
            assert_eq!(keys, K::metric_keys(), "{metrics:?}");
            assert_eq!(metrics["chunks"], chunks, "{metrics:?}");
        }
        assert_eq!(run_ids.len(), 1, "one invocation, one run id");
        assert!(
            catalog
                .pipeline_audit_for_book(PartitionIdx::new(3).root().get())
                .expect("trail")
                .is_empty()
        );

        let ids: Vec<i64> = report.intakes.iter().map(|o| o.intake_id).collect();
        assert_eq!(ids, vec![1, 2]);
        assert_eq!(report.skipped_empty, vec![3]);
    }

    #[tokio::test]
    async fn reembed_all_only_ids_pins_the_set_and_ignores_only_and_stale_only() {
        only_ids_pins_the_set::<IngestError>().await;
        only_ids_pins_the_set::<GleanError>().await;
    }

    async fn only_ids_pins_the_set<K: Fixture>() {
        let dir = tempfile::tempdir().expect("tempdir");
        let corpus = Corpus::open_in_memory().expect("corpus");
        let mut catalog = Catalog::open_in_memory().expect("catalog");
        seed_catalog_embedded::<K>(&mut catalog, &[1, 2]);
        seed_partition(dir.path(), 1, 3).await;
        seed_partition(dir.path(), 2, 2).await;

        // `only` names an unknown id and `stale_only` is on: were
        // either consulted, the call would abort or filter the pinned
        // target away. The pinned list alone decides.
        let report = pass::<K, _>(
            &catalog,
            &corpus,
            dir.path(),
            &embed_cfg("fake-1"),
            &Fake { generation: 7 },
            Some(9_999),
            Some(&[1]),
            true,
        )
        .await
        .expect("reembed");
        assert_eq!(report.intakes.len(), 1);
        assert_eq!(report.intakes[0].intake_id, 1);
        assert_eq!(report.intakes[0].embed_run.chunks_written, 3);

        // The pinned partition was rewritten; the unpinned one was not.
        assert!(
            partition_tags(dir.path(), 1)
                .await
                .iter()
                .all(|&t| t == 7.0)
        );
        assert!(
            partition_tags(dir.path(), 2)
                .await
                .iter()
                .all(|&t| t == 0.0)
        );
    }

    #[tokio::test]
    async fn reembed_all_aborts_on_embed_failure_and_audits_the_fail() {
        aborts_on_embed_failure_and_audits_the_fail::<IngestError>().await;
        aborts_on_embed_failure_and_audits_the_fail::<GleanError>().await;
    }

    async fn aborts_on_embed_failure_and_audits_the_fail<K: Fixture>() {
        let dir = tempfile::tempdir().expect("tempdir");
        let corpus = Corpus::open_in_memory().expect("corpus");
        let mut catalog = Catalog::open_in_memory().expect("catalog");
        seed_catalog_embedded::<K>(&mut catalog, &[1]);
        seed_partition(dir.path(), 1, 3).await;

        let err = pass::<K, _>(
            &catalog,
            &corpus,
            dir.path(),
            &embed_cfg("fake-1"),
            &Offline,
            None,
            None,
            false,
        )
        .await
        .expect_err("the offline embedder must abort the run");
        assert!(err.is_embed_failure(), "got {err:?}");

        // The failure landed as an audit row on the partition root.
        let root_raw = PartitionIdx::new(1).root().get();
        let rows = catalog
            .pipeline_audit_for_book(root_raw)
            .expect("audit rows");
        let fail = rows
            .iter()
            .find(|r| {
                r.stage == "embed"
                    && r.outcome == "fail"
                    && r.actor_detail.as_deref() == Some(K::trail_actor())
            })
            .unwrap_or_else(|| panic!("expected a {} fail row, got {rows:?}", K::trail_actor()));
        assert_eq!(
            fail.error_message.as_deref(),
            Some(OFFLINE_TRAIL_ERROR),
            "{:?}",
            K::KIND
        );
    }

    #[tokio::test]
    async fn an_empty_partition_is_skipped_and_planning_writes_nothing() {
        empty_partition_is_skipped::<IngestError>().await;
        empty_partition_is_skipped::<GleanError>().await;
    }

    async fn empty_partition_is_skipped<K: Fixture>() {
        let dir = tempfile::tempdir().expect("tempdir");
        let corpus = Corpus::open_in_memory().expect("corpus");
        let mut catalog = Catalog::open_in_memory().expect("catalog");
        seed_catalog_embedded::<K>(&mut catalog, &[1, 2]);
        // Partition 1 left empty; partition 2 carries chunks.
        seed_partition(dir.path(), 2, 2).await;

        // The planner lists only the non-empty partition and leaves
        // the stored vectors untouched.
        let plans = plan::<K>(&catalog, dir.path(), None, None, false)
            .await
            .expect("plan");
        assert_eq!(plans.len(), 1);
        assert_eq!(plans[0].intake_id, 2);
        assert_eq!(plans[0].chunk_count, 2);
        assert!(
            partition_tags(dir.path(), 2)
                .await
                .iter()
                .all(|&t| t == 0.0)
        );

        // The driver buckets the empty partition as skipped, not failed.
        let report = pass::<K, _>(
            &catalog,
            &corpus,
            dir.path(),
            &embed_cfg("fake-1"),
            &Fake { generation: 7 },
            None,
            None,
            false,
        )
        .await
        .expect("reembed");
        assert_eq!(report.skipped_empty, vec![1]);
        assert_eq!(report.intakes.len(), 1);
        assert_eq!(report.intakes[0].intake_id, 2);
    }

    #[tokio::test]
    async fn plan_reembed_naming_an_unknown_intake_reports_it_without_creating_the_vector_table() {
        naming_an_unknown_intake_creates_no_vector_table::<IngestError>().await;
        naming_an_unknown_intake_creates_no_vector_table::<GleanError>().await;
    }

    async fn naming_an_unknown_intake_creates_no_vector_table<K: Fixture>() {
        let dir = tempfile::tempdir().expect("tempdir");
        let lancedb_dir = dir.path().join("lancedb");
        let catalog = Catalog::open_in_memory().expect("catalog");

        let err = plan::<K>(&catalog, &lancedb_dir, Some(9_999_999), None, false)
            .await
            .expect_err("an id the catalog does not hold cannot be planned");

        assert_eq!(err.unknown_id(), Some(9_999_999), "{err:?}");
        assert!(
            !lancedb_dir.exists(),
            "planning created the vector table it found missing",
        );
    }

    #[tokio::test]
    async fn reembedding_with_no_vector_table_reports_zero_and_creates_none() {
        no_vector_table_reports_zero::<IngestError>().await;
        no_vector_table_reports_zero::<GleanError>().await;
    }

    async fn no_vector_table_reports_zero<K: Fixture>() {
        let dir = tempfile::tempdir().expect("tempdir");
        let lancedb_dir = dir.path().join("lancedb");
        let corpus = Corpus::open_for_write(&dir.path().join("corpus.db")).expect("corpus");

        let report = reembed_one::<K, _>(1, &Offline, &corpus, &lancedb_dir, &embed_cfg("fake-1"))
            .await
            .expect("nothing to reembed");

        assert_eq!(
            report,
            EmbedRunReport::default(),
            "nothing was there to write"
        );
        assert!(
            !lancedb_dir.exists(),
            "reembedding created the vector table it found missing",
        );
    }

    /// The pass registers on its execute leg, on the kind's own catalog
    /// and under the kind's own command name. The plan leg is a dry run
    /// and stays out of the registry.
    #[tokio::test]
    async fn reembed_registers_on_the_execute_leg_only() {
        registers_on_the_execute_leg_only::<IngestError>().await;
        registers_on_the_execute_leg_only::<GleanError>().await;
    }

    async fn registers_on_the_execute_leg_only<K: Fixture>() {
        let (_tmp, cfg) = empty_root();
        seed_library::<K>(&cfg).await;

        let plan = plan_reembed(&cfg, K::KIND, None, false)
            .await
            .expect("plan");
        let pinned: Vec<i64> = plan.iter().map(|p| p.intake_id).collect();
        assert_eq!(pinned, vec![1], "the seeded intake is planned");
        assert!(
            runs(&cfg, K::KIND).is_empty(),
            "the plan leg registers nothing"
        );

        execute_reembed_from_plan(&cfg, K::KIND, &pinned, || {
            Ok((embed_cfg("fake-1"), Fake { generation: 1 }))
        })
        .await
        .expect("execute");

        assert_eq!(
            runs(&cfg, K::KIND),
            vec![(K::run_command().to_string(), Some("ok".to_string()))]
        );
    }

    /// The execute leg records the model and time of the re-embed in the
    /// state of each item it rewrites, and keeps the rest of the row. An
    /// item it skips for an empty partition keeps its whole row.
    #[tokio::test]
    async fn reembed_records_the_model_and_time_on_each_item_it_rewrites() {
        records_the_model_and_time::<IngestError>().await;
        records_the_model_and_time::<GleanError>().await;
    }

    async fn records_the_model_and_time<K: Fixture>() {
        let (_tmp, cfg) = empty_root();
        seed_library::<K>(&cfg).await;
        let stores = KindStores::from_config(&cfg, K::KIND).expect("a kind with stores");
        let earlier = "2020-01-01T00:00:00Z";
        let root = |id: i64| PartitionIdx::new(id).root().get();
        {
            let mut catalog =
                Catalog::open_for_write_unbacked(&stores.catalog_db).expect("seed catalog");
            // Intake 2 is at `Embedded` with no chunks in its partition.
            seed_catalog_embedded::<K>(&mut catalog, &[2]);
            for id in [1, 2] {
                catalog
                    .upsert_book_state(
                        &NewItemState::new(root(id), id, "embed")
                            .embed_model("old-model")
                            .parsed_at(earlier)
                            .embedded_at(earlier),
                    )
                    .expect("seed item state");
            }
        }
        let state = |id: i64| {
            Catalog::open_read_only(&stores.catalog_db)
                .expect("open read-only")
                .book_state(root(id))
                .expect("read item state")
                .expect("item state present")
        };
        let (before_1, before_2) = (state(1), state(2));

        let report = execute_reembed_from_plan(&cfg, K::KIND, &[1, 2], || {
            Ok((embed_cfg("fake-1"), Fake { generation: 1 }))
        })
        .await
        .expect("execute");
        assert_eq!(report.skipped_empty, vec![2], "{:?}: {report:?}", K::KIND);

        let after_1 = state(1);
        assert_ne!(
            after_1.embedded_at.as_deref(),
            Some(earlier),
            "{:?}: the re-embed left the item's embed time where its last embed put it",
            K::KIND,
        );
        assert_eq!(
            after_1,
            ItemState {
                embed_model: Some("fake-1".to_string()),
                embedded_at: after_1.embedded_at.clone(),
                ..before_1
            },
            "{:?}: the re-embed changed more of the item's state than the model and time",
            K::KIND,
        );
        assert_eq!(
            state(2),
            before_2,
            "{:?}: the re-embed wrote the state of an item it skipped",
            K::KIND,
        );
    }

    /// Seed `K`'s stores under `cfg`'s data root with one intake at
    /// `Embedded` and at this binary's extractor version, whose
    /// partition holds two chunks.
    async fn seed_library<K: Fixture>(cfg: &Config) {
        let stores = KindStores::from_config(cfg, K::KIND).expect("a kind with stores");
        let mut catalog =
            Catalog::open_for_write_unbacked(&stores.catalog_db).expect("seed catalog");
        seed_catalog_embedded::<K>(&mut catalog, &[1]);
        catalog
            .set_extraction(K::KIND, 1, "fake", EXTRACTOR_VERSION)
            .expect("pin extractor_version");
        drop(catalog);
        // The seed handle is released by falling out of the statement.
        Corpus::open_for_write(&stores.corpus_db).expect("seed corpus");
        seed_partition(&stores.lancedb_dir, 1, 2).await;
    }

    /// An empty plan's execute leg on a data root with nothing under it
    /// leaves the root as it found it, and never asks for an embedder.
    #[tokio::test]
    async fn executing_an_empty_reembed_plan_on_an_empty_root_creates_no_store() {
        empty_plan_on_an_empty_root::<IngestError>().await;
        empty_plan_on_an_empty_root::<GleanError>().await;
    }

    async fn empty_plan_on_an_empty_root<K: Fixture>() {
        let (tmp, cfg) = empty_root();
        let resolved = std::cell::Cell::new(false);

        let report = execute_reembed_from_plan(&cfg, K::KIND, &[], || {
            resolved.set(true);
            Ok((embed_cfg("fake-1"), Fake { generation: 1 }))
        })
        .await
        .expect("execute an empty plan on an empty root");

        let left: Vec<String> = std::fs::read_dir(tmp.path())
            .expect("read the data root")
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            left.is_empty(),
            "{:?}: an empty reembed plan created {left:?}",
            K::KIND,
        );
        assert!(
            report.intakes.is_empty() && report.skipped_empty.is_empty(),
            "{:?}: {report:?}",
            K::KIND,
        );
        assert!(
            !resolved.get(),
            "{:?}: an empty reembed plan resolved an embedder",
            K::KIND,
        );
    }

    /// An empty plan's execute leg on a library — here a `--stale-only`
    /// plan with nothing stale — registers no run and rewrites no
    /// vector.
    #[tokio::test]
    async fn executing_an_empty_reembed_plan_on_a_library_registers_no_run() {
        empty_plan_on_a_library::<IngestError>().await;
        empty_plan_on_a_library::<GleanError>().await;
    }

    async fn empty_plan_on_a_library<K: Fixture>() {
        let (_tmp, cfg) = empty_root();
        seed_library::<K>(&cfg).await;
        let stores = KindStores::from_config(&cfg, K::KIND).expect("a kind with stores");
        let resolved = std::cell::Cell::new(false);

        let plan = plan_reembed(&cfg, K::KIND, None, true)
            .await
            .expect("plan the stale intakes");
        assert!(plan.is_empty(), "{:?}: nothing is stale: {plan:?}", K::KIND);
        let pinned: Vec<i64> = plan.iter().map(|p| p.intake_id).collect();

        execute_reembed_from_plan(&cfg, K::KIND, &pinned, || {
            resolved.set(true);
            Ok((embed_cfg("fake-1"), Fake { generation: 1 }))
        })
        .await
        .expect("execute an empty plan on a library");

        assert_eq!(
            runs(&cfg, K::KIND),
            Vec::<(String, Option<String>)>::new(),
            "{:?}: an empty reembed plan registered a run",
            K::KIND,
        );
        assert_eq!(
            partition_tags(&stores.lancedb_dir, 1).await,
            vec![0.0, 0.0],
            "{:?}: an empty reembed plan rewrote vectors",
            K::KIND,
        );
        assert!(
            !resolved.get(),
            "{:?}: an empty reembed plan resolved an embedder",
            K::KIND,
        );
    }

    /// An execute leg whose pinned set no longer holds refuses before it
    /// resolves an embedder or registers a run: an intake that left
    /// `Embedded` after the plan, and an id the catalog does not hold,
    /// each leave `pipeline_runs` and the vectors as they were.
    #[tokio::test]
    async fn a_reembed_execute_leg_refusing_its_pinned_set_registers_no_run() {
        refusing_its_pinned_set_registers_no_run::<IngestError>().await;
        refusing_its_pinned_set_registers_no_run::<GleanError>().await;
    }

    async fn refusing_its_pinned_set_registers_no_run<K: Fixture>() {
        let (_tmp, cfg) = empty_root();
        seed_library::<K>(&cfg).await;
        let stores = KindStores::from_config(&cfg, K::KIND).expect("a kind with stores");
        let pinned: Vec<i64> = plan_reembed(&cfg, K::KIND, None, false)
            .await
            .expect("plan")
            .iter()
            .map(|p| p.intake_id)
            .collect();
        assert_eq!(
            pinned,
            vec![1],
            "{:?}: the seeded intake is planned",
            K::KIND
        );
        Catalog::open_for_write_unbacked(&stores.catalog_db)
            .expect("open catalog")
            .set_intake_status(K::KIND, 1, IntakeStatus::Extracted)
            .expect("move the planned intake out of Embedded");

        for (ids, refused) in [(pinned.clone(), "left Embedded"), (vec![9_999], "unknown")] {
            let resolved = std::cell::Cell::new(false);
            let err = execute_reembed_from_plan(&cfg, K::KIND, &ids, || {
                resolved.set(true);
                Ok((embed_cfg("fake-1"), Fake { generation: 1 }))
            })
            .await
            .expect_err("a pinned set that no longer holds is refused");
            let cause = err
                .chain()
                .find_map(|cause| cause.downcast_ref::<K>())
                .unwrap_or_else(|| panic!("{:?}: no {:?} error in {err:?}", K::KIND, K::KIND));
            let refused_id = cause.not_embedded_id().or(cause.unknown_id());
            assert_eq!(
                refused_id,
                Some(ids[0]),
                "{:?}: the {refused} intake is not the refusal: {err:?}",
                K::KIND,
            );
            assert_eq!(
                runs(&cfg, K::KIND),
                Vec::<(String, Option<String>)>::new(),
                "{:?}: refusing a pinned set whose intake is {refused} registered a run",
                K::KIND,
            );
            assert!(
                !resolved.get(),
                "{:?}: refusing a pinned set whose intake is {refused} resolved an embedder",
                K::KIND,
            );
            assert_eq!(
                partition_tags(&stores.lancedb_dir, 1).await,
                vec![0.0, 0.0],
                "{:?}: refusing a pinned set whose intake is {refused} rewrote vectors",
                K::KIND,
            );
        }
    }

    #[tokio::test]
    async fn plan_reembed_on_an_empty_root_creates_no_store() {
        for kind in [ItemKind::Book, ItemKind::Paper] {
            let (tmp, cfg) = empty_root();

            let plan = plan_reembed(&cfg, kind, None, false)
                .await
                .expect("plan on an empty root");

            assert!(plan.is_empty(), "{kind:?}: an empty root plans no work");
            assert!(
                store_files(tmp.path()).is_empty(),
                "{kind:?}: a reembed plan created {:?}",
                store_files(tmp.path()),
            );
        }
    }

    #[tokio::test]
    async fn plan_reembed_naming_an_unknown_intake_on_an_empty_root_reports_it_and_creates_no_store()
     {
        unknown_on_an_empty_root::<IngestError>().await;
        unknown_on_an_empty_root::<GleanError>().await;
    }

    async fn unknown_on_an_empty_root<K: Fixture>() {
        let (tmp, cfg) = empty_root();

        let err = plan_reembed(&cfg, K::KIND, Some(9_999_999), false)
            .await
            .expect_err("an id no catalog holds cannot be planned");

        assert!(
            err.chain()
                .any(|cause| cause.downcast_ref::<K>().and_then(K::unknown_id) == Some(9_999_999)),
            "{err:?}",
        );
        assert!(
            store_files(tmp.path()).is_empty(),
            "a reembed plan created {:?}",
            store_files(tmp.path()),
        );
    }
}
