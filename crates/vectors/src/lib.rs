// SPDX-License-Identifier: Apache-2.0

//! `vectors`: the LanceDB `chunks` table — the dense vector store.
//!
//! This crate owns the read and write side of the slim chunks table:
//! a flat seven-column schema holding one row per embedded chunk,
//! read through [`ChunkReader`] and written through [`ChunkStore`]. It
//! is the persistence half of the EMBED stage — the `embed` crate
//! produces vectors, this crate stores and searches them.
//!
//! The chunks table carries *no* book or chapter metadata: those are
//! soft-referenced by `start_node_id` and joined from `catalog.db` at
//! query time, so editing metadata never invalidates a vector. A row's
//! owning book is recovered from `start_node_id` by integer division
//! alone (invariant I2), which is also how [`ChunkStore::delete_partition`]
//! erases exactly one book.
//!
//! Scope: this is the store. The IVF-PQ approximate index and the
//! jieba full-text index are deliberate follow-ons — at pilot scale a
//! brute-force [`ChunkReader::search`] is both exact and fast, and the
//! index is only worth building past tens of thousands of rows.
//!
//! A second table family, the translation memory, lives in [`tm`]: one
//! row per sealed translation segment, searched by language pair. It
//! shares the connection plumbing and nothing else — the sidecar, the
//! ANN index and the partition arithmetic are all `chunks`-specific.

pub mod meta;
pub mod tm;

pub use lancedb::index::IndexStatistics;
pub use meta::{DEFAULT_INDEX_NAME, META_FILENAME, SCHEMA_VERSION, VectorsMeta};
pub use tm::{TM_SCHEMA_VERSION, TM_TABLE, TmFilter, TmHitRow, TmRow, TmStore};

use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use arrow_array::cast::AsArray;
use arrow_array::types::{Float32Type, Int32Type, Int64Type};
use arrow_array::{
    FixedSizeListArray, Float32Array, Int32Array, Int64Array, RecordBatch, RecordBatchIterator,
    RecordBatchReader, StringArray,
};
use arrow_schema::{ArrowError, DataType, Field, Schema, SchemaRef};
use futures::TryStreamExt;
use lancedb::DistanceType;
use lancedb::query::{ExecutableQuery, QueryBase};
use lancedb::table::OptimizeAction;

use bookrack_core::{
    NODE_CAPACITY, NODE_PARTITION_FACTOR, NodeId, PartitionIdx, VectorDefect, vector_defect,
};

/// Name of the single table this crate manages.
const TABLE: &str = "chunks";

/// One-shot init of process-global environment lancedb consults.
/// Reads this once on first [`ChunkStore::open_for_write`] call and never again.
static LANCE_ENV_INIT: OnceLock<()> = OnceLock::new();

/// Set the environment variables lancedb honours at startup. Today
/// just `LANCE_INCLUDE_VECTOR_CENTROIDS=false`, which silences a noisy
/// per-`list_indices` warning on lancedb 0.30 about an upcoming
/// default change.
pub(crate) fn ensure_lance_env() {
    LANCE_ENV_INIT.get_or_init(|| {
        // SAFETY: env is mutated exactly once, before any background
        // task could observe it. `OnceLock::get_or_init` guarantees
        // the closure runs at most once across all threads.
        unsafe {
            std::env::set_var("LANCE_INCLUDE_VECTOR_CENTROIDS", "false");
        }
    });
}

/// Why a `vectors` operation failed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum VectorsError {
    /// The underlying LanceDB layer reported an error. The text is the
    /// whole LanceDB chain, already redacted: see [`LanceError`].
    #[error("LanceDB error: {0}")]
    Lance(LanceError),

    /// An Arrow record batch could not be built or decoded.
    #[error("Arrow error")]
    Arrow(#[from] ArrowError),

    /// A chunk's vector length does not match the dimension the store
    /// was opened with. Every row in the table must share one
    /// dimension, fixed by the embedding model.
    #[error("chunk vector has dimension {got}, store expects {expected}")]
    DimensionMismatch {
        /// The offending vector's length.
        got: usize,
        /// The dimension the store was opened with.
        expected: usize,
    },

    /// A row's vector cannot be indexed: a component is NaN or
    /// infinite, or its length is zero or overflows. An embedder is
    /// expected to refuse such a vector first; this is the store's own
    /// invariant, and the whole batch is rejected before any write.
    #[error("chunk row {row} carries an unusable vector: {}", .defect.describe())]
    UnusableVector {
        /// The row's position in the batch.
        row: usize,
        /// What makes it unusable.
        defect: VectorDefect,
    },

    /// A query result was missing an expected column, or it held an
    /// unexpected type — a schema the store did not write.
    #[error("chunks query result is missing or mistyped the {0:?} column")]
    BadColumn(&'static str),

    /// A caller-supplied filter value is outside the shape the store
    /// admits into a query predicate: a language tag that is not
    /// `[A-Za-z0-9-]{1,16}`. Refused before any query is assembled.
    #[error("translation-memory filter is not a language tag: {0}")]
    BadFilter(&'static str),

    /// IO failure on the `vectors_meta.json` sidecar — read, write, or
    /// rename.
    #[error("vectors_meta IO error")]
    MetaIo(#[from] std::io::Error),

    /// `vectors_meta.json` was unparseable: malformed JSON, an unknown
    /// `kind`, or a field whose type does not match the schema.
    #[error("vectors_meta parse error")]
    MetaParse(#[from] serde_json::Error),

    /// `vectors_meta.json` carried a `kind` string this build does not
    /// recognise. Likely a meta file written by a newer crate version.
    #[error("vectors_meta has unknown kind {0:?}")]
    UnknownAnnKind(String),

    /// A caller asked to build an ANN index for `AnnKind::BruteForce`,
    /// which has no index — only `drop_ann_index` is meaningful for
    /// that kind.
    #[error("cannot build an ANN index for kind brute-force")]
    BuildOnBruteForceKind,

    /// An `IvfPq` build was attempted without the required quantization
    /// parameters in the config.
    #[error("IvfPq build is missing required parameter {0}")]
    MissingPqParam(&'static str),

    /// Product quantization is configured too coarsely for the
    /// embedding dimension: `dim / num_sub_vectors > 8`. Loss from
    /// over-aggressive compression is unacceptable. LanceDB recommends
    /// `num_sub_vectors = dim / 8`.
    #[error(
        "IvfPq quantization too coarse: dim={dim} / num_sub_vectors={num_sub_vectors} > 8 \
         (recommended num_sub_vectors = dim / 8)"
    )]
    IvfPqQuantizationTooCoarse {
        /// The embedding dimension.
        dim: usize,
        /// The configured PQ sub-vector count.
        num_sub_vectors: usize,
    },

    /// An ANN configuration no build accepts, whatever the data: a
    /// zero partition count, probe count, or refine factor, a PQ code
    /// width other than 4 or 8, a sub-vector count that does not
    /// divide the dimension, or an odd one with 4-bit codes.
    #[error("invalid ANN configuration: {field} {reason}")]
    InvalidAnnConfig {
        /// The [`AnnConfig`] field at fault.
        field: &'static str,
        /// What the field must satisfy, and the value it holds.
        reason: String,
    },

    /// The table holds fewer vectors than the requested index can
    /// train on. This is the hard floor below which the build fails;
    /// clearing it does not guarantee that training succeeds.
    #[error("cannot train {} on {rows} vectors: it needs at least {required}", .kind.as_str())]
    TooFewVectors {
        /// The requested index kind.
        kind: AnnKind,
        /// The rows the table holds.
        rows: u64,
        /// The rows the binding limit needs.
        required: u64,
        /// The limit that binds.
        limit: TrainingLimit,
    },

    /// `vectors_meta.json` carried a `min_reader_version` stamp this
    /// binary cannot meet. The writer required a reader at version
    /// `required` or higher; this build is at `current`.
    #[error(
        "vectors_meta requires a newer reader: stamp demands v{required}, \
         this build is at v{current}"
    )]
    ReaderTooOld {
        /// The `min_reader_version` value recorded on disk.
        required: u32,
        /// [`bookrack_dbkit::READER_VERSION`] this build was compiled at.
        current: u32,
    },
}

/// The `min_reader_version` value this binary stamps when writing
/// `vectors_meta.json`.
///
/// Bump when a writer-side change to the meta or to the chunk-row
/// schema would make older readers misinterpret what they load — e.g.
/// repurposing an existing field, or changing the meaning of an
/// `AnnKind` label. New optional JSON fields do not require a bump.
// setting: internal -- a version stamp; docs/UPGRADE.md's runbook governs a bump
pub const MIN_READER_VERSION: u32 = 1;

/// A fallible `vectors` operation.
pub type Result<T> = std::result::Result<T, VectorsError>;

/// A LanceDB error with its message flattened and the build-machine
/// prefix of any dependency source location removed
/// ([`bookrack_core::redact_source_paths`]).
///
/// Every LanceDB error enters bookrack through [`VectorsError::Lance`],
/// so this is where its text is made fit to leave the process. `Display`
/// and `Debug` both print the redacted chain — `Debug` is what
/// `tracing`'s `?e` writes — and `source()` is `None`, so walking the
/// chain cannot reach the original text. [`LanceError::inner`] keeps
/// the original error for code that has to match on it.
pub struct LanceError {
    inner: lancedb::Error,
    text: String,
}

impl LanceError {
    /// The LanceDB error as raised, unredacted.
    pub fn inner(&self) -> &lancedb::Error {
        &self.inner
    }
}

impl From<lancedb::Error> for LanceError {
    fn from(inner: lancedb::Error) -> LanceError {
        let text =
            bookrack_core::redact_source_paths(&bookrack_core::error_chain(&inner)).into_owned();
        LanceError { inner, text }
    }
}

impl std::fmt::Display for LanceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}

impl std::fmt::Debug for LanceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}

impl std::error::Error for LanceError {}

impl From<lancedb::Error> for VectorsError {
    fn from(e: lancedb::Error) -> VectorsError {
        VectorsError::Lance(LanceError::from(e))
    }
}

/// The training requirement behind a [`VectorsError::TooFewVectors`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrainingLimit {
    /// IVF k-means needs at least one vector per partition.
    Partitions {
        /// The requested partition count.
        num_partitions: u32,
    },
    /// A PQ codebook needs at least `2^num_bits` vectors.
    PqCodebook {
        /// The code width in bits, after the 8-bit default applies.
        num_bits: u32,
        /// The configured sub-vector count, which decides whether
        /// 4-bit codes are an option.
        num_sub_vectors: Option<u32>,
    },
}

/// The PQ code widths LanceDB builds.
// setting: internal -- what the pinned LanceDB accepts, not a bookrack choice
const PQ_NUM_BITS: [u32; 2] = [4, 8];

/// The PQ code width LanceDB applies when the configuration omits one.
// setting: internal -- the pinned LanceDB's default, not a bookrack choice
const PQ_DEFAULT_NUM_BITS: u32 = 8;

/// The ANN index family attached to the chunks table. `BruteForce` is
/// the explicit "no index" state — distinct from "no meta file yet,"
/// which [`ChunkReader::current_ann_cfg`] surfaces as `None`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnnKind {
    /// IVF with no quantization. Default — C1 recommendation.
    IvfFlat,
    /// IVF with 8-bit scalar quantization. ~2× faster than IvfFlat with
    /// <1% recall loss on L2-normalized vectors.
    IvfSq,
    /// IVF with product quantization. Higher compression, but `nsv` must
    /// be tuned to the embedding dimension (see [`AnnConfig::default_for`]).
    IvfPq,
    /// IVF with an HNSW sub-graph in each partition; raw vectors.
    /// Unstable on lancedb 0.30 — see upstream issue 1428.
    IvfHnswFlat,
    /// IVF + HNSW + scalar quantization. Reserved for future CLI rebuild.
    IvfHnswSq,
    /// IVF + HNSW + product quantization. Reserved for future CLI rebuild.
    IvfHnswPq,
    /// No ANN index attached; queries scan the table directly.
    BruteForce,
}

impl AnnKind {
    /// Every kind, in declaration order. A caller that has to present
    /// the accepted set — an error message, a help string — reads it
    /// from here, so a new variant cannot drift out of a list written
    /// somewhere else.
    pub const ALL: &'static [AnnKind] = &[
        AnnKind::IvfFlat,
        AnnKind::IvfSq,
        AnnKind::IvfPq,
        AnnKind::IvfHnswFlat,
        AnnKind::IvfHnswSq,
        AnnKind::IvfHnswPq,
        AnnKind::BruteForce,
    ];

    /// The kebab-case label this kind serializes as in
    /// `vectors_meta.json::kind`.
    pub fn as_str(&self) -> &'static str {
        match self {
            AnnKind::IvfFlat => "ivf-flat",
            AnnKind::IvfSq => "ivf-sq",
            AnnKind::IvfPq => "ivf-pq",
            AnnKind::IvfHnswFlat => "ivf-hnsw-flat",
            AnnKind::IvfHnswSq => "ivf-hnsw-sq",
            AnnKind::IvfHnswPq => "ivf-hnsw-pq",
            AnnKind::BruteForce => "brute-force",
        }
    }
}

impl std::str::FromStr for AnnKind {
    type Err = VectorsError;

    fn from_str(s: &str) -> Result<Self> {
        match s {
            "ivf-flat" => Ok(AnnKind::IvfFlat),
            "ivf-sq" => Ok(AnnKind::IvfSq),
            "ivf-pq" => Ok(AnnKind::IvfPq),
            "ivf-hnsw-flat" => Ok(AnnKind::IvfHnswFlat),
            "ivf-hnsw-sq" => Ok(AnnKind::IvfHnswSq),
            "ivf-hnsw-pq" => Ok(AnnKind::IvfHnswPq),
            "brute-force" => Ok(AnnKind::BruteForce),
            _ => Err(VectorsError::UnknownAnnKind(s.to_string())),
        }
    }
}

