// SPDX-License-Identifier: Apache-2.0

//! ANN index maintenance on a kind's chunks table: build or rebuild the
//! index, or drop it so search falls back to a full scan.
//!
//! Written once for books and papers. Each kind's stores come from
//! [`KindStores`]; what differs in wording — the refusal of a library
//! with nothing to index, the reset a missing table calls for, the
//! context an error chain carries — comes from one private table per
//! kind.

use bookrack_config::Config;
use bookrack_core::ItemKind;
use bookrack_corpus::Corpus;
use bookrack_vectors::{AnnConfig, AnnKind, ChunkReader, ChunkStore};
use eyre::{Context, Result};
use serde::Serialize;

use crate::input_error::CmdInputError;
use crate::pipeline::common::embed::now_rfc3339;
use crate::pipeline::no_vector_store;
use crate::reads::view::KindStores;
use crate::state_error::CmdStateError;

/// The ANN configuration a rebuild built the index with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AnnRebuildReport {
    /// The index kind, spelled as `--kind` takes it.
    pub kind: &'static str,
    /// IVF partition count.
    pub num_partitions: u32,
    /// PQ sub-vector count, for the PQ kinds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub num_sub_vectors: Option<u32>,
    /// PQ code width, for the PQ kinds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub num_bits: Option<u32>,
    /// Query-time partition fan-out.
    pub nprobes: u32,
    /// Query-time refinement multiplier, when set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refine_factor: Option<u32>,
}

impl From<&AnnConfig> for AnnRebuildReport {
    fn from(cfg: &AnnConfig) -> Self {
        AnnRebuildReport {
            kind: cfg.kind.as_str(),
            num_partitions: cfg.num_partitions,
            num_sub_vectors: cfg.num_sub_vectors,
            num_bits: cfg.num_bits,
            nprobes: cfg.nprobes,
            refine_factor: cfg.refine_factor,
        }
    }
}

/// The index kind a drop left the store at.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AnnDropReport {
    /// Always `brute-force`: search falls back to a full scan.
    pub kind: &'static str,
}

impl AnnDropReport {
    fn brute_force() -> Self {
        AnnDropReport {
            kind: AnnKind::BruteForce.as_str(),
        }
    }
}

/// Build or rebuild `kind`'s ANN index, as `bookrack vectors rebuild`
/// and `bookrack papers vectors rebuild` do: the index kind is
/// `ann_kind` when given, else the one the store's sidecar records,
/// else IVF-Flat; each other setting given replaces that baseline's.
/// Returns the configuration the index was built with.
///
/// A library with nothing to index is refused with nothing created,
/// before `ann_kind` is read; see [`open_ann_store_for_write`].
// The index settings are independent optional flags, passed through as
// the CLI and the control plane take them.
#[allow(clippy::too_many_arguments)]
pub async fn rebuild_ann(
    cfg: &Config,
    kind: ItemKind,
    ann_kind: Option<&str>,
    num_partitions: Option<u32>,
    num_sub_vectors: Option<u32>,
    num_bits: Option<u32>,
    nprobes: Option<u32>,
    refine_factor: Option<u32>,
) -> Result<AnnRebuildReport> {
    let (stores, wording) = side(cfg, kind)?;
    let lancedb_dir = &stores.lancedb_dir;
    let store = open_ann_store_for_write(
        &stores,
        wording,
        CmdInputError::NotIngested {
            what: wording.chunks,
            hint: wording.rebuild_hint,
        },
    )
    .await?;
    let mut base = if let Some(s) = ann_kind {
        AnnConfig::default_for(parse_ann_kind(s)?)
    } else if let Some(c) = store
        .current_ann_cfg(lancedb_dir)
        .context("read ann config")?
    {
        c
    } else {
        AnnConfig::default_for(AnnKind::IvfFlat)
    };
    if let Some(v) = num_partitions {
        base.num_partitions = v;
    }
    if let Some(v) = num_sub_vectors {
        base.num_sub_vectors = Some(v);
    }
    if let Some(v) = num_bits {
        base.num_bits = Some(v);
    }
    if let Some(v) = nprobes {
        base.nprobes = v;
    }
    if let Some(v) = refine_factor {
        base.refine_factor = Some(v);
    }
    store
        .build_ann_index(&base, lancedb_dir, now_rfc3339())
        .await
        .context(wording.build_index)?;
    Ok(AnnRebuildReport::from(&base))
}

