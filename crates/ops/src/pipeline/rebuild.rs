// SPDX-License-Identifier: Apache-2.0

//! Corpus rebuild: regenerate a kind's corpus tree from the envelopes
//! in its intake store, without re-extracting any source file.
//!
//! For each intake whose lifecycle is past `Extracted` and whose
//! `stored_path` points to a readable envelope, the cached extraction
//! is read back and the kind's tree is built from it again: a book's
//! through [`ingest_structure`], a paper's through `build_structure`
//! with its abstract reseated from the `node_publication_attrs` row the
//! glean wrote. The chunks live in LanceDB and are not touched here:
//! partition layout is deterministic from `intake_id`, so the rebuilt
//! nodes keep the ids the vectors point at.
//!
//! The daemon's two-step protocol drives it: [`plan_rebuild`] computes
//! the dry-run classification, and [`execute_rebuild_from_plan`] acts on
//! the exact target set the dry run pinned, then either stamps the
//! corpus from the vectors on disk or re-embeds the rebuilt intakes
//! through [`reembed_all`].
//!
//! The pass is written once for books and papers. Each kind keeps its
//! own pipeline error, [`IngestError`] or [`GleanError`], which callers
//! and the error classifier read to tell one kind's failure from the
//! other's. What else differs between the kinds — the refusal of an
//! intake that is not rebuildable, how the tree is built, the names in
//! an error chain — is held by `KindRebuild`, implemented on the two
//! error types. The public entry points take the kind as an
//! [`ItemKind`] and report a failure as an [`eyre::Report`] whose chain
//! holds the kind's error.

use std::collections::HashSet;
use std::path::Path;

use bookrack_catalog::{Catalog, CatalogError, Intake, IntakeStatus};
use bookrack_config::{Config, EmbedConfig};
use bookrack_core::{ItemKind, NodeType};
use bookrack_corpus::{Corpus, CorpusError};
use bookrack_embed::Embedder;
use bookrack_extract::EXTRACTOR_VERSION;
use bookrack_extract::envelope::{self, EnvelopeError, ExtractionEnvelope};
use bookrack_vectors::{ChunkReader, VectorsError};
use eyre::{Context, Result};

use crate::pipeline::book::{IngestError, StructureParams, ingest_structure};
use crate::pipeline::common::stamps::current_index_stamps;
use crate::pipeline::no_corpus;
use crate::pipeline::paper::{GleanError, build_structure};
use crate::pipeline::reembed::reembed_all;
use crate::reads::view::KindStores;

/// Per-intake outcome bucket the driver fills in.
#[derive(Debug, Clone, Default)]
pub struct RebuildReport {
    /// Intakes whose corpus tree was successfully rebuilt from the
    /// envelope.
    pub rebuilt: Vec<i64>,
    /// Intakes whose `intake.stored_path` is empty or whose envelope
    /// file does not exist on disk.
    pub missing_envelope: Vec<i64>,
    /// Intakes whose envelope's `source_sha256` did not match the
    /// catalog row's. The driver does not re-extract; the operator
    /// must decide.
    pub mismatched: Vec<i64>,
    /// Intakes the driver skipped because their envelope could not be
    /// parsed (corrupt JSON, schema_version drift, etc) or the tree
    /// could not be built from it.
    pub failed: Vec<(i64, String)>,
}

/// What to rebuild and how.
#[derive(Debug, Clone, Default)]
pub struct RebuildParams {
    /// When set, restrict the rebuild to this intake only. An unknown
    /// id, or one not in a rebuildable state, aborts the call with the
    /// kind's unknown-intake error or its refusal of an intake it
    /// cannot rebuild.
    pub only: Option<i64>,
    /// When true, restrict the rebuild to intakes whose stored
    /// `extractor_version` does not equal this binary's
    /// [`EXTRACTOR_VERSION`] — the partitions whose derived content
    /// was produced by an older extractor and so most needs a refresh.
    /// Combines with [`Self::only`] by intersection.
    pub stale_only: bool,
    /// When set, the target set is exactly this list of intake ids —
    /// [`Self::only`] and [`Self::stale_only`] are ignored. Each id
    /// must resolve to an existing catalog row in a rebuildable state;
    /// any unknown or non-rebuildable id aborts the whole call, as
    /// [`Self::only`] does, before any tree is written.
    ///
    /// Used by destructive RPCs to pin the execute leg to the exact
    /// target set the operator confirmed during the dry-run leg,
    /// independent of catalog drift between the two RPCs.
    pub only_ids: Option<Vec<i64>>,
    /// When true, do not write anything: produce a [`RebuildReport`]
    /// that classifies each intake (rebuildable / missing_envelope /
    /// mismatched / failed) but skips the actual structure call.
    pub dry_run: bool,
}

/// Aggregate outcome of [`execute_rebuild_from_plan`]: the rebuild
/// classification plus the stamp or re-embed the execute leg performed
/// after it.
#[derive(Debug, Clone, Default)]
pub struct ExecuteRebuildOutcome {
    pub report: RebuildReport,
    /// `Some(true)` if [`stamp_index_from_existing_chunks`] wrote
    /// stamps; `Some(false)` if the chunks table was empty so no
    /// stamping happened; `None` when the `include_vectors` path took
    /// precedence and stamping was skipped intentionally.
    pub stamped_from_existing_chunks: Option<bool>,
    /// Set when `include_vectors = true`: number of intakes
    /// re-embedded and total chunks written.
    pub reembed: Option<ReembedSummary>,
}

/// Counts surfaced when an execute included a follow-up re-embed.
#[derive(Debug, Clone, Default)]
pub struct ReembedSummary {
    pub intakes: usize,
    pub chunks_written: usize,
}

/// Rebuild the corpus tree of each of `kind`'s rebuildable intakes —
/// `Extracted`, `DedupHold`, or `Embedded` — from its envelope on disk.
/// Returns the outcome bucket: per-intake success, per-intake skip
/// reasons.
pub fn rebuild_from_intakes(
    kind: ItemKind,
    corpus: &mut Corpus,
    catalog: &Catalog,
    params: &RebuildParams,
) -> Result<RebuildReport> {
    match kind {
        ItemKind::Book => Ok(rebuild::<IngestError>(corpus, catalog, params)?),
        ItemKind::Paper => Ok(rebuild::<GleanError>(corpus, catalog, params)?),
        ItemKind::Reference => Err(no_corpus()),
    }
}