/// In-memory view of an ANN configuration. The `nprobes` /
/// `refine_factor` fields here drive query behaviour; build-time
/// parameters (`num_partitions`, `num_sub_vectors`, `num_bits`) come
/// from the same struct so the same value can be passed to
/// `build_ann_index` and consulted at query time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnnConfig {
    /// Which IVF family.
    pub kind: AnnKind,
    /// `k` for the IVF k-means quantizer. Ignored for `BruteForce`.
    pub num_partitions: u32,
    /// PQ sub-vector count; only meaningful for the `IvfPq*` kinds.
    pub num_sub_vectors: Option<u32>,
    /// PQ code width in bits per sub-vector; only meaningful for the
    /// `IvfPq*` kinds.
    pub num_bits: Option<u32>,
    /// Query-time partition fan-out.
    pub nprobes: u32,
    /// Query-time refinement multiplier; primarily for PQ and HNSW.
    pub refine_factor: Option<u32>,
}

impl AnnConfig {
    /// The recommended default configuration for a given kind on the
    /// current corpus. IvfFlat and IvfSq use `num_partitions = 64` and
    /// `nprobes = 40` — both cleared the C1 recall threshold on the
    /// 66.7K-chunk corpus. IvfPq uses the LanceDB-recommended
    /// `num_sub_vectors = dim / 8 = 128` and `num_bits = 8`; the
    /// alternative `nsv = 64` was shown insufficient under
    /// `dim = 1024`.
    pub fn default_for(kind: AnnKind) -> AnnConfig {
        match kind {
            AnnKind::IvfFlat | AnnKind::IvfSq => AnnConfig {
                kind,
                num_partitions: 64,
                num_sub_vectors: None,
                num_bits: None,
                nprobes: 40,
                refine_factor: None,
            },
            AnnKind::IvfPq => AnnConfig {
                kind,
                num_partitions: 64,
                num_sub_vectors: Some(128),
                num_bits: Some(8),
                nprobes: 40,
                refine_factor: None,
            },
            AnnKind::IvfHnswFlat | AnnKind::IvfHnswSq | AnnKind::IvfHnswPq => AnnConfig {
                kind,
                num_partitions: 64,
                num_sub_vectors: None,
                num_bits: None,
                nprobes: 40,
                refine_factor: Some(5),
            },
            AnnKind::BruteForce => AnnConfig {
                kind,
                num_partitions: 0,
                num_sub_vectors: None,
                num_bits: None,
                nprobes: 0,
                refine_factor: None,
            },
        }
    }

    /// Decode a persisted [`VectorsMeta`] into an [`AnnConfig`].
    pub fn from_meta(meta: &VectorsMeta) -> Result<AnnConfig> {
        let kind: AnnKind = meta.kind.parse()?;
        Ok(AnnConfig {
            kind,
            num_partitions: meta.num_partitions,
            num_sub_vectors: meta.num_sub_vectors,
            num_bits: meta.num_bits,
            nprobes: meta.default_nprobes,
            refine_factor: meta.default_refine_factor,
        })
    }

    /// Stamp this config into a fresh [`VectorsMeta`] for persisting.
    /// `built_at` is RFC 3339 (the caller owns the clock so this module
    /// stays deterministic).
    pub fn to_meta(
        &self,
        built_at: String,
        built_at_chunk_count: u64,
        churn_since_rebuild: u64,
        lance_index_name: String,
    ) -> VectorsMeta {
        VectorsMeta {
            schema_version: SCHEMA_VERSION,
            min_reader_version: Some(MIN_READER_VERSION),
            kind: self.kind.as_str().to_string(),
            num_partitions: self.num_partitions,
            num_sub_vectors: self.num_sub_vectors,
            num_bits: self.num_bits,
            default_nprobes: self.nprobes,
            default_refine_factor: self.refine_factor,
            built_at,
            built_at_chunk_count,
            churn_since_rebuild,
            lance_index_name,
        }
    }

    /// Check this configuration against what an index build accepts on
    /// a `dim`-wide table, before any data is consulted.
    ///
    /// Read-only: an omitted PQ code width is checked as LanceDB's 8-bit
    /// default without being written back, and the PQ fields of a
    /// non-PQ kind are ignored. A [`AnnKind::BruteForce`] configuration
    /// has no build parameters and always passes.
    pub fn validate(&self, dim: usize) -> Result<()> {
        if self.kind == AnnKind::BruteForce {
            return Ok(());
        }
        if self.num_partitions == 0 {
            return Err(invalid("num_partitions", "must be greater than 0, got 0"));
        }
        if self.is_pq() {
            let nsv = self
                .num_sub_vectors
                .ok_or(VectorsError::MissingPqParam("num_sub_vectors"))?;
            if nsv == 0 {
                return Err(invalid("num_sub_vectors", "must be greater than 0, got 0"));
            }
            let nsv_width = nsv as usize;
            if !dim.is_multiple_of(nsv_width) {
                return Err(invalid(
                    "num_sub_vectors",
                    format!("must divide the dimension {dim}, got {nsv}"),
                ));
            }
            if dim / nsv_width > 8 {
                return Err(VectorsError::IvfPqQuantizationTooCoarse {
                    dim,
                    num_sub_vectors: nsv_width,
                });
            }
            let num_bits = self.pq_num_bits();
            if !PQ_NUM_BITS.contains(&num_bits) {
                return Err(invalid_num_bits(num_bits));
            }
            if num_bits == 4 && !nsv.is_multiple_of(2) {
                return Err(invalid(
                    "num_sub_vectors",
                    format!("must be even with 4-bit codes, got {nsv}"),
                ));
            }
        }
        if self.nprobes == 0 {
            return Err(invalid("nprobes", "must be greater than 0, got 0"));
        }
        if self.refine_factor == Some(0) {
            return Err(invalid(
                "refine_factor",
                "must be greater than 0 when set, got 0",
            ));
        }
        Ok(())
    }

    /// Check that a table of `rows` vectors clears the floor below
    /// which building this index fails: one vector per IVF partition
    /// and, for the PQ families, `2^num_bits` vectors for the codebook.
    ///
    /// Clearing the floor does not guarantee that training succeeds.
    /// When both floors bind, the higher one is reported, the codebook
    /// on a tie. Safe to call without [`Self::validate`]: a code width
    /// outside 4 and 8 is refused here too, before any power of two is
    /// taken.
    pub fn check_trainable(&self, rows: u64) -> Result<()> {
        if self.kind == AnnKind::BruteForce {
            return Ok(());
        }
        let mut binding = None;
        if self.is_pq() {
            let num_bits = self.pq_num_bits();
            if !PQ_NUM_BITS.contains(&num_bits) {
                return Err(invalid_num_bits(num_bits));
            }
            let required = 1u64 << num_bits;
            if rows < required {
                binding = Some((
                    required,
                    TrainingLimit::PqCodebook {
                        num_bits,
                        num_sub_vectors: self.num_sub_vectors,
                    },
                ));
            }
        }
        let partitions = u64::from(self.num_partitions);
        if rows < partitions && binding.is_none_or(|(required, _)| partitions > required) {
            binding = Some((
                partitions,
                TrainingLimit::Partitions {
                    num_partitions: self.num_partitions,
                },
            ));
        }
        match binding {
            None => Ok(()),
            Some((required, limit)) => Err(VectorsError::TooFewVectors {
                kind: self.kind,
                rows,
                required,
                limit,
            }),
        }
    }

    /// Whether this kind quantizes with PQ.
    fn is_pq(&self) -> bool {
        matches!(self.kind, AnnKind::IvfPq | AnnKind::IvfHnswPq)
    }

    /// The PQ code width a build uses: the configured one, or LanceDB's
    /// default when it is omitted.
    fn pq_num_bits(&self) -> u32 {
        self.num_bits.unwrap_or(PQ_DEFAULT_NUM_BITS)
    }
}

/// A [`VectorsError::InvalidAnnConfig`] for `field`.
fn invalid(field: &'static str, reason: impl Into<String>) -> VectorsError {
    VectorsError::InvalidAnnConfig {
        field,
        reason: reason.into(),
    }
}

/// The refusal for a PQ code width LanceDB does not build.
fn invalid_num_bits(num_bits: u32) -> VectorsError {
    invalid("num_bits", format!("must be 4 or 8, got {num_bits}"))
}

/// One chunk row about to be written to the store.
///
/// `start_node_id` / `end_node_id` are soft references into
/// `corpus.db`: a chunk spans from a position in one prose leaf to a
/// position in another (the same leaf for a single-paragraph chunk).
#[derive(Debug, Clone)]
pub struct ChunkRow {
    /// The embedding vector; its length must equal the store dimension.
    pub vector: Vec<f32>,
    /// The chunk's verbatim text — what a search result displays.
    pub text: String,
    /// The leaf the chunk starts in.
    pub start_node_id: NodeId,
    /// Character offset of the chunk start within `start_node_id`.
    pub start_char_offset: i32,
    /// The leaf the chunk ends in; equal to `start_node_id` for a
    /// single-paragraph chunk.
    pub end_node_id: NodeId,
    /// Character offset of the chunk end within `end_node_id`.
    pub end_char_offset: i32,
    /// SHA-256 of the normalized chunk text — the query-time
    /// near-duplicate fold key and the embed-cache key.
    pub norm_chunk_sha256: String,
}

/// Per-query overrides for [`ChunkReader::search_with`]. All fields are
/// optional and default to "no override" — at the LanceDB layer this
/// means the index uses its built-in defaults.
#[derive(Debug, Default, Clone)]
pub struct SearchOptions {
    /// Override the IVF probe count for this query. When `None`, the
    /// index defaults apply.
    pub nprobes: Option<usize>,
    /// Override the IVF-PQ refinement multiplier for this query.
    pub refine_factor: Option<u32>,
    /// Force a brute-force scan even if an index exists. Useful for
    /// AB-testing recall against the ground truth without dropping
    /// the index on disk.
    pub bypass_index: bool,
    /// Partitions whose rows this query must not return. Empty — the
    /// default — leaves the query byte-for-byte what it would be
    /// without the field.
    ///
    /// Three properties of the mechanism:
    ///
    /// * Only [`ChunkReader::search_with`] honours it.
    ///   [`ChunkReader::search_partition_with`] ignores it, since a
    ///   search already confined to one partition has nothing to
    ///   exclude.
    /// * The exclusion is a metadata filter over the candidates the
    ///   ANN query produces, not a narrowing of the IVF cells it
    ///   probes. Excluding partitions that dominate the neighbourhood
    ///   can therefore return fewer than `top_k` hits unless `nprobes`
    ///   is raised to compensate.
    /// * Indices that name no stored partition are silently inert —
    ///   [`PartitionIdx::new`] validates nothing, so an out-of-range
    ///   or never-allocated index only contributes a range no row
    ///   falls in.
    pub exclude_partitions: Vec<PartitionIdx>,
}

/// The inclusive `start_node_id` range that `partition` owns: from its
/// root node to the last id its block can hold.
fn partition_bounds(partition: PartitionIdx) -> (i64, i64) {
    (
        partition.root().get(),
        partition.get() * NODE_PARTITION_FACTOR + NODE_CAPACITY,
    )
}

/// A SQL predicate that holds for every row outside `excluded`: one
/// negated range per partition, conjoined. Callers must not pass an
/// empty slice — the empty conjunction is `TRUE`, which is a predicate
/// the query builder need not carry at all.
fn exclusion_predicate(excluded: &[PartitionIdx]) -> String {
    excluded
        .iter()
        .map(|p| {
            let (lo, hi) = partition_bounds(*p);
            format!("NOT (start_node_id BETWEEN {lo} AND {hi})")
        })
        .collect::<Vec<_>>()
        .join(" AND ")
}

/// One hit from a [`ChunkReader::search`], carrying the slim row plus
/// its distance to the query. The vector itself is not returned — it is
/// heavy and the search side never needs it.
#[derive(Debug, Clone, PartialEq)]
pub struct SearchHit {
    /// The chunk's verbatim text.
    pub text: String,
    /// The leaf the chunk starts in.
    pub start_node_id: NodeId,
    /// Character offset of the chunk start within `start_node_id`.
    pub start_char_offset: i32,
    /// The leaf the chunk ends in.
    pub end_node_id: NodeId,
    /// Character offset of the chunk end within `end_node_id`.
    pub end_char_offset: i32,
    /// SHA-256 of the normalized chunk text.
    pub norm_chunk_sha256: String,
    /// Distance to the query vector under the cosine metric — smaller
    /// is nearer.
    pub distance: f32,
}

/// A read handle to the LanceDB `chunks` table.
///
/// Every read of the dense store goes through this type; callers never
/// assemble LanceDB queries themselves. Opening one creates neither the
/// directory nor the table, and the handle exposes the read methods
/// only.
pub struct ChunkReader {
    table: lancedb::Table,
    dim: usize,
}

/// A write handle to the LanceDB `chunks` table.
///
/// Adds the writes — append, partition delete, index build and drop,
/// optimize — to the reads of the [`ChunkReader`] it dereferences to.
/// Opening one creates the table when none is on disk.
pub struct ChunkStore {
    reader: ChunkReader,
}

impl std::ops::Deref for ChunkStore {
    type Target = ChunkReader;

    fn deref(&self) -> &ChunkReader {
        &self.reader
    }
}

