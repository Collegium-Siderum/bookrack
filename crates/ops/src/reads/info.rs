// SPDX-License-Identifier: Apache-2.0

//! Library-status reads.
//!
//! The on-disk facts — corpus stamps, vectors metadata, catalog counts,
//! file sizes — live in this crate, read through the read-only store
//! probes defined here. The static facts about where the
//! library is open and how it was configured ride in on
//! [`LibraryInfoContext`], which the caller fills from its
//! [`bookrack_config::Config`].

use std::path::Path;

use bookrack_catalog::{Catalog, CatalogError};
use bookrack_config::Config;
use bookrack_core::ItemKind;
use bookrack_corpus::{Corpus, CorpusError, RawCorpusStamps};
pub use bookrack_dbkit::StoreHealth;
use bookrack_embed::Embedder;
use bookrack_refs::{Refs, RefsError};
use bookrack_vectors::{AnnConfig, ChunkReader, VectorsError, VectorsMeta};

use crate::Caller;
use crate::Ops;
use crate::Result;
use crate::dto::info::{CorpusStamps, DiskUsage, LibraryInfo, PapersInfo};
use crate::reads::view::KindStores;
use crate::recorder::record_call_with_caller_async;

/// Static facts about the library being inspected. The caller fills
/// this from its [`bookrack_config::Config`] before calling
/// [`show_library_info`].
#[derive(Debug, Clone)]
pub struct LibraryInfoContext {
    /// Where the library lives on disk (rendered).
    pub data_dir: String,
    /// Registry name of the open library, when one was selected.
    pub library_name: Option<String>,
    /// Ollama HTTP endpoint the daemon will reach.
    pub ollama_url: String,
    /// Model tag the daemon is configured to embed with.
    pub embed_model_configured: String,
    /// MCP listener address the daemon advertises through the lock
    /// file and `session.info`, in `host:port` form. Empty when the
    /// daemon is running without an MCP listener (e.g. `bookrack run
    /// --no-mcp`).
    pub mcp_addr: String,
}

/// Read the one-page library status card.
///
/// Errors are swallowed for the count-class values (chunk and intake
/// counts, disk sizes) so the card stays informational on a half-built
/// library. Store-open failures are health signals, not counts: a
/// database or vector store that exists but cannot be read reports the
/// reason, flattened to its full cause chain, in the `*_error` fields
/// instead of collapsing into the same absent values a fresh library
/// shows.
pub async fn show_library_info<E: Embedder>(
    ops: &Ops<E>,
    caller: &Caller,
    ctx: LibraryInfoContext,
) -> Result<LibraryInfo> {
    record_call_with_caller_async!(ops, caller, "library.info", serde_json::Value::Null, {
        let stores = KindStoreHealth::probe(&ops.books);
        let (corpus_stamps, corpus_error) = stamps_field(stores.corpus);
        let (vectors_meta, meta_error) = meta_field(stores.vectors_meta);
        let (current_chunks, chunks_error) = read_current_chunk_count(ops.lancedb_dir()).await;
        let vectors_error = meta_error.or(chunks_error);
        let (catalog, mut catalog_error) = catalog_field(stores.catalog);
        let intake_count = catalog
            .as_ref()
            .and_then(|c| c.count_intakes(ItemKind::Book).ok());
        let ready_book_count = catalog
            .as_ref()
            .and_then(|c| c.count_book_states_by_stage("ready").ok());
        let catalog_schema_version_on_disk =
            match catalog.as_ref().map(|c| c.schema_version_on_disk()) {
                Some(Ok(version)) => version,
                Some(Err(e)) => {
                    catalog_error.get_or_insert_with(|| bookrack_core::error_chain(&e));
                    None
                }
                None => None,
            };
        let papers = read_papers_info(ops).await;
        Ok(LibraryInfo {
            data_dir: ctx.data_dir,
            library_name: ctx.library_name,
            ollama_url: ctx.ollama_url,
            embed_model_configured: ctx.embed_model_configured,
            corpus_schema_version_expected: bookrack_corpus::SCHEMA_VERSION,
            catalog_schema_version_expected: bookrack_catalog::SCHEMA_VERSION,
            catalog_schema_version_on_disk,
            catalog_error,
            corpus_stamps,
            corpus_error,
            vectors_meta,
            current_chunks,
            vectors_error,
            intake_count,
            ready_book_count,
            disk: disk_usage(ops.catalog_db(), ops.corpus_db(), ops.lancedb_dir()),
            papers,
        })
    })
}

