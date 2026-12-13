// SPDX-License-Identifier: Apache-2.0

//! Item removal: drop one book or one paper from every store of its
//! kind.
//!
//! Resolves the target intake by id or by sha, fans out a partition
//! delete to the vector store and the corpus, drops the per-item rows
//! from the cascaded catalog tables, removes the opaque-store envelope
//! file — and, for a paper, the archived source PDF beside it — and last
//! deletes the `intake` row itself. Keeping the `intake` row until every
//! other step has succeeded makes a mid-run failure resumable by feeding
//! the same `intake_id` to a second call.
//!
//! The catalog cascade is schema-identical for both kinds, so
//! [`Catalog::count_book_derived`] and [`Catalog::delete_book_derived`]
//! serve either kind's catalog. `metadata_audit` and the pipeline audit
//! rows are preserved by design: both tables are denormalized to outlive
//! their item.
//!
//! The vector-store delete leaves tombstones in LanceDB. Compaction is
//! left to the `optimize` path that the ingest and reembed flows run on
//! their next pass — removal does not run it inline.
//!
//! [`plan_remove`] computes the dry-run plan and
//! [`execute_remove_from_plan`] runs the destructive step against the
//! pinned intake id. Strict: the intake must still resolve when the
//! execute leg runs, else the call aborts without writing. What differs
//! between the kinds — the wording, the fingerprint's domain, the
//! source PDF a paper archives — is a table keyed by [`ItemKind`].

use std::path::Path;

use bookrack_catalog::{Catalog, Intake};
use bookrack_config::Config;
use bookrack_core::{ItemKind, NodeId, PartitionIdx};
use bookrack_corpus::Corpus;
use bookrack_vectors::{ChunkReader, ChunkStore};
use eyre::{Context, Result};
use sha2::{Digest, Sha256};

use crate::input_error::CmdInputError;
use crate::pipeline::no_corpus;
use crate::reads::view::KindStores;

pub use bookrack_catalog::ItemRemovalCounts;

/// Which intake a remove plan targets: by id, or by the sha of its
/// source file when the id is absent.
#[derive(Debug, Clone, Default)]
pub struct RemoveTarget {
    /// The intake id. `None` means the caller named the sha.
    pub intake_id: Option<i64>,
    /// The whole-file sha256 of the intake's source.
    pub sha: Option<String>,
}

/// Plan a removal of one of `kind`'s intakes without writing: resolve
/// the intake, count everything the execute step would delete, and
/// report whether the envelope file — and a paper's source PDF — is on
/// disk. Consumed by the control-plane handler's dry-run leg.
///
/// Every store is opened read-only, so the plan neither creates a
/// database nor migrates one nor materializes the lancedb layout. A
/// missing catalog is an error — there is no intake to resolve; a
/// missing corpus or vector store is reported as empty.
pub async fn plan_remove(
    cfg: &Config,
    kind: ItemKind,
    target: &RemoveTarget,
) -> Result<RemovePlan> {
    let (side, stores) = side_of(cfg, kind)?;
    if target.intake_id.is_none() && target.sha.is_none() {
        eyre::bail!("pass an intake id (positional) or --sha <hex>");
    }
    // Only the absent file is caller input: a library nobody has put an
    // item of this kind into has no intake to name. Every other way the
    // open can fail is a fault and keeps its own reporting.
    if !stores.catalog_db.exists() {
        return Err(CmdInputError::NotIngested {
            what: side.catalog,
            hint: side.first,
        }
        .into());
    }
    let catalog = Catalog::open_read_only(&stores.catalog_db).context(side.open_catalog)?;
    let intake = resolve_intake(&catalog, kind, target)?;
    derive_remove_plan(kind, side, &stores, &catalog, intake).await
}

/// Drift-check selector for [`execute_remove_from_plan`].
pub enum ExpectedFingerprint<'a> {
    /// In-process callers «plan → execute in the same call frame»
    /// have no drift window and skip the check.
    None,
    /// Two-step control-plane callers: the dry-run leg pins the
    /// plan's fingerprint and the execute leg verifies the current
    /// state still hashes to the same value before any deletion.
    Required(&'a str),
}

/// Execute the removal of one of `kind`'s intakes, pinned by an earlier
/// [`plan_remove`] call. Strict: the intake must still resolve in the
/// catalog (even with the cascade rows already cleaned, e.g. a resumed
/// removal), else the call aborts without writing.
///
/// When `expected_fingerprint` is [`ExpectedFingerprint::Required`],
/// the plan body is re-derived against current state and its
/// fingerprint must match before any deletion runs; this is the drift
/// guard for the two-RPC control-plane path.
pub async fn execute_remove_from_plan(
    cfg: &Config,
    kind: ItemKind,
    intake_id: i64,
    expected_fingerprint: ExpectedFingerprint<'_>,
) -> Result<RemoveOutcome> {
    let (side, stores) = side_of(cfg, kind)?;
    let mut catalog = Catalog::open_for_write(&stores.catalog_db, &cfg.backup_dir())
        .context(side.open_catalog)?;
    let intake = catalog
        .intake_by_id(intake_id)
        .context("look up intake")?
        .ok_or_else(|| CmdInputError::TargetDrifted {
            intake_id,
            kind,
            detail: side.gone.to_string(),
        })?;

    if let ExpectedFingerprint::Required(expected) = expected_fingerprint {
        let current = derive_remove_plan(kind, side, &stores, &catalog, intake.clone()).await?;
        let actual = current.fingerprint();
        if actual != expected {
            return Err(CmdInputError::TargetDrifted {
                intake_id,
                kind,
                detail: format!(
                    "The dry-run pinned fingerprint {expected}; the target now hashes to {actual}."
                ),
            }
            .into());
        }
    }

    let partition = PartitionIdx::new(intake_id);
    let root_id: i64 = partition.root().get();
    let envelope_path = intake.stored_path.clone();
    let source_pdf_path = intake.source_pdf_path.clone();

    // Order:
    //   1. catalog derived rows (transactional)
    //   2. corpus partition drop (idempotent)
    //   3. vectors partition delete (tombstones; compaction deferred)
    //   4. envelope file
    //   5. a paper's source PDF
    //   6. intake row (the resume anchor — last)
    let deleted = catalog
        .delete_book_derived(intake_id, root_id)
        .context("delete cascaded catalog rows")?;

    // A store this intake never reached is left absent: each one is
    // probed through a door that creates nothing, and the write door
    // is taken only when there is something to delete from.
    if Corpus::open(&stores.corpus_db)
        .context(side.open_corpus)?
        .is_some()
    {
        let mut corpus = Corpus::open_for_write(&stores.corpus_db).context(side.open_corpus)?;
        corpus
            .drop_partition(partition)
            .context("drop corpus partition")?;
    }

    if let Some(dim) = corpus_vector_dim(side, &stores.corpus_db)?
        && ChunkReader::open(&stores.lancedb_dir)
            .await
            .context(side.open_vectors)?
            .is_some()
    {
        let store = ChunkStore::open_for_write(&stores.lancedb_dir, dim)
            .await
            .context(side.open_vectors)?;
        store
            .delete_partition(partition)
            .await
            .context("delete vector partition")?;
    }

    if let Some(path) = envelope_path.as_deref() {
        let p = Path::new(path);
        if p.exists() {
            std::fs::remove_file(p)
                .with_context(|| format!("remove envelope file {}", p.display()))?;
        }
    }

    if side.archives_source_pdf
        && let Some(path) = source_pdf_path.as_deref()
    {
        let p = Path::new(path);
        if p.exists() {
            std::fs::remove_file(p)
                .with_context(|| format!("remove source PDF {}", p.display()))?;
        }
    }

    let existed = catalog
        .delete_intake(intake_id)
        .context("delete intake row")?;

    Ok(RemoveOutcome {
        intake_id,
        source_sha256: intake.source_sha256,
        catalog_deleted: deleted,
        intake_row_existed: existed,
    })
}