/// Open a LanceDB connection on `lancedb_dir` with strong read
/// consistency.
///
/// A connection checks for versions committed by other connections only
/// as often as its read-consistency interval allows, and LanceDB's
/// default is never. A zero interval makes every read on a table opened
/// through this connection resolve the latest on-disk version first, so
/// a handle held for the lifetime of a process observes deletes and
/// rebuilds performed through other handles or other processes. The
/// check reads one manifest per operation, which on local storage costs
/// far less than the query it precedes.
pub(crate) async fn connect(lancedb_dir: &Path) -> Result<lancedb::Connection> {
    Ok(lancedb::connect(&lancedb_dir.to_string_lossy())
        .read_consistency_interval(Duration::ZERO)
        .execute()
        .await?)
}

impl ChunkReader {
    /// Open the existing chunks table under `lancedb_dir`, or return
    /// `None` if no such table is on disk.
    ///
    /// Unlike [`ChunkStore::open_for_write`] this never creates the
    /// table — a missing directory or a directory without the `chunks`
    /// table is reported as `Ok(None)` rather than silently established
    /// with a placeholder dimension. The reader-version guard still
    /// runs before the table is opened, so a sidecar written by a
    /// newer binary refuses the open.
    pub async fn open(lancedb_dir: &Path) -> Result<Option<ChunkReader>> {
        ensure_lance_env();
        // `lancedb::connect` materializes the directory it is pointed at,
        // even when the table is missing. Short-circuit so a read-only
        // probe never leaves a half-built lancedb layout on disk.
        if !lancedb_dir.exists() {
            return Ok(None);
        }
        let stored_min_reader = meta::load(lancedb_dir)?.and_then(|m| m.min_reader_version);
        if let bookrack_dbkit::OpenDecision::Refuse { .. } =
            bookrack_dbkit::reader_version_decision(stored_min_reader)
        {
            return Err(VectorsError::ReaderTooOld {
                required: stored_min_reader.expect("Refuse implies a stamp was present"),
                current: bookrack_dbkit::READER_VERSION,
            });
        }
        let conn = connect(lancedb_dir).await?;
        let names = conn.table_names().execute().await?;
        if !names.iter().any(|name| name == TABLE) {
            return Ok(None);
        }
        let table = conn.open_table(TABLE).execute().await?;
        let dim = vector_dim_from_schema(table.schema().await?.as_ref())?;
        Ok(Some(ChunkReader { table, dim }))
    }

    /// The embedding dimension this store holds.
    pub fn dimension(&self) -> usize {
        self.dim
    }

    /// Total number of chunk rows in the table.
    pub async fn count_rows(&self) -> Result<usize> {
        Ok(self.table.count_rows(None).await?)
    }

    /// Read every chunk row of one book back, vectors included.
    ///
    /// The partition is named by [`PartitionIdx`]; the filter mirrors
    /// [`ChunkStore::delete_partition`] so the same `start_node_id` range that
    /// would clear the partition's rows scans them. Rows are returned in
    /// whatever order LanceDB walks the underlying fragments — callers
    /// that care about a deterministic order must sort themselves.
    pub async fn scan_partition(&self, partition: PartitionIdx) -> Result<Vec<ChunkRow>> {
        let (lo, hi) = partition_bounds(partition);
        let batches: Vec<RecordBatch> = self
            .table
            .query()
            .only_if(format!("start_node_id BETWEEN {lo} AND {hi}"))
            .execute()
            .await?
            .try_collect()
            .await?;
        let mut rows = Vec::new();
        for batch in &batches {
            read_chunk_rows(batch, self.dim, &mut rows)?;
        }
        Ok(rows)
    }

    /// Names of all indices LanceDB has on the chunks table. Empty for
    /// a freshly opened, brute-force store.
    pub async fn list_indices(&self) -> Result<Vec<String>> {
        Ok(self
            .table
            .list_indices()
            .await?
            .into_iter()
            .map(|cfg| cfg.name)
            .collect())
    }

    /// Statistics for the named index, or `None` if no index by that
    /// name exists.
    ///
    /// The headline field is [`IndexStatistics::num_unindexed_rows`]:
    /// the count of rows the table holds that are not yet covered by
    /// the index. When `> 0` the index is "behind" and a call to
    /// [`ChunkStore::optimize`] will catch it up.
    pub async fn index_stats(&self, name: &str) -> Result<Option<IndexStatistics>> {
        Ok(self.table.index_stats(name).await?)
    }

    /// Read the persisted [`AnnConfig`] from
    /// `<lancedb_dir>/vectors_meta.json`. Returns `Ok(None)` when no
    /// meta file is present — the "legacy / fresh library" state — and
    /// an error if the file is unparseable or carries an unknown kind.
    ///
    /// Reads through to disk every call; the meta is < 1 KB and writes
    /// are rare, so caching would buy little and complicate invalidation.
    pub fn current_ann_cfg(&self, lancedb_dir: &Path) -> Result<Option<AnnConfig>> {
        match meta::load(lancedb_dir)? {
            None => Ok(None),
            Some(m) => Ok(Some(AnnConfig::from_meta(&m)?)),
        }
    }

    /// Return the `top_k` chunks nearest `query` under cosine distance,
    /// nearest first.
    ///
    /// Defaults to "no overrides" — equivalent to
    /// [`Self::search_with(query, top_k, SearchOptions::default())`].
    pub async fn search(&self, query: &[f32], top_k: usize) -> Result<Vec<SearchHit>> {
        self.search_with(query, top_k, SearchOptions::default())
            .await
    }

    /// Return the `top_k` chunks nearest `query` with explicit ANN
    /// overrides.
    ///
    /// `opts.nprobes` and `opts.refine_factor` adjust the IVF query
    /// fan-out and PQ refinement for this call; `opts.bypass_index`
    /// forces a brute-force scan even when an index is present (an
    /// AB-testing escape hatch). When no override is set the index's
    /// built-in defaults apply.
    ///
    /// `opts.exclude_partitions` drops the named books' rows from the
    /// result through a `start_node_id` range predicate; an empty list
    /// attaches no predicate at all.
    pub async fn search_with(
        &self,
        query: &[f32],
        top_k: usize,
        opts: SearchOptions,
    ) -> Result<Vec<SearchHit>> {
        let mut q = self
            .table
            .vector_search(query)?
            .distance_type(DistanceType::Cosine);
        if !opts.exclude_partitions.is_empty() {
            q = q.only_if(exclusion_predicate(&opts.exclude_partitions));
        }
        if opts.bypass_index {
            q = q.bypass_vector_index();
        }
        if let Some(np) = opts.nprobes {
            q = q.nprobes(np);
        }
        if let Some(rf) = opts.refine_factor {
            q = q.refine_factor(rf);
        }
        let batches: Vec<RecordBatch> = q.limit(top_k).execute().await?.try_collect().await?;
        let mut hits = Vec::new();
        for batch in &batches {
            read_hits(batch, &mut hits)?;
        }
        Ok(hits)
    }

    /// Return the `top_k` chunks nearest `query`, restricted to one
    /// book's partition.
    ///
    /// Pairs the ANN query with the same `start_node_id BETWEEN ...`
    /// metadata predicate [`Self::scan_partition`] uses, so the
    /// retrieval covers exactly the chunks owned by `partition` and no
    /// others. Empty partitions return an empty `Vec`. Defaults to "no
    /// ANN overrides" — equivalent to
    /// `search_partition_with(query, partition, top_k, SearchOptions::default())`.
    pub async fn search_by_partition(
        &self,
        query: &[f32],
        partition: PartitionIdx,
        top_k: usize,
    ) -> Result<Vec<SearchHit>> {
        self.search_partition_with(query, partition, top_k, SearchOptions::default())
            .await
    }

    /// [`Self::search_by_partition`] with explicit ANN overrides.
    ///
    /// `opts.exclude_partitions` is ignored here: the query is already
    /// confined to `partition`, so excluding other books changes
    /// nothing and excluding `partition` itself would make the call
    /// pointless.
    pub async fn search_partition_with(
        &self,
        query: &[f32],
        partition: PartitionIdx,
        top_k: usize,
        opts: SearchOptions,
    ) -> Result<Vec<SearchHit>> {
        let (lo, hi) = partition_bounds(partition);
        let mut q = self
            .table
            .vector_search(query)?
            .distance_type(DistanceType::Cosine)
            .only_if(format!("start_node_id BETWEEN {lo} AND {hi}"));
        if opts.bypass_index {
            q = q.bypass_vector_index();
        }
        if let Some(np) = opts.nprobes {
            q = q.nprobes(np);
        }
        if let Some(rf) = opts.refine_factor {
            q = q.refine_factor(rf);
        }
        let batches: Vec<RecordBatch> = q.limit(top_k).execute().await?.try_collect().await?;
        let mut hits = Vec::new();
        for batch in &batches {
            read_hits(batch, &mut hits)?;
        }
        Ok(hits)
    }
}

impl ChunkStore {
    /// Drop the chunks table under `lancedb_dir` and remove the
    /// `vectors_meta.json` sidecar in the same call.
    ///
    /// Use this when the next embed run must build the table with a
    /// different vector dimension than the existing one — model swap is
    /// the canonical case. The two side effects are coupled because the
    /// ANN configuration in `vectors_meta.json` is tied to the
    /// dimension that the table schema fixes; leaving one behind after
    /// dropping the other yields an inconsistent intermediate state the
    /// later open path cannot reason about.
    ///
    /// Idempotent: a missing directory, a missing table, and a missing
    /// meta file are all silently accepted. Safe to call repeatedly,
    /// either as a cleanup before reembedding or to recover from a
    /// half-finished reset.
    ///
    /// This is an associated function rather than a method because the
    /// caller may not hold a [`ChunkStore`] handle — and any handle held
    /// at the moment of drop is invalidated by the drop anyway.
    pub async fn drop_chunks_table(lancedb_dir: &Path) -> Result<()> {
        ensure_lance_env();
        // Mirror `ChunkReader::open`'s short-circuit: `lancedb::connect` materializes
        // the directory it points at, so an absent dir would otherwise be
        // re-established as an empty lance layout — visible side effect on
        // a no-op.
        if !lancedb_dir.exists() {
            meta::remove(lancedb_dir)?;
            return Ok(());
        }
        let conn = connect(lancedb_dir).await?;
        let names = conn.table_names().execute().await?;
        if names.iter().any(|name| name == TABLE) {
            conn.drop_table(TABLE, &[]).await?;
        }
        meta::remove(lancedb_dir)?;
        Ok(())
    }

    /// Open the chunks table under `lancedb_dir`, creating an empty one
    /// if none exists.
    ///
    /// `dim` is the embedding vector dimension. It is fixed when the
    /// table is first created; reopening a store with a different `dim`
    /// than its rows were written with will fail later, on write or
    /// read — a directory must be reused only with one embedding model.
    pub async fn open_for_write(lancedb_dir: &Path, dim: usize) -> Result<ChunkStore> {
        ensure_lance_env();
        // Reader-version axis: a meta file written by a future binary
        // may demand a stamp this build cannot meet. The check runs
        // before the table is opened so a refused open never touches
        // the on-disk lancedb state.
        let stored_min_reader = meta::load(lancedb_dir)?.and_then(|m| m.min_reader_version);
        if let bookrack_dbkit::OpenDecision::Refuse { .. } =
            bookrack_dbkit::reader_version_decision(stored_min_reader)
        {
            return Err(VectorsError::ReaderTooOld {
                required: stored_min_reader.expect("Refuse implies a stamp was present"),
                current: bookrack_dbkit::READER_VERSION,
            });
        }
        // `lancedb::connect` creates the directory on demand; create it
        // explicitly so the side effect on a fresh data root is intended
        // and visible at this call site rather than buried in the FFI.
        std::fs::create_dir_all(lancedb_dir)?;
        let conn = connect(lancedb_dir).await?;
        let names = conn.table_names().execute().await?;
        let (table, dim) = if names.iter().any(|name| name == TABLE) {
            let table = conn.open_table(TABLE).execute().await?;
            // If the on-disk table already fixes a vector dim, reflect
            // that in the handle rather than the caller's hint — the
            // table's schema is the source of truth and any mismatch is
            // caught at write time anyway.
            let on_disk_dim = vector_dim_from_schema(table.schema().await?.as_ref())?;
            (table, on_disk_dim)
        } else {
            (
                conn.create_empty_table(TABLE, chunk_schema(dim))
                    .execute()
                    .await?,
                dim,
            )
        };
        Ok(ChunkStore {
            reader: ChunkReader { table, dim },
        })
    }

    /// Append chunk rows to the table in one batch. Returns the number
    /// written; an empty input is a no-op. Every vector must match the
    /// store dimension and be usable for cosine search
    /// ([`bookrack_core::vector_defect`]), or the whole batch is
    /// rejected before any write.
    pub async fn append(&self, rows: &[ChunkRow]) -> Result<usize> {
        if rows.is_empty() {
            return Ok(0);
        }
        for (index, row) in rows.iter().enumerate() {
            if row.vector.len() != self.dim {
                return Err(VectorsError::DimensionMismatch {
                    got: row.vector.len(),
                    expected: self.dim,
                });
            }
            if let Some(defect) = vector_defect(&row.vector) {
                return Err(VectorsError::UnusableVector { row: index, defect });
            }
        }
        let batch = build_batch(rows, self.dim)?;
        let schema = batch.schema();
        let batch: std::result::Result<RecordBatch, ArrowError> = Ok(batch);
        let reader = RecordBatchIterator::new(std::iter::once(batch), schema);
        self.table
            .add(Box::new(reader) as Box<dyn RecordBatchReader + Send>)
            .execute()
            .await?;
        Ok(rows.len())
    }