/// Read the paper-side companion section, mirroring the book-side
/// reads above. Returns `None` when the calling `Ops` was built
/// without a papers backend; otherwise missing files are tolerated
/// and unreadable stores report through the same `*_error` fields the
/// book-side path uses.
async fn read_papers_info<E: Embedder>(ops: &Ops<E>) -> Option<PapersInfo> {
    let paths = ops.papers.as_ref()?;
    let stores = KindStoreHealth::probe(paths);
    let (corpus_stamps, corpus_error) = stamps_field(stores.corpus);
    let (vectors_meta, meta_error) = meta_field(stores.vectors_meta);
    let (current_chunks, chunks_error) = read_current_chunk_count(&paths.lancedb_dir).await;
    let vectors_error = meta_error.or(chunks_error);
    let (catalog, catalog_error) = catalog_field(stores.catalog);
    let intake_count = catalog
        .as_ref()
        .and_then(|c| c.count_intakes(ItemKind::Paper).ok());
    Some(PapersInfo {
        corpus_stamps,
        corpus_error,
        vectors_meta,
        current_chunks,
        vectors_error,
        intake_count,
        catalog_error,
        disk: disk_usage(&paths.catalog_db, &paths.corpus_db, &paths.lancedb_dir),
    })
}

/// The status card's stamps and the reason they could not be read. An
/// absent corpus carries no stamps and no reason.
fn stamps_field(health: StoreHealth<Corpus, CorpusError>) -> (CorpusStamps, Option<String>) {
    match health {
        StoreHealth::Absent => (CorpusStamps::default(), None),
        StoreHealth::Healthy(corpus) => (corpus.read_raw_stamps().into(), None),
        StoreHealth::Unreadable(e) => (
            CorpusStamps::default(),
            Some(bookrack_core::error_chain(&e)),
        ),
    }
}

/// The status card's vector metadata and the reason it could not be
/// read. `MetaIo` and `MetaParse` are wrapper variants whose Display
/// names the sidecar alone; the IO or serde reason is the source.
fn meta_field(
    health: StoreHealth<Option<VectorsMeta>, VectorsError>,
) -> (Option<VectorsMeta>, Option<String>) {
    match health {
        StoreHealth::Absent => (None, None),
        StoreHealth::Healthy(meta) => (meta, None),
        StoreHealth::Unreadable(e) => (None, Some(bookrack_core::error_chain(&e))),
    }
}

/// The status card's catalog and the reason it could not be opened. A
/// missing catalog is a fresh root, not an error.
fn catalog_field(health: StoreHealth<Catalog, CatalogError>) -> (Option<Catalog>, Option<String>) {
    match health {
        StoreHealth::Absent => (None, None),
        StoreHealth::Healthy(catalog) => (Some(catalog), None),
        StoreHealth::Unreadable(e) => (None, Some(bookrack_core::error_chain(&e))),
    }
}

/// Probe a catalog through its read-only door.
pub fn probe_catalog(catalog_db: &Path) -> StoreHealth<Catalog, CatalogError> {
    StoreHealth::probe(catalog_db, Catalog::open_read_only)
}

/// Probe a corpus through its read-only door.
pub fn probe_corpus(corpus_db: &Path) -> StoreHealth<Corpus, CorpusError> {
    StoreHealth::probe(corpus_db, Corpus::open_read_only)
}

/// Probe a corpus through its read-only door and read the stamps it
/// records.
pub fn probe_corpus_stamps(corpus_db: &Path) -> StoreHealth<RawCorpusStamps, CorpusError> {
    probe_corpus(corpus_db).map(|corpus| corpus.read_raw_stamps())
}

/// Probe a vector store's metadata sidecar: absent when the vector
/// directory is, healthy with `None` when the directory holds no
/// sidecar, as a fresh or legacy store does. Opening LanceDB itself is
/// neither cheap nor synchronous; the sidecar is what carries the
/// build's ANN configuration and what a reader parses.
pub fn probe_vectors_meta(lancedb_dir: &Path) -> StoreHealth<Option<VectorsMeta>, VectorsError> {
    StoreHealth::probe(lancedb_dir, bookrack_vectors::meta::load)
}

/// Probe `reference.db` through its read-only door, which checks the
/// schema version in both directions.
pub fn probe_reference(reference_db: &Path) -> StoreHealth<(), RefsError> {
    StoreHealth::probe(reference_db, |path| Refs::open_read_only(path).map(drop))
}