/// Stamp `kind`'s corpus `index_meta` with the build parameters of the
/// vectors currently on disk in `lancedb_dir`.
///
/// Use after a rebuild that refreshed the corpus tree without touching
/// the chunks table: the rebuilt corpus would otherwise carry no
/// stamps, and the query path's `verify_index_stamps` gate would refuse
/// to serve until a separate `vectors reembed` writes them. Reads the
/// vector dimension from the chunks table's schema — the on-disk source
/// of truth — and takes the embedding model from `embed_model` (the
/// caller's configured runtime value). The chunk and normalize versions
/// come from this binary's compiled-in constants on the documented
/// assumption that a rebuild does not bump them; if it did, the vectors
/// are stale and a reembed is the right path, not this helper.
///
/// Returns `Ok(true)` if stamps were written or already matched,
/// `Ok(false)` if the chunks table is missing or empty (nothing to
/// stamp against — the caller is expected to embed before serving).
/// A stamp mismatch — pre-existing stamps that disagree with the
/// inferred ones — is propagated with the kind's error on the chain.
pub async fn stamp_index_from_existing_chunks(
    kind: ItemKind,
    corpus: &Corpus,
    lancedb_dir: &Path,
    embed_model: &str,
) -> Result<bool> {
    match kind {
        ItemKind::Book => Ok(stamp::<IngestError>(corpus, lancedb_dir, embed_model).await?),
        ItemKind::Paper => Ok(stamp::<GleanError>(corpus, lancedb_dir, embed_model).await?),
        ItemKind::Reference => Err(no_corpus()),
    }
}

/// Compute a rebuild plan of `kind` without writing anything. Returns
/// the classification buckets a subsequent [`execute_rebuild_from_plan`]
/// call will pin to.
///
/// The catalog is read through its read-only door and the corpus is
/// not opened. With no catalog on disk the plan is empty, unless `only`
/// names an intake, which is then reported as unknown.
pub fn plan_rebuild(
    cfg: &Config,
    kind: ItemKind,
    only: Option<i64>,
    stale_only: bool,
) -> Result<RebuildReport> {
    match kind {
        ItemKind::Book => plan::<IngestError>(cfg, only, stale_only),
        ItemKind::Paper => plan::<GleanError>(cfg, only, stale_only),
        ItemKind::Reference => Err(no_corpus()),
    }
}

/// Execute a rebuild of `kind` against the exact pinned set computed by
/// an earlier [`plan_rebuild`] call. Strict: every id in `pinned_ids`
/// must still resolve to a rebuildable catalog row, else the call
/// aborts without writing.
///
/// Opens the kind's corpus and catalog for writing and rebuilds the
/// pinned trees. When any tree was rebuilt, `embed_config` is called
/// once for the configuration the library is built with: with
/// `include_vectors` the rebuilt intakes are re-embedded under it
/// through [`reembed_all`] with the client `embedder` builds from it;
/// without, the corpus is stamped with its model through
/// [`stamp_index_from_existing_chunks`] and no client is built.
///
/// An empty `pinned_ids` returns the default outcome before any store
/// is opened, and calls neither closure.
pub async fn execute_rebuild_from_plan<E, C, B>(
    cfg: &Config,
    kind: ItemKind,
    pinned_ids: &[i64],
    include_vectors: bool,
    embed_config: C,
    embedder: B,
) -> Result<ExecuteRebuildOutcome>
where
    E: Embedder,
    C: FnOnce() -> Result<EmbedConfig>,
    B: FnOnce(&EmbedConfig) -> Result<E>,
{
    match kind {
        ItemKind::Book => {
            execute::<IngestError, E, C, B>(
                cfg,
                pinned_ids,
                include_vectors,
                embed_config,
                embedder,
            )
            .await
        }
        ItemKind::Paper => {
            execute::<GleanError, E, C, B>(cfg, pinned_ids, include_vectors, embed_config, embedder)
                .await
        }
        ItemKind::Reference => Err(no_corpus()),
    }
}

/// What the rebuild does its own way for one kind, implemented on the
/// kind's pipeline error.
trait KindRebuild:
    std::error::Error
    + Send
    + Sync
    + 'static
    + From<CatalogError>
    + From<CorpusError>
    + From<VectorsError>
{
    /// The kind whose intakes the rebuild visits.
    const KIND: ItemKind;
    /// The kind's names in an error chain.
    const LABELS: Labels;

    /// The refusal of an id the catalog does not hold.
    fn unknown_intake(id: i64) -> Self;
    /// The refusal of an intake that is not in a rebuildable state.
    fn not_rebuildable(id: i64) -> Self;
    /// Build `intake_id`'s tree from `envelope` into `corpus`. An `Err`
    /// is the reason the intake is filed under
    /// [`RebuildReport::failed`].
    fn build_tree(
        corpus: &mut Corpus,
        catalog: &Catalog,
        intake_id: i64,
        envelope: &ExtractionEnvelope,
    ) -> std::result::Result<(), String>;
}

/// The contexts one kind's rebuild wraps its failures in.
struct Labels {
    /// A failure to open the catalog.
    open_catalog: &'static str,
    /// A failure to open the corpus.
    open_corpus: &'static str,
    /// A failure to plan.
    plan: &'static str,
    /// A failure of the execute leg's rebuild.
    rebuild: &'static str,
    /// A failure of the re-embed after the rebuild.
    reembed: &'static str,
    /// A failure to stamp the corpus after the rebuild.
    stamp: &'static str,
}

/// A book's tree is built from the whole extraction, under a `Work`
/// root.
impl KindRebuild for IngestError {
    const KIND: ItemKind = ItemKind::Book;
    const LABELS: Labels = Labels {
        open_catalog: "open catalog",
        open_corpus: "open corpus",
        plan: "plan rebuild",
        rebuild: "rebuild",
        reembed: "reembed after rebuild",
        stamp: "stamp index_meta after rebuild",
    };

    fn unknown_intake(id: i64) -> Self {
        IngestError::UnknownIntake(id)
    }

    fn not_rebuildable(id: i64) -> Self {
        IngestError::IntakeNotEmbedded(id)
    }

    fn build_tree(
        corpus: &mut Corpus,
        _catalog: &Catalog,
        intake_id: i64,
        envelope: &ExtractionEnvelope,
    ) -> std::result::Result<(), String> {
        ingest_structure(
            corpus,
            intake_id,
            NodeType::Work,
            &envelope.extraction,
            &StructureParams::default(),
        )
        .map(|_| ())
        .map_err(|e| e.to_string())
    }
}

/// A paper's tree is built from the extraction's blocks, with the
/// abstract the catalog holds for it.
impl KindRebuild for GleanError {
    const KIND: ItemKind = ItemKind::Paper;
    const LABELS: Labels = Labels {
        open_catalog: "open papers catalog",
        open_corpus: "open papers corpus",
        plan: "plan papers rebuild",
        rebuild: "papers rebuild",
        reembed: "papers reembed after rebuild",
        stamp: "stamp papers index_meta after rebuild",
    };

    fn unknown_intake(id: i64) -> Self {
        GleanError::UnknownIntake(id)
    }

    fn not_rebuildable(id: i64) -> Self {
        GleanError::IntakeNotRebuildable(id)
    }

    fn build_tree(
        corpus: &mut Corpus,
        catalog: &Catalog,
        intake_id: i64,
        envelope: &ExtractionEnvelope,
    ) -> std::result::Result<(), String> {
        let abstract_text = catalog
            .publication_attrs(intake_id, ItemKind::Paper)
            .map_err(|e| e.to_string())?
            .and_then(|attrs| attrs.abstract_text);
        build_structure(
            corpus,
            intake_id,
            abstract_text,
            &envelope.extraction.blocks,
        )
        .map(|_| ())
        .map_err(|e| e.to_string())
    }
}