    /// Delete every chunk row of one book. The book is named by its
    /// partition; the deletion is a `start_node_id` range filter, the
    /// same form the search prefilter uses. Re-embedding a book is
    /// therefore delete-then-append, which cannot duplicate rows.
    pub async fn delete_partition(&self, partition: PartitionIdx) -> Result<()> {
        let (lo, hi) = partition_bounds(partition);
        self.table
            .delete(&format!("start_node_id BETWEEN {lo} AND {hi}"))
            .await?;
        Ok(())
    }

    /// Build an ANN index over the chunks table according to `cfg`,
    /// dropping any existing index of the canonical name first. The new
    /// configuration is stamped to `<lancedb_dir>/vectors_meta.json` on
    /// success, as given — an omitted PQ code width stays omitted —
    /// and `built_at` is owned by the caller (RFC 3339 expected) so this
    /// module stays clock-deterministic.
    ///
    /// Guardrails, all checked before the existing index is touched:
    ///
    /// * `AnnKind::BruteForce` is rejected — there is no index to
    ///   build; call [`drop_ann_index`] instead.
    /// * [`AnnConfig::validate`] refuses a configuration no build
    ///   accepts: zero partitions, probes, or refine factor; for the PQ
    ///   kinds a missing, zero, or non-dividing `num_sub_vectors`,
    ///   `dim / num_sub_vectors > 8`, a code width other than 4 or 8,
    ///   and an odd sub-vector count with 4-bit codes.
    /// * [`AnnConfig::check_trainable`] refuses a table with fewer rows
    ///   than partitions, or fewer than `2^num_bits` rows for a PQ
    ///   codebook. Clearing that floor does not guarantee training
    ///   succeeds: a build can still fail after the old index is gone.
    /// * `IvfHnsw*` builds are accepted but logged at `warn` — they
    ///   carry an upstream recall regression on lancedb 0.30 and should
    ///   not be relied on as a default.
    pub async fn build_ann_index(
        &self,
        cfg: &AnnConfig,
        lancedb_dir: &Path,
        built_at: String,
    ) -> Result<()> {
        use lancedb::index::Index;
        use lancedb::index::vector::{
            IvfFlatIndexBuilder, IvfHnswFlatIndexBuilder, IvfHnswPqIndexBuilder,
            IvfHnswSqIndexBuilder, IvfPqIndexBuilder, IvfSqIndexBuilder,
        };

        if matches!(cfg.kind, AnnKind::BruteForce) {
            return Err(VectorsError::BuildOnBruteForceKind);
        }
        cfg.validate(self.dim)?;
        cfg.check_trainable(self.count_rows().await? as u64)?;
        if matches!(
            cfg.kind,
            AnnKind::IvfHnswFlat | AnnKind::IvfHnswSq | AnnKind::IvfHnswPq
        ) {
            tracing::warn!(
                kind = cfg.kind.as_str(),
                "IvfHnsw* family is unstable on lancedb 0.30 (upstream recall regression)"
            );
        }

        // Drop any pre-existing index of the canonical name. Missing-
        // index errors are tolerated; other failures bubble up before
        // the sidecar gets rewritten in `meta::store` below.
        drop_index_tolerating_absence(&self.table).await?;

        let started = std::time::Instant::now();
        let index = match cfg.kind {
            AnnKind::IvfFlat => Index::IvfFlat(
                IvfFlatIndexBuilder::default()
                    .distance_type(DistanceType::Cosine)
                    .num_partitions(cfg.num_partitions),
            ),
            AnnKind::IvfSq => Index::IvfSq(
                IvfSqIndexBuilder::default()
                    .distance_type(DistanceType::Cosine)
                    .num_partitions(cfg.num_partitions),
            ),
            AnnKind::IvfPq => {
                let mut b = IvfPqIndexBuilder::default()
                    .distance_type(DistanceType::Cosine)
                    .num_partitions(cfg.num_partitions);
                if let Some(nsv) = cfg.num_sub_vectors {
                    b = b.num_sub_vectors(nsv);
                }
                if let Some(nb) = cfg.num_bits {
                    b = b.num_bits(nb);
                }
                Index::IvfPq(b)
            }
            AnnKind::IvfHnswFlat => Index::IvfHnswFlat(
                IvfHnswFlatIndexBuilder::default()
                    .distance_type(DistanceType::Cosine)
                    .num_partitions(cfg.num_partitions),
            ),
            AnnKind::IvfHnswSq => Index::IvfHnswSq(
                IvfHnswSqIndexBuilder::default()
                    .distance_type(DistanceType::Cosine)
                    .num_partitions(cfg.num_partitions),
            ),
            AnnKind::IvfHnswPq => {
                let mut b = IvfHnswPqIndexBuilder::default()
                    .distance_type(DistanceType::Cosine)
                    .num_partitions(cfg.num_partitions);
                if let Some(nsv) = cfg.num_sub_vectors {
                    b = b.num_sub_vectors(nsv);
                }
                if let Some(nb) = cfg.num_bits {
                    b = b.num_bits(nb);
                }
                Index::IvfHnswPq(b)
            }
            AnnKind::BruteForce => unreachable!("guarded above"),
        };

        self.table
            .create_index(&["vector"], index)
            .name(DEFAULT_INDEX_NAME.to_string())
            .execute()
            .await?;

        let built_at_chunk_count = self.count_rows().await? as u64;
        let meta = cfg.to_meta(
            built_at,
            built_at_chunk_count,
            0,
            DEFAULT_INDEX_NAME.to_string(),
        );
        meta::store(lancedb_dir, &meta)?;

        let elapsed_ms = started.elapsed().as_secs_f64() * 1e3;
        tracing::info!(
            kind = cfg.kind.as_str(),
            num_partitions = cfg.num_partitions,
            nprobes = cfg.nprobes,
            elapsed_ms,
            built_at_chunk_count,
            "built ann index"
        );

        Ok(())
    }

    /// Drop the ANN index attached to the chunks table (if any) and
    /// mark `vectors_meta.json` as `kind = "brute-force"`. Idempotent —
    /// a missing index is not an error, but a real failure (I/O,
    /// permission, dataset corruption) bubbles up before the sidecar
    /// metadata is rewritten so it cannot end up reporting
    /// `brute-force` while the on-disk index is still partially there.
    pub async fn drop_ann_index(&self, lancedb_dir: &Path, built_at: String) -> Result<()> {
        drop_index_tolerating_absence(&self.table).await?;
        let row_count = self.count_rows().await? as u64;
        let cfg = AnnConfig::default_for(AnnKind::BruteForce);
        let meta = cfg.to_meta(built_at, row_count, 0, DEFAULT_INDEX_NAME.to_string());
        meta::store(lancedb_dir, &meta)?;
        tracing::info!("dropped ann index; kind now brute-force");
        Ok(())
    }

    /// Run table-level maintenance: compact small fragments, prune
    /// versions older than the LanceDB default retention, and absorb any
    /// freshly-appended rows into existing indices.
    ///
    /// Safe to call on an empty table or one with no vector index — the
    /// corresponding step is a no-op in those cases. A book write is
    /// `delete_partition` followed by `append`, which leaves tombstones
    /// and unindexed rows behind; running this at the end of each book
    /// keeps that churn from accumulating.
    pub async fn optimize(&self) -> Result<()> {
        let started = std::time::Instant::now();
        let stats = self.table.optimize(OptimizeAction::All).await?;
        let elapsed_ms = started.elapsed().as_secs_f64() * 1e3;
        let compaction = stats.compaction.as_ref();
        let prune = stats.prune.as_ref();
        tracing::info!(
            elapsed_ms,
            fragments_added = compaction.map(|c| c.fragments_added).unwrap_or(0),
            fragments_removed = compaction.map(|c| c.fragments_removed).unwrap_or(0),
            files_added = compaction.map(|c| c.files_added).unwrap_or(0),
            files_removed = compaction.map(|c| c.files_removed).unwrap_or(0),
            old_versions_pruned = prune.map(|p| p.old_versions).unwrap_or(0),
            bytes_pruned = prune.map(|p| p.bytes_removed).unwrap_or(0),
            deletion_files_pruned = prune.map(|p| p.deletion_files_removed).unwrap_or(0),
            "optimized chunks table"
        );
        Ok(())
    }
}

/// Drop the canonical ANN index off `table`, treating
/// "index isn't there" as a no-op while propagating every other
/// failure. Previously both call sites swallowed every error with
/// `tracing::debug!` and continued on to rewrite the sidecar, leaving
/// `vectors_meta.json` claiming a successful rebuild even when the
/// drop had actually failed.
async fn drop_index_tolerating_absence(table: &lancedb::Table) -> Result<()> {
    match table.drop_index(DEFAULT_INDEX_NAME).await {
        Ok(()) => Ok(()),
        Err(err) if is_index_not_found(&err) => {
            tracing::debug!(
                index = DEFAULT_INDEX_NAME,
                "drop_index: no pre-existing index (no-op)"
            );
            Ok(())
        }
        Err(err) => Err(err.into()),
    }
}

/// True when the failure is the tolerated "index does not exist"
/// shape. `lancedb 0.30`'s `drop_index` returns the wrapped
/// `lance-core` variant rather than the top-level
/// `lancedb::Error::IndexNotFound`, so both shapes are accepted —
/// the typed match for forward compatibility, and a tight string
/// check against lance-core's Display format (`Lance index not
/// found: ...`) for the wrapped form. Every other variant —
/// `ObjectStore`, `CreateDir`, `Schema`, `Runtime`, a `Lance` with a
/// non-`IndexNotFound` source — falls through so the caller never
/// rewrites the sidecar metadata under an unhealthy index.
fn is_index_not_found(err: &lancedb::Error) -> bool {
    if matches!(err, lancedb::Error::IndexNotFound { .. }) {
        return true;
    }
    if let lancedb::Error::Lance { source } = err {
        return source.to_string().starts_with("Lance index not found:");
    }
    false
}

/// Read the fixed-size list width of the `vector` column from a
/// LanceDB schema. Used when opening an existing chunks table so the
/// store handle reflects the on-disk dim, not the caller's hint.
pub(crate) fn vector_dim_from_schema(schema: &Schema) -> Result<usize> {
    let field = schema
        .field_with_name("vector")
        .map_err(|_| VectorsError::BadColumn("vector"))?;
    match field.data_type() {
        DataType::FixedSizeList(_, size) => Ok(*size as usize),
        _ => Err(VectorsError::BadColumn("vector")),
    }
}

/// The slim seven-column chunks schema, parameterized by vector
/// dimension. `vector` is a fixed-size list so LanceDB can index it;
/// every other column is a flat scalar.
fn chunk_schema(dim: usize) -> SchemaRef {
    Arc::new(Schema::new(vec![
        Field::new(
            "vector",
            DataType::FixedSizeList(
                Arc::new(Field::new("item", DataType::Float32, true)),
                dim as i32,
            ),
            true,
        ),
        Field::new("text", DataType::Utf8, false),
        Field::new("start_node_id", DataType::Int64, false),
        Field::new("start_char_offset", DataType::Int32, false),
        Field::new("end_node_id", DataType::Int64, false),
        Field::new("end_char_offset", DataType::Int32, false),
        Field::new("norm_chunk_sha256", DataType::Utf8, false),
    ]))
}

/// Build one Arrow record batch from a non-empty slice of chunk rows.
fn build_batch(rows: &[ChunkRow], dim: usize) -> Result<RecordBatch> {
    let vectors = rows
        .iter()
        .map(|r| {
            Some(
                r.vector
                    .iter()
                    .map(|&f| Some(f))
                    .collect::<Vec<Option<f32>>>(),
            )
        })
        .collect::<Vec<_>>();
    let vector_arr =
        FixedSizeListArray::from_iter_primitive::<Float32Type, _, _>(vectors, dim as i32);

    let text = StringArray::from(rows.iter().map(|r| r.text.clone()).collect::<Vec<_>>());
    let start_node = Int64Array::from(
        rows.iter()
            .map(|r| r.start_node_id.get())
            .collect::<Vec<_>>(),
    );
    let start_off = Int32Array::from(rows.iter().map(|r| r.start_char_offset).collect::<Vec<_>>());
    let end_node = Int64Array::from(rows.iter().map(|r| r.end_node_id.get()).collect::<Vec<_>>());
    let end_off = Int32Array::from(rows.iter().map(|r| r.end_char_offset).collect::<Vec<_>>());
    let sha = StringArray::from(
        rows.iter()
            .map(|r| r.norm_chunk_sha256.clone())
            .collect::<Vec<_>>(),
    );

    let batch = RecordBatch::try_new(
        chunk_schema(dim),
        vec![
            Arc::new(vector_arr),
            Arc::new(text),
            Arc::new(start_node),
            Arc::new(start_off),
            Arc::new(end_node),
            Arc::new(end_off),
            Arc::new(sha),
        ],
    )?;
    Ok(batch)
}

/// Read every row of a plain (non-vector-search) batch into `out`,
/// reconstructing the vector column into `Vec<f32>`.
fn read_chunk_rows(batch: &RecordBatch, dim: usize, out: &mut Vec<ChunkRow>) -> Result<()> {
    let vector_col = batch
        .column_by_name("vector")
        .and_then(|c| c.as_any().downcast_ref::<FixedSizeListArray>())
        .ok_or(VectorsError::BadColumn("vector"))?;
    let text = string_column(batch, "text")?;
    let start_node = i64_column(batch, "start_node_id")?;
    let start_off = i32_column(batch, "start_char_offset")?;
    let end_node = i64_column(batch, "end_node_id")?;
    let end_off = i32_column(batch, "end_char_offset")?;
    let sha = string_column(batch, "norm_chunk_sha256")?;

    for i in 0..batch.num_rows() {
        let inner = vector_col.value(i);
        let f32_arr = inner
            .as_any()
            .downcast_ref::<Float32Array>()
            .ok_or(VectorsError::BadColumn("vector"))?;
        if f32_arr.len() != dim {
            return Err(VectorsError::DimensionMismatch {
                got: f32_arr.len(),
                expected: dim,
            });
        }
        let vector: Vec<f32> = (0..dim).map(|j| f32_arr.value(j)).collect();
        out.push(ChunkRow {
            vector,
            text: text.value(i).to_string(),
            start_node_id: NodeId::new(start_node.value(i)),
            start_char_offset: start_off.value(i),
            end_node_id: NodeId::new(end_node.value(i)),
            end_char_offset: end_off.value(i),
            norm_chunk_sha256: sha.value(i).to_string(),
        });
    }
    Ok(())
}