/// The three stores of one kind, each probed through its read-only
/// door.
pub struct KindStoreHealth {
    /// The catalog.
    pub catalog: StoreHealth<Catalog, CatalogError>,
    /// The corpus.
    pub corpus: StoreHealth<Corpus, CorpusError>,
    /// The vector store's metadata sidecar; see [`probe_vectors_meta`].
    pub vectors_meta: StoreHealth<Option<VectorsMeta>, VectorsError>,
}

impl KindStoreHealth {
    /// Probe the catalog, corpus, and vector sidecar at `stores`.
    pub fn probe(stores: &KindStores) -> Self {
        Self {
            catalog: probe_catalog(&stores.catalog_db),
            corpus: probe_corpus(&stores.corpus_db),
            vectors_meta: probe_vectors_meta(&stores.lancedb_dir),
        }
    }
}

/// Every store under a data root, each probed through its read-only
/// door.
pub struct LibraryStoreHealth {
    /// The book stores.
    pub books: KindStoreHealth,
    /// The paper stores.
    pub papers: KindStoreHealth,
    /// `reference.db`.
    pub reference: StoreHealth<(), RefsError>,
}

/// Probe every store under `cfg`'s data root.
///
/// Every door is a read-only connection or a sidecar read: no write
/// lock is taken, no migration is applied, and nothing is created, so
/// a probe is safe beside a running daemon. What it buys is the schema
/// verification each door performs on the way in: a store written by
/// a newer binary, or corrupted, is reported here rather than at the
/// next command that needs it.
pub fn probe_library_stores(cfg: &Config) -> LibraryStoreHealth {
    let [books, papers] = [ItemKind::Book, ItemKind::Paper].map(|kind| {
        KindStoreHealth::probe(
            &KindStores::from_config(cfg, kind).expect("books and papers have stores of their own"),
        )
    });
    LibraryStoreHealth {
        books,
        papers,
        reference: probe_reference(&cfg.reference_db()),
    }
}

/// What one side of a data root holds about the vectors it serves.
#[derive(Debug, Clone, Default)]
pub struct StoreFacts {
    /// The stamps the side's corpus records; every field `None` when
    /// it has no corpus.
    pub stamps: CorpusStamps,
    /// Whether the side's vector store holds at least one chunk. An
    /// empty store's stamps describe no vectors.
    pub has_vectors: bool,
    /// The ANN configuration the side's `vectors_meta.json` persists,
    /// when it persists one.
    pub ann: Option<AnnConfig>,
}

/// What a data root's stores say about the library they hold: each
/// side's vectors, and when the first intake was registered.
#[derive(Debug, Clone, Default)]
pub struct RootFacts {
    /// The book side.
    pub books: StoreFacts,
    /// The paper side.
    pub papers: StoreFacts,
    /// The registration time of the earliest intake on either side, as
    /// the catalog records it.
    pub first_intake_at: Option<String>,
}

/// Read the [`RootFacts`] of the stores under `cfg`'s data root, every
/// store opened read-only. A store that is absent contributes nothing;
/// one that is present and cannot be read is an error, so a caller
/// never mistakes an unreadable store for an empty one.
pub async fn read_root_facts(cfg: &Config) -> Result<RootFacts> {
    let books = read_store_facts(&cfg.corpus_db(), &cfg.lancedb_dir()).await?;
    let papers = read_store_facts(&cfg.papers_corpus_db(), &cfg.papers_lancedb_dir()).await?;
    let mut first_intake_at: Option<String> = None;
    for catalog_db in [cfg.catalog_db(), cfg.papers_catalog_db()] {
        let catalog = match probe_catalog(&catalog_db) {
            StoreHealth::Absent => continue,
            StoreHealth::Healthy(catalog) => catalog,
            StoreHealth::Unreadable(e) => return Err(e.into()),
        };
        let first = catalog
            .intakes_head(1)?
            .pop()
            .map(|intake| intake.intake_at);
        first_intake_at = match (first_intake_at, first) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
    }
    Ok(RootFacts {
        books,
        papers,
        first_intake_at,
    })
}

async fn read_store_facts(corpus_db: &Path, lancedb_dir: &Path) -> Result<StoreFacts> {
    let stamps = match probe_corpus_stamps(corpus_db) {
        StoreHealth::Absent => CorpusStamps::default(),
        StoreHealth::Healthy(stamps) => stamps.into(),
        StoreHealth::Unreadable(e) => return Err(e.into()),
    };
    let has_vectors = match ChunkReader::open(lancedb_dir).await? {
        Some(store) => store.count_rows().await? > 0,
        None => false,
    };
    let ann = match probe_vectors_meta(lancedb_dir) {
        StoreHealth::Absent | StoreHealth::Healthy(None) => None,
        StoreHealth::Healthy(Some(meta)) => Some(AnnConfig::from_meta(&meta)?),
        StoreHealth::Unreadable(e) => return Err(e.into()),
    };
    Ok(StoreFacts {
        stamps,
        has_vectors,
        ann,
    })
}