/// What the execute step would delete: returned by [`plan_remove`]
/// and consumed by the control-plane dry-run leg.
#[derive(Debug, Clone)]
pub struct RemovePlan {
    /// The kind the intake belongs to.
    pub kind: ItemKind,
    pub intake: Intake,
    pub counts: ItemRemovalCounts,
    pub vector_rows: Option<usize>,
    pub corpus_nodes: u64,
    pub envelope_path: Option<String>,
    pub envelope_exists: bool,
    /// The source PDF a paper archives beside its envelope. `None` for
    /// a book: its removal leaves every source file alone.
    pub source_pdf: Option<SourcePdf>,
}

/// A paper's archived source PDF, as the plan found it.
#[derive(Debug, Clone)]
pub struct SourcePdf {
    /// The path the intake records, if any.
    pub path: Option<String>,
    /// Whether a file is on disk at that path.
    pub exists: bool,
}

impl RemovePlan {
    /// Stable hex SHA-256 over the fields the operator confirmed in
    /// the dry-run output, under a domain that differs by kind. The
    /// two-step control-plane path stores this with the registered plan
    /// and the execute leg recomputes it against current state; a
    /// mismatch means the catalog, corpus, vector store, envelope file,
    /// or a paper's source PDF drifted between the two RPCs and the
    /// call must abort instead of deleting under an unconfirmed target.
    pub fn fingerprint(&self) -> String {
        let mut h = Sha256::new();
        h.update(match self.kind {
            ItemKind::Paper => &b"papers.remove\x00"[..],
            _ => &b"remove\x00"[..],
        });
        h.update(self.intake.intake_id.to_be_bytes());
        h.update(b"\x00");
        h.update(self.intake.source_sha256.as_bytes());
        h.update(b"\x00");
        h.update(self.intake.status.as_str().as_bytes());
        h.update(b"\x00");
        h.update(self.corpus_nodes.to_be_bytes());
        h.update(b"\x00");
        match self.vector_rows {
            Some(n) => {
                h.update(b"S");
                h.update((n as u64).to_be_bytes());
            }
            None => h.update(b"N"),
        }
        h.update(b"\x00");
        h.update(self.envelope_path.as_deref().unwrap_or("").as_bytes());
        h.update(b"\x00");
        h.update([u8::from(self.envelope_exists)]);
        h.update(b"\x00");
        if let Some(pdf) = &self.source_pdf {
            h.update(pdf.path.as_deref().unwrap_or("").as_bytes());
            h.update(b"\x00");
            h.update([u8::from(pdf.exists)]);
            h.update(b"\x00");
        }
        for v in [
            self.counts.book_state,
            self.counts.node_publication_attrs,
            self.counts.node_overrides,
            self.counts.node_contributors,
            self.counts.node_categories,
            self.counts.node_reviews,
            self.counts.node_role_takeovers,
            self.counts.node_paper_audit,
            self.counts.toc_edits,
        ] {
            h.update(v.to_be_bytes());
        }
        format!("{:x}", h.finalize())
    }
}

/// Aggregate outcome of [`execute_remove_from_plan`]: what actually
/// got deleted.
#[derive(Debug, Clone, Default)]
pub struct RemoveOutcome {
    pub intake_id: i64,
    pub source_sha256: String,
    pub catalog_deleted: ItemRemovalCounts,
    /// `true` if the `intake` row was deleted by this call;
    /// `false` if a prior partial removal had already cleaned it.
    pub intake_row_existed: bool,
}

/// What one kind's removal says and does its own way.
struct Side {
    /// The catalog a plan names when the kind's catalog is not on disk.
    catalog: &'static str,
    /// What produces that catalog.
    first: &'static str,
    /// The context of a failure to open the catalog.
    open_catalog: &'static str,
    /// The context of a failure to open the corpus.
    open_corpus: &'static str,
    /// The context of a failure to open the vector store.
    open_vectors: &'static str,
    /// The drift detail when the pinned intake is gone.
    gone: &'static str,
    /// Whether the kind archives its source PDF beside the envelope.
    archives_source_pdf: bool,
}