/// Read every row of a search-result batch into `out`.
fn read_hits(batch: &RecordBatch, out: &mut Vec<SearchHit>) -> Result<()> {
    let text = string_column(batch, "text")?;
    let start_node = i64_column(batch, "start_node_id")?;
    let start_off = i32_column(batch, "start_char_offset")?;
    let end_node = i64_column(batch, "end_node_id")?;
    let end_off = i32_column(batch, "end_char_offset")?;
    let sha = string_column(batch, "norm_chunk_sha256")?;
    // `_distance` is the column LanceDB appends to a vector search.
    let distance = f32_column(batch, "_distance")?;

    for i in 0..batch.num_rows() {
        out.push(SearchHit {
            text: text.value(i).to_string(),
            start_node_id: NodeId::new(start_node.value(i)),
            start_char_offset: start_off.value(i),
            end_node_id: NodeId::new(end_node.value(i)),
            end_char_offset: end_off.value(i),
            norm_chunk_sha256: sha.value(i).to_string(),
            distance: distance.value(i),
        });
    }
    Ok(())
}

pub(crate) fn string_column<'a>(
    batch: &'a RecordBatch,
    name: &'static str,
) -> Result<&'a StringArray> {
    batch
        .column_by_name(name)
        .and_then(|c| c.as_string_opt::<i32>())
        .ok_or(VectorsError::BadColumn(name))
}

pub(crate) fn i64_column<'a>(batch: &'a RecordBatch, name: &'static str) -> Result<&'a Int64Array> {
    batch
        .column_by_name(name)
        .and_then(|c| c.as_primitive_opt::<Int64Type>())
        .ok_or(VectorsError::BadColumn(name))
}

pub(crate) fn i32_column<'a>(batch: &'a RecordBatch, name: &'static str) -> Result<&'a Int32Array> {
    batch
        .column_by_name(name)
        .and_then(|c| c.as_primitive_opt::<Int32Type>())
        .ok_or(VectorsError::BadColumn(name))
}