/// Live chunk count plus the reason it could not be read. A missing
/// store is `(None, None)`; a store this binary cannot read — e.g. a
/// reader-version refusal — is `(None, Some(reason))` rather than
/// posing as missing. A count failure on an open store stays
/// best-effort.
pub async fn read_current_chunk_count(lancedb_dir: &Path) -> (Option<usize>, Option<String>) {
    match ChunkReader::open(lancedb_dir).await {
        Ok(Some(store)) => (store.count_rows().await.ok(), None),
        Ok(None) => (None, None),
        Err(e) => (None, Some(bookrack_core::error_chain(&e))),
    }
}

fn disk_usage(catalog_db: &Path, corpus_db: &Path, lancedb_dir: &Path) -> DiskUsage {
    DiskUsage {
        catalog_db: file_size(catalog_db),
        corpus_db: file_size(corpus_db),
        lancedb_dir: dir_size(lancedb_dir),
    }
}

fn file_size(path: &Path) -> Option<u64> {
    std::fs::metadata(path).ok().map(|m| m.len())
}

fn dir_size(path: &Path) -> Option<u64> {
    // Top-level absence «no lancedb yet» surfaces as `None` so the
    // caller's DTO treats it as "unknown / not present" rather than
    // reporting a misleading 0. Once the root is open, each
    // unreadable subdirectory or vanished entry is best-effort: skip
    // it and keep accumulating, so a single permission-denied
    // subtree does not collapse the whole library size to `None`.
    let root = std::fs::read_dir(path).ok()?;
    let mut total: u64 = 0;
    let mut stack: Vec<std::path::PathBuf> = Vec::new();
    accumulate(root, &mut total, &mut stack);
    while let Some(p) = stack.pop() {
        if let Ok(read_dir) = std::fs::read_dir(&p) {
            accumulate(read_dir, &mut total, &mut stack);
        }
    }
    Some(total)
}