const BOOK: Side = Side {
    catalog: "catalog",
    first: "Ingest a book into this library first.",
    open_catalog: "open catalog",
    open_corpus: "open corpus",
    open_vectors: "open vector store",
    gone: "The intake the plan was minted against is no longer in the catalog.",
    archives_source_pdf: false,
};

const PAPER: Side = Side {
    catalog: "papers catalog",
    first: "Glean a paper into this library first.",
    open_catalog: "open papers catalog",
    open_corpus: "open papers corpus",
    open_vectors: "open papers vector store",
    gone: "The paper intake the plan was minted against is no longer in the catalog.",
    archives_source_pdf: true,
};

/// `kind`'s side of the table and the stores `cfg`'s data root holds
/// for it.
fn side_of(cfg: &Config, kind: ItemKind) -> Result<(&'static Side, KindStores)> {
    let side = match kind {
        ItemKind::Book => &BOOK,
        ItemKind::Paper => &PAPER,
        ItemKind::Reference => return Err(no_corpus()),
    };
    let stores = KindStores::from_config(cfg, kind).ok_or_else(no_corpus)?;
    Ok((side, stores))
}

/// Compute the plan body for an already-resolved intake against the
/// caller's catalog handle. Both legs pass a handle they already hold,
/// so deriving a plan never opens the catalog a second time — which is
/// what lets the execute leg re-derive the plan for its drift check
/// without churning a second backup file per RPC.
async fn derive_remove_plan(
    kind: ItemKind,
    side: &Side,
    stores: &KindStores,
    catalog: &Catalog,
    intake: Intake,
) -> Result<RemovePlan> {
    let intake_id = intake.intake_id;
    let partition = PartitionIdx::new(intake_id);
    let root_node_id: NodeId = partition.root();
    let root_id = root_node_id.get();

    let counts = catalog
        .count_book_derived(intake_id, root_id)
        .context("count catalog rows")?;

    let envelope_path = intake.stored_path.clone();
    let envelope_exists = file_exists(envelope_path.as_deref());
    let source_pdf = side.archives_source_pdf.then(|| {
        let path = intake.source_pdf_path.clone();
        let exists = file_exists(path.as_deref());
        SourcePdf { path, exists }
    });

    // The read handle takes the dimension off the table's own schema and
    // reports a store that is not on disk as absent, so the plan
    // needs neither the corpus stamp nor a creating open.
    let vector_rows = match ChunkReader::open(&stores.lancedb_dir)
        .await
        .context(side.open_vectors)?
    {
        Some(store) => count_vector_rows(&store, partition).await.ok(),
        None => None,
    };

    let corpus_nodes = read_corpus_node_count(side, &stores.corpus_db, root_node_id)?;

    Ok(RemovePlan {
        kind,
        intake,
        counts,
        vector_rows,
        corpus_nodes,
        envelope_path,
        envelope_exists,
        source_pdf,
    })
}

fn file_exists(path: Option<&str>) -> bool {
    path.map(|p| Path::new(p).exists()).unwrap_or(false)
}

fn resolve_intake(catalog: &Catalog, kind: ItemKind, target: &RemoveTarget) -> Result<Intake> {
    if let Some(id) = target.intake_id {
        catalog
            .intake_by_id(id)
            .context("look up intake")?
            .ok_or_else(|| {
                CmdInputError::UnknownIntake {
                    intake_id: id,
                    kind,
                }
                .into()
            })
    } else {
        let sha = target.sha.as_deref().expect("checked by plan_remove");
        catalog
            .intake_by_sha(kind, sha)
            .context("look up intake by sha")?
            .ok_or_else(|| {
                CmdInputError::UnknownSha {
                    sha: sha.to_string(),
                    kind,
                }
                .into()
            })
    }
}

/// Open the corpus at `path` read-only, or report it absent. An intake
/// row can exist before the corpus does, so a caller that only reads
/// treats a missing file as an empty corpus instead of creating one.
fn open_corpus_read_only(side: &Side, path: &Path) -> Result<Option<Corpus>> {
    if !path.is_file() {
        return Ok(None);
    }
    Ok(Some(
        Corpus::open_read_only(path).context(side.open_corpus)?,
    ))
}

/// Read the persisted vector dimension from the corpus. `None` means
/// the kind's stores were never embedded into — there is no vector
/// store on disk.
fn corpus_vector_dim(side: &Side, corpus_db: &Path) -> Result<Option<usize>> {
    let Some(corpus) = open_corpus_read_only(side, corpus_db)? else {
        return Ok(None);
    };
    let dim = corpus
        .meta_get(bookrack_corpus::VECTOR_DIM_KEY)
        .context("read vector_dim stamp")?;
    Ok(dim.and_then(|s| s.parse::<usize>().ok()))
}

async fn count_vector_rows(
    store: &ChunkReader,
    partition: PartitionIdx,
) -> std::result::Result<usize, bookrack_vectors::VectorsError> {
    Ok(store.scan_partition(partition).await?.len())
}