pub(crate) fn f32_column<'a>(
    batch: &'a RecordBatch,
    name: &'static str,
) -> Result<&'a Float32Array> {
    batch
        .column_by_name(name)
        .and_then(|c| c.as_primitive_opt::<Float32Type>())
        .ok_or(VectorsError::BadColumn(name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    const DIM: usize = 4;

    /// A chunk row in `partition`, at local offset `offset`, with the
    /// given vector. Text and hash are derived so rows are
    /// distinguishable in assertions.
    fn row(partition: i64, offset: i64, vector: [f32; DIM]) -> ChunkRow {
        let node = PartitionIdx::new(partition)
            .node_id(offset)
            .expect("offset is in range");
        ChunkRow {
            vector: vector.to_vec(),
            text: format!("chunk p{partition} o{offset}"),
            start_node_id: node,
            start_char_offset: 0,
            end_node_id: node,
            end_char_offset: 100,
            norm_chunk_sha256: format!("sha-p{partition}-o{offset}"),
        }
    }

    /// [`AnnKind::ALL`] is only worth reading from if it is complete.
    /// The `match` fails to compile on a new variant, which is the
    /// prompt to extend the constant; the count then fails until it is
    /// extended, so acknowledging the variant is not enough.
    #[test]
    fn all_holds_every_kind_exactly_once() {
        for kind in AnnKind::ALL {
            match kind {
                AnnKind::IvfFlat
                | AnnKind::IvfSq
                | AnnKind::IvfPq
                | AnnKind::IvfHnswFlat
                | AnnKind::IvfHnswSq
                | AnnKind::IvfHnswPq
                | AnnKind::BruteForce => {}
            }
            assert_eq!(
                kind.as_str().parse::<AnnKind>().expect("label round-trips"),
                *kind
            );
        }
        let mut labels: Vec<&str> = AnnKind::ALL.iter().map(AnnKind::as_str).collect();
        let listed = labels.len();
        labels.sort_unstable();
        labels.dedup();
        assert_eq!(labels.len(), listed, "ALL lists a kind twice");
        assert_eq!(listed, 7, "ALL is short a kind");
    }

    /// Open a fresh store in a temp directory. The `TempDir` is returned
    /// so the test keeps it alive (drop cleans the directory up).
    async fn fresh_store() -> (TempDir, ChunkStore) {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = ChunkStore::open_for_write(dir.path(), DIM)
            .await
            .expect("open");
        (dir, store)
    }

    #[tokio::test]
    async fn open_refuses_a_meta_stamp_above_this_binarys_reader_version() {
        let dir = tempfile::tempdir().expect("temp dir");
        let too_new = bookrack_dbkit::READER_VERSION + 1;
        // Write a sidecar whose `min_reader_version` exceeds this
        // build's cap; the open guard must refuse before touching
        // lancedb.
        let forged = meta::VectorsMeta {
            schema_version: meta::SCHEMA_VERSION,
            min_reader_version: Some(too_new),
            kind: "ivf-flat".to_string(),
            num_partitions: 64,
            num_sub_vectors: None,
            num_bits: None,
            default_nprobes: 40,
            default_refine_factor: None,
            built_at: "2026-06-04T00:00:00Z".to_string(),
            built_at_chunk_count: 0,
            churn_since_rebuild: 0,
            lance_index_name: crate::DEFAULT_INDEX_NAME.to_string(),
        };
        meta::store(dir.path(), &forged).expect("store forged meta");

        let Err(err) = ChunkStore::open_for_write(dir.path(), DIM).await else {
            panic!("open must refuse a too-new reader stamp")
        };
        assert!(
            matches!(err, VectorsError::ReaderTooOld { required, current }
                if required == too_new && current == bookrack_dbkit::READER_VERSION),
            "unexpected error: {err:?}"
        );
    }

    #[tokio::test]
    async fn reader_open_on_a_missing_dir_returns_none_without_materializing_it() {
        let dir = tempfile::tempdir().expect("temp dir");
        let lancedb_dir = dir.path().join("lancedb");
        let opened = ChunkReader::open(&lancedb_dir).await.expect("open reader");
        assert!(opened.is_none(), "no table on disk must read as None");
        assert!(
            !lancedb_dir.exists(),
            "a read-only probe must not leave a half-built lancedb layout on disk"
        );
    }

    #[tokio::test]
    async fn reader_open_on_a_dir_without_the_table_returns_none_and_creates_no_table() {
        let dir = tempfile::tempdir().expect("temp dir");
        let opened = ChunkReader::open(dir.path()).await.expect("open reader");
        assert!(
            opened.is_none(),
            "a dir without the table must read as None"
        );
        assert!(
            !dir.path().join(format!("{TABLE}.lance")).exists(),
            "the read door must not create the table it did not find"
        );
    }

    #[tokio::test]
    async fn reader_open_refuses_a_meta_stamp_above_this_binarys_reader_version() {
        let dir = tempfile::tempdir().expect("temp dir");
        let too_new = bookrack_dbkit::READER_VERSION + 1;
        // Only the sidecar exists — no chunks table. The reader-version
        // guard must fire before the table probe, so the refusal wins
        // over the `Ok(None)` a missing table would otherwise produce.
        let forged = meta::VectorsMeta {
            schema_version: meta::SCHEMA_VERSION,
            min_reader_version: Some(too_new),
            kind: "ivf-flat".to_string(),
            num_partitions: 64,
            num_sub_vectors: None,
            num_bits: None,
            default_nprobes: 40,
            default_refine_factor: None,
            built_at: "2026-06-04T00:00:00Z".to_string(),
            built_at_chunk_count: 0,
            churn_since_rebuild: 0,
            lance_index_name: crate::DEFAULT_INDEX_NAME.to_string(),
        };
        meta::store(dir.path(), &forged).expect("store forged meta");

        let Err(err) = ChunkReader::open(dir.path()).await else {
            panic!("the read door must refuse a too-new reader stamp")
        };
        assert!(
            matches!(err, VectorsError::ReaderTooOld { required, current }
                if required == too_new && current == bookrack_dbkit::READER_VERSION),
            "unexpected error: {err:?}"
        );
    }

    #[tokio::test]
    async fn reader_open_finds_the_existing_table_and_its_dimension() {
        let dir = tempfile::tempdir().expect("temp dir");
        {
            let store = ChunkStore::open_for_write(dir.path(), DIM)
                .await
                .expect("open");
            store
                .append(&[row(1, 1, [1.0, 0.0, 0.0, 0.0])])
                .await
                .expect("append");
        }
        let store = ChunkReader::open(dir.path())
            .await
            .expect("open reader")
            .expect("table present");
        assert_eq!(store.dimension(), DIM);
        assert_eq!(store.count_rows().await.expect("count"), 1);
    }

    #[tokio::test]
    async fn open_with_a_mismatched_dim_hint_adopts_the_on_disk_dimension() {
        let dir = tempfile::tempdir().expect("temp dir");
        {
            let store = ChunkStore::open_for_write(dir.path(), DIM)
                .await
                .expect("open");
            store
                .append(&[row(1, 1, [1.0, 0.0, 0.0, 0.0])])
                .await
                .expect("append");
        }
        // Reopen with a wrong hint: the table schema is the source of
        // truth, so the handle must reflect the on-disk dimension.
        let reopened = ChunkStore::open_for_write(dir.path(), DIM + 3)
            .await
            .expect("reopen");
        assert_eq!(
            reopened.dimension(),
            DIM,
            "the on-disk schema, not the caller's hint, fixes the dimension"
        );
        // Write validation follows the adopted dimension on both sides:
        // an on-disk-dim row is accepted, a hint-dim row is rejected.
        reopened
            .append(&[row(1, 2, [0.0, 1.0, 0.0, 0.0])])
            .await
            .expect("append at the on-disk dimension");
        let mut bad = row(1, 3, [0.0, 0.0, 1.0, 0.0]);
        bad.vector = vec![0.0; DIM + 3];
        let err = reopened.append(&[bad]).await.unwrap_err();
        assert!(
            matches!(
                err,
                VectorsError::DimensionMismatch {
                    got: 7,
                    expected: 4
                }
            ),
            "got {err:?}"
        );
    }

    #[test]
    fn default_for_ivf_flat_matches_c1_recommendation() {
        let cfg = AnnConfig::default_for(AnnKind::IvfFlat);
        assert_eq!(cfg.num_partitions, 64);
        assert_eq!(cfg.nprobes, 40);
        assert!(cfg.refine_factor.is_none());
        assert!(cfg.num_sub_vectors.is_none());
    }

    #[test]
    fn default_for_ivf_pq_uses_lance_recommended_nsv() {
        let cfg = AnnConfig::default_for(AnnKind::IvfPq);
        assert_eq!(cfg.num_sub_vectors, Some(128));
        assert_eq!(cfg.num_bits, Some(8));
    }

    #[test]
    fn default_for_brute_force_clears_ivf_params() {
        let cfg = AnnConfig::default_for(AnnKind::BruteForce);
        assert_eq!(cfg.num_partitions, 0);
        assert_eq!(cfg.nprobes, 0);
        assert!(cfg.num_sub_vectors.is_none());
        assert!(cfg.refine_factor.is_none());
    }

    #[test]
    fn ann_kind_as_str_round_trips_through_from_str() {
        for kind in [
            AnnKind::IvfFlat,
            AnnKind::IvfSq,
            AnnKind::IvfPq,
            AnnKind::IvfHnswFlat,
            AnnKind::IvfHnswSq,
            AnnKind::IvfHnswPq,
            AnnKind::BruteForce,
        ] {
            let parsed: AnnKind = kind.as_str().parse().expect("kebab parses");
            assert_eq!(parsed, kind);
        }
    }

    #[test]
    fn from_str_rejects_unknown_kind() {
        let err = "ivf-quantum".parse::<AnnKind>().unwrap_err();
        assert!(matches!(err, VectorsError::UnknownAnnKind(s) if s == "ivf-quantum"));
    }

    #[test]
    fn meta_round_trip_preserves_config() {
        let cfg = AnnConfig::default_for(AnnKind::IvfPq);
        let meta = cfg.clone().to_meta(
            "2026-06-03T17:47:00Z".to_string(),
            66_703,
            0,
            crate::DEFAULT_INDEX_NAME.to_string(),
        );
        let decoded = AnnConfig::from_meta(&meta).expect("from_meta");
        assert_eq!(decoded, cfg);
    }

    #[test]
    fn from_meta_propagates_unknown_kind() {
        let mut meta = AnnConfig::default_for(AnnKind::IvfFlat).to_meta(
            "2026-06-03T00:00:00Z".to_string(),
            0,
            0,
            crate::DEFAULT_INDEX_NAME.to_string(),
        );
        meta.kind = "ivf-warpdrive".to_string();
        let err = AnnConfig::from_meta(&meta).unwrap_err();
        assert!(matches!(err, VectorsError::UnknownAnnKind(_)));
    }

    /// Helper for tests that need a non-default embedding dimension.
    async fn fresh_store_with_dim(dim: usize) -> (TempDir, ChunkStore) {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = ChunkStore::open_for_write(dir.path(), dim)
            .await
            .expect("open");
        (dir, store)
    }

    fn fixed_ts() -> String {
        "2026-06-03T17:47:00Z".to_string()
    }

    #[tokio::test]
    async fn build_on_brute_force_kind_is_rejected() {
        let (dir, store) = fresh_store().await;
        let cfg = AnnConfig::default_for(AnnKind::BruteForce);
        let err = store
            .build_ann_index(&cfg, dir.path(), fixed_ts())
            .await
            .unwrap_err();
        assert!(matches!(err, VectorsError::BuildOnBruteForceKind));
    }

    #[tokio::test]
    async fn build_ivf_pq_without_num_sub_vectors_is_rejected() {
        let (dir, store) = fresh_store().await;
        let cfg = AnnConfig {
            kind: AnnKind::IvfPq,
            num_partitions: 1,
            num_sub_vectors: None,
            num_bits: Some(8),
            nprobes: 1,
            refine_factor: None,
        };
        let err = store
            .build_ann_index(&cfg, dir.path(), fixed_ts())
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            VectorsError::MissingPqParam("num_sub_vectors")
        ));
    }

    #[tokio::test]
    async fn build_ivf_pq_with_too_coarse_quantization_is_rejected() {
        // dim/nsv = 16/1 = 16 > 8, so the guardrail trips.
        let (dir, store) = fresh_store_with_dim(16).await;
        let cfg = AnnConfig {
            kind: AnnKind::IvfPq,
            num_partitions: 1,
            num_sub_vectors: Some(1),
            num_bits: Some(8),
            nprobes: 1,
            refine_factor: None,
        };
        let err = store
            .build_ann_index(&cfg, dir.path(), fixed_ts())
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            VectorsError::IvfPqQuantizationTooCoarse {
                dim: 16,
                num_sub_vectors: 1,
            }
        ));
    }

    /// `n` chunk rows in book 1 whose vectors vary in every component,
    /// so each PQ sub-vector has distinct points to train on.
    fn varied_rows(n: i64) -> Vec<ChunkRow> {
        (0..n)
            .map(|i| {
                let v = (i as f32 + 1.0) / (n as f32 + 1.0);
                let a = ((i * 7) % 13) as f32 / 13.0 + 0.05;
                let b = ((i * 3) % 11) as f32 / 11.0 + 0.05;
                row(1, i + 1, [v, 1.0 - v, a, b])
            })
            .collect()
    }

    /// A configuration of `kind` with every parameter set explicitly.
    fn ann(
        kind: AnnKind,
        num_partitions: u32,
        num_sub_vectors: Option<u32>,
        num_bits: Option<u32>,
    ) -> AnnConfig {
        AnnConfig {
            kind,
            num_partitions,
            num_sub_vectors,
            num_bits,
            nprobes: 1,
            refine_factor: None,
        }
    }

    /// A store of `rows` varied rows carrying a one-partition IvfFlat
    /// index, and the index list and sidecar bytes it starts from.
    async fn store_with_index(rows: i64) -> (TempDir, ChunkStore, Vec<String>, Vec<u8>) {
        let (dir, store) = fresh_store().await;
        store.append(&varied_rows(rows)).await.expect("append");
        store
            .build_ann_index(
                &ann(AnnKind::IvfFlat, 1, None, None),
                dir.path(),
                fixed_ts(),
            )
            .await
            .expect("seed index");
        let indices = store.list_indices().await.expect("list_indices");
        assert!(
            indices.contains(&DEFAULT_INDEX_NAME.to_string()),
            "{indices:?}"
        );
        let meta = std::fs::read(dir.path().join(META_FILENAME)).expect("read meta");
        (dir, store, indices, meta)
    }

    /// The index and the sidecar are exactly what they were.
    async fn assert_untouched(dir: &TempDir, store: &ChunkStore, indices: &[String], meta: &[u8]) {
        assert_eq!(
            store.list_indices().await.expect("list_indices"),
            indices,
            "a refused build must leave the index in place"
        );
        assert_eq!(
            std::fs::read(dir.path().join(META_FILENAME)).expect("read meta"),
            meta,
            "a refused build must leave the sidecar byte for byte"
        );
    }

    #[tokio::test]
    async fn too_few_rows_for_the_partitions_is_refused_before_the_old_index_goes() {
        let (dir, store, indices, meta) = store_with_index(4).await;
        let err = store
            .build_ann_index(
                &ann(AnnKind::IvfFlat, 256, None, None),
                dir.path(),
                fixed_ts(),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                VectorsError::TooFewVectors {
                    kind: AnnKind::IvfFlat,
                    rows: 4,
                    required: 256,
                    limit: TrainingLimit::Partitions {
                        num_partitions: 256
                    },
                }
            ),
            "{err:?}"
        );
        assert_untouched(&dir, &store, &indices, &meta).await;
    }

    #[tokio::test]
    async fn the_partition_floor_is_one_row_per_partition() {
        let (dir, store, indices, meta) = store_with_index(3).await;
        let cfg = ann(AnnKind::IvfFlat, 4, None, None);
        let err = store
            .build_ann_index(&cfg, dir.path(), fixed_ts())
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                VectorsError::TooFewVectors {
                    rows: 3,
                    required: 4,
                    ..
                }
            ),
            "{err:?}"
        );
        assert_untouched(&dir, &store, &indices, &meta).await;

        let (dir, store) = fresh_store().await;
        store.append(&varied_rows(4)).await.expect("append");
        store
            .build_ann_index(&cfg, dir.path(), fixed_ts())
            .await
            .expect("one row per partition builds");
    }

    #[tokio::test]
    async fn the_pq_floor_is_one_row_per_codebook_entry() {
        for (num_bits, enough) in [(8u32, 256i64), (4, 16)] {
            let cfg = ann(AnnKind::IvfPq, 1, Some(2), Some(num_bits));
            let (dir, store, indices, meta) = store_with_index(enough - 1).await;
            let err = store
                .build_ann_index(&cfg, dir.path(), fixed_ts())
                .await
                .unwrap_err();
            assert!(
                matches!(
                    err,
                    VectorsError::TooFewVectors {
                        limit: TrainingLimit::PqCodebook { num_bits: b, .. },
                        required,
                        ..
                    } if b == num_bits && required == enough as u64
                ),
                "{num_bits} bits: {err:?}"
            );
            assert_untouched(&dir, &store, &indices, &meta).await;

            let (dir, store) = fresh_store().await;
            store.append(&varied_rows(enough)).await.expect("append");
            store
                .build_ann_index(&cfg, dir.path(), fixed_ts())
                .await
                .unwrap_or_else(|e| panic!("{num_bits} bits on {enough} rows builds: {e:?}"));
        }
    }

    #[tokio::test]
    async fn an_empty_table_is_refused_without_writing_a_sidecar() {
        let (dir, store) = fresh_store().await;
        let err = store
            .build_ann_index(
                &ann(AnnKind::IvfFlat, 1, None, None),
                dir.path(),
                fixed_ts(),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                VectorsError::TooFewVectors {
                    rows: 0,
                    required: 1,
                    ..
                }
            ),
            "{err:?}"
        );
        assert!(!dir.path().join(META_FILENAME).exists());
    }

    #[test]
    fn the_higher_floor_binds_and_the_codebook_wins_a_tie() {
        let limit = |num_partitions: u32, rows: u64| match ann(
            AnnKind::IvfPq,
            num_partitions,
            Some(2),
            Some(8),
        )
        .check_trainable(rows)
        .unwrap_err()
        {
            VectorsError::TooFewVectors {
                required, limit, ..
            } => (required, limit),
            other => panic!("{other:?}"),
        };
        assert!(matches!(
            limit(300, 200),
            (
                300,
                TrainingLimit::Partitions {
                    num_partitions: 300
                }
            )
        ));
        assert!(matches!(
            limit(100, 50),
            (256, TrainingLimit::PqCodebook { num_bits: 8, .. })
        ));
        assert!(matches!(
            limit(256, 100),
            (256, TrainingLimit::PqCodebook { num_bits: 8, .. })
        ));
    }

    #[test]
    fn check_trainable_refuses_a_wide_code_without_overflowing() {
        for num_bits in [16, 64] {
            let err = ann(AnnKind::IvfPq, 1, Some(2), Some(num_bits))
                .check_trainable(1_000_000)
                .unwrap_err();
            assert!(
                matches!(
                    err,
                    VectorsError::InvalidAnnConfig {
                        field: "num_bits",
                        ..
                    }
                ),
                "{num_bits} bits: {err:?}"
            );
        }
    }

    #[tokio::test]
    async fn static_mistakes_are_refused_before_the_old_index_goes() {
        let pq = |nsv: u32, bits: u32| ann(AnnKind::IvfPq, 1, Some(nsv), Some(bits));
        let cases: Vec<(&str, AnnConfig, &str)> = vec![
            (
                "zero partitions",
                ann(AnnKind::IvfFlat, 0, None, None),
                "num_partitions",
            ),
            (
                "zero probes",
                AnnConfig {
                    nprobes: 0,
                    ..ann(AnnKind::IvfFlat, 1, None, None)
                },
                "nprobes",
            ),
            (
                "zero refine factor",
                AnnConfig {
                    refine_factor: Some(0),
                    ..ann(AnnKind::IvfFlat, 1, None, None)
                },
                "refine_factor",
            ),
            ("2-bit codes", pq(2, 2), "num_bits"),
            ("16-bit codes", pq(2, 16), "num_bits"),
            (
                "odd sub-vectors with 4-bit codes",
                pq(1, 4),
                "num_sub_vectors",
            ),
            (
                "sub-vectors not dividing the dimension",
                pq(3, 8),
                "num_sub_vectors",
            ),
            ("zero sub-vectors", pq(0, 8), "num_sub_vectors"),
        ];
        let (dir, store, indices, meta) = store_with_index(300).await;
        for (case, cfg, field) in cases {
            let err = store
                .build_ann_index(&cfg, dir.path(), fixed_ts())
                .await
                .expect_err(case);
            assert!(
                matches!(&err, VectorsError::InvalidAnnConfig { field: f, .. } if *f == field),
                "{case}: {err:?}"
            );
            assert_untouched(&dir, &store, &indices, &meta).await;
        }
    }

    #[tokio::test]
    async fn valid_pq_builds_search_and_keep_an_omitted_width_omitted() {
        let cases = [
            (AnnKind::IvfPq, None, 300),
            (AnnKind::IvfHnswPq, None, 300),
            (AnnKind::IvfPq, Some(4), 16),
        ];
        for (kind, num_bits, rows) in cases {
            let (dir, store) = fresh_store().await;
            store.append(&varied_rows(rows)).await.expect("append");
            let cfg = ann(kind, 1, Some(2), num_bits);
            store
                .build_ann_index(&cfg, dir.path(), fixed_ts())
                .await
                .unwrap_or_else(|e| panic!("{kind:?} {num_bits:?}: {e:?}"));
            let hits = store
                .search(&[0.5, 0.5, 0.3, 0.3], 3)
                .await
                .expect("search");
            assert!(!hits.is_empty(), "{kind:?} {num_bits:?}: no hits");
            let stored = meta::load(dir.path()).expect("load").expect("meta");
            assert_eq!(
                stored.num_bits, num_bits,
                "{kind:?}: the meta records the given width"
            );
        }
    }

    /// The text up to `registry/src/` from the last space or quote
    /// before it: the build machine's cargo home, as an error prints it.
    fn registry_prefix(text: &str) -> Option<&str> {
        let marker = text.find("registry/src/")?;
        let start = text[..marker].rfind([' ', '"']).map_or(0, |p| p + 1);
        Some(&text[start..marker])
    }

    /// A LanceDB error raised by a real table carries the absolute
    /// source location of the dependency that raised it. Once it is a
    /// `VectorsError`, every way bookrack formats it keeps the
    /// crate-relative location and drops the build-machine prefix.
    #[tokio::test]
    async fn a_lance_error_formats_without_the_build_machine_prefix() {
        use lancedb::index::Index;
        use lancedb::index::vector::IvfFlatIndexBuilder;

        let (_dir, store) = fresh_store().await;
        store.append(&varied_rows(4)).await.expect("append");
        // Straight to LanceDB, past `build_ann_index`'s own floor, so
        // the error is LanceDB's.
        let raw = store
            .table
            .create_index(
                &["vector"],
                Index::IvfFlat(IvfFlatIndexBuilder::default().num_partitions(256)),
            )
            .execute()
            .await
            .expect_err("k-means cannot train 256 centroids on 4 rows");
        let unredacted = format!("{raw:?}");
        let prefix = registry_prefix(&unredacted)
            .filter(|p| p.starts_with('/') || p.contains(":\\"))
            .unwrap_or_else(|| panic!("the raw error carries no absolute location: {unredacted}"))
            .to_string();

        let err = VectorsError::from(raw);
        for (form, text) in [
            ("error_chain", bookrack_core::error_chain(&err)),
            ("Debug", format!("{err:?}")),
            ("Display", err.to_string()),
        ] {
            assert!(!text.contains(&prefix), "{form} keeps {prefix:?}: {text}");
            assert!(
                text.contains("/src/vector/kmeans.rs:"),
                "{form} keeps the crate-relative location: {text}"
            );
        }
    }

    #[tokio::test]
    async fn drop_on_empty_table_writes_brute_force_meta() {
        let (dir, store) = fresh_store().await;
        store
            .drop_ann_index(dir.path(), fixed_ts())
            .await
            .expect("drop");
        let meta = meta::load(dir.path()).expect("load").expect("meta present");
        assert_eq!(meta.kind, "brute-force");
        assert_eq!(meta.built_at_chunk_count, 0);
        assert_eq!(meta.churn_since_rebuild, 0);
    }

    #[tokio::test]
    async fn drop_is_idempotent() {
        let (dir, store) = fresh_store().await;
        store
            .drop_ann_index(dir.path(), fixed_ts())
            .await
            .expect("first drop");
        store
            .drop_ann_index(dir.path(), fixed_ts())
            .await
            .expect("second drop");
        let meta = meta::load(dir.path()).expect("load").expect("meta present");
        assert_eq!(meta.kind, "brute-force");
    }

    /// `IndexNotFound` is the only tolerated failure shape from
    /// `Table::drop_index`. Other lancedb error variants must propagate
    /// so the caller does not rewrite `vectors_meta.json` while the
    /// on-disk index is still unhealthy. The first build of a fresh
    /// table exercises the wrapped `Lance(Lance { source:
    /// IndexNotFound { .. } })` shape end-to-end through `drop_is_
    /// idempotent`; this test pins the surrounding cases.
    #[test]
    fn is_index_not_found_only_matches_the_missing_index_variants() {
        let missing = lancedb::Error::IndexNotFound {
            name: "ann".to_string(),
        };
        assert!(is_index_not_found(&missing));

        let other = lancedb::Error::InvalidInput {
            message: "anything else".to_string(),
        };
        assert!(!is_index_not_found(&other));

        let runtime = lancedb::Error::Runtime {
            message: "io failure".to_string(),
        };
        assert!(!is_index_not_found(&runtime));
    }

    #[tokio::test]
    async fn drop_chunks_table_on_a_missing_dir_is_a_noop() {
        let dir = tempfile::tempdir().expect("temp dir");
        let target = dir.path().join("never-created");
        ChunkStore::drop_chunks_table(&target)
            .await
            .expect("drop on missing dir");
        assert!(!target.exists(), "dir must not be materialized");
    }

    #[tokio::test]
    async fn drop_chunks_table_clears_table_and_meta() {
        let (dir, store) = fresh_store().await;
        store
            .append(&[row(1, 1, [0.1, 0.2, 0.3, 0.4])])
            .await
            .expect("append seed");
        store
            .drop_ann_index(dir.path(), fixed_ts())
            .await
            .expect("seed meta");
        assert!(meta::load(dir.path()).expect("load").is_some());
        drop(store);

        ChunkStore::drop_chunks_table(dir.path())
            .await
            .expect("drop");

        assert!(
            ChunkReader::open(dir.path())
                .await
                .expect("open reader")
                .is_none(),
            "chunks table must be gone",
        );
        assert!(
            meta::load(dir.path()).expect("load").is_none(),
            "vectors_meta.json must be gone",
        );
    }

    #[tokio::test]
    async fn drop_chunks_table_lets_a_fresh_table_take_a_new_dim() {
        let (dir, store) = fresh_store().await;
        store
            .append(&[row(1, 1, [0.1, 0.2, 0.3, 0.4])])
            .await
            .expect("seed");
        assert_eq!(store.dimension(), DIM);
        drop(store);

        ChunkStore::drop_chunks_table(dir.path())
            .await
            .expect("drop");

        const NEW_DIM: usize = 8;
        let fresh = ChunkStore::open_for_write(dir.path(), NEW_DIM)
            .await
            .expect("reopen with new dim");
        assert_eq!(fresh.dimension(), NEW_DIM);
    }

    #[tokio::test]
    async fn drop_chunks_table_is_idempotent() {
        let (dir, _store) = fresh_store().await;
        ChunkStore::drop_chunks_table(dir.path())
            .await
            .expect("first drop");
        ChunkStore::drop_chunks_table(dir.path())
            .await
            .expect("second drop");
    }

    #[tokio::test]
    async fn list_indices_on_an_empty_table_is_empty() {
        let (_dir, store) = fresh_store().await;
        let names = store.list_indices().await.expect("list_indices");
        assert!(names.is_empty(), "got {names:?}");
    }

    #[tokio::test]
    async fn index_stats_for_an_unknown_name_returns_none() {
        let (_dir, store) = fresh_store().await;
        let stats = store
            .index_stats("nonexistent_index")
            .await
            .expect("index_stats");
        assert!(stats.is_none());
    }

    #[tokio::test]
    async fn list_indices_includes_vector_idx_after_build() {
        let (dir, store) = fresh_store().await;
        let rows: Vec<ChunkRow> = (0..300)
            .map(|i| {
                let v = i as f32 / 300.0;
                row(1, i + 1, [v, 1.0 - v, 0.5, 0.25])
            })
            .collect();
        store.append(&rows).await.expect("append");
        let cfg = AnnConfig {
            kind: AnnKind::IvfFlat,
            num_partitions: 1,
            num_sub_vectors: None,
            num_bits: None,
            nprobes: 1,
            refine_factor: None,
        };
        store
            .build_ann_index(&cfg, dir.path(), fixed_ts())
            .await
            .expect("build");
        let names = store.list_indices().await.expect("list_indices");
        assert!(
            names.contains(&DEFAULT_INDEX_NAME.to_string()),
            "got {names:?}"
        );
        let stats = store
            .index_stats(DEFAULT_INDEX_NAME)
            .await
            .expect("index_stats")
            .expect("stats present");
        assert_eq!(stats.num_unindexed_rows, 0);
    }

    #[tokio::test]
    async fn current_ann_cfg_returns_none_without_meta() {
        let (dir, store) = fresh_store().await;
        assert!(
            store
                .current_ann_cfg(dir.path())
                .expect("read cfg")
                .is_none()
        );
    }

    #[tokio::test]
    async fn current_ann_cfg_returns_brute_force_after_drop() {
        let (dir, store) = fresh_store().await;
        store
            .drop_ann_index(dir.path(), fixed_ts())
            .await
            .expect("drop");
        let cfg = store
            .current_ann_cfg(dir.path())
            .expect("read cfg")
            .expect("meta present");
        assert_eq!(cfg.kind, AnnKind::BruteForce);
    }

    #[tokio::test]
    async fn current_ann_cfg_round_trips_after_build() {
        let (dir, store) = fresh_store().await;
        let rows: Vec<ChunkRow> = (0..300)
            .map(|i| {
                let v = i as f32 / 300.0;
                row(1, i + 1, [v, 1.0 - v, 0.5, 0.25])
            })
            .collect();
        store.append(&rows).await.expect("append");
        let cfg = AnnConfig {
            kind: AnnKind::IvfFlat,
            num_partitions: 1,
            num_sub_vectors: None,
            num_bits: None,
            nprobes: 1,
            refine_factor: None,
        };
        store
            .build_ann_index(&cfg, dir.path(), fixed_ts())
            .await
            .expect("build");
        let read = store
            .current_ann_cfg(dir.path())
            .expect("read cfg")
            .expect("present");
        assert_eq!(read, cfg);
    }

    #[tokio::test]
    async fn build_ivf_flat_then_meta_reflects_config() {
        // Use enough rows to satisfy lancedb's IVF training; even
        // num_partitions=1 wants a substantive sample. 300 vectors at
        // dim=4 are tiny in absolute terms but exercise the path.
        let (dir, store) = fresh_store().await;
        let rows: Vec<ChunkRow> = (0..300)
            .map(|i| {
                let v = i as f32 / 300.0;
                row(1, i + 1, [v, 1.0 - v, 0.5, 0.25])
            })
            .collect();
        store.append(&rows).await.expect("append");
        let cfg = AnnConfig {
            kind: AnnKind::IvfFlat,
            num_partitions: 1,
            num_sub_vectors: None,
            num_bits: None,
            nprobes: 1,
            refine_factor: None,
        };
        store
            .build_ann_index(&cfg, dir.path(), fixed_ts())
            .await
            .expect("build");
        let meta = meta::load(dir.path()).expect("load").expect("meta present");
        assert_eq!(meta.kind, "ivf-flat");
        assert_eq!(meta.num_partitions, 1);
        assert_eq!(meta.default_nprobes, 1);
        assert_eq!(meta.built_at_chunk_count, 300);
        assert_eq!(meta.churn_since_rebuild, 0);
        assert_eq!(meta.lance_index_name, DEFAULT_INDEX_NAME);
    }

    #[tokio::test]
    async fn append_then_count_round_trips() {
        let (_dir, store) = fresh_store().await;
        let written = store
            .append(&[
                row(1, 1, [1.0, 0.0, 0.0, 0.0]),
                row(1, 2, [0.0, 1.0, 0.0, 0.0]),
                row(1, 3, [0.0, 0.0, 1.0, 0.0]),
            ])
            .await
            .expect("append");
        assert_eq!(written, 3);
        assert_eq!(store.count_rows().await.expect("count"), 3);
    }

    #[tokio::test]
    async fn an_empty_append_writes_nothing() {
        let (_dir, store) = fresh_store().await;
        assert_eq!(store.append(&[]).await.expect("append"), 0);
        assert_eq!(store.count_rows().await.expect("count"), 0);
    }

    #[tokio::test]
    async fn a_wrong_dimension_vector_is_rejected() {
        let (_dir, store) = fresh_store().await;
        let mut bad = row(1, 1, [1.0, 0.0, 0.0, 0.0]);
        bad.vector = vec![1.0, 0.0, 0.0]; // three elements, store expects four
        let err = store.append(&[bad]).await.unwrap_err();
        assert!(
            matches!(
                err,
                VectorsError::DimensionMismatch {
                    got: 3,
                    expected: 4
                }
            ),
            "got {err:?}"
        );
    }

    /// An unusable vector anywhere in a batch rejects the whole batch
    /// before it is written: the rows ahead of it do not land, and the
    /// rows written earlier stay.
    #[tokio::test]
    async fn an_unusable_vector_rejects_its_whole_batch() {
        let cases = [
            (f32::NAN, VectorDefect::NonFinite),
            (f32::INFINITY, VectorDefect::NonFinite),
            (f32::NEG_INFINITY, VectorDefect::NonFinite),
        ];
        for (bad, defect) in cases {
            let (_dir, store) = fresh_store().await;
            store
                .append(&[row(1, 1, [1.0, 0.0, 0.0, 0.0])])
                .await
                .expect("first batch");
            let batch = [
                row(2, 1, [0.0, 1.0, 0.0, 0.0]),
                row(2, 2, [0.0, 0.0, 1.0, 0.0]),
                row(2, 3, [0.5, bad, 0.5, 0.5]),
            ];
            let err = store.append(&batch).await.unwrap_err();
            assert!(
                matches!(err, VectorsError::UnusableVector { row: 2, defect: d } if d == defect),
                "{bad}: got {err:?}"
            );
            assert_eq!(store.count_rows().await.expect("count"), 1, "{bad}");
            assert!(
                store
                    .scan_partition(PartitionIdx::new(2))
                    .await
                    .expect("scan")
                    .is_empty(),
                "{bad}: no row of the rejected batch lands"
            );
        }

        let (_dir, store) = fresh_store().await;
        let err = store
            .append(&[row(1, 1, [0.0, 0.0, 0.0, 0.0])])
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                VectorsError::UnusableVector {
                    row: 0,
                    defect: VectorDefect::DegenerateNorm
                }
            ),
            "got {err:?}"
        );
        assert_eq!(store.count_rows().await.expect("count"), 0);
    }

    #[tokio::test]
    async fn scan_partition_on_an_empty_store_returns_no_rows() {
        let (_dir, store) = fresh_store().await;
        let rows = store
            .scan_partition(PartitionIdx::new(7))
            .await
            .expect("scan");
        assert!(rows.is_empty());
    }

    #[tokio::test]
    async fn scan_partition_returns_only_rows_of_that_book_with_vectors() {
        let (_dir, store) = fresh_store().await;
        let written = [
            row(1, 1, [1.0, 0.0, 0.0, 0.0]),
            row(1, 2, [0.0, 1.0, 0.0, 0.0]),
            row(1, 3, [0.0, 0.0, 1.0, 0.0]),
            row(2, 1, [0.0, 0.0, 0.0, 1.0]),
        ];
        store.append(&written).await.expect("append");

        let mut rows = store
            .scan_partition(PartitionIdx::new(1))
            .await
            .expect("scan");
        assert_eq!(rows.len(), 3);
        // Order is LanceDB-defined; sort by offset for a stable assertion.
        rows.sort_by_key(|r| r.start_node_id.get());
        for (got, expected) in rows.iter().zip(written.iter().take(3)) {
            assert_eq!(got.vector, expected.vector);
            assert_eq!(got.text, expected.text);
            assert_eq!(got.start_node_id, expected.start_node_id);
            assert_eq!(got.start_char_offset, expected.start_char_offset);
            assert_eq!(got.end_node_id, expected.end_node_id);
            assert_eq!(got.end_char_offset, expected.end_char_offset);
            assert_eq!(got.norm_chunk_sha256, expected.norm_chunk_sha256);
        }

        let other = store
            .scan_partition(PartitionIdx::new(2))
            .await
            .expect("scan");
        assert_eq!(other.len(), 1);
        assert_eq!(other[0].vector, written[3].vector);
    }

    #[tokio::test]
    async fn delete_partition_erases_only_that_book() {
        let (_dir, store) = fresh_store().await;
        store
            .append(&[
                row(1, 1, [1.0, 0.0, 0.0, 0.0]),
                row(1, 2, [0.0, 1.0, 0.0, 0.0]),
                row(2, 1, [0.0, 0.0, 1.0, 0.0]),
            ])
            .await
            .expect("append");
        store
            .delete_partition(PartitionIdx::new(1))
            .await
            .expect("delete");
        // Only partition 2's single row survives.
        assert_eq!(store.count_rows().await.expect("count"), 1);
    }

    #[tokio::test]
    async fn search_returns_the_nearest_chunk_first() {
        let (_dir, store) = fresh_store().await;
        store
            .append(&[
                row(1, 1, [1.0, 0.0, 0.0, 0.0]),
                row(1, 2, [0.0, 1.0, 0.0, 0.0]),
                row(1, 3, [0.0, 0.0, 1.0, 0.0]),
            ])
            .await
            .expect("append");
        // A query closest to the first row's direction.
        let hits = store
            .search(&[0.9, 0.1, 0.0, 0.0], 3)
            .await
            .expect("search");
        assert_eq!(hits.len(), 3);
        assert_eq!(hits[0].text, "chunk p1 o1");
        assert_eq!(hits[0].start_node_id, NodeId::new(100_000_001));
        // Distances are sorted nearest-first.
        assert!(hits[0].distance <= hits[1].distance);
    }

    #[tokio::test]
    async fn search_by_partition_isolates_one_book() {
        let (_dir, store) = fresh_store().await;
        // Same vector in two partitions: without filtering, both would
        // hit; with partition filtering only one book's row may appear.
        store
            .append(&[
                row(1, 1, [1.0, 0.0, 0.0, 0.0]),
                row(1, 2, [0.0, 1.0, 0.0, 0.0]),
                row(2, 1, [1.0, 0.0, 0.0, 0.0]),
                row(2, 2, [0.0, 1.0, 0.0, 0.0]),
            ])
            .await
            .expect("append");

        let hits = store
            .search_by_partition(&[0.9, 0.1, 0.0, 0.0], PartitionIdx::new(1), 4)
            .await
            .expect("search by partition");

        assert_eq!(hits.len(), 2);
        for hit in &hits {
            assert_eq!(hit.start_node_id.partition(), PartitionIdx::new(1));
        }
        assert!(hits[0].text.starts_with("chunk p1"));
    }

    #[tokio::test]
    async fn search_by_partition_on_an_empty_partition_returns_no_hits() {
        let (_dir, store) = fresh_store().await;
        store
            .append(&[row(1, 1, [1.0, 0.0, 0.0, 0.0])])
            .await
            .expect("append");
        let hits = store
            .search_by_partition(&[1.0, 0.0, 0.0, 0.0], PartitionIdx::new(7), 4)
            .await
            .expect("search empty partition");
        assert!(hits.is_empty());
    }

    #[tokio::test]
    async fn whole_store_search_skips_excluded_partitions() {
        let (_dir, store) = fresh_store().await;
        // Three books carrying the same two directions: nothing but the
        // exclusion predicate can tell their rows apart.
        store
            .append(&[
                row(1, 1, [1.0, 0.0, 0.0, 0.0]),
                row(1, 2, [0.0, 1.0, 0.0, 0.0]),
                row(2, 1, [1.0, 0.0, 0.0, 0.0]),
                row(2, 2, [0.0, 1.0, 0.0, 0.0]),
                row(3, 1, [1.0, 0.0, 0.0, 0.0]),
                row(3, 2, [0.0, 1.0, 0.0, 0.0]),
            ])
            .await
            .expect("append");

        // Two exclusions, so the conjunction of the negated ranges is
        // exercised: a disjunction would let every row through.
        let hits = store
            .search_with(
                &[0.9, 0.1, 0.0, 0.0],
                6,
                SearchOptions {
                    exclude_partitions: vec![PartitionIdx::new(1), PartitionIdx::new(3)],
                    ..SearchOptions::default()
                },
            )
            .await
            .expect("search_with");

        assert_eq!(hits.len(), 2, "only the unexcluded book's rows survive");
        for hit in &hits {
            assert_eq!(hit.start_node_id.partition(), PartitionIdx::new(2));
        }
        assert_eq!(hits[0].text, "chunk p2 o1", "nearest-first order holds");
    }

    #[tokio::test]
    async fn empty_exclusion_matches_the_unfiltered_search() {
        let (_dir, store) = fresh_store().await;
        store
            .append(&[
                row(1, 1, [1.0, 0.0, 0.0, 0.0]),
                row(1, 2, [0.0, 1.0, 0.0, 0.0]),
                row(2, 1, [0.0, 0.0, 1.0, 0.0]),
            ])
            .await
            .expect("append");

        let hits = store
            .search_with(
                &[0.9, 0.1, 0.0, 0.0],
                6,
                SearchOptions {
                    exclude_partitions: Vec::new(),
                    ..SearchOptions::default()
                },
            )
            .await
            .expect("search_with");

        // Every appended row comes back: an empty list must attach no
        // predicate at all, not an empty one that matches nothing.
        let mut texts: Vec<&str> = hits.iter().map(|h| h.text.as_str()).collect();
        texts.sort_unstable();
        assert_eq!(texts, ["chunk p1 o1", "chunk p1 o2", "chunk p2 o1"]);
    }

    #[tokio::test]
    async fn partition_search_ignores_the_exclusion_list() {
        let (_dir, store) = fresh_store().await;
        store
            .append(&[
                row(1, 1, [1.0, 0.0, 0.0, 0.0]),
                row(1, 2, [0.0, 1.0, 0.0, 0.0]),
                row(2, 1, [1.0, 0.0, 0.0, 0.0]),
            ])
            .await
            .expect("append");

        // Excluding the very partition the search is confined to has no
        // effect: the single-book form does not read the list.
        let hits = store
            .search_partition_with(
                &[0.9, 0.1, 0.0, 0.0],
                PartitionIdx::new(1),
                4,
                SearchOptions {
                    exclude_partitions: vec![PartitionIdx::new(1), PartitionIdx::new(2)],
                    ..SearchOptions::default()
                },
            )
            .await
            .expect("search_partition_with");

        assert_eq!(hits.len(), 2);
        for hit in &hits {
            assert_eq!(hit.start_node_id.partition(), PartitionIdx::new(1));
        }
    }

    #[tokio::test]
    async fn optimize_on_an_empty_table_is_a_noop() {
        let (_dir, store) = fresh_store().await;
        store.optimize().await.expect("optimize");
        assert_eq!(store.count_rows().await.expect("count"), 0);
    }

    #[tokio::test]
    async fn optimize_after_append_keeps_rows_and_can_search() {
        let (_dir, store) = fresh_store().await;
        store
            .append(&[
                row(1, 1, [1.0, 0.0, 0.0, 0.0]),
                row(1, 2, [0.0, 1.0, 0.0, 0.0]),
            ])
            .await
            .expect("append");
        store.optimize().await.expect("optimize");
        assert_eq!(store.count_rows().await.expect("count"), 2);
        let hits = store
            .search(&[0.9, 0.1, 0.0, 0.0], 2)
            .await
            .expect("search");
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].text, "chunk p1 o1");
    }

    #[tokio::test]
    async fn optimize_after_delete_then_append_clears_tombstones() {
        let (_dir, store) = fresh_store().await;
        store
            .append(&[
                row(1, 1, [1.0, 0.0, 0.0, 0.0]),
                row(1, 2, [0.0, 1.0, 0.0, 0.0]),
                row(1, 3, [0.0, 0.0, 1.0, 0.0]),
            ])
            .await
            .expect("append");
        // Simulate the book-write pattern: delete the partition, append
        // fresh rows, then optimize. The optimize call must succeed and
        // the row count must reflect only the second batch.
        store
            .delete_partition(PartitionIdx::new(1))
            .await
            .expect("delete");
        store
            .append(&[
                row(1, 1, [0.5, 0.5, 0.0, 0.0]),
                row(1, 2, [0.5, 0.0, 0.5, 0.0]),
            ])
            .await
            .expect("re-append");
        store.optimize().await.expect("optimize");
        assert_eq!(store.count_rows().await.expect("count"), 2);
    }

    #[tokio::test]
    async fn search_with_default_options_matches_old_search() {
        let (_dir, store) = fresh_store().await;
        store
            .append(&[
                row(1, 1, [1.0, 0.0, 0.0, 0.0]),
                row(1, 2, [0.0, 1.0, 0.0, 0.0]),
                row(1, 3, [0.0, 0.0, 1.0, 0.0]),
            ])
            .await
            .expect("append");
        let q = [0.9, 0.1, 0.0, 0.0];
        let a = store.search(&q, 3).await.expect("search");
        let b = store
            .search_with(&q, 3, SearchOptions::default())
            .await
            .expect("search_with");
        assert_eq!(a, b);
    }

    #[tokio::test]
    async fn search_with_bypass_index_returns_results() {
        // Without an index, lancedb already runs brute-force; the
        // bypass flag is the no-op path. Still exercise it so a future
        // refactor cannot silently break the API.
        let (_dir, store) = fresh_store().await;
        store
            .append(&[
                row(1, 1, [1.0, 0.0, 0.0, 0.0]),
                row(1, 2, [0.0, 1.0, 0.0, 0.0]),
            ])
            .await
            .expect("append");
        let opts = SearchOptions {
            bypass_index: true,
            ..SearchOptions::default()
        };
        let hits = store
            .search_with(&[0.9, 0.1, 0.0, 0.0], 2, opts)
            .await
            .expect("search_with");
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].text, "chunk p1 o1");
    }

    #[tokio::test]
    async fn search_with_nprobes_override_runs_without_error() {
        let (_dir, store) = fresh_store().await;
        store
            .append(&[
                row(1, 1, [1.0, 0.0, 0.0, 0.0]),
                row(1, 2, [0.0, 1.0, 0.0, 0.0]),
            ])
            .await
            .expect("append");
        let opts = SearchOptions {
            nprobes: Some(5),
            refine_factor: Some(2),
            bypass_index: false,
            exclude_partitions: Vec::new(),
        };
        let hits = store
            .search_with(&[0.9, 0.1, 0.0, 0.0], 2, opts)
            .await
            .expect("search_with");
        assert_eq!(hits.len(), 2);
    }

    #[tokio::test]
    async fn nprobes_and_refine_overrides_apply_on_a_real_ivf_index() {
        // Build a real IVF-flat index so the overrides reach an actual
        // ANN query plan instead of the no-index brute-force fallback.
        let (dir, store) = fresh_store().await;
        let rows: Vec<ChunkRow> = (0..300)
            .map(|i| {
                let v = i as f32 / 300.0;
                row(1, i + 1, [v, 1.0 - v, 0.5, 0.25])
            })
            .collect();
        store.append(&rows).await.expect("append");
        let cfg = AnnConfig {
            kind: AnnKind::IvfFlat,
            num_partitions: 2,
            num_sub_vectors: None,
            num_bits: None,
            nprobes: 1,
            refine_factor: None,
        };
        store
            .build_ann_index(&cfg, dir.path(), fixed_ts())
            .await
            .expect("build");

        // With nprobes covering every IVF cell, the indexed search is
        // exhaustive and must agree with a brute-force scan of the
        // same query — result set and order both.
        let query = [0.0, 1.0, 0.5, 0.25];
        let indexed = store
            .search_with(
                &query,
                3,
                SearchOptions {
                    nprobes: Some(2),
                    refine_factor: Some(2),
                    bypass_index: false,
                    exclude_partitions: Vec::new(),
                },
            )
            .await
            .expect("indexed search");
        let brute = store
            .search_with(
                &query,
                3,
                SearchOptions {
                    bypass_index: true,
                    ..SearchOptions::default()
                },
            )
            .await
            .expect("brute-force search");
        let indexed_texts: Vec<&str> = indexed.iter().map(|h| h.text.as_str()).collect();
        let brute_texts: Vec<&str> = brute.iter().map(|h| h.text.as_str()).collect();
        assert_eq!(indexed_texts, brute_texts);
        assert_eq!(indexed[0].text, "chunk p1 o1", "exact match ranks first");
    }

    #[tokio::test]
    async fn a_reopened_store_sees_existing_rows() {
        let dir = tempfile::tempdir().expect("temp dir");
        {
            let store = ChunkStore::open_for_write(dir.path(), DIM)
                .await
                .expect("open");
            store
                .append(&[row(1, 1, [1.0, 0.0, 0.0, 0.0])])
                .await
                .expect("append");
        }
        // A second handle on the same directory finds the committed row.
        let reopened = ChunkStore::open_for_write(dir.path(), DIM)
            .await
            .expect("reopen");
        assert_eq!(reopened.count_rows().await.expect("count"), 1);
    }

    /// A handle held open across a write made through a different handle
    /// reads the table as it is on disk now, not as it was when the
    /// handle was opened. Both the row count and a search must stop
    /// seeing the deleted partition.
    #[tokio::test]
    async fn a_long_lived_handle_sees_a_delete_made_through_another_handle() {
        let dir = tempfile::tempdir().expect("temp dir");
        let reader = ChunkStore::open_for_write(dir.path(), DIM)
            .await
            .expect("open reader");
        reader
            .append(&[
                row(1, 1, [1.0, 0.0, 0.0, 0.0]),
                row(2, 1, [0.0, 1.0, 0.0, 0.0]),
            ])
            .await
            .expect("append");
        assert_eq!(reader.count_rows().await.expect("count before"), 2);

        let writer = ChunkStore::open_for_write(dir.path(), DIM)
            .await
            .expect("open writer");
        writer
            .delete_partition(PartitionIdx::new(1))
            .await
            .expect("delete");
        drop(writer);

        assert_eq!(
            reader.count_rows().await.expect("count after"),
            1,
            "the reader still counts the deleted partition"
        );
        let hits = reader
            .search(&[1.0, 0.0, 0.0, 0.0], 10)
            .await
            .expect("search after");
        let texts: Vec<&str> = hits.iter().map(|h| h.text.as_str()).collect();
        assert_eq!(
            texts,
            vec!["chunk p2 o1"],
            "the reader still returns deleted rows"
        );
    }
}