/// The stores `cfg`'s data root holds for `K`'s kind.
fn stores_of<K: KindRebuild>(cfg: &Config) -> Result<KindStores> {
    KindStores::from_config(cfg, K::KIND).ok_or_else(no_corpus)
}

fn plan<K: KindRebuild>(
    cfg: &Config,
    only: Option<i64>,
    stale_only: bool,
) -> Result<RebuildReport> {
    let stores = stores_of::<K>(cfg)?;
    let Some(catalog) = Catalog::open(&stores.catalog_db).context(K::LABELS.open_catalog)? else {
        return match only {
            Some(id) => Err(K::unknown_intake(id)).context(K::LABELS.plan),
            None => Ok(RebuildReport::default()),
        };
    };
    let params = RebuildParams {
        only,
        stale_only,
        dry_run: true,
        ..Default::default()
    };
    walk_rebuild_targets::<K>(&catalog, &params, |_, _| Ok(())).context(K::LABELS.plan)
}

async fn execute<K, E, C, B>(
    cfg: &Config,
    pinned_ids: &[i64],
    include_vectors: bool,
    embed_config: C,
    embedder: B,
) -> Result<ExecuteRebuildOutcome>
where
    K: KindRebuild,
    E: Embedder,
    C: FnOnce() -> Result<EmbedConfig>,
    B: FnOnce(&EmbedConfig) -> Result<E>,
{
    if pinned_ids.is_empty() {
        return Ok(ExecuteRebuildOutcome::default());
    }
    let stores = stores_of::<K>(cfg)?;
    let mut corpus = Corpus::open_for_write(&stores.corpus_db).context(K::LABELS.open_corpus)?;
    let catalog = Catalog::open_for_write(&stores.catalog_db, &cfg.backup_dir())
        .context(K::LABELS.open_catalog)?;

    let report = rebuild::<K>(
        &mut corpus,
        &catalog,
        &RebuildParams {
            only_ids: Some(pinned_ids.to_vec()),
            dry_run: false,
            ..Default::default()
        },
    )
    .context(K::LABELS.rebuild)?;

    let mut outcome = ExecuteRebuildOutcome {
        report,
        ..Default::default()
    };
    if outcome.report.rebuilt.is_empty() {
        return Ok(outcome);
    }

    let embed_cfg = embed_config()?;
    if include_vectors {
        let client = embedder(&embed_cfg)?;
        let reembed = reembed_all(
            K::KIND,
            &catalog,
            &corpus,
            &stores.lancedb_dir,
            &embed_cfg,
            &client,
            None,
            Some(&outcome.report.rebuilt),
            false,
        )
        .await
        .context(K::LABELS.reembed)?;
        let chunks_written: usize = reembed
            .intakes
            .iter()
            .map(|o| o.embed_run.chunks_written)
            .sum();
        outcome.reembed = Some(ReembedSummary {
            intakes: reembed.intakes.len(),
            chunks_written,
        });
    } else {
        let stamped = stamp::<K>(&corpus, &stores.lancedb_dir, &embed_cfg.model)
            .await
            .context(K::LABELS.stamp)?;
        outcome.stamped_from_existing_chunks = Some(stamped);
    }
    Ok(outcome)
}

/// [`rebuild_from_intakes`] for `K`'s kind.
fn rebuild<K: KindRebuild>(
    corpus: &mut Corpus,
    catalog: &Catalog,
    params: &RebuildParams,
) -> std::result::Result<RebuildReport, K> {
    let dry_run = params.dry_run;
    walk_rebuild_targets::<K>(catalog, params, |intake_id, envelope| {
        if dry_run {
            return Ok(());
        }
        K::build_tree(corpus, catalog, intake_id, envelope)
    })
}

/// [`stamp_index_from_existing_chunks`] for `K`'s kind.
async fn stamp<K: KindRebuild>(
    corpus: &Corpus,
    lancedb_dir: &Path,
    embed_model: &str,
) -> std::result::Result<bool, K> {
    let Some(store) = ChunkReader::open(lancedb_dir).await? else {
        return Ok(false);
    };
    if store.count_rows().await? == 0 {
        return Ok(false);
    }
    let dim = store.dimension() as u32;
    corpus.reconcile_index_stamps(&current_index_stamps(embed_model, dim))?;
    Ok(true)
}

/// Resolve the target set, sort each intake into a bucket, and hand
/// every intake whose envelope is present and matches its catalog row
/// to `rebuild`. An `Err` from `rebuild` files the intake under
/// `failed`; `Ok` files it under `rebuilt`.
fn walk_rebuild_targets<K: KindRebuild>(
    catalog: &Catalog,
    params: &RebuildParams,
    mut rebuild: impl FnMut(i64, &ExtractionEnvelope) -> std::result::Result<(), String>,
) -> std::result::Result<RebuildReport, K> {
    let targets = if let Some(ids) = params.only_ids.as_deref() {
        collect_pinned_targets::<K>(catalog, ids)?
    } else {
        let mut t = collect_targets::<K>(catalog, params.only)?;
        if params.stale_only {
            let stale: HashSet<i64> = catalog
                .stale_partitions(K::KIND, EXTRACTOR_VERSION)?
                .into_iter()
                .collect();
            t.retain(|i| stale.contains(&i.intake_id));
        }
        t
    };
    let mut report = RebuildReport::default();
    for intake in targets {
        let intake_id = intake.intake_id;
        let Some(stored_path) = intake.stored_path.as_deref() else {
            report.missing_envelope.push(intake_id);
            continue;
        };
        let envelope = match envelope::read_envelope_with_fallback(Path::new(stored_path)) {
            Ok(env) => env,
            Err(EnvelopeError::Io(_)) => {
                report.missing_envelope.push(intake_id);
                continue;
            }
            Err(err) => {
                report.failed.push((intake_id, err.to_string()));
                continue;
            }
        };
        if envelope.source_sha256 != intake.source_sha256 {
            report.mismatched.push(intake_id);
            continue;
        }
        match rebuild(intake_id, &envelope) {
            Ok(()) => report.rebuilt.push(intake_id),
            Err(reason) => report.failed.push((intake_id, reason)),
        }
    }
    Ok(report)
}

fn collect_pinned_targets<K: KindRebuild>(
    catalog: &Catalog,
    ids: &[i64],
) -> std::result::Result<Vec<Intake>, K> {
    ids.iter()
        .map(|&id| {
            let intake = catalog
                .intake_by_id(id)?
                .ok_or_else(|| K::unknown_intake(id))?;
            if !is_rebuildable(intake.status) {
                return Err(K::not_rebuildable(id));
            }
            Ok(intake)
        })
        .collect()
}

fn collect_targets<K: KindRebuild>(
    catalog: &Catalog,
    only: Option<i64>,
) -> std::result::Result<Vec<Intake>, K> {
    Ok(match only {
        Some(id) => {
            let intake = catalog
                .intake_by_id(id)?
                .ok_or_else(|| K::unknown_intake(id))?;
            if !is_rebuildable(intake.status) {
                return Err(K::not_rebuildable(id));
            }
            vec![intake]
        }
        None => {
            let mut out = Vec::new();
            for status in [
                IntakeStatus::Extracted,
                IntakeStatus::DedupHold,
                IntakeStatus::Embedded,
            ] {
                out.extend(catalog.intakes_with_status(K::KIND, status)?);
            }
            out.sort_by_key(|i| i.intake_id);
            out
        }
    })
}