fn read_corpus_node_count(side: &Side, corpus_db: &Path, root_id: NodeId) -> Result<u64> {
    let Some(corpus) = open_corpus_read_only(side, corpus_db)? else {
        return Ok(0);
    };
    corpus
        .count_book_nodes(root_id)
        .context("count corpus nodes")
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use bookrack_catalog::NewIntake;
    use bookrack_core::{Explain, NodeType};
    use bookrack_corpus::NewNode;

    use super::*;
    use crate::error_class::classify_report;
    use crate::pipeline::test_roots::empty_root;

    const KINDS: [ItemKind; 2] = [ItemKind::Book, ItemKind::Paper];

    fn stores(cfg: &Config, kind: ItemKind) -> KindStores {
        KindStores::from_config(cfg, kind).expect("a kind with stores")
    }

    /// The file names the kind's catalog and corpus live under.
    fn db_names(kind: ItemKind) -> Vec<String> {
        match kind {
            ItemKind::Paper => vec!["papers_catalog.db".into(), "papers_corpus.db".into()],
            _ => vec!["catalog.db".into(), "corpus.db".into()],
        }
    }

    /// Seed a minimal item directly through the library APIs the
    /// production paths use: intake row, envelope file on disk, corpus
    /// partition with a root node. No embedded vectors, so the vector
    /// store is never opened.
    fn seed(cfg: &Config, kind: ItemKind, sha: &str) -> (i64, PathBuf) {
        let stores = stores(cfg, kind);
        let mut catalog = Catalog::open_for_write_unbacked(&stores.catalog_db).expect("catalog");
        let mut corpus = Corpus::open_for_write(&stores.corpus_db).expect("corpus");
        let format = match kind {
            ItemKind::Paper => "pdf",
            _ => "epub",
        };
        let intake_id = catalog
            .register_intake(kind, &NewIntake::new(sha).format(format))
            .expect("register")
            .into_intake()
            .intake_id;
        std::fs::create_dir_all(&stores.intake_dir).expect("intake dir");
        let envelope_path = stores
            .intake_dir
            .join(bookrack_extract::envelope::envelope_filename(
                kind, intake_id,
            ));
        std::fs::write(&envelope_path, b"{\"schema_version\":2}").expect("seed envelope");
        catalog
            .set_stored_path(kind, intake_id, envelope_path.to_string_lossy().as_ref())
            .expect("stored_path");
        let partition = corpus.allocate_partition(intake_id).expect("partition");
        let root_node =
            NewNode::root(partition.book_root_id, NodeType::Work).title(sha.to_string());
        corpus.insert_node(&root_node).expect("root node");
        (intake_id, envelope_path)
    }

    /// Names of the `.db` files sitting directly under `dir`, sorted.
    /// The contract the dry-run leg owes is about databases and the
    /// lancedb directory: a read-only connection to an existing WAL
    /// database still creates `-shm` / `-wal` sidecars, so a
    /// byte-identical directory is deliberately not required.
    fn database_files(dir: &Path) -> Vec<String> {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return Vec::new();
        };
        let mut names: Vec<String> = entries
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".db"))
            .collect();
        names.sort();
        names
    }

    /// Every entry directly under `dir`, sorted. Used where the
    /// contract is "this directory gains nothing", regardless of the
    /// file's extension — catalog snapshots land as `.bak`.
    fn dir_entries(dir: &Path) -> Vec<String> {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return Vec::new();
        };
        let mut names: Vec<String> = entries
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    fn user_version(path: &Path) -> i64 {
        let conn = bookrack_dbkit::open_production(path).expect("open for pragma read");
        conn.pragma_query_value(None, "user_version", |row| row.get(0))
            .expect("read user_version")
    }

    fn set_user_version(path: &Path, version: i64) {
        let conn = bookrack_dbkit::open_production(path).expect("open for pragma write");
        conn.pragma_update(None, "user_version", version)
            .expect("write user_version");
    }

    fn by_id(intake_id: i64) -> RemoveTarget {
        RemoveTarget {
            intake_id: Some(intake_id),
            sha: None,
        }
    }

    /// One `node_paper_audit` row for the item's own scope, filled with
    /// values the projection writer would produce.
    fn paper_audit_row(kind: ItemKind, intake_id: i64) -> bookrack_catalog::NewNodePaperAudit {
        use bookrack_catalog::{FLAG_COLUMNS, GRADE_COLUMNS};
        let mut grades: [String; GRADE_COLUMNS.len()] = Default::default();
        for g in grades.iter_mut() {
            *g = "medium".to_string();
        }
        bookrack_catalog::NewNodePaperAudit {
            intake_id,
            scope: kind.as_scope_str().to_string(),
            profile_name: "default".to_string(),
            verdict: "clean".to_string(),
            confidence: "medium".to_string(),
            csl_type: Some("article-journal".to_string()),
            audited_at: "2026-06-04T00:00:00Z".to_string(),
            extractor_version: "0.0.0-test".to_string(),
            grades,
            flags: [0; FLAG_COLUMNS.len()],
            pipeline_run_id: None,
            profile_fingerprint: None,
            profile_toggle_summary: None,
        }
    }

    /// Drive the plan+execute pair the control-plane handler runs,
    /// without the drift check. Mirrors what the dry-run / execute
    /// RPC sequence does end-to-end for an in-process test.
    async fn plan_and_execute(
        cfg: &Config,
        kind: ItemKind,
        target: &RemoveTarget,
    ) -> Result<RemoveOutcome> {
        let plan = plan_remove(cfg, kind, target).await?;
        execute_remove_from_plan(cfg, kind, plan.intake.intake_id, ExpectedFingerprint::None).await
    }

    #[tokio::test]
    async fn plan_reports_counts_and_writes_nothing() {
        for kind in KINDS {
            let (_tmp, cfg) = empty_root();
            let (intake_id, _) = seed(&cfg, kind, "sha-dry");

            let plan = plan_remove(&cfg, kind, &by_id(intake_id))
                .await
                .expect("plan succeeds");
            assert_eq!(plan.corpus_nodes, 1, "{kind:?}");

            let catalog = Catalog::open_read_only(&stores(&cfg, kind).catalog_db).expect("reopen");
            assert!(
                catalog.intake_by_id(intake_id).expect("lookup").is_some(),
                "{kind:?}: plan-only must not delete the intake row",
            );
            assert_eq!(
                database_files(cfg.data_dir()),
                db_names(kind),
                "{kind:?}: plan-only must not create a database the seed did not",
            );
            assert!(
                !stores(&cfg, kind).lancedb_dir.exists(),
                "{kind:?}: plan-only must not materialize the vector store",
            );
            assert!(
                dir_entries(&cfg.backup_dir()).is_empty(),
                "{kind:?}: plan-only must not write a catalog backup",
            );
        }
    }

    /// A count that reaches the dry-run output but not the fingerprint
    /// is a table the drift check cannot see between two RPCs.
    /// A plan counts the vector rows the item's partition holds, and
    /// reports an envelope, or a paper's source PDF, that is not on disk
    /// as absent.
    #[tokio::test]
    async fn a_plan_counts_the_vector_rows_and_reports_absent_files() {
        for kind in KINDS {
            let (_tmp, cfg) = empty_root();
            let (intake_id, envelope) = seed(&cfg, kind, "sha-counted");
            let stores = stores(&cfg, kind);
            let missing_pdf = stores.intake_dir.join("never-archived.pdf");
            Catalog::open_for_write_unbacked(&stores.catalog_db)
                .expect("catalog")
                .set_source_pdf_path(kind, intake_id, &missing_pdf.to_string_lossy())
                .expect("source pdf path");
            let partition = PartitionIdx::new(intake_id);
            let rows: Vec<bookrack_vectors::ChunkRow> = (1..=3)
                .map(|offset| {
                    let node = partition.node_id(offset).expect("offset in range");
                    bookrack_vectors::ChunkRow {
                        vector: vec![1.0, 0.0, 0.0, 0.0],
                        text: format!("chunk {offset}"),
                        start_node_id: node,
                        start_char_offset: 0,
                        end_node_id: node,
                        end_char_offset: 7,
                        norm_chunk_sha256: format!("sha-o{offset}"),
                    }
                })
                .collect();
            ChunkStore::open_for_write(&stores.lancedb_dir, 4)
                .await
                .expect("vector store")
                .append(&rows)
                .await
                .expect("seed rows");

            let present = plan_remove(&cfg, kind, &by_id(intake_id))
                .await
                .expect("plan");
            std::fs::remove_file(&envelope).expect("remove envelope");
            let absent = plan_remove(&cfg, kind, &by_id(intake_id))
                .await
                .expect("plan");

            assert_eq!(present.vector_rows, Some(3), "{kind:?}");
            assert!(present.envelope_exists, "{kind:?}");
            assert!(!absent.envelope_exists, "{kind:?}");
            match kind {
                ItemKind::Paper => {
                    let pdf = absent.source_pdf.as_ref().expect("a paper plans its PDF");
                    assert!(!pdf.exists, "{kind:?}: {pdf:?}");
                }
                _ => assert!(absent.source_pdf.is_none(), "{kind:?}"),
            }
        }
    }

    #[tokio::test]
    async fn the_plan_fingerprint_covers_the_paper_audit_projection() {
        for kind in KINDS {
            let (_tmp, cfg) = empty_root();
            let (intake_id, _) = seed(&cfg, kind, "sha-fingerprint");

            let before = plan_remove(&cfg, kind, &by_id(intake_id))
                .await
                .expect("plan without a projection row")
                .fingerprint();

            Catalog::open_for_write_unbacked(&stores(&cfg, kind).catalog_db)
                .expect("catalog")
                .upsert_node_paper_audit(&paper_audit_row(kind, intake_id))
                .expect("projection row");

            let after = plan_remove(&cfg, kind, &by_id(intake_id))
                .await
                .expect("plan with a projection row")
                .fingerprint();

            assert_ne!(
                before, after,
                "{kind:?}: the fingerprint did not move when the audit projection gained a row",
            );
        }
    }

    /// The fingerprint over a fixed plan, frozen: the values the
    /// per-kind implementations produced before they were merged, so
    /// the merged one hashes each kind's plan under its own domain and
    /// folds a paper's source PDF in where it always did.
    #[test]
    fn the_fingerprint_of_a_fixed_plan_is_pinned_for_both_kinds() {
        let counts = ItemRemovalCounts {
            book_state: 1,
            node_publication_attrs: 2,
            node_overrides: 3,
            node_contributors: 4,
            node_categories: 5,
            node_reviews: 6,
            node_role_takeovers: 7,
            node_paper_audit: 8,
            toc_edits: 9,
        };
        let plan = |kind: ItemKind, vector_rows: Option<usize>, exists: bool| {
            let mut catalog = Catalog::open_in_memory().expect("catalog");
            let intake = catalog
                .register_intake(kind, &NewIntake::new("sha-golden").format("pdf"))
                .expect("register")
                .into_intake();
            let (envelope, source_pdf) = match kind {
                ItemKind::Paper => (
                    "/stores/paper-1.json",
                    Some(SourcePdf {
                        path: Some("/stores/paper-1.pdf".to_string()),
                        exists,
                    }),
                ),
                _ => ("/stores/book-1.json", None),
            };
            RemovePlan {
                kind,
                intake,
                counts: counts.clone(),
                vector_rows,
                corpus_nodes: 7,
                envelope_path: Some(envelope.to_string()),
                envelope_exists: exists,
                source_pdf,
            }
        };
        assert_eq!(
            plan(ItemKind::Book, Some(3), true).fingerprint(),
            "a6965c4e9b7220111a321ee8c899249e083d1242de24113ae9e0bf5bef5ed319"
        );
        assert_eq!(
            plan(ItemKind::Book, None, false).fingerprint(),
            "eb1fe5c4b7d87f366234431cea9c51b7051e3d1b75aac45f42ac7d2e3df39013"
        );
        assert_eq!(
            plan(ItemKind::Paper, Some(3), true).fingerprint(),
            "da194b0028f64b17bbd980a3cf0308f16ad6af7626929384698b4fa3a3a07a0f"
        );
        assert_eq!(
            plan(ItemKind::Paper, None, false).fingerprint(),
            "e2786809712d096fc4f855f97a51274c2dde7bba23b4e98e056cc883326103b8"
        );
    }

    #[tokio::test]
    async fn plan_on_an_empty_data_root_creates_no_database() {
        for kind in KINDS {
            let (tmp, cfg) = empty_root();

            let _err = plan_remove(&cfg, kind, &by_id(1))
                .await
                .expect_err("a data root with no catalog cannot resolve an intake");

            assert!(
                database_files(tmp.path()).is_empty(),
                "{kind:?}: plan-only against an empty data root created {:?}",
                database_files(tmp.path()),
            );
        }
    }

    #[tokio::test]
    async fn plan_does_not_materialize_the_vector_store() {
        for kind in KINDS {
            let (_tmp, cfg) = empty_root();
            let (intake_id, _) = seed(&cfg, kind, "sha-no-lance");
            // A library that has been embedded once carries the stamp,
            // even after its lancedb directory is deleted.
            Corpus::open_for_write(&stores(&cfg, kind).corpus_db)
                .expect("corpus")
                .meta_set(bookrack_corpus::VECTOR_DIM_KEY, "8")
                .expect("stamp vector_dim");
            assert!(!stores(&cfg, kind).lancedb_dir.exists());

            let plan = plan_remove(&cfg, kind, &by_id(intake_id))
                .await
                .expect("plan succeeds without a vector store");

            assert!(
                !stores(&cfg, kind).lancedb_dir.exists(),
                "{kind:?}: plan-only must not materialize the lancedb layout",
            );
            assert_eq!(
                plan.vector_rows, None,
                "{kind:?}: a plan that found no vector store must report no row count",
            );
        }
    }

    #[tokio::test]
    async fn plan_neither_migrates_nor_backs_up_the_catalog() {
        for kind in KINDS {
            let (_tmp, cfg) = empty_root();
            let (intake_id, _) = seed(&cfg, kind, "sha-stale");
            let catalog_db = stores(&cfg, kind).catalog_db;
            // Present the catalog as one revision behind: a write door would
            // back it up and migrate it, the read door refuses it as it is.
            let stale = user_version(&catalog_db) - 1;
            set_user_version(&catalog_db, stale);

            let planned = plan_remove(&cfg, kind, &by_id(intake_id)).await;

            assert!(
                dir_entries(&cfg.backup_dir()).is_empty(),
                "{kind:?}: plan-only wrote a catalog backup: {:?}",
                dir_entries(&cfg.backup_dir()),
            );
            assert_eq!(
                user_version(&catalog_db),
                stale,
                "{kind:?}: plan-only migrated the catalog",
            );
            let err = planned.expect_err("a catalog behind this build must not be planned against");
            assert!(
                err.chain().any(|cause| matches!(
                    cause.downcast_ref::<bookrack_catalog::CatalogError>(),
                    Some(bookrack_catalog::CatalogError::SchemaTooOld { .. })
                )),
                "{kind:?}: {err:?}",
            );
        }
    }

    #[tokio::test]
    async fn plan_of_a_current_catalog_takes_no_backup() {
        for kind in KINDS {
            let (_tmp, cfg) = empty_root();
            let (intake_id, _) = seed(&cfg, kind, "sha-stale");
            let catalog_db = stores(&cfg, kind).catalog_db;
            let current = user_version(&catalog_db);

            let planned = plan_remove(&cfg, kind, &by_id(intake_id)).await;

            assert!(
                dir_entries(&cfg.backup_dir()).is_empty(),
                "{kind:?}: plan-only wrote a catalog backup: {:?}",
                dir_entries(&cfg.backup_dir()),
            );
            assert_eq!(
                user_version(&catalog_db),
                current,
                "{kind:?}: plan-only migrated the catalog",
            );
            assert!(
                planned.is_ok(),
                "{kind:?}: a current catalog must plan: {:?}",
                planned.err(),
            );
        }
    }

    #[tokio::test]
    async fn remove_clears_intake_corpus_and_envelope() {
        for kind in KINDS {
            let (_tmp, cfg) = empty_root();
            let (intake_id, envelope_path) = seed(&cfg, kind, "sha-rm");
            assert!(envelope_path.exists());

            plan_and_execute(&cfg, kind, &by_id(intake_id))
                .await
                .expect("remove succeeds");

            // Intake row gone.
            let catalog =
                Catalog::open_read_only(&stores(&cfg, kind).catalog_db).expect("reopen catalog");
            assert!(
                catalog.intake_by_id(intake_id).expect("lookup").is_none(),
                "{kind:?}"
            );
            // Corpus partition gone.
            let corpus =
                Corpus::open_for_write(&stores(&cfg, kind).corpus_db).expect("reopen corpus");
            assert!(
                corpus
                    .partition_for_intake(intake_id)
                    .expect("lookup")
                    .is_none(),
                "{kind:?}"
            );
            // Envelope file gone.
            assert!(!envelope_path.exists(), "{kind:?}");
        }
    }

    /// A paper's removal deletes the source PDF it archived beside its
    /// envelope; a book's leaves a file its intake points at, which it
    /// never archived.
    #[tokio::test]
    async fn only_a_paper_removal_deletes_the_source_pdf_its_intake_names() {
        for (kind, deleted) in [(ItemKind::Book, false), (ItemKind::Paper, true)] {
            let (_tmp, cfg) = empty_root();
            let (intake_id, _) = seed(&cfg, kind, "sha-pdf");
            let pdf = stores(&cfg, kind).intake_dir.join("source-1.pdf");
            std::fs::write(&pdf, b"%PDF-1.7").expect("seed pdf");
            Catalog::open_for_write_unbacked(&stores(&cfg, kind).catalog_db)
                .expect("catalog")
                .set_source_pdf_path(kind, intake_id, pdf.to_string_lossy().as_ref())
                .expect("source pdf path");

            let plan = plan_remove(&cfg, kind, &by_id(intake_id))
                .await
                .expect("plan");
            assert_eq!(
                plan.source_pdf
                    .as_ref()
                    .map(|p| (p.path.is_some(), p.exists)),
                deleted.then_some((true, true)),
                "{kind:?}: {plan:?}"
            );
            execute_remove_from_plan(&cfg, kind, intake_id, ExpectedFingerprint::None)
                .await
                .expect("remove");

            assert_eq!(pdf.exists(), !deleted, "{kind:?}");
        }
    }

    #[tokio::test]
    async fn remove_is_idempotent_when_rerun_after_a_partial_failure() {
        // Simulate the resumption case: the first remove succeeded
        // catalog-cascade but crashed before the intake row delete.
        // A second run with the same intake id must complete cleanly.
        for kind in KINDS {
            let (_tmp, cfg) = empty_root();
            let (intake_id, _) = seed(&cfg, kind, "sha-rerun");
            // Drop everything but the intake row to mimic the partial state.
            {
                let mut catalog = Catalog::open_for_write_unbacked(&stores(&cfg, kind).catalog_db)
                    .expect("catalog");
                let root_id = PartitionIdx::new(intake_id).root().get();
                catalog
                    .delete_book_derived(intake_id, root_id)
                    .expect("partial cascade");
                Corpus::open_for_write(&stores(&cfg, kind).corpus_db)
                    .expect("corpus")
                    .drop_partition(PartitionIdx::new(intake_id))
                    .expect("partial corpus drop");
            }

            plan_and_execute(&cfg, kind, &by_id(intake_id))
                .await
                .expect("resumed remove succeeds");

            let catalog = Catalog::open_read_only(&stores(&cfg, kind).catalog_db).expect("reopen");
            assert!(
                catalog.intake_by_id(intake_id).expect("lookup").is_none(),
                "{kind:?}"
            );
        }
    }

    #[tokio::test]
    async fn remove_resolves_by_sha_when_only_sha_supplied() {
        for kind in KINDS {
            let (_tmp, cfg) = empty_root();
            let (intake_id, _) = seed(&cfg, kind, "sha-by-hash");
            plan_and_execute(
                &cfg,
                kind,
                &RemoveTarget {
                    intake_id: None,
                    sha: Some("sha-by-hash".to_string()),
                },
            )
            .await
            .expect("remove by sha succeeds");
            let catalog = Catalog::open_read_only(&stores(&cfg, kind).catalog_db).expect("reopen");
            assert!(
                catalog.intake_by_id(intake_id).expect("lookup").is_none(),
                "{kind:?}"
            );
        }
    }

    #[tokio::test]
    async fn plan_errors_when_neither_id_nor_sha_is_supplied() {
        for kind in KINDS {
            let (_tmp, cfg) = empty_root();
            let err = plan_remove(&cfg, kind, &RemoveTarget::default())
                .await
                .expect_err("missing selector must error");
            assert!(format!("{err:#}").contains("intake id"), "{kind:?}");
        }
    }

    #[tokio::test]
    async fn plan_errors_on_unknown_intake_id() {
        for kind in KINDS {
            let (_tmp, cfg) = empty_root();
            // Open and close to materialize empty catalog + corpus.
            {
                Catalog::open_for_write_unbacked(&stores(&cfg, kind).catalog_db)
                    .expect("init catalog");
                Corpus::open_for_write(&stores(&cfg, kind).corpus_db).expect("init corpus");
            }
            let err = plan_remove(&cfg, kind, &by_id(999))
                .await
                .expect_err("unknown id must error");
            // The type is what the control plane classifies on; the string
            // is only what the operator reads. Asserting the message alone
            // would stay green if a later `wrap_err` stripped the type and
            // the refusal reached the wire as a fault again.
            assert!(
                matches!(
                    err.root_cause().downcast_ref::<CmdInputError>(),
                    Some(CmdInputError::UnknownIntake { intake_id: 999, kind: k }) if *k == kind
                ),
                "{kind:?}: unknown id must reach the caller as caller input: {err:#}"
            );
        }
    }

    #[tokio::test]
    async fn plan_on_a_library_with_no_catalog_reports_the_missing_layer() {
        for (kind, layer, first) in [
            (
                ItemKind::Book,
                "catalog",
                "Ingest a book into this library first.",
            ),
            (
                ItemKind::Paper,
                "papers catalog",
                "Glean a paper into this library first.",
            ),
        ] {
            let (_tmp, cfg) = empty_root();
            let err = plan_remove(&cfg, kind, &by_id(1))
                .await
                .expect_err("a data root with no catalog cannot resolve an intake");
            assert!(
                matches!(
                    err.root_cause().downcast_ref::<CmdInputError>(),
                    Some(CmdInputError::NotIngested { what, hint })
                        if *what == layer && *hint == first
                ),
                "{kind:?}: an un-ingested library is caller input, not a fault: {err:#}"
            );
        }
    }

    /// The guard above tests `!exists()` and nothing else. A catalog
    /// that is on disk but cannot be opened is a fault, and must stay
    /// one — without this, widening the guard to `open(..).is_err()`
    /// would turn a real IO failure into "go ingest a book".
    #[tokio::test]
    async fn a_catalog_that_exists_but_will_not_open_stays_a_fault() {
        for kind in KINDS {
            let (_tmp, cfg) = empty_root();
            std::fs::write(stores(&cfg, kind).catalog_db, b"not a database at all")
                .expect("seed junk");

            let err = plan_remove(&cfg, kind, &by_id(1))
                .await
                .expect_err("an unreadable catalog must error");
            assert!(
                err.root_cause().downcast_ref::<CmdInputError>().is_none(),
                "{kind:?}: an unopenable catalog is not caller input: {err:#}"
            );
        }
    }

    #[tokio::test]
    async fn fingerprint_is_stable_for_unchanged_state() {
        for kind in KINDS {
            let (_tmp, cfg) = empty_root();
            let (intake_id, _) = seed(&cfg, kind, "sha-fp");
            let a = plan_remove(&cfg, kind, &by_id(intake_id))
                .await
                .expect("plan a");
            let b = plan_remove(&cfg, kind, &by_id(intake_id))
                .await
                .expect("plan b");
            assert_eq!(a.fingerprint(), b.fingerprint(), "{kind:?}");
        }
    }

    #[tokio::test]
    async fn execute_aborts_when_target_state_drifts_after_plan() {
        for kind in KINDS {
            let (_tmp, cfg) = empty_root();
            let (intake_id, _) = seed(&cfg, kind, "sha-drift");
            let plan = plan_remove(&cfg, kind, &by_id(intake_id))
                .await
                .expect("plan");
            let pinned = plan.fingerprint();
            // Mutate the catalog cascade out from under the plan: drop
            // the derived rows so corpus_nodes shrinks. The execute leg
            // must notice and refuse to delete.
            {
                let mut catalog = Catalog::open_for_write_unbacked(&stores(&cfg, kind).catalog_db)
                    .expect("reopen catalog");
                let root_id = PartitionIdx::new(intake_id).root().get();
                catalog
                    .delete_book_derived(intake_id, root_id)
                    .expect("drift cascade");
                Corpus::open_for_write(&stores(&cfg, kind).corpus_db)
                    .expect("reopen corpus")
                    .drop_partition(PartitionIdx::new(intake_id))
                    .expect("drift corpus");
            }
            let err = execute_remove_from_plan(
                &cfg,
                kind,
                intake_id,
                ExpectedFingerprint::Required(&pinned),
            )
            .await
            .expect_err("drift must be rejected");
            let drifted = err.root_cause().downcast_ref::<CmdInputError>();
            assert!(
                matches!(drifted, Some(CmdInputError::TargetDrifted { .. })),
                "{kind:?}: expected a typed drift refusal, got: {err:#}",
            );
            assert!(
                drifted
                    .map(|e| e.explain())
                    .and_then(|p| p.data.detail)
                    .is_some_and(|d| d.contains(&pinned)),
                "{kind:?}: the fingerprint the operator confirmed is the evidence: {err:#}",
            );
            // Without the guard, the same call proceeds to clean up the
            // remaining intake row idempotently.
            let outcome =
                execute_remove_from_plan(&cfg, kind, intake_id, ExpectedFingerprint::None)
                    .await
                    .expect("unguarded execute");
            assert_eq!(outcome.intake_id, intake_id, "{kind:?}");
        }
    }

    /// An intake gone between the legs is refused as drift, with the
    /// kind's own words for what is missing.
    #[tokio::test]
    async fn execute_refuses_a_pinned_intake_that_is_gone() {
        for (kind, detail) in [
            (
                ItemKind::Book,
                "The intake the plan was minted against is no longer in the catalog.",
            ),
            (
                ItemKind::Paper,
                "The paper intake the plan was minted against is no longer in the catalog.",
            ),
        ] {
            let (_tmp, cfg) = empty_root();
            let (intake_id, _) = seed(&cfg, kind, "sha-gone");
            let pinned = plan_remove(&cfg, kind, &by_id(intake_id))
                .await
                .expect("plan")
                .fingerprint();
            plan_and_execute(&cfg, kind, &by_id(intake_id))
                .await
                .expect("an earlier removal");

            let err = execute_remove_from_plan(
                &cfg,
                kind,
                intake_id,
                ExpectedFingerprint::Required(&pinned),
            )
            .await
            .expect_err("a gone intake must be refused");

            assert!(
                matches!(
                    err.root_cause().downcast_ref::<CmdInputError>(),
                    Some(CmdInputError::TargetDrifted { intake_id: id, kind: k, detail: d })
                        if *id == intake_id && *k == kind && d == detail
                ),
                "{kind:?}: {err:#}"
            );
        }
    }

    /// The refusals a removal can meet reach the caller worded for the
    /// kind it addressed: a selector that names no intake lists that
    /// kind's items, and a drifted target is called by that kind's noun.
    #[tokio::test]
    async fn refusals_are_worded_for_the_addressed_kind() {
        for (kind, noun, other, list) in [
            (
                ItemKind::Book,
                "book",
                "paper",
                "Run `bookrack list --scope book --library <name>` to see the registered books.",
            ),
            (
                ItemKind::Paper,
                "paper",
                "book",
                "Run `bookrack list --scope paper --library <name>` to see the registered papers.",
            ),
        ] {
            let (_tmp, cfg) = empty_root();
            let (intake_id, _) = seed(&cfg, kind, "sha-worded");

            let by_unknown_id = plan_remove(&cfg, kind, &by_id(999))
                .await
                .expect_err("unknown id");
            let problem = classify_report(&by_unknown_id).expect("judged").problem;
            assert_eq!(
                problem.summary, "no intake registered for id 999",
                "{kind:?}"
            );
            assert_eq!(problem.data.hint.as_deref(), Some(list), "{kind:?}");

            let by_unknown_sha = plan_remove(
                &cfg,
                kind,
                &RemoveTarget {
                    intake_id: None,
                    sha: Some("sha-nowhere".to_string()),
                },
            )
            .await
            .expect_err("unknown sha");
            let problem = classify_report(&by_unknown_sha).expect("judged").problem;
            assert_eq!(
                problem.summary, "no intake registered for source_sha256 \"sha-nowhere\"",
                "{kind:?}"
            );
            assert_eq!(problem.data.hint.as_deref(), Some(list), "{kind:?}");

            let pinned = plan_remove(&cfg, kind, &by_id(intake_id))
                .await
                .expect("plan")
                .fingerprint();
            plan_and_execute(&cfg, kind, &by_id(intake_id))
                .await
                .expect("an earlier removal");
            let drifted = execute_remove_from_plan(
                &cfg,
                kind,
                intake_id,
                ExpectedFingerprint::Required(&pinned),
            )
            .await
            .expect_err("a gone intake must be refused");
            let summary = classify_report(&drifted).expect("judged").problem.summary;
            assert_eq!(
                summary,
                format!("plan target for {noun} {intake_id} no longer matches the catalog"),
                "{kind:?}"
            );
            assert!(!summary.contains(other), "{kind:?}: {summary}");
        }
    }

    #[tokio::test]
    async fn removing_an_intake_with_no_corpus_does_not_create_one() {
        for kind in KINDS {
            let (_tmp, cfg) = empty_root();
            let intake_id = Catalog::open_for_write_unbacked(&stores(&cfg, kind).catalog_db)
                .expect("catalog")
                .register_intake(kind, &NewIntake::new("sha-intake-only"))
                .expect("register intake")
                .into_intake()
                .intake_id;

            execute_remove_from_plan(&cfg, kind, intake_id, ExpectedFingerprint::None)
                .await
                .expect("an intake with nothing derived from it removes cleanly");

            assert!(
                Catalog::open_read_only(&stores(&cfg, kind).catalog_db)
                    .expect("reopen")
                    .intake_by_id(intake_id)
                    .expect("lookup")
                    .is_none(),
                "{kind:?}: the intake row is gone",
            );
            assert!(
                !stores(&cfg, kind).corpus_db.exists(),
                "{kind:?}: removing an intake that never reached the corpus created {:?}",
                database_files(cfg.data_dir()),
            );
        }
    }
}