/// Drop `kind`'s ANN index and stamp its sidecar as `brute-force`, as
/// `bookrack vectors drop` and `bookrack papers vectors drop` do: search
/// falls back to a full scan. A library with nothing to index is
/// refused with nothing created; see [`open_ann_store_for_write`].
pub async fn drop_ann(cfg: &Config, kind: ItemKind) -> Result<AnnDropReport> {
    let (stores, wording) = side(cfg, kind)?;
    let store = open_ann_store_for_write(
        &stores,
        wording,
        CmdInputError::NotIngested {
            what: wording.chunks,
            hint: wording.drop_hint,
        },
    )
    .await?;
    store
        .drop_ann_index(&stores.lancedb_dir, now_rfc3339())
        .await
        .context(wording.drop_index)?;
    Ok(AnnDropReport::brute_force())
}

/// What one kind's index maintenance says in a refusal and in an error
/// chain.
struct Wording {
    /// What a library with nothing to index lacks.
    chunks: &'static str,
    /// The step a rebuild refused for lack of chunks names.
    rebuild_hint: &'static str,
    /// The step a drop refused for lack of chunks names.
    drop_hint: &'static str,
    /// The command that rebuilds a missing chunks table.
    reset_command: &'static str,
    /// The context of a failure to open the corpus.
    open_corpus: &'static str,
    /// The context of a failure to open the chunks table.
    open_store: &'static str,
    /// The context of a failure to build the index.
    build_index: &'static str,
    /// The context of a failure to drop the index.
    drop_index: &'static str,
}

const BOOK: Wording = Wording {
    chunks: "ingested chunks",
    rebuild_hint: "Ingest a book before rebuilding the index.",
    drop_hint: "There is no index to drop until a book has been ingested.",
    reset_command: "bookrack vectors reset --library <name>",
    open_corpus: "open corpus",
    open_store: "open vector store",
    build_index: "build ann index",
    drop_index: "drop ann index",
};

const PAPER: Wording = Wording {
    chunks: "ingested paper chunks",
    rebuild_hint: "Glean a paper before rebuilding the index.",
    drop_hint: "There is no index to drop until a paper has been gleaned.",
    reset_command: "bookrack papers vectors reset --library <name>",
    open_corpus: "open papers corpus",
    open_store: "open papers vector store",
    build_index: "build papers ann index",
    drop_index: "drop papers ann index",
};

/// `kind`'s stores under `cfg`'s data root, and its wording.
fn side(cfg: &Config, kind: ItemKind) -> Result<(KindStores, &'static Wording)> {
    let wording = match kind {
        ItemKind::Book => &BOOK,
        ItemKind::Paper => &PAPER,
        ItemKind::Reference => return Err(no_vector_store()),
    };
    let stores = KindStores::from_config(cfg, kind).ok_or_else(no_vector_store)?;
    Ok((stores, wording))
}

/// Parse a `--kind` value, reporting an unsupported one against the
/// accepted set.
///
/// The set is read off [`AnnKind::ALL`] rather than transcribed, so a
/// new kind reaches this message without anyone remembering to add it.
/// The parse's own error is dropped: its wording describes a
/// `vectors_meta.json` this caller never named.
pub fn parse_ann_kind(s: &str) -> Result<AnnKind> {
    s.parse().map_err(|_| {
        CmdInputError::BadArgument {
            arg: "kind",
            value: s.to_string(),
            expected: AnnKind::ALL
                .iter()
                .map(|k| k.as_str())
                .collect::<Vec<_>>()
                .join(", "),
        }
        .into()
    })
}

