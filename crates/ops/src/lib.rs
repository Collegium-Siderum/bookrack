// SPDX-License-Identifier: Apache-2.0

//! bookrack-ops: the shared operation layer behind CLI and MCP.
//!
//! Each user-visible action — searching, listing books, editing metadata
//! — is one function here. The CLI parses arguments with `clap` and calls
//! into this crate; the MCP server deserializes tool arguments and calls
//! into this crate. Output shapes are DTOs that both surfaces serialize.
//!
//! Two constructors:
//!
//! - [`Ops::with_library`] holds a warm [`bookrack_query::Library`], so
//!   search ops are available. The daemon's session and the setup
//!   wizard's smoke probe build one; a `bookrack search` reaches it
//!   through the daemon.
//! - [`Ops::catalog_only`] omits the embedder and vector store, so a
//!   short-lived CLI process that only browses the catalog does not pay
//!   the Ollama probe cost. Search ops on this variant fail with
//!   [`OpsError::SearchUnavailable`].
//!
//! Reads open the catalog read-only per call and take the [`Caller`]
//! their tool-call row is attributed to; writes run in a
//! [`write_session::WriteSession`], which carries the caller their
//! [`bookrack_catalog::MetadataAudit`] rows are tagged with. An [`Ops`]
//! carries no caller of its own: one handle per library serves every
//! surface.

pub mod audit_overlay;
pub mod diagnose;
pub mod dto;
pub mod error_class;
pub mod input_error;
#[cfg(test)]
pub(crate) mod log_capture;
pub mod methods;
pub mod pipeline;
pub mod pipeline_runs;
pub mod reads;
pub(crate) mod recorder;
pub mod registry;
pub mod rule;
pub mod settings;
pub mod state_error;
pub mod write_session;
pub mod writes;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use bookrack_catalog::ActorKind;
use bookrack_embed::Embedder;
use bookrack_query::{Library, QueryError};
use bookrack_rerank::RerankClient;

pub use crate::pipeline::book::{AuditData, AuditProfile};
/// The build stamps an index records, as a host compares them.
pub use bookrack_corpus::IndexStamps;
pub use bookrack_extract::pdfium_pin::PDFIUM_RELEASE_TAG;
/// The extractor's surface a host reaches through ops: the formats an
/// intake accepts, the envelope file naming, and the PDFium build this
/// binary is pinned to.
pub use bookrack_extract::{SUPPORTED_EXTENSIONS, envelope, pdfium_pin};
pub use bookrack_metadata::paper::{
    ALL_BUILT_IN_NAMES as PAPER_AUDIT_BUILT_IN_NAMES, PROFILE_DEFAULT as PAPER_PROFILE_DEFAULT,
    PROFILE_STRICT as PAPER_PROFILE_STRICT, PROFILE_TRUST_SOURCE as PAPER_PROFILE_TRUST_SOURCE,
    PaperAuditData, PaperAuditProfile,
};
pub use bookrack_query::{Citation, SearchOptions};
/// The ANN configuration a vector store's sidecar persists, as a host
/// plans an index change against it.
pub use bookrack_vectors::AnnConfig;
pub use dto::audit::Caller;
pub use reads::view::KindStores;