fn accumulate(read_dir: std::fs::ReadDir, total: &mut u64, stack: &mut Vec<std::path::PathBuf>) {
    for entry in read_dir.flatten() {
        if let Ok(meta) = entry.metadata() {
            if meta.is_dir() {
                stack.push(entry.path());
            } else if meta.is_file() {
                *total = total.saturating_add(meta.len());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The state a probe found, by name, so a failure message says
    /// which state came back instead of printing a store handle.
    fn state<T, E>(health: &StoreHealth<T, E>) -> &'static str {
        match health {
            StoreHealth::Absent => "absent",
            StoreHealth::Healthy(_) => "healthy",
            StoreHealth::Unreadable(_) => "unreadable",
        }
    }

    fn sidecar() -> VectorsMeta {
        VectorsMeta {
            schema_version: bookrack_vectors::SCHEMA_VERSION,
            min_reader_version: None,
            kind: "ivf-flat".to_string(),
            num_partitions: 3,
            num_sub_vectors: None,
            num_bits: None,
            default_nprobes: 5,
            default_refine_factor: None,
            built_at: "2026-01-01T00:00:00Z".to_string(),
            built_at_chunk_count: 11,
            churn_since_rebuild: 2,
            lance_index_name: bookrack_vectors::DEFAULT_INDEX_NAME.to_string(),
        }
    }

    /// Lay out every store of one kind so that it opens.
    fn seed_healthy(stores: &KindStores) {
        drop(Catalog::open_for_write_unbacked(&stores.catalog_db).expect("create catalog"));
        drop(Corpus::open_for_write(&stores.corpus_db).expect("create corpus"));
        std::fs::create_dir_all(&stores.lancedb_dir).expect("create vector dir");
        bookrack_vectors::meta::store(&stores.lancedb_dir, &sidecar()).expect("write sidecar");
    }

    /// Put bytes that are no store at every store path of one kind.
    fn seed_unreadable(stores: &KindStores) {
        std::fs::write(&stores.catalog_db, b"not a database").expect("catalog garbage");
        std::fs::write(&stores.corpus_db, b"not a database").expect("corpus garbage");
        std::fs::create_dir_all(&stores.lancedb_dir).expect("create vector dir");
        std::fs::write(
            stores.lancedb_dir.join(bookrack_vectors::META_FILENAME),
            b"not json",
        )
        .expect("sidecar garbage");
    }

    fn kind_states(health: &KindStoreHealth) -> [&'static str; 3] {
        [
            state(&health.catalog),
            state(&health.corpus),
            state(&health.vectors_meta),
        ]
    }

    #[test]
    fn probe_library_stores_separates_absent_healthy_and_unreadable_across_both_kinds() {
        let empty = tempfile::tempdir().expect("tempdir");
        let probed = probe_library_stores(&Config::new(empty.path().to_path_buf()));
        assert_eq!(kind_states(&probed.books), ["absent"; 3]);
        assert_eq!(kind_states(&probed.papers), ["absent"; 3]);
        assert_eq!(state(&probed.reference), "absent");
        assert!(
            std::fs::read_dir(empty.path())
                .expect("read root")
                .next()
                .is_none(),
            "probing an empty root created something in it"
        );

        // One kind healthy and the other unreadable, then the other way
        // round, so a probe reading the wrong kind's paths shows. The
        // reference store takes the unreadable state in the first round
        // and the healthy one in the second.
        for (healthy, unreadable) in [
            (ItemKind::Book, ItemKind::Paper),
            (ItemKind::Paper, ItemKind::Book),
        ] {
            let dir = tempfile::tempdir().expect("tempdir");
            let cfg = Config::new(dir.path().to_path_buf());
            let stores = |kind| KindStores::from_config(&cfg, kind).expect("kind has stores");
            seed_healthy(&stores(healthy));
            seed_unreadable(&stores(unreadable));
            let reference_healthy = healthy == ItemKind::Paper;
            if reference_healthy {
                drop(
                    Refs::open_for_write(&cfg.reference_db(), &cfg.backup_dir())
                        .expect("create reference store"),
                );
            } else {
                std::fs::write(cfg.reference_db(), b"not a database").expect("reference garbage");
            }

            let probed = probe_library_stores(&cfg);
            let (good, bad) = match healthy {
                ItemKind::Book => (&probed.books, &probed.papers),
                _ => (&probed.papers, &probed.books),
            };
            assert_eq!(kind_states(good), ["healthy"; 3], "{healthy:?} stores");
            assert_eq!(kind_states(bad), ["unreadable"; 3], "{unreadable:?} stores");
            assert!(
                matches!(&good.corpus, StoreHealth::Healthy(corpus)
                    if corpus.read_raw_stamps().schema_version
                        == Some(bookrack_corpus::SCHEMA_VERSION.to_string())),
                "the corpus probe did not open the store it was pointed at"
            );
            assert!(
                matches!(&good.vectors_meta, StoreHealth::Healthy(Some(meta)) if *meta == sidecar()),
                "the sidecar probe did not read the sidecar it was pointed at"
            );
            assert_eq!(
                state(&probed.reference),
                if reference_healthy {
                    "healthy"
                } else {
                    "unreadable"
                }
            );
        }
    }

    #[test]
    fn a_vector_directory_without_a_sidecar_is_healthy_with_no_metadata() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert!(
            matches!(probe_vectors_meta(dir.path()), StoreHealth::Healthy(None)),
            "a directory holding no sidecar read as absent or unreadable"
        );
    }

    #[test]
    fn dir_size_returns_none_when_root_is_absent() {
        let dir = tempfile::tempdir().expect("tempdir");
        let missing = dir.path().join("never-existed");
        assert_eq!(dir_size(&missing), None);
    }

    #[test]
    fn dir_size_sums_files_across_subdirectories() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("a"), b"123").expect("a");
        let sub = dir.path().join("sub");
        std::fs::create_dir_all(&sub).expect("sub");
        std::fs::write(sub.join("b"), b"45").expect("b");
        assert_eq!(dir_size(dir.path()), Some(5));
    }

    #[cfg(unix)]
    #[test]
    fn dir_size_skips_unreadable_subdirectory_and_returns_partial_sum() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("visible"), b"1234").expect("visible");
        let locked = dir.path().join("locked");
        std::fs::create_dir_all(&locked).expect("locked");
        std::fs::write(locked.join("hidden"), b"would be 9 bytes").expect("hidden");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000))
            .expect("chmod 000");
        // Root is readable; the locked subdir's entries cannot be
        // scanned. The partial sum must still come back instead of
        // collapsing to None.
        let result = dir_size(dir.path());
        // Restore permissions so the tempdir cleanup can run.
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755))
            .expect("chmod 755");
        assert_eq!(result, Some(4));
    }
}