/// Open the chunks table an ANN command works on. The vector dimension
/// is read from the corpus stamp through a read-only door and the table
/// is probed before the write door is taken, so a library with nothing
/// to index is refused with nothing created: `not_ingested` when the
/// corpus or its stamp is absent, [`CmdStateError::VectorTableMissing`]
/// when the stamp is there and the table is not.
async fn open_ann_store_for_write(
    stores: &KindStores,
    wording: &Wording,
    not_ingested: CmdInputError,
) -> Result<ChunkStore> {
    let stamp = match Corpus::open(&stores.corpus_db).context(wording.open_corpus)? {
        Some(corpus) => corpus
            .meta_get(bookrack_corpus::VECTOR_DIM_KEY)
            .context("read vector_dim stamp")?,
        None => None,
    };
    let dim = stamp
        .ok_or(not_ingested)?
        .parse::<usize>()
        .context("parse vector_dim stamp")?;
    if ChunkReader::open(&stores.lancedb_dir)
        .await
        .context(wording.open_store)?
        .is_none()
    {
        return Err(CmdStateError::VectorTableMissing {
            dim,
            reset_command: wording.reset_command,
        }
        .into());
    }
    ChunkStore::open_for_write(&stores.lancedb_dir, dim)
        .await
        .context(wording.open_store)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bookrack_catalog::Catalog;
    use bookrack_core::PartitionIdx;
    use bookrack_corpus::VECTOR_DIM_KEY;
    use bookrack_vectors::ChunkRow;

    use crate::error_class::classify_report;
    use crate::pipeline::test_roots::{empty_root, store_files};

    const DIM: usize = 4;
    const KINDS: [ItemKind; 2] = [ItemKind::Book, ItemKind::Paper];

    fn stores(cfg: &Config, kind: ItemKind) -> KindStores {
        KindStores::from_config(cfg, kind).expect("a kind with stores")
    }

    /// A data root holding `kind`'s catalog and corpus, both empty.
    fn seeded_root(kind: ItemKind) -> (tempfile::TempDir, Config) {
        let (dir, cfg) = empty_root();
        let stores = stores(&cfg, kind);
        // The seed handles are released by falling out of the statement.
        Catalog::open_for_write_unbacked(&stores.catalog_db).expect("seed catalog");
        Corpus::open_for_write(&stores.corpus_db).expect("seed corpus");
        (dir, cfg)
    }

    /// Stamp `kind`'s corpus with the store width and write `n` chunk
    /// rows, enough for a one-partition IVF index to train on.
    async fn seed_chunks(cfg: &Config, kind: ItemKind, n: i64) {
        let stores = stores(cfg, kind);
        Corpus::open_for_write(&stores.corpus_db)
            .expect("open corpus")
            .meta_set(VECTOR_DIM_KEY, &DIM.to_string())
            .expect("stamp vector_dim");
        let store = ChunkStore::open_for_write(&stores.lancedb_dir, DIM)
            .await
            .expect("open store");
        let rows: Vec<ChunkRow> = (1..=n)
            .map(|offset| {
                let node = PartitionIdx::new(1).node_id(offset).expect("in range");
                let v = offset as f32 / n as f32;
                ChunkRow {
                    vector: vec![v, 1.0 - v, 0.5, 0.25],
                    text: format!("chunk {offset}"),
                    start_node_id: node,
                    start_char_offset: 0,
                    end_node_id: node,
                    end_char_offset: 10,
                    norm_chunk_sha256: format!("sha-{offset}"),
                }
            })
            .collect();
        store.append(&rows).await.expect("append rows");
    }

    /// The ANN configuration as `kind`'s store's own sidecar records it.
    async fn stored_ann_cfg(cfg: &Config, kind: ItemKind) -> AnnConfig {
        let lancedb_dir = stores(cfg, kind).lancedb_dir;
        ChunkStore::open_for_write(&lancedb_dir, DIM)
            .await
            .expect("open store")
            .current_ann_cfg(&lancedb_dir)
            .expect("read ann config")
            .expect("an index was recorded")
    }

    /// The report is the configuration the index was built with: the
    /// flags given, the kind's defaults for the rest, and the same
    /// values the store's sidecar holds afterwards.
    #[tokio::test]
    async fn rebuild_reports_the_configuration_it_built() {
        for kind in KINDS {
            let (_tmp, cfg) = seeded_root(kind);
            seed_chunks(&cfg, kind, 300).await;

            let report = rebuild_ann(
                &cfg,
                kind,
                Some("ivf-flat"),
                Some(1),
                None,
                None,
                Some(3),
                None,
            )
            .await
            .expect("rebuild");

            assert_eq!(
                report,
                AnnRebuildReport {
                    kind: "ivf-flat",
                    num_partitions: 1,
                    num_sub_vectors: None,
                    num_bits: None,
                    nprobes: 3,
                    refine_factor: None,
                }
            );
            assert_eq!(
                report,
                AnnRebuildReport::from(&stored_ann_cfg(&cfg, kind).await),
                "{kind:?}: the report must describe what the store recorded"
            );
        }
    }

    #[tokio::test]
    async fn drop_reports_the_brute_force_kind_it_left() {
        for kind in KINDS {
            let (_tmp, cfg) = seeded_root(kind);
            seed_chunks(&cfg, kind, 4).await;

            let report = drop_ann(&cfg, kind).await.expect("drop");

            assert_eq!(report.kind, "brute-force");
            assert_eq!(stored_ann_cfg(&cfg, kind).await.kind.as_str(), report.kind);
        }
    }

    /// The chunks `err` reports as not yet ingested, when it is that
    /// refusal.
    fn not_ingested(err: &eyre::Report) -> Option<&'static str> {
        err.chain()
            .find_map(|cause| match cause.downcast_ref::<CmdInputError>() {
                Some(CmdInputError::NotIngested { what, .. }) => Some(*what),
                _ => None,
            })
    }

    #[tokio::test]
    async fn ann_rebuild_and_drop_on_an_empty_root_report_not_ingested_and_create_no_store() {
        for (kind, chunks) in [
            (ItemKind::Book, "ingested chunks"),
            (ItemKind::Paper, "ingested paper chunks"),
        ] {
            let (tmp, cfg) = empty_root();

            let err = rebuild_ann(&cfg, kind, None, None, None, None, None, None)
                .await
                .expect_err("nothing to index on an empty root");
            assert_eq!(
                not_ingested(&err),
                Some(chunks),
                "{kind:?} rebuild: {err:?}"
            );
            assert!(
                store_files(tmp.path()).is_empty(),
                "{kind:?}: an index rebuild created {:?}",
                store_files(tmp.path()),
            );

            let err = drop_ann(&cfg, kind)
                .await
                .expect_err("no index to drop on an empty root");
            assert_eq!(not_ingested(&err), Some(chunks), "{kind:?} drop: {err:?}");
            assert!(
                store_files(tmp.path()).is_empty(),
                "{kind:?}: an index drop created {:?}",
                store_files(tmp.path()),
            );
        }
    }

    #[tokio::test]
    async fn ann_rebuild_and_drop_refuse_a_stamped_corpus_whose_vector_table_is_missing() {
        for (kind, reset, other_side) in [
            (
                ItemKind::Book,
                "`bookrack vectors reset --library <name>`",
                "`bookrack papers vectors reset",
            ),
            (
                ItemKind::Paper,
                "`bookrack papers vectors reset --library <name>`",
                "`bookrack vectors reset",
            ),
        ] {
            let (_tmp, cfg) = empty_root();
            let stores = stores(&cfg, kind);
            Corpus::open_for_write(&stores.corpus_db)
                .expect("create corpus")
                .meta_set(VECTOR_DIM_KEY, "4")
                .expect("stamp vector_dim");

            // The refusal is the missing-table state at the stamped
            // width, and the hint the caller reads names this side's
            // reset in a form the client accepts.
            let assert_table_missing = |what: &str, err: &eyre::Report| {
                assert!(
                    err.chain().any(|cause| matches!(
                        cause.downcast_ref::<CmdStateError>(),
                        Some(CmdStateError::VectorTableMissing { dim: 4, .. })
                    )),
                    "{kind:?} {what}: {err:?}"
                );
                let hint = classify_report(err)
                    .and_then(|classified| classified.problem.data.hint)
                    .unwrap_or_default();
                assert!(
                    hint.contains(reset),
                    "{kind:?} {what}: the hint {hint:?} does not name {reset}"
                );
                assert!(
                    !hint.contains(other_side),
                    "{kind:?} {what}: the hint {hint:?} names the other side's reset"
                );
            };

            let err = rebuild_ann(&cfg, kind, None, None, None, None, None, None)
                .await
                .expect_err("a stamp with no table behind it is not a state to index");
            assert!(
                !stores.lancedb_dir.exists(),
                "{kind:?}: an index rebuild created the vector table it found missing",
            );
            assert_table_missing("rebuild", &err);

            let err = drop_ann(&cfg, kind)
                .await
                .expect_err("a stamp with no table behind it has no index to drop");
            assert!(
                !stores.lancedb_dir.exists(),
                "{kind:?}: an index drop created the vector table it found missing",
            );
            assert_table_missing("drop", &err);
        }
    }
}