/// Why an op failed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum OpsError {
    /// The underlying read facade returned an error.
    #[error("query error")]
    Query(#[from] QueryError),

    /// A catalog read or write failed.
    #[error("catalog error")]
    Catalog(#[from] bookrack_catalog::CatalogError),

    /// A corpus read failed.
    #[error("corpus error")]
    Corpus(#[from] bookrack_corpus::CorpusError),

    /// The vector store layer reported an error.
    #[error("vectors error")]
    Vectors(#[from] bookrack_vectors::VectorsError),

    /// The reranker stage failed. The effective profile promises the
    /// stage as part of an atomic retrieval combination, so the search
    /// fails rather than silently returning the unreranked order; the
    /// escape is a profile without a reranker.
    #[error("rerank error")]
    Rerank(#[from] bookrack_rerank::RerankError),

    /// The named intake does not exist.
    #[error("{}", crate::input_error::unknown_intake_summary(.intake_id))]
    IntakeNotFound {
        /// The intake id the caller asked for.
        intake_id: i64,
        /// The kind of item the caller addressed.
        kind: bookrack_core::ItemKind,
    },

    /// The named field is not a curator-editable bibliographic
    /// attribute of the addressed pipeline. The message carries that
    /// pipeline's editable set so the caller can self-correct without
    /// a second lookup — the book and paper sides accept different
    /// sets, and naming the wrong one points at a field the write
    /// would refuse.
    #[error(
        "unknown metadata field {field:?}; editable fields are: {}",
        editable.join(", ")
    )]
    UnknownMetadataField {
        /// The field name the caller asked to edit.
        field: String,
        /// The fields the addressed pipeline accepts, in the order the
        /// surface advertises them.
        editable: Vec<String>,
    },

    /// The named contribution role is not in the closed role set. The
    /// message carries the full set so the caller can self-correct.
    #[error(
        "unknown contributor role {role:?}; roles are: {}",
        bookrack_catalog::CONTRIBUTOR_ROLES.join(", ")
    )]
    UnknownContributorRole {
        /// The role the caller asked to attribute.
        role: String,
    },

    /// The named contributor row does not exist on the named item.
    #[error(
        "no contributor row {contributor_id} on {} {intake_id}",
        .kind.as_scope_str()
    )]
    ContributorNotFound {
        /// The surrogate id the caller asked to remove.
        contributor_id: i64,
        /// The item the caller addressed.
        intake_id: i64,
        /// The kind of item the caller addressed.
        kind: bookrack_core::ItemKind,
    },

    /// The named corpus node does not exist.
    #[error("no corpus node exists with id {node_id}")]
    NodeNotFound {
        /// The node id the caller asked for.
        node_id: i64,
    },

    /// A context read was anchored on a node that is not a content
    /// leaf. Organizing nodes are read with `read_span` instead.
    #[error("node {node_id} is not a content leaf; read organizing nodes with read_span")]
    NotALeaf {
        /// The node id the caller asked for.
        node_id: i64,
    },

    /// A span read targeted a node that is not an organizing node.
    /// Content leaves are read with `read_context` instead.
    #[error("node {node_id} is not an organizing node; read leaves with read_context")]
    NotOrganizing {
        /// The node id the caller asked for.
        node_id: i64,
    },

    /// A passage read named a kind whose items have no corpus nodes.
    /// Only books and papers are read by node.
    #[error("cannot read passages of kind {:?}", kind.as_scope_str())]
    NoPassagesForKind {
        /// The kind the caller asked to read.
        kind: bookrack_core::ItemKind,
    },

    /// A search op was issued on an [`Ops`] built without a vector store.
    #[error("search is not available on a catalog-only Ops handle")]
    SearchUnavailable,

    /// A paper-side op was issued on an [`Ops`] built without a
    /// papers backend (no `Ops::with_papers` call). The op was
    /// rejected before it could open a database.
    #[error("papers backend not configured on this Ops handle")]
    PapersBackendNotConfigured,

    /// A `fetch_source` op named an intake whose `source_pdf_path` is
    /// NULL — either glean ran with `keep_source_pdf = false`, or the
    /// intake was registered before Phase 0 added the column.
    #[error("intake {intake_id} has no archived source PDF")]
    SourceNotArchived {
        /// The intake id the caller asked for.
        intake_id: i64,
    },

    /// An audit-profile name matched no built-in profile of the side
    /// it was sent to.
    #[error("audit_profile {value:?} is not a supported value")]
    UnknownAuditProfile {
        /// The name the caller sent.
        value: String,
        /// The built-in names that side accepts, in their declared
        /// order.
        expected: Vec<String>,
    },

    /// An exclusive write session was asked for while another one
    /// holds the write mutex.
    #[error(transparent)]
    WriteBusy(#[from] crate::write_session::WriteBusy),

    /// A paper re-audit was asked for while a paper job holds the
    /// library's paper intake lock.
    #[error(transparent)]
    PaperIntakeBusy(#[from] crate::write_session::PaperIntakeBusy),

    /// Catch-all for ad-hoc errors that have no dedicated variant.
    #[error(transparent)]
    Other(eyre::Report),
}

impl bookrack_core::Explain for OpsError {
    fn explain(&self) -> bookrack_core::Problem {
        match self {
            // Delegate to whichever layer wrote wording for itself; the
            // remaining variants are leaves or have none yet.
            OpsError::Query(e) => e.explain(),
            OpsError::Rerank(e) => e.explain(),
            OpsError::WriteBusy(e) => e.explain(),
            OpsError::PaperIntakeBusy(e) => e.explain(),
            OpsError::IntakeNotFound { intake_id, kind } => {
                crate::input_error::unknown_intake_problem(*kind, *intake_id)
            }
            OpsError::UnknownAuditProfile { expected, .. } => {
                bookrack_core::Problem::new(self.to_string())
                    .detail(format!("Supported values: {}.", expected.join(", ")))
            }
            OpsError::NoPassagesForKind { .. } => bookrack_core::Problem::new(self.to_string())
                .detail(
                    "Passage reads are anchored on corpus nodes, and only books and papers \
                     have them.",
                )
                .hint(
                    "Pass `kind` as \"book\" or \"paper\". Entries of a reference book are \
                     read with reference.lookup.",
                ),
            other => bookrack_core::Problem::from_error_chain(other),
        }
    }
}

/// A fallible op.
pub type Result<T> = std::result::Result<T, OpsError>;

/// The reranker stage the search ops apply when the effective profile
/// enables one: the client for the serving backend and the profile's
/// candidate window. One stage serves both the book and paper sides —
/// the profile is a per-library fact, not a per-pipeline one.
#[derive(Clone)]
pub struct RerankStage {
    /// Client for the rerank endpoint, already pointed at the
    /// supervised subprocess or the operator-run server.
    pub client: Arc<RerankClient>,
    /// How many ANN candidates are recalled for scoring.
    pub top_k_in: usize,
    /// How many reranked passages survive the stage.
    pub top_k_out: usize,
}

/// Warm, shareable op state.
///
/// Holds the file-system paths every op needs and, optionally, a warm
/// [`Library`] for search. The path set covers both reads (catalog,
/// corpus, vector store) and the registry-mediated ingest write path
/// (books staging directory, catalog backup directory). The paper-side
/// fields are populated via [`Ops::with_papers`] and remain `None` on
/// book-only handles, so code that should never touch the paper
/// pipeline does not pick up a paper handle by accident.
pub struct Ops<E: Embedder> {
    library: Option<Library<E>>,
    books: KindStores,
    backup_dir: PathBuf,
    papers_library: Option<Library<E>>,
    papers: Option<KindStores>,
    rerank: Option<RerankStage>,
}

impl<E: Embedder> Ops<E> {
    /// Build an `Ops` over a warm [`Library`]. Use this when search ops
    /// are needed.
    pub fn with_library(
        library: Library<E>,
        corpus_db: PathBuf,
        catalog_db: PathBuf,
        lancedb_dir: &Path,
        books_dir: PathBuf,
        backup_dir: PathBuf,
    ) -> Ops<E> {
        Ops {
            library: Some(library),
            books: KindStores {
                catalog_db,
                corpus_db,
                lancedb_dir: lancedb_dir.to_path_buf(),
                intake_dir: books_dir,
            },
            backup_dir,
            papers_library: None,
            papers: None,
            rerank: None,
        }
    }

    /// Attach a warm paper-side library and the paper stores to this
    /// `Ops`. The book-side fields are unchanged; callers that should
    /// not know about papers continue to see `papers_library() == None`
    /// and the paper-side path getters return `None`.
    pub fn with_papers(mut self, library: Library<E>, stores: KindStores) -> Self {
        self.papers_library = Some(library);
        self.papers = Some(stores);
        self
    }

    /// Attach the reranker stage the effective profile demands. Search
    /// ops then recall `top_k_in` candidates, score them through the
    /// stage, and return at most `top_k_out`; a stage failure fails the
    /// search.
    pub fn with_reranker(mut self, stage: RerankStage) -> Self {
        self.rerank = Some(stage);
        self
    }

    /// The reranker stage, when the effective profile enables one.
    pub fn rerank_stage(&self) -> Option<&RerankStage> {
        self.rerank.as_ref()
    }

    /// Build an `Ops` over the catalog and corpus only. Search ops on
    /// this handle return [`OpsError::SearchUnavailable`]; reads of book
    /// metadata, TOC, stats, and audit trails all work. This skips the
    /// embedder probe, which a short-lived CLI invocation cannot afford
    /// to pay on every call.
    pub fn catalog_only(
        corpus_db: PathBuf,
        catalog_db: PathBuf,
        lancedb_dir: &Path,
        books_dir: PathBuf,
        backup_dir: PathBuf,
    ) -> Ops<E> {
        Ops {
            library: None,
            books: KindStores {
                catalog_db,
                corpus_db,
                lancedb_dir: lancedb_dir.to_path_buf(),
                intake_dir: books_dir,
            },
            backup_dir,
            papers_library: None,
            papers: None,
            rerank: None,
        }
    }

    /// The embedding dimension the vector store was opened at, if this
    /// `Ops` was built with a warm library.
    pub fn dimension(&self) -> Option<usize> {
        self.library.as_ref().map(Library::dimension)
    }

    /// Borrow the underlying read facade, or [`None`] when this `Ops`
    /// was built catalog-only.
    pub(crate) fn library(&self) -> Option<&Library<E>> {
        self.library.as_ref()
    }

    /// Borrow the warm paper-side read facade, or [`None`] when no
    /// papers backend was attached via [`Ops::with_papers`].
    pub(crate) fn papers_library(&self) -> Option<&Library<E>> {
        self.papers_library.as_ref()
    }

    /// Borrow the warm paper-side embedder, or [`None`] when no
    /// papers backend was attached. The registry-level glean wrapper
    /// pulls the embedder from here and forwards it to
    /// [`crate::pipeline::paper::glean_paper`].
    pub(crate) fn papers_embedder(&self) -> Option<&E> {
        self.papers_library.as_ref().map(Library::embedder)
    }

    /// Path to `papers_corpus.db`, when a papers backend is attached.
    pub(crate) fn papers_corpus_db(&self) -> Option<&Path> {
        self.papers.as_ref().map(|p| p.corpus_db.as_path())
    }

    /// Path to `papers_catalog.db`, when a papers backend is attached.
    pub(crate) fn papers_catalog_db(&self) -> Option<&Path> {
        self.papers.as_ref().map(|p| p.catalog_db.as_path())
    }

    /// Path to the `lancedb_papers` directory, when a papers backend
    /// is attached.
    pub(crate) fn papers_lancedb_dir(&self) -> Option<&Path> {
        self.papers.as_ref().map(|p| p.lancedb_dir.as_path())
    }

    /// Path to the opaque intake store at `<data>/papers/`, when a
    /// papers backend is attached.
    pub(crate) fn papers_dir(&self) -> Option<&Path> {
        self.papers.as_ref().map(|p| p.intake_dir.as_path())
    }

    /// Path of the corpus database. The in-crate readers open it per
    /// call, and so does the MCP `translate.*` read surface.
    pub fn corpus_db(&self) -> &Path {
        &self.books.corpus_db
    }

    /// The catalog database this `Ops` opens. Identifies which library
    /// the stores belong to, so a caller pairing it with a
    /// [`bookrack_config::Config`] can check the two are the same
    /// library's.
    pub fn catalog_db(&self) -> &Path {
        &self.books.catalog_db
    }

    pub(crate) fn lancedb_dir(&self) -> &Path {
        &self.books.lancedb_dir
    }

    pub(crate) fn books_dir(&self) -> &Path {
        &self.books.intake_dir
    }

    /// The directory a store of this library is snapshotted into
    /// before a migration.
    pub fn backup_dir(&self) -> &Path {
        &self.backup_dir
    }

    /// Path of the reference-store database, derived from the data
    /// root that hosts the catalog. The `refs` crate opens this path
    /// on every MCP `reference.*` call and on every CLI
    /// `distill build / verify` invocation; no warm handle is held
    /// here because both call paths are stateless across requests.
    pub fn reference_db_path(&self) -> PathBuf {
        let data_root = self
            .books
            .catalog_db
            .parent()
            .unwrap_or_else(|| Path::new(""));
        bookrack_config::reference_db_in(data_root)
    }

    /// Path of the translation store, derived from the data root that
    /// hosts the catalog. The `translate` crate opens this path on
    /// every MCP `translate.*` call; no warm handle is held because
    /// the read surface is stateless across requests.
    pub fn translate_db_path(&self) -> PathBuf {
        let data_root = self
            .books
            .catalog_db
            .parent()
            .unwrap_or_else(|| Path::new(""));
        bookrack_config::translate_db_in(data_root)
    }

    /// Directory of the translation memory, derived from the same data
    /// root as [`Self::translate_db_path`]. The MCP translate tools open
    /// it per call; it is derived from the translation store and
    /// rebuilt from it.
    pub fn translate_lancedb_dir(&self) -> PathBuf {
        let data_root = self
            .books
            .catalog_db
            .parent()
            .unwrap_or_else(|| Path::new(""));
        bookrack_config::translate_lancedb_in(data_root)
    }

    /// Borrow the warm embedder, if this `Ops` was built with a library.
    /// The registry-level ingest wrapper feeds it into
    /// [`crate::pipeline::book::ingest_book`]; the MCP translate tools
    /// embed segment text with it.
    pub fn embedder(&self) -> Option<&E> {
        self.library.as_ref().map(Library::embedder)
    }

    /// The embedding model the warm library serves, if this `Ops` was
    /// built with one. Stamped on derived vector stores so a store
    /// written by another model is never searched with this one.
    pub fn embed_model(&self) -> Option<&str> {
        self.library.as_ref().map(Library::embed_model)
    }
}

/// Conventional `actor_detail` value for the CLI surface.
pub const ACTOR_DETAIL_CLI: &str = "cli";

/// Conventional `actor_detail` value for the MCP surface.
pub const ACTOR_DETAIL_MCP: &str = "mcp";

/// Conventional `actor_detail` value for control-plane callers
/// reaching the daemon over the local JSON-RPC socket.
pub const ACTOR_DETAIL_CONTROL_PLANE: &str = "control_plane";

impl Caller {
    /// A CLI caller: [`ActorKind::Human`] with `actor_detail = "cli"`.
    pub fn cli() -> Caller {
        Caller {
            actor_kind: ActorKind::Human,
            actor_detail: Some(ACTOR_DETAIL_CLI.to_string()),
            session_id: None,
            reason: None,
        }
    }

    /// An MCP caller: [`ActorKind::Llm`] with `actor_detail = "mcp"`.
    pub fn mcp() -> Caller {
        Caller {
            actor_kind: ActorKind::Llm,
            actor_detail: Some(ACTOR_DETAIL_MCP.to_string()),
            session_id: None,
            reason: None,
        }
    }

    /// A control-plane caller: [`ActorKind::Human`] with
    /// `actor_detail = "control_plane"`. Used by JSON-RPC handlers that
    /// reach the runtime business functions on behalf of a local socket
    /// client.
    pub fn control_plane() -> Caller {
        Caller {
            actor_kind: ActorKind::Human,
            actor_detail: Some(ACTOR_DETAIL_CONTROL_PLANE.to_string()),
            session_id: None,
            reason: None,
        }
    }
}

#[cfg(test)]
mod explain_tests {
    use bookrack_core::Explain;
    use bookrack_embed::EmbedError;
    use bookrack_query::QueryError;

    use super::OpsError;

    /// One assertion through all three layers: the ops wrapper, the
    /// query wrapper, and the embed leaf that actually knows what to
    /// suggest. A wrapper that stops delegating drops the hint, and
    /// this is what notices.
    #[test]
    fn ops_delegates_through_query_to_the_embed_leaf() {
        let e = OpsError::Query(QueryError::Embed(EmbedError::ModelNotFound {
            model: "test-model".into(),
            reason: "model not found".into(),
        }));
        let p = e.explain();
        let hint = p
            .data
            .hint
            .expect("the leaf's hint must survive two wrappers");
        assert!(hint.contains("ollama pull test-model"), "{hint}");
        assert!(
            !p.summary.contains("query error"),
            "the wrapper's placeholder Display must not reach the summary: {}",
            p.summary
        );
    }

    /// The same delegation through the search layer, the shape a
    /// search's own embed round trip fails in.
    #[test]
    fn ops_delegates_through_query_and_search_to_the_embed_leaf() {
        let e = OpsError::Query(QueryError::Search(bookrack_search::SearchError::Embed(
            EmbedError::ModelNotFound {
                model: "test-model".into(),
                reason: "model not found".into(),
            },
        )));
        let p = e.explain();
        let hint = p
            .data
            .hint
            .expect("the leaf's hint must survive three wrappers");
        assert!(hint.contains("ollama pull test-model"), "{hint}");
        for wrapper in ["query error", "search error", "embed error"] {
            assert!(
                !p.summary.contains(wrapper),
                "a wrapper's placeholder Display must not reach the summary: {}",
                p.summary
            );
        }
    }
}