fn is_rebuildable(status: IntakeStatus) -> bool {
    matches!(
        status,
        IntakeStatus::Extracted | IntakeStatus::DedupHold | IntakeStatus::Embedded
    )
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::future::Future;

    use bookrack_catalog::{NewIntake, NewPublicationAttrs, fixtures};
    use bookrack_core::PartitionIdx;
    use bookrack_embed::Result as EmbedResult;
    use bookrack_extract::envelope::{envelope_filename, write_envelope};
    use bookrack_extract::{
        Biblio, Block, BlockKind, Contributor, Extraction, Provenance, SkippedUnit,
        TextLayerQuality, Toc,
    };
    use bookrack_vectors::{ChunkRow, ChunkStore};
    use tempfile::tempdir;

    use super::*;
    use crate::pipeline::test_roots::{empty_root, store_files};

    /// One kind's fixture for the tests both kinds run.
    trait Fixture: KindRebuild + std::fmt::Debug {
        /// A new intake of this kind, registered under `sha`.
        fn new_intake(sha: String) -> NewIntake;
        /// An extraction of this kind's shape whose tree has more than
        /// a root.
        fn sample_extraction() -> Extraction;
        /// The id `self` refuses as unknown, when it is that refusal.
        fn unknown_id(&self) -> Option<i64>;
        /// The id `self` refuses as not rebuildable, when it is that
        /// refusal.
        fn not_rebuildable_id(&self) -> Option<i64>;
    }

    impl Fixture for IngestError {
        fn new_intake(sha: String) -> NewIntake {
            NewIntake::new(sha).format("txt").byte_size(1)
        }
        fn sample_extraction() -> Extraction {
            Extraction {
                blocks: vec![
                    Block {
                        kind: BlockKind::Heading { level: 1 },
                        text: "Chapter One".into(),
                        source_unit: 0,
                        style: None,
                    },
                    Block {
                        kind: BlockKind::Body,
                        text: "Some sample prose for rebuild.".into(),
                        source_unit: 0,
                        style: None,
                    },
                ],
                toc: Toc::default(),
                biblio: Biblio::default(),
                provenance: Provenance {
                    adapter: "txt".into(),
                    extractor_version: 1,
                    text_layer_quality: TextLayerQuality::BornDigital,
                    skipped_units: vec![],
                    derived_from_sha256: None,
                    partial_pages: None,
                    source_of_structure: None,
                    fallbacks: Vec::new(),
                    rule: None,
                },
            }
        }
        fn unknown_id(&self) -> Option<i64> {
            match self {
                IngestError::UnknownIntake(id) => Some(*id),
                _ => None,
            }
        }
        fn not_rebuildable_id(&self) -> Option<i64> {
            match self {
                IngestError::IntakeNotEmbedded(id) => Some(*id),
                _ => None,
            }
        }
    }

    impl Fixture for GleanError {
        fn new_intake(sha: String) -> NewIntake {
            NewIntake::new(sha).format("pdf".to_string())
        }
        fn sample_extraction() -> Extraction {
            Extraction {
                biblio: Biblio {
                    title: Some("Synthetic Findings in Test Spaces".to_string()),
                    subtitle: None,
                    publisher: None,
                    year: Some(2020),
                    year_raw: Some("2020".to_string()),
                    isbn: None,
                    series: None,
                    language: Some("en".to_string()),
                    contributors: Vec::<Contributor>::new(),
                    doi: None,
                    arxiv_id: None,
                    issn: None,
                    container_title: None,
                    abstract_text: None,
                    csl_type: None,
                },
                blocks: vec![Block {
                    kind: BlockKind::Body,
                    text: "Body paragraph of the synthetic sample paper.".to_string(),
                    source_unit: 0,
                    style: None,
                }],
                toc: Toc::default(),
                provenance: Provenance {
                    adapter: "pdf".to_string(),
                    extractor_version: 1,
                    text_layer_quality: TextLayerQuality::Usable,
                    skipped_units: Vec::<SkippedUnit>::new(),
                    derived_from_sha256: None,
                    partial_pages: None,
                    source_of_structure: None,
                    fallbacks: Vec::new(),
                    rule: None,
                },
            }
        }
        fn unknown_id(&self) -> Option<i64> {
            match self {
                GleanError::UnknownIntake(id) => Some(*id),
                _ => None,
            }
        }
        fn not_rebuildable_id(&self) -> Option<i64> {
            match self {
                GleanError::IntakeNotRebuildable(id) => Some(*id),
                _ => None,
            }
        }
    }

    /// The kind's error on `err`'s chain.
    fn kind_error<K: Fixture>(err: &eyre::Report) -> &K {
        err.chain()
            .find_map(|cause| cause.downcast_ref::<K>())
            .unwrap_or_else(|| panic!("{:?}: no {:?} error on {err:?}", K::KIND, K::KIND))
    }

    fn register<K: Fixture>(catalog: &mut Catalog, sha: &str) -> i64 {
        catalog
            .register_intake(K::KIND, &K::new_intake(sha.to_string()))
            .expect("register")
            .intake()
            .intake_id
    }

    fn seed_envelope<K: Fixture>(
        dir: &Path,
        intake_id: i64,
        sha: &str,
        extraction: &Extraction,
    ) -> String {
        let path = dir.join(envelope_filename(K::KIND, intake_id));
        write_envelope(&path, extraction, intake_id, sha).expect("write envelope");
        path.to_string_lossy().into_owned()
    }

    /// Register an intake at `status` with an envelope on disk whose
    /// `source_sha256` matches the catalog row.
    fn seed_rebuildable<K: Fixture>(
        catalog: &mut Catalog,
        dir: &Path,
        sha: &str,
        status: IntakeStatus,
    ) -> i64 {
        let intake_id = register::<K>(catalog, sha);
        let path = seed_envelope::<K>(dir, intake_id, sha, &K::sample_extraction());
        catalog
            .set_stored_path(K::KIND, intake_id, &path)
            .expect("set stored path");
        catalog
            .set_intake_status(K::KIND, intake_id, status)
            .expect("set status");
        intake_id
    }

    fn partition_leaves(corpus: &Corpus, intake_id: i64) -> Vec<bookrack_corpus::Node> {
        corpus
            .leaves_in_doc_span(PartitionIdx::new(intake_id).root(), 0, i64::MAX, 100)
            .expect("leaves query")
    }

    /// Seed a single chunk row into the lancedb dir so the helper
    /// has a non-empty chunks table to read its dim from. Uses a
    /// minimal 4-dim vector to keep the test cheap.
    async fn seed_one_chunk(lancedb_dir: &Path) {
        let store = ChunkStore::open_for_write(lancedb_dir, 4)
            .await
            .expect("open");
        let node = PartitionIdx::new(1).node_id(1).expect("offset in range");
        store
            .append(&[ChunkRow {
                vector: vec![0.1, 0.2, 0.3, 0.4],
                text: "seed".into(),
                start_node_id: node,
                start_char_offset: 0,
                end_node_id: node,
                end_char_offset: 4,
                norm_chunk_sha256: "sha-seed".into(),
            }])
            .await
            .expect("append");
    }

    #[tokio::test]
    async fn stamp_index_writes_stamps_when_chunks_are_present() {
        stamp_writes_when_chunks_are_present::<IngestError>().await;
        stamp_writes_when_chunks_are_present::<GleanError>().await;
    }

    async fn stamp_writes_when_chunks_are_present<K: Fixture>() {
        let dir = tempdir().expect("tempdir");
        let corpus = Corpus::open_in_memory().expect("corpus");
        seed_one_chunk(dir.path()).await;

        let wrote = stamp_index_from_existing_chunks(K::KIND, &corpus, dir.path(), "fake-model")
            .await
            .expect("stamp");
        assert!(wrote, "{:?}", K::KIND);
        // Read back the four stamps and confirm they match the
        // inferred build parameters.
        let model = corpus
            .meta_get(bookrack_corpus::EMBED_MODEL_KEY)
            .expect("meta")
            .expect("model present");
        assert_eq!(model, "fake-model", "{:?}", K::KIND);
        let dim = corpus
            .meta_get(bookrack_corpus::VECTOR_DIM_KEY)
            .expect("meta")
            .expect("dim present");
        assert_eq!(dim, "4", "{:?}", K::KIND);
    }

    #[tokio::test]
    async fn stamp_index_reports_no_write_when_chunks_are_empty() {
        stamp_skips_an_empty_table::<IngestError>().await;
        stamp_skips_an_empty_table::<GleanError>().await;
    }

    async fn stamp_skips_an_empty_table<K: Fixture>() {
        let dir = tempdir().expect("tempdir");
        let corpus = Corpus::open_in_memory().expect("corpus");
        // Create an empty chunks table by opening with a real dim;
        // count_rows is zero, and the helper should not stamp.
        let _ = ChunkStore::open_for_write(dir.path(), 4)
            .await
            .expect("open");

        let wrote = stamp_index_from_existing_chunks(K::KIND, &corpus, dir.path(), "fake-model")
            .await
            .expect("stamp");
        assert!(!wrote, "{:?}", K::KIND);
        assert!(
            corpus
                .meta_get(bookrack_corpus::EMBED_MODEL_KEY)
                .expect("meta")
                .is_none(),
            "{:?}",
            K::KIND
        );
    }

    #[tokio::test]
    async fn stamp_index_reports_no_write_when_table_is_absent() {
        stamp_skips_a_missing_table::<IngestError>().await;
        stamp_skips_a_missing_table::<GleanError>().await;
    }

    async fn stamp_skips_a_missing_table<K: Fixture>() {
        let dir = tempdir().expect("tempdir");
        let corpus = Corpus::open_in_memory().expect("corpus");
        // No ChunkStore::open_for_write call: the chunks table does not exist.
        // The helper must report `false` without creating one.

        let wrote = stamp_index_from_existing_chunks(K::KIND, &corpus, dir.path(), "fake-model")
            .await
            .expect("stamp");
        assert!(!wrote, "{:?}", K::KIND);
    }

    /// A stamp that disagrees with the corpus is refused with the
    /// kind's error on the chain, so the classifier names the kind's
    /// repair.
    #[tokio::test]
    async fn a_stamp_mismatch_carries_the_kinds_error() {
        stamp_mismatch_carries_the_kinds_error::<IngestError>().await;
        stamp_mismatch_carries_the_kinds_error::<GleanError>().await;
    }

    async fn stamp_mismatch_carries_the_kinds_error<K: Fixture>() {
        let dir = tempdir().expect("tempdir");
        let corpus = Corpus::open_in_memory().expect("corpus");
        corpus
            .reconcile_index_stamps(&current_index_stamps("fake-model", 4))
            .expect("stamp");
        corpus
            .meta_set(bookrack_corpus::CHUNK_VERSION_KEY, "9999")
            .expect("stamp another chunk version");
        seed_one_chunk(dir.path()).await;

        let err = stamp_index_from_existing_chunks(K::KIND, &corpus, dir.path(), "fake-model")
            .await
            .expect_err("a corpus chunked under another version cannot be stamped");

        assert!(
            matches!(
                kind_error::<K>(&err)
                    .source()
                    .and_then(|s| s.downcast_ref::<CorpusError>()),
                Some(CorpusError::IndexStampMismatch { .. })
            ),
            "{:?}: {err:?}",
            K::KIND
        );
    }

    #[test]
    fn rebuild_populates_corpus_from_envelope() {
        populates_corpus_from_envelope::<IngestError>();
        populates_corpus_from_envelope::<GleanError>();
    }

    fn populates_corpus_from_envelope<K: Fixture>() {
        let dir = tempdir().expect("tempdir");
        let mut corpus = Corpus::open_in_memory().expect("corpus");
        let mut catalog = Catalog::open_in_memory().expect("catalog");
        let intake_id =
            seed_rebuildable::<K>(&mut catalog, dir.path(), "sha-1", IntakeStatus::Embedded);

        let report =
            rebuild_from_intakes(K::KIND, &mut corpus, &catalog, &RebuildParams::default())
                .expect("rebuild");
        assert_eq!(report.rebuilt, vec![intake_id], "{:?}", K::KIND);
        assert!(report.missing_envelope.is_empty(), "{:?}", K::KIND);
        assert!(report.mismatched.is_empty(), "{:?}", K::KIND);
        assert!(report.failed.is_empty(), "{:?}", K::KIND);

        let partition = corpus
            .partition_for_intake(intake_id)
            .expect("lookup")
            .expect("present");
        assert!(
            corpus
                .book_nodes(partition.book_root_id)
                .expect("nodes")
                .len()
                > 1,
            "{:?}",
            K::KIND
        );
    }

    /// A paper's tree carries the abstract the catalog holds for it; a
    /// book's is built from its extraction alone.
    #[test]
    fn a_rebuild_reseats_the_abstract_from_the_catalog_on_papers_only() {
        reseats_the_abstract::<IngestError>(false);
        reseats_the_abstract::<GleanError>(true);
    }

    fn reseats_the_abstract<K: Fixture>(reseated: bool) {
        const ABSTRACT: &str = "A synthetic abstract the catalog holds.";
        let dir = tempdir().expect("tempdir");
        let mut corpus = Corpus::open_in_memory().expect("corpus");
        let mut catalog = Catalog::open_in_memory().expect("catalog");
        let intake_id =
            seed_rebuildable::<K>(&mut catalog, dir.path(), "sha-1", IntakeStatus::Embedded);
        let mut attrs = NewPublicationAttrs::new(intake_id, K::KIND);
        attrs.abstract_text = Some(ABSTRACT.to_string());
        catalog
            .upsert_publication_attrs(&attrs)
            .expect("seed the abstract");

        rebuild_from_intakes(K::KIND, &mut corpus, &catalog, &RebuildParams::default())
            .expect("rebuild");

        let texts: Vec<Option<String>> = partition_leaves(&corpus, intake_id)
            .into_iter()
            .map(|leaf| leaf.text_content)
            .collect();
        assert_eq!(
            texts.iter().any(|t| t.as_deref() == Some(ABSTRACT)),
            reseated,
            "{:?}: {texts:?}",
            K::KIND
        );
    }

    #[test]
    fn stale_only_skips_partitions_at_current_extractor_version() {
        stale_only_skips_current::<IngestError>();
        stale_only_skips_current::<GleanError>();
    }

    fn stale_only_skips_current<K: Fixture>() {
        let dir = tempdir().expect("tempdir");
        let mut corpus = Corpus::open_in_memory().expect("corpus");
        let mut catalog = Catalog::open_in_memory().expect("catalog");

        // One row that has been bumped to the current extractor version
        // (so it is NOT stale) and one that is still at the default
        // (also not stale today; pretend a future binary is at v2).
        let fresh = seed_rebuildable::<K>(
            &mut catalog,
            dir.path(),
            "sha-fresh",
            IntakeStatus::Embedded,
        );
        catalog
            .set_extraction(K::KIND, fresh, "txt", EXTRACTOR_VERSION)
            .expect("stamp fresh");
        let stale = seed_rebuildable::<K>(
            &mut catalog,
            dir.path(),
            "sha-stale",
            IntakeStatus::Embedded,
        );
        catalog
            .set_extraction(K::KIND, stale, "txt", EXTRACTOR_VERSION + 99)
            .expect("stamp stale");

        // Without the filter, both rebuild; with it, only the stale one.
        let report = rebuild_from_intakes(
            K::KIND,
            &mut corpus,
            &catalog,
            &RebuildParams {
                stale_only: true,
                dry_run: true,
                ..Default::default()
            },
        )
        .expect("rebuild");
        assert_eq!(report.rebuilt, vec![stale], "{:?}", K::KIND);
    }

    /// A plan asked for stale intakes only keeps those whose extraction
    /// is at another extractor version; asked for all, it keeps both.
    #[test]
    fn a_stale_only_plan_keeps_the_stale_intakes_alone() {
        stale_only_plan_keeps_the_stale_intakes::<IngestError>();
        stale_only_plan_keeps_the_stale_intakes::<GleanError>();
    }

    fn stale_only_plan_keeps_the_stale_intakes<K: Fixture>() {
        let (tmp, cfg) = empty_root();
        let stores = KindStores::from_config(&cfg, K::KIND).expect("a kind with stores");
        let (fresh, stale) = {
            let mut catalog =
                Catalog::open_for_write_unbacked(&stores.catalog_db).expect("catalog");
            let fresh = seed_rebuildable::<K>(
                &mut catalog,
                tmp.path(),
                "sha-fresh",
                IntakeStatus::Embedded,
            );
            catalog
                .set_extraction(K::KIND, fresh, "txt", EXTRACTOR_VERSION)
                .expect("stamp fresh");
            let stale = seed_rebuildable::<K>(
                &mut catalog,
                tmp.path(),
                "sha-stale",
                IntakeStatus::Embedded,
            );
            catalog
                .set_extraction(K::KIND, stale, "txt", EXTRACTOR_VERSION + 99)
                .expect("stamp stale");
            (fresh, stale)
        };

        let all = plan_rebuild(&cfg, K::KIND, None, false).expect("plan");
        let stale_only = plan_rebuild(&cfg, K::KIND, None, true).expect("plan");

        assert_eq!(all.rebuilt, vec![fresh, stale], "{:?}", K::KIND);
        assert_eq!(stale_only.rebuilt, vec![stale], "{:?}", K::KIND);
    }

    #[test]
    fn missing_and_mismatched_envelopes_land_in_their_buckets() {
        missing_and_mismatched_land_in_their_buckets::<IngestError>();
        missing_and_mismatched_land_in_their_buckets::<GleanError>();
    }

    fn missing_and_mismatched_land_in_their_buckets<K: Fixture>() {
        let dir = tempdir().expect("tempdir");
        let mut corpus = Corpus::open_in_memory().expect("corpus");
        let mut catalog = Catalog::open_in_memory().expect("catalog");

        // No stored_path at all.
        let missing = register::<K>(&mut catalog, "sha-1");
        catalog
            .set_intake_status(K::KIND, missing, IntakeStatus::Embedded)
            .expect("status");

        // An envelope whose recorded sha differs from the catalog row.
        let mismatched = register::<K>(&mut catalog, "sha-real");
        catalog
            .set_intake_status(K::KIND, mismatched, IntakeStatus::Extracted)
            .expect("status");
        let path = seed_envelope::<K>(dir.path(), mismatched, "sha-other", &K::sample_extraction());
        catalog
            .set_stored_path(K::KIND, mismatched, &path)
            .expect("stored");

        let report =
            rebuild_from_intakes(K::KIND, &mut corpus, &catalog, &RebuildParams::default())
                .expect("rebuild");
        assert_eq!(report.missing_envelope, vec![missing], "{:?}", K::KIND);
        assert_eq!(report.mismatched, vec![mismatched], "{:?}", K::KIND);
        assert!(report.rebuilt.is_empty(), "{:?}", K::KIND);
        assert!(report.failed.is_empty(), "{:?}", K::KIND);
        assert!(
            corpus
                .partition_for_intake(mismatched)
                .expect("lookup")
                .is_none(),
            "{:?}: mismatched envelope must not write any corpus nodes",
            K::KIND
        );
    }

    #[test]
    fn dry_run_classifies_without_writing() {
        dry_run_classifies::<IngestError>();
        dry_run_classifies::<GleanError>();
    }

    fn dry_run_classifies<K: Fixture>() {
        let dir = tempdir().expect("tempdir");
        let mut corpus = Corpus::open_in_memory().expect("corpus");
        let mut catalog = Catalog::open_in_memory().expect("catalog");

        let with_envelope =
            seed_rebuildable::<K>(&mut catalog, dir.path(), "sha-a", IntakeStatus::Embedded);
        let without_envelope = register::<K>(&mut catalog, "sha-b");
        catalog
            .set_intake_status(K::KIND, without_envelope, IntakeStatus::Embedded)
            .expect("status");

        let params = RebuildParams {
            dry_run: true,
            ..RebuildParams::default()
        };
        let report =
            rebuild_from_intakes(K::KIND, &mut corpus, &catalog, &params).expect("rebuild");
        assert_eq!(report.rebuilt, vec![with_envelope], "{:?}", K::KIND);
        assert_eq!(
            report.missing_envelope,
            vec![without_envelope],
            "{:?}",
            K::KIND
        );
        assert!(
            corpus
                .partition_for_intake(with_envelope)
                .expect("lookup")
                .is_none(),
            "{:?}: dry_run must not write any corpus nodes",
            K::KIND
        );
        assert!(
            partition_leaves(&corpus, with_envelope).is_empty(),
            "{:?}: a dry run must not write the corpus tree",
            K::KIND
        );

        // The same params minus dry_run do write — proving the
        // emptiness above measured the skip, not a broken fixture.
        let wet = RebuildParams::default();
        let report = rebuild_from_intakes(K::KIND, &mut corpus, &catalog, &wet).expect("rebuild");
        assert_eq!(report.rebuilt, vec![with_envelope], "{:?}", K::KIND);
        assert!(
            !partition_leaves(&corpus, with_envelope).is_empty(),
            "{:?}",
            K::KIND
        );
    }

    #[test]
    fn only_ids_pins_target_set_and_ignores_stale_only() {
        pinned_set_ignores_stale_only::<IngestError>();
        pinned_set_ignores_stale_only::<GleanError>();
    }

    fn pinned_set_ignores_stale_only<K: Fixture>() {
        let dir = tempdir().expect("tempdir");
        let mut corpus = Corpus::open_in_memory().expect("corpus");
        let mut catalog = Catalog::open_in_memory().expect("catalog");

        let fresh = seed_rebuildable::<K>(
            &mut catalog,
            dir.path(),
            "sha-fresh",
            IntakeStatus::Embedded,
        );
        catalog
            .set_extraction(K::KIND, fresh, "txt", EXTRACTOR_VERSION)
            .expect("stamp fresh");
        let stale = seed_rebuildable::<K>(
            &mut catalog,
            dir.path(),
            "sha-stale",
            IntakeStatus::Embedded,
        );
        catalog
            .set_extraction(K::KIND, stale, "txt", EXTRACTOR_VERSION + 99)
            .expect("stamp stale");

        // Without pinning, stale_only would drop the fresh intake.
        // With pinning to both ids, stale_only is bypassed.
        let report = rebuild_from_intakes(
            K::KIND,
            &mut corpus,
            &catalog,
            &RebuildParams {
                only_ids: Some(vec![fresh, stale]),
                stale_only: true,
                dry_run: true,
                ..Default::default()
            },
        )
        .expect("rebuild");
        let mut got = report.rebuilt.clone();
        got.sort();
        let mut want = vec![fresh, stale];
        want.sort();
        assert_eq!(got, want, "{:?}", K::KIND);
    }

    #[test]
    fn only_ids_pins_the_target_set_and_ignores_only_and_stale_only() {
        pinned_set_ignores_only_and_stale_only::<IngestError>();
        pinned_set_ignores_only_and_stale_only::<GleanError>();
    }

    fn pinned_set_ignores_only_and_stale_only<K: Fixture>() {
        let dir = tempdir().expect("tempdir");
        let mut corpus = Corpus::open_in_memory().expect("corpus");
        let mut catalog = Catalog::open_in_memory().expect("catalog");
        let pinned = seed_rebuildable::<K>(
            &mut catalog,
            dir.path(),
            "feedface01",
            IntakeStatus::Extracted,
        );
        let unpinned = seed_rebuildable::<K>(
            &mut catalog,
            dir.path(),
            "feedface02",
            IntakeStatus::Extracted,
        );

        // `only` names an unknown id and `stale_only` is on: were either
        // consulted, the call would abort with UnknownIntake or filter
        // the target away. The pinned list alone decides.
        let params = RebuildParams {
            only: Some(9_999),
            stale_only: true,
            only_ids: Some(vec![pinned]),
            dry_run: false,
        };
        let report =
            rebuild_from_intakes(K::KIND, &mut corpus, &catalog, &params).expect("rebuild");
        assert_eq!(report.rebuilt, vec![pinned], "{:?}", K::KIND);
        assert!(
            !partition_leaves(&corpus, pinned).is_empty(),
            "{:?}",
            K::KIND
        );
        assert!(
            partition_leaves(&corpus, unpinned).is_empty(),
            "{:?}",
            K::KIND
        );
    }

    #[test]
    fn an_unknown_id_in_only_ids_aborts_the_whole_call() {
        unknown_pinned_id_aborts::<IngestError>();
        unknown_pinned_id_aborts::<GleanError>();
    }

    fn unknown_pinned_id_aborts<K: Fixture>() {
        let dir = tempdir().expect("tempdir");
        let mut corpus = Corpus::open_in_memory().expect("corpus");
        let mut catalog = Catalog::open_in_memory().expect("catalog");
        let known = seed_rebuildable::<K>(
            &mut catalog,
            dir.path(),
            "feedface01",
            IntakeStatus::Extracted,
        );

        let params = RebuildParams {
            only_ids: Some(vec![known, 9_999]),
            ..RebuildParams::default()
        };
        let err = rebuild_from_intakes(K::KIND, &mut corpus, &catalog, &params)
            .expect_err("an unknown pinned id must abort");
        assert_eq!(
            kind_error::<K>(&err).unknown_id(),
            Some(9_999),
            "{:?}: got {err:?}",
            K::KIND
        );
        // The whole call aborted: no partial work for the known intake.
        assert!(partition_leaves(&corpus, known).is_empty(), "{:?}", K::KIND);
    }

    #[test]
    fn a_non_rebuildable_id_in_only_ids_aborts_the_whole_call() {
        non_rebuildable_pinned_id_aborts::<IngestError>();
        non_rebuildable_pinned_id_aborts::<GleanError>();
    }

    fn non_rebuildable_pinned_id_aborts<K: Fixture>() {
        let dir = tempdir().expect("tempdir");
        let mut corpus = Corpus::open_in_memory().expect("corpus");
        let mut catalog = Catalog::open_in_memory().expect("catalog");
        let known = seed_rebuildable::<K>(
            &mut catalog,
            dir.path(),
            "feedface01",
            IntakeStatus::Extracted,
        );
        // A second intake left at the initial status, Pending, which is
        // not in the rebuildable set (Extracted / DedupHold / Embedded).
        let pending = register::<K>(&mut catalog, "feedface02");

        let params = RebuildParams {
            only_ids: Some(vec![known, pending]),
            ..RebuildParams::default()
        };
        let err = rebuild_from_intakes(K::KIND, &mut corpus, &catalog, &params)
            .expect_err("a non-rebuildable pinned id must abort");
        assert_eq!(
            kind_error::<K>(&err).not_rebuildable_id(),
            Some(pending),
            "{:?}: got {err:?}",
            K::KIND
        );
        assert!(partition_leaves(&corpus, known).is_empty(), "{:?}", K::KIND);
    }

    #[test]
    fn plan_on_an_empty_root_creates_no_store() {
        plan_on_an_empty_root::<IngestError>();
        plan_on_an_empty_root::<GleanError>();
    }

    fn plan_on_an_empty_root<K: Fixture>() {
        let (tmp, cfg) = empty_root();

        let report = plan_rebuild(&cfg, K::KIND, None, false).expect("plan on an empty root");

        assert!(report.rebuilt.is_empty(), "{:?}: {report:?}", K::KIND);
        assert!(
            store_files(tmp.path()).is_empty(),
            "{:?}: a rebuild plan created {:?}",
            K::KIND,
            store_files(tmp.path()),
        );
    }

    #[test]
    fn plan_on_a_behind_catalog_neither_migrates_it_nor_creates_the_corpus() {
        plan_on_a_behind_catalog::<IngestError>();
        plan_on_a_behind_catalog::<GleanError>();
    }

    fn plan_on_a_behind_catalog<K: Fixture>() {
        let (tmp, cfg) = empty_root();
        let stores = KindStores::from_config(&cfg, K::KIND).expect("a kind with stores");
        let behind = fixtures::CURRENT_VERSION - 1;
        fixtures::create_at_version(&stores.catalog_db, behind);

        // Whether a behind catalog yields a plan is not under test.
        let _ = plan_rebuild(&cfg, K::KIND, None, false);

        assert_eq!(
            fixtures::user_version(&stores.catalog_db),
            behind,
            "{:?}: a rebuild plan migrated the catalog",
            K::KIND,
        );
        assert!(
            !stores.corpus_db.exists(),
            "{:?}: a rebuild plan created {:?}",
            K::KIND,
            store_files(tmp.path()),
        );
    }

    #[test]
    fn plan_naming_an_unknown_intake_on_an_empty_root_reports_it_and_creates_no_store() {
        plan_naming_an_unknown_intake::<IngestError>();
        plan_naming_an_unknown_intake::<GleanError>();
    }

    fn plan_naming_an_unknown_intake<K: Fixture>() {
        let (tmp, cfg) = empty_root();

        let err = plan_rebuild(&cfg, K::KIND, Some(9_999_999), false)
            .expect_err("an id no catalog holds cannot be planned");

        assert_eq!(
            kind_error::<K>(&err).unknown_id(),
            Some(9_999_999),
            "{:?}: {err:?}",
            K::KIND
        );
        assert!(
            store_files(tmp.path()).is_empty(),
            "{:?}: a rebuild plan created {:?}",
            K::KIND,
            store_files(tmp.path()),
        );
    }

    /// An intake id no catalog holds reaches the caller in the words
    /// every surface uses for it, with the step that lists the items of
    /// the kind the plan addressed.
    #[test]
    fn an_unknown_intake_in_a_plan_is_worded_for_the_addressed_kind() {
        unknown_intake_wording::<IngestError>(
            "Run `bookrack list --scope book --library <name>` to see the registered books.",
        );
        unknown_intake_wording::<GleanError>(
            "Run `bookrack list --scope paper --library <name>` to see the registered papers.",
        );
    }

    fn unknown_intake_wording<K: Fixture>(list: &str) {
        let (_tmp, cfg) = empty_root();
        let err = plan_rebuild(&cfg, K::KIND, Some(9_999_999), false)
            .expect_err("an id no catalog holds cannot be planned");
        let problem = crate::error_class::classify_report(&err)
            .expect("judged")
            .problem;
        assert_eq!(
            problem.summary,
            "no intake registered for id 9999999",
            "{:?}",
            K::KIND
        );
        assert_eq!(problem.data.hint.as_deref(), Some(list), "{:?}", K::KIND);
    }

    /// An embedder that is never asked for anything: the tests that
    /// build one never reach a chunk to embed.
    struct Unused;

    impl Embedder for Unused {
        fn embed_batch(
            &self,
            _texts: &[String],
        ) -> impl Future<Output = EmbedResult<Vec<Vec<f32>>>> + Send {
            std::future::ready(Ok(Vec::new()))
        }
    }

    fn embed_cfg(model: &str) -> EmbedConfig {
        EmbedConfig {
            model: model.to_string(),
            ..EmbedConfig::default()
        }
    }

    #[tokio::test]
    async fn executing_an_empty_plan_on_an_empty_root_creates_no_store() {
        empty_plan_on_an_empty_root::<IngestError>().await;
        empty_plan_on_an_empty_root::<GleanError>().await;
    }

    async fn empty_plan_on_an_empty_root<K: Fixture>() {
        let (tmp, cfg) = empty_root();
        let resolved = Cell::new(false);
        let built = Cell::new(false);

        let outcome = execute_rebuild_from_plan(
            &cfg,
            K::KIND,
            &[],
            false,
            || {
                resolved.set(true);
                Ok(embed_cfg("fake-1"))
            },
            |_: &EmbedConfig| {
                built.set(true);
                Ok(Unused)
            },
        )
        .await
        .expect("an empty plan executes");

        assert!(
            outcome.report.rebuilt.is_empty(),
            "{:?}: {outcome:?}",
            K::KIND
        );
        assert!(
            outcome.stamped_from_existing_chunks.is_none(),
            "{:?}: {outcome:?}",
            K::KIND
        );
        assert!(outcome.reembed.is_none(), "{:?}: {outcome:?}", K::KIND);
        assert!(
            store_files(tmp.path()).is_empty(),
            "{:?}: executing an empty plan created {:?}",
            K::KIND,
            store_files(tmp.path()),
        );
        assert!(
            !resolved.get() && !built.get(),
            "{:?}: an empty plan asked for an embedder",
            K::KIND
        );
    }

    /// Seed one rebuildable intake into `cfg`'s stores for `K`'s kind,
    /// with its envelope under the kind's intake directory.
    fn seed_library<K: Fixture>(cfg: &Config) -> i64 {
        let stores = KindStores::from_config(cfg, K::KIND).expect("a kind with stores");
        std::fs::create_dir_all(&stores.intake_dir).expect("intake dir");
        let mut catalog =
            Catalog::open_for_write_unbacked(&stores.catalog_db).expect("seed catalog");
        seed_rebuildable::<K>(
            &mut catalog,
            &stores.intake_dir,
            "sha-1",
            IntakeStatus::Embedded,
        )
    }

    /// Without `include_vectors` the execute leg stamps the corpus
    /// under the resolved model and builds no client; with it, the
    /// leg builds one from that configuration and re-embeds.
    #[tokio::test]
    async fn the_execute_leg_builds_a_client_only_to_reembed() {
        builds_a_client_only_to_reembed::<IngestError>().await;
        builds_a_client_only_to_reembed::<GleanError>().await;
    }

    async fn builds_a_client_only_to_reembed<K: Fixture>() {
        let (_tmp, cfg) = empty_root();
        let intake_id = seed_library::<K>(&cfg);

        for include_vectors in [false, true] {
            let resolved = Cell::new(0);
            let built_for = std::cell::RefCell::new(Vec::<String>::new());
            let outcome = execute_rebuild_from_plan(
                &cfg,
                K::KIND,
                &[intake_id],
                include_vectors,
                || {
                    resolved.set(resolved.get() + 1);
                    Ok(embed_cfg("fake-1"))
                },
                |embed_cfg: &EmbedConfig| {
                    built_for.borrow_mut().push(embed_cfg.model.clone());
                    Ok(Unused)
                },
            )
            .await
            .expect("execute");

            assert_eq!(outcome.report.rebuilt, vec![intake_id], "{:?}", K::KIND);
            assert_eq!(resolved.get(), 1, "{:?}, {include_vectors}", K::KIND);
            if include_vectors {
                assert_eq!(*built_for.borrow(), ["fake-1"], "{:?}", K::KIND);
                assert!(outcome.reembed.is_some(), "{:?}: {outcome:?}", K::KIND);
                assert!(
                    outcome.stamped_from_existing_chunks.is_none(),
                    "{:?}: {outcome:?}",
                    K::KIND
                );
            } else {
                assert!(built_for.borrow().is_empty(), "{:?}", K::KIND);
                assert_eq!(
                    outcome.stamped_from_existing_chunks,
                    Some(false),
                    "{:?}: {outcome:?}",
                    K::KIND
                );
                assert!(outcome.reembed.is_none(), "{:?}: {outcome:?}", K::KIND);
            }
        }
    }
}
