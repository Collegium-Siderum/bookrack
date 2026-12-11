// SPDX-License-Identifier: Apache-2.0

//! Integration tests for the metadata curation write ops, on both kinds
//! that carry a curated record.
//!
//! Each test mounts a catalog-only library with a papers backend over a
//! tempdir, runs one write op in a write session on it, and inspects the
//! resulting catalog state to make sure both the data change and the
//! audit row are recorded. A test of a path both kinds share runs it on
//! each kind with the same assertions.
//!
//! What the control-plane tests cannot reach lives here: every call
//! arriving over the daemon's socket carries the same caller, so "a CLI
//! edit and an MCP edit are distinguishable" needs two callers on one
//! library — which is exactly the shape the daemon runs, where each
//! surface opens its write session with its own caller.

use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;

use bookrack_catalog::{
    Catalog, MetadataAudit, NewContributor, NewIntake, NewOverride, NewPublicationAttrs,
    STATUS_ACKNOWLEDGED,
};
use bookrack_config::Config;
use bookrack_core::{ItemKind, PartitionIdx};
use bookrack_embed::{Embedder, Result as EmbedResult};
use bookrack_ops::dto::writes::{
    AcknowledgeMetadataGapRequest, AddContributorRequest, ApproveMetadataRequest,
    ClearMetadataFieldRequest, ReauditMetadataRequest, RejectMetadataRequest,
    RemoveContributorRequest, ReopenReviewRequest, SetMetadataFieldRequest,
    VoidMetadataFieldRequest,
};
use bookrack_ops::reads::books::{find_books, show_book};
use bookrack_ops::reads::metadata::show_audit_trail;
use bookrack_ops::reads::papers_metadata::show_paper_audit_trail;
use bookrack_ops::registry::{LibraryHandle, LibraryRegistry};
use bookrack_ops::write_session::{Region, WriteSession};
use bookrack_ops::writes::metadata::{
    acknowledge_metadata_gap, add_contributor, approve_metadata, clear_metadata_field,
    reaudit_metadata, reject_metadata, remove_contributor, reopen_review, set_metadata_field,
    void_metadata_field,
};
use bookrack_ops::{
    AuditData, AuditProfile, Caller, KindStores, Ops, OpsError, PaperAuditData, PaperAuditProfile,
};
use tempfile::TempDir;

/// Both kinds a curation write addresses.
const KINDS: [ItemKind; 2] = [ItemKind::Book, ItemKind::Paper];

/// A constant-vector embedder, so the fixture opens the paper side's
/// warm `Library` without a live embedding service.
struct Fake {
    dim: usize,
}

impl Embedder for Fake {
    fn embed_batch(
        &self,
        texts: &[String],
    ) -> impl Future<Output = EmbedResult<Vec<Vec<f32>>>> + Send {
        let (dim, n) = (self.dim, texts.len());
        async move { Ok(vec![vec![0.25f32; dim]; n]) }
    }
}

struct Fixture {
    _tmp: TempDir,
    handle: Arc<LibraryHandle<Fake>>,
    registry: Arc<LibraryRegistry<Fake>>,
    catalog_db: PathBuf,
    papers_catalog_db: PathBuf,
    backup_dir: PathBuf,
}

impl Fixture {
    /// Mount a catalog-only library with a papers backend attached.
    async fn build() -> Fixture {
        let tmp = tempfile::tempdir().expect("tempdir");
        let cfg = Arc::new(Config::new(tmp.path().to_path_buf()));
        let catalog_db = cfg.catalog_db();
        let corpus_db = cfg.corpus_db();
        let papers_catalog_db = cfg.papers_catalog_db();
        let papers_corpus_db = cfg.papers_corpus_db();
        let papers_lancedb = cfg.papers_lancedb_dir();
        let backup_dir = tmp.path().join("backup");
        // Create every store once so its schema is migrated before the
        // first op runs. The read ops open `corpus.db` through the
        // read-only door, which refuses a missing file, so the fixture
        // materializes it the way ingest does in a real library.
        Catalog::open_for_write_unbacked(&catalog_db).expect("seed catalog");
        bookrack_corpus::Corpus::open_for_write(&corpus_db).expect("seed corpus");
        Catalog::open_for_write_unbacked(&papers_catalog_db).expect("seed paper catalog");
        bookrack_corpus::Corpus::open_for_write(&papers_corpus_db).expect("seed paper corpus");

        let papers_library = bookrack_query::Library::open(
            papers_corpus_db.clone(),
            papers_catalog_db.clone(),
            &papers_lancedb,
            Fake { dim: 8 },
            "fake-model".to_string(),
            5,
        )
        .await
        .expect("open papers library")
        .with_kind(ItemKind::Paper);

        let ops = Ops::catalog_only(
            corpus_db,
            catalog_db.clone(),
            &cfg.lancedb_dir(),
            cfg.books_dir(),
            backup_dir.clone(),
        )
        .with_papers(
            papers_library,
            KindStores {
                corpus_db: papers_corpus_db,
                catalog_db: papers_catalog_db.clone(),
                lancedb_dir: papers_lancedb,
                intake_dir: cfg.papers_dir(),
            },
        );
        let handle = LibraryHandle::new("default", cfg, ops);
        let registry = LibraryRegistry::single(Arc::clone(&handle));
        Fixture {
            _tmp: tmp,
            handle,
            registry,
            catalog_db,
            papers_catalog_db,
            backup_dir,
        }
    }

    /// The library's ops, for the read side of a test.
    fn ops(&self) -> &Ops<Fake> {
        self.handle.ops()
    }

    /// A write session on the library, attributed to the CLI.
    fn session(&self) -> WriteSession<Fake> {
        self.session_as(Caller::cli())
    }

    /// A write session on the library, attributed to `caller`.
    fn session_as(&self, caller: Caller) -> WriteSession<Fake> {
        self.registry
            .begin_write(&self.handle, Region::Library, caller)
            .expect("no other session is open on the fixture")
    }

    /// The book catalog, which also holds the call rows of both kinds.
    fn catalog(&self) -> Catalog {
        self.catalog_of(ItemKind::Book)
    }

    /// `kind`'s catalog.
    fn catalog_of(&self, kind: ItemKind) -> Catalog {
        let path = match kind {
            ItemKind::Paper => &self.papers_catalog_db,
            _ => &self.catalog_db,
        };
        Catalog::open_for_write_unbacked(path).expect("open catalog")
    }

    fn seed_intake(&self, sha: &str) -> i64 {
        self.seed(ItemKind::Book, sha)
    }

    /// Register an intake of `kind`; a paper's is a PDF, as a glean's
    /// is.
    fn seed(&self, kind: ItemKind, sha: &str) -> i64 {
        let intake = match kind {
            ItemKind::Paper => NewIntake::new(sha).format("pdf"),
            _ => NewIntake::new(sha),
        };
        self.catalog_of(kind)
            .register_intake(kind, &intake)
            .expect("register intake")
            .into_intake()
            .intake_id
    }

    /// The audit trail of `kind`'s item `intake_id`, oldest first.
    fn audit_rows(&self, kind: ItemKind, intake_id: i64) -> Vec<MetadataAudit> {
        self.catalog_of(kind)
            .metadata_audit_for_node(PartitionIdx::new(intake_id).root().get())
            .expect("read audit trail")
    }
}

#[tokio::test]
async fn set_metadata_field_records_the_override_and_an_update_audit_row() {
    let fx = Fixture::build().await;
    let id = fx.seed_intake("sha-set");
    set_metadata_field(
        &mut fx.session(),
        ItemKind::Book,
        SetMetadataFieldRequest {
            intake_id: id,
            field: "title".to_string(),
            value: "A New Title".to_string(),
            reason: None,
            confirmed: false,
        },
    )
    .expect("set");

    let cat = fx.catalog();
    let effective = cat
        .effective_publication_attrs(id, ItemKind::Book)
        .expect("effective");
    assert_eq!(effective.get("title"), Some("A New Title"));

    let book_root_id = PartitionIdx::new(id).root().get();
    let audit = cat.metadata_audit_for_node(book_root_id).expect("audit");
    let update_row = audit
        .iter()
        .find(|r| r.action == "update")
        .expect("an update row");
    assert_eq!(update_row.field.as_deref(), Some("title"));
    assert_eq!(update_row.new_value.as_deref(), Some("A New Title"));
    assert!(update_row.old_value.is_none());
    assert!(
        update_row.reason.is_none(),
        "no reason given, none recorded"
    );
}

#[tokio::test]
async fn set_metadata_field_records_the_confirmed_mark() {
    let fx = Fixture::build().await;
    let id = fx.seed_intake("sha-set-confirmed");
    set_metadata_field(
        &mut fx.session(),
        ItemKind::Book,
        SetMetadataFieldRequest {
            intake_id: id,
            field: "publisher".to_string(),
            value: "Verified Press".to_string(),
            reason: Some("checked the copyright page".to_string()),
            confirmed: true,
        },
    )
    .expect("set confirmed");
    let row = fx
        .catalog()
        .overrides_for_address(id, ItemKind::Book)
        .expect("overrides")
        .into_iter()
        .find(|o| o.field == "publisher")
        .expect("publisher override");
    assert!(row.confirmed);

    // A later unconfirmed rewrite drops the mark: the new value has
    // not been checked against the source.
    set_metadata_field(
        &mut fx.session(),
        ItemKind::Book,
        SetMetadataFieldRequest {
            intake_id: id,
            field: "publisher".to_string(),
            value: "Another Press".to_string(),
            reason: None,
            confirmed: false,
        },
    )
    .expect("set unconfirmed");
    let row = fx
        .catalog()
        .overrides_for_address(id, ItemKind::Book)
        .expect("overrides")
        .into_iter()
        .find(|o| o.field == "publisher")
        .expect("publisher override");
    assert!(!row.confirmed);
}

#[tokio::test]
async fn set_and_clear_record_the_reason_on_their_audit_rows() {
    let fx = Fixture::build().await;
    for kind in KINDS {
        let id = fx.seed(kind, "sha-reason");
        set_metadata_field(
            &mut fx.session(),
            kind,
            SetMetadataFieldRequest {
                intake_id: id,
                field: "title".to_string(),
                value: "Corrected Title".to_string(),
                reason: Some("matches the title page".to_string()),
                confirmed: false,
            },
        )
        .expect("set");
        clear_metadata_field(
            &mut fx.session(),
            kind,
            ClearMetadataFieldRequest {
                intake_id: id,
                field: "title".to_string(),
                reason: Some("override entered by mistake".to_string()),
            },
        )
        .expect("clear");

        let audit = fx
            .catalog_of(kind)
            .metadata_audit_for_node(PartitionIdx::new(id).root().get())
            .expect("audit");
        let update = audit
            .iter()
            .find(|r| r.action == "update")
            .expect("update row");
        assert_eq!(update.reason.as_deref(), Some("matches the title page"));
        let delete = audit
            .iter()
            .find(|r| r.action == "delete")
            .expect("delete row");
        assert_eq!(
            delete.reason.as_deref(),
            Some("override entered by mistake")
        );
    }
}

#[tokio::test]
async fn set_metadata_field_pub_place_and_original_year_flow_through_effective() {
    let fx = Fixture::build().await;
    let id = fx.seed_intake("sha-pubplace");
    set_metadata_field(
        &mut fx.session(),
        ItemKind::Book,
        SetMetadataFieldRequest {
            intake_id: id,
            field: "pub_place".to_string(),
            value: "New York".to_string(),
            reason: None,
            confirmed: false,
        },
    )
    .expect("set pub_place");
    set_metadata_field(
        &mut fx.session(),
        ItemKind::Book,
        SetMetadataFieldRequest {
            intake_id: id,
            field: "original_year".to_string(),
            value: "1949".to_string(),
            reason: None,
            confirmed: false,
        },
    )
    .expect("set original_year");
    let effective = fx
        .catalog()
        .effective_publication_attrs(id, ItemKind::Book)
        .expect("effective");
    assert_eq!(effective.get("pub_place"), Some("New York"));
    assert_eq!(effective.get("original_year"), Some("1949"));
}

#[tokio::test]
async fn clear_metadata_field_falls_back_to_base_and_records_a_delete() {
    let fx = Fixture::build().await;
    let id = fx.seed_intake("sha-clear");
    let mut base = NewPublicationAttrs::new(id, ItemKind::Book);
    base.title = Some("Base Title".to_string());
    fx.catalog().upsert_publication_attrs(&base).expect("base");
    set_metadata_field(
        &mut fx.session(),
        ItemKind::Book,
        SetMetadataFieldRequest {
            intake_id: id,
            field: "title".to_string(),
            value: "Override Title".to_string(),
            reason: None,
            confirmed: false,
        },
    )
    .expect("set");
    let outcome = clear_metadata_field(
        &mut fx.session(),
        ItemKind::Book,
        ClearMetadataFieldRequest {
            intake_id: id,
            field: "title".to_string(),
            reason: None,
        },
    )
    .expect("clear");
    assert!(outcome.changed);

    let effective = fx
        .catalog()
        .effective_publication_attrs(id, ItemKind::Book)
        .expect("effective");
    assert_eq!(effective.get("title"), Some("Base Title"));

    let book_root_id = PartitionIdx::new(id).root().get();
    let audit = fx
        .catalog()
        .metadata_audit_for_node(book_root_id)
        .expect("audit");
    assert!(audit.iter().any(|r| r.action == "delete"));
}

#[tokio::test]
async fn acknowledge_records_a_review_and_a_gate_audit_row() {
    let fx = Fixture::build().await;
    for kind in KINDS {
        let id = fx.seed(kind, "sha-ack");
        acknowledge_metadata_gap(
            &mut fx.session(),
            kind,
            AcknowledgeMetadataGapRequest {
                intake_id: id,
                reason: "operator vetted".to_string(),
            },
        )
        .expect("ack");
        let review = fx
            .catalog_of(kind)
            .review(id, kind)
            .expect("review")
            .expect("present");
        assert_eq!(review.status, STATUS_ACKNOWLEDGED);

        let book_root_id = PartitionIdx::new(id).root().get();
        let audit = fx
            .catalog_of(kind)
            .metadata_audit_for_node(book_root_id)
            .expect("audit");
        assert!(audit.iter().any(|r| r.action == "acknowledge_gate"));
    }
}

#[tokio::test]
async fn approve_records_a_review_and_an_approval_audit_row() {
    let fx = Fixture::build().await;
    for kind in KINDS {
        let id = fx.seed(kind, "sha-approve");
        approve_metadata(
            &mut fx.session(),
            kind,
            ApproveMetadataRequest {
                intake_id: id,
                reason: Some("checked against the printed copy".to_string()),
            },
        )
        .expect("approve");
        let review = fx
            .catalog_of(kind)
            .review(id, kind)
            .expect("review")
            .expect("present");
        assert_eq!(review.status, bookrack_catalog::STATUS_APPROVED);
        assert_eq!(review.reviewed_by, "human");

        let book_root_id = PartitionIdx::new(id).root().get();
        let audit = fx
            .catalog_of(kind)
            .metadata_audit_for_node(book_root_id)
            .expect("audit");
        assert!(audit.iter().any(|r| r.action == "approve"));
    }
}

#[tokio::test]
async fn approve_without_a_reason_still_records_the_audit_row() {
    let fx = Fixture::build().await;
    for kind in KINDS {
        let id = fx.seed(kind, "sha-approve-noreason");
        approve_metadata(
            &mut fx.session(),
            kind,
            ApproveMetadataRequest {
                intake_id: id,
                reason: None,
            },
        )
        .expect("approve");
        let review = fx
            .catalog_of(kind)
            .review(id, kind)
            .expect("review")
            .expect("present");
        assert_eq!(review.status, bookrack_catalog::STATUS_APPROVED);
        assert_eq!(review.notes, None);
    }
}

#[tokio::test]
async fn reject_records_a_review_and_a_reject_audit_row() {
    let fx = Fixture::build().await;
    for kind in KINDS {
        let id = fx.seed(kind, "sha-reject");
        reject_metadata(
            &mut fx.session(),
            kind,
            RejectMetadataRequest {
                intake_id: id,
                reason: "wrong source file".to_string(),
            },
        )
        .expect("reject");
        let review = fx
            .catalog_of(kind)
            .review(id, kind)
            .expect("review")
            .expect("present");
        assert_eq!(review.status, bookrack_catalog::STATUS_REJECTED);
        // The reason lives on the audit row; the review note is untouched.
        assert_eq!(review.notes, None);
        let book_root_id = PartitionIdx::new(id).root().get();
        let audit = fx
            .catalog_of(kind)
            .metadata_audit_for_node(book_root_id)
            .expect("audit");
        assert!(audit.iter().any(|r| r.action == "reject"));
    }
}

#[tokio::test]
async fn reopen_returns_an_approved_review_to_pending_and_records_a_reopen_row() {
    let fx = Fixture::build().await;
    for kind in KINDS {
        let id = fx.seed(kind, "sha-reopen");
        approve_metadata(
            &mut fx.session(),
            kind,
            ApproveMetadataRequest {
                intake_id: id,
                reason: None,
            },
        )
        .expect("approve");
        reopen_review(
            &mut fx.session(),
            kind,
            ReopenReviewRequest {
                intake_id: id,
                reason: Some("the title page disagrees".to_string()),
            },
        )
        .expect("reopen");
        let review = fx
            .catalog_of(kind)
            .review(id, kind)
            .expect("review")
            .expect("present");
        assert_eq!(review.status, bookrack_catalog::STATUS_PENDING, "{kind:?}");
        assert_eq!(review.notes, None, "{kind:?}");

        let reopen = fx
            .audit_rows(kind, id)
            .into_iter()
            .find(|r| r.action == "reopen")
            .unwrap_or_else(|| panic!("{kind:?}: no reopen audit row"));
        assert_eq!(
            reopen.reason.as_deref(),
            Some("the title page disagrees"),
            "{kind:?}"
        );
    }
}

#[tokio::test]
async fn status_flips_preserve_the_ingest_audit_note() {
    let fx = Fixture::build().await;
    for kind in KINDS {
        let id = fx.seed(kind, "sha-preserve-notes");
        fx.catalog_of(kind)
            .upsert_review(
                &bookrack_catalog::NewReview::new(
                    id,
                    kind,
                    "bookrack-ingest:default",
                    bookrack_catalog::STATUS_PENDING,
                )
                .notes("audit verdict=needs_work, flagged: publisher, year"),
            )
            .expect("ingest review");

        approve_metadata(
            &mut fx.session(),
            kind,
            ApproveMetadataRequest {
                intake_id: id,
                reason: Some("verified against the source".to_string()),
            },
        )
        .expect("approve");

        let review = fx
            .catalog_of(kind)
            .review(id, kind)
            .expect("review")
            .expect("present");
        assert_eq!(review.status, bookrack_catalog::STATUS_APPROVED);
        assert_eq!(
            review.notes.as_deref(),
            Some("audit verdict=needs_work, flagged: publisher, year")
        );
    }
}

#[tokio::test]
async fn write_ops_reject_unknown_intake_ids() {
    let fx = Fixture::build().await;
    for kind in KINDS {
        let err = set_metadata_field(
            &mut fx.session(),
            kind,
            SetMetadataFieldRequest {
                intake_id: 999,
                field: "title".to_string(),
                value: "X".to_string(),
                reason: None,
                confirmed: false,
            },
        )
        .expect_err("error");
        assert!(matches!(
            err,
            bookrack_ops::OpsError::IntakeNotFound { intake_id: 999, kind: k } if k == kind
        ));
        let err = clear_metadata_field(
            &mut fx.session(),
            kind,
            ClearMetadataFieldRequest {
                intake_id: 999,
                field: "title".to_string(),
                reason: None,
            },
        )
        .expect_err("error");
        assert!(matches!(
            err,
            bookrack_ops::OpsError::IntakeNotFound { intake_id: 999, kind: k } if k == kind
        ));
        let err = acknowledge_metadata_gap(
            &mut fx.session(),
            kind,
            AcknowledgeMetadataGapRequest {
                intake_id: 999,
                reason: "r".to_string(),
            },
        )
        .expect_err("error");
        assert!(matches!(
            err,
            bookrack_ops::OpsError::IntakeNotFound { intake_id: 999, kind: k } if k == kind
        ));
        let err = approve_metadata(
            &mut fx.session(),
            kind,
            ApproveMetadataRequest {
                intake_id: 999,
                reason: None,
            },
        )
        .expect_err("error");
        assert!(matches!(
            err,
            bookrack_ops::OpsError::IntakeNotFound { intake_id: 999, kind: k } if k == kind
        ));
        let err = reject_metadata(
            &mut fx.session(),
            kind,
            RejectMetadataRequest {
                intake_id: 999,
                reason: "r".to_string(),
            },
        )
        .expect_err("error");
        assert!(matches!(
            err,
            bookrack_ops::OpsError::IntakeNotFound { intake_id: 999, kind: k } if k == kind
        ));
    }
}

/// A write refused over an id reaches the caller worded for the kind it
/// addressed: an intake the catalog does not hold takes one summary for
/// every kind and a hint listing that kind's items, and a contributor
/// row the item does not own is refused under the item's own noun.
#[tokio::test]
async fn refusals_are_worded_for_the_addressed_kind() {
    let fx = Fixture::build().await;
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
        let err = set_metadata_field(
            &mut fx.session(),
            kind,
            SetMetadataFieldRequest {
                intake_id: 999,
                field: "title".to_string(),
                value: "X".to_string(),
                reason: None,
                confirmed: false,
            },
        )
        .expect_err("unknown intake");
        let problem = bookrack_ops::error_class::from_ops(&err).problem;
        assert_eq!(
            problem.summary, "no intake registered for id 999",
            "{kind:?}"
        );
        assert_eq!(problem.data.hint.as_deref(), Some(list), "{kind:?}");

        let owner = fx.seed(kind, "sha-worded-owner");
        let bystander = fx.seed(kind, "sha-worded-bystander");
        let added = add_contributor(
            &mut fx.session(),
            kind,
            AddContributorRequest {
                intake_id: owner,
                role: "author".to_string(),
                name: "Alex Sample".to_string(),
                nationality: None,
                family: Some("Sample".to_string()),
                given: Some("Alex".to_string()),
                orcid: None,
                reason: None,
            },
        )
        .expect("add contributor");
        let err = remove_contributor(
            &mut fx.session(),
            kind,
            RemoveContributorRequest {
                intake_id: bystander,
                contributor_id: added.contributor_id,
                reason: None,
            },
        )
        .expect_err("a row on another item");
        let summary = bookrack_ops::error_class::from_ops(&err).problem.summary;
        assert_eq!(
            summary,
            format!(
                "no contributor row {} on {noun} {bystander}",
                added.contributor_id
            ),
            "{kind:?}"
        );
        assert!(!summary.contains(other), "{kind:?}: {summary}");
    }
}

/// A re-audit and an audit-trail read of an id the catalog does not
/// hold report the kind the call addressed, which is what the refusal
/// lists the items of.
#[tokio::test]
async fn reaudit_and_audit_trail_refusals_carry_the_addressed_kind() {
    let fx = Fixture::build().await;
    let unknown = || ReauditMetadataRequest { intake_id: 999 };
    // One statement per write: the fixture holds one session at a time.
    let book_reaudit = reaudit_metadata(
        &mut fx.session(),
        unknown(),
        &AuditData::default_data(),
        &AuditProfile::default(),
    )
    .map(|_| ());
    let paper_reaudit = reaudit_metadata(
        &mut fx.session(),
        unknown(),
        &PaperAuditData::default_data(),
        &PaperAuditProfile::default_profile(),
    )
    .map(|_| ());
    let refusals = [
        ("book reaudit", ItemKind::Book, book_reaudit),
        ("paper reaudit", ItemKind::Paper, paper_reaudit),
        (
            "book audit trail",
            ItemKind::Book,
            show_audit_trail(fx.ops(), &Caller::cli(), 999).map(|_| ()),
        ),
        (
            "paper audit trail",
            ItemKind::Paper,
            show_paper_audit_trail(fx.ops(), &Caller::cli(), 999).map(|_| ()),
        ),
    ];
    for (what, kind, result) in refusals {
        assert!(
            matches!(
                result,
                Err(OpsError::IntakeNotFound { intake_id: 999, kind: k }) if k == kind
            ),
            "{what}: {result:?}"
        );
    }
}

#[tokio::test]
async fn cli_and_mcp_writes_are_distinguishable_by_actor_kind() {
    // A CLI session should write `actor_kind = human`, an MCP session
    // should write `actor_kind = llm`, with the matching `actor_detail`
    // on each. The pair of rows lets the audit trail tell the two
    // surfaces apart.
    let fx = Fixture::build().await;
    for kind in KINDS {
        let id_cli = fx.seed(kind, "sha-cli");
        set_metadata_field(
            &mut fx.session_as(Caller::cli()),
            kind,
            SetMetadataFieldRequest {
                intake_id: id_cli,
                field: "title".to_string(),
                value: "From CLI".to_string(),
                reason: None,
                confirmed: false,
            },
        )
        .expect("cli set");
        let cli_row = fx
            .catalog_of(kind)
            .metadata_audit_for_node(PartitionIdx::new(id_cli).root().get())
            .expect("audit")
            .into_iter()
            .find(|r| r.action == "update")
            .expect("update row");
        assert_eq!(cli_row.actor_kind.as_str(), "human");
        assert_eq!(cli_row.actor_detail.as_deref(), Some("cli"));

        let id_mcp = fx.seed(kind, "sha-mcp");
        set_metadata_field(
            &mut fx.session_as(Caller::mcp()),
            kind,
            SetMetadataFieldRequest {
                intake_id: id_mcp,
                field: "title".to_string(),
                value: "From MCP".to_string(),
                reason: None,
                confirmed: false,
            },
        )
        .expect("mcp set");
        let mcp_row = fx
            .catalog_of(kind)
            .metadata_audit_for_node(PartitionIdx::new(id_mcp).root().get())
            .expect("audit")
            .into_iter()
            .find(|r| r.action == "update")
            .expect("update row");
        assert_eq!(mcp_row.actor_kind.as_str(), "llm");
        assert_eq!(mcp_row.actor_detail.as_deref(), Some("mcp"));
    }
}

#[tokio::test]
async fn the_session_caller_labels_the_audit_row_the_call_row_and_the_outcome() {
    // The fixture's `Ops` is shared and names no caller: the write's
    // audit row, its call row, and the reported outcome all carry the
    // session's own.
    let fx = Fixture::build().await;
    for kind in KINDS {
        let id = fx.seed(kind, "sha-session-caller");
        let outcome = set_metadata_field(
            &mut fx.session_as(Caller::control_plane()),
            kind,
            SetMetadataFieldRequest {
                intake_id: id,
                field: "title".to_string(),
                value: "From the control plane".to_string(),
                reason: None,
                confirmed: false,
            },
        )
        .expect("set");
        assert_eq!(outcome.actor_kind, "human");
        assert_eq!(outcome.actor_detail.as_deref(), Some("control_plane"));

        let catalog = fx.catalog_of(kind);
        let row = catalog
            .metadata_audit_for_node(PartitionIdx::new(id).root().get())
            .expect("audit")
            .into_iter()
            .find(|r| r.action == "update")
            .expect("update row");
        assert_eq!(row.actor_kind.as_str(), "human");
        assert_eq!(row.actor_detail.as_deref(), Some("control_plane"));

        let tool = match kind {
            ItemKind::Paper => "papers.metadata.set",
            _ => "library.metadata.set",
        };
        let sources: Vec<String> = fx
            .catalog()
            .tool_calls_for_tool(tool)
            .expect("call rows")
            .into_iter()
            .map(|c| c.source)
            .collect();
        assert_eq!(sources, ["control_plane"]);
    }
}

#[tokio::test]
async fn the_audit_trail_reads_cli_and_control_plane_rows_back_as_written() {
    // A library curated over the control socket before and after the
    // surface was renamed holds both values for it. The trail reports
    // each row with the attribution it was written under.
    let fx = Fixture::build().await;
    let id = fx.seed_intake("sha-two-labels");
    for (caller, value) in [
        (Caller::cli(), "Written as cli"),
        (Caller::control_plane(), "Written as control_plane"),
    ] {
        set_metadata_field(
            &mut fx.session_as(caller),
            ItemKind::Book,
            SetMetadataFieldRequest {
                intake_id: id,
                field: "title".to_string(),
                value: value.to_string(),
                reason: None,
                confirmed: false,
            },
        )
        .expect("set");
    }

    let trail = show_audit_trail(fx.ops(), &Caller::cli(), id).expect("trail");
    let rows: Vec<(&str, Option<&str>, Option<&str>)> = trail
        .iter()
        .map(|e| {
            (
                e.actor_kind.as_str(),
                e.actor_detail.as_deref(),
                e.new_value.as_deref(),
            )
        })
        .collect();
    assert_eq!(
        rows,
        [
            ("human", Some("cli"), Some("Written as cli")),
            (
                "human",
                Some("control_plane"),
                Some("Written as control_plane")
            ),
        ]
    );
}

#[tokio::test]
async fn show_book_lists_active_overrides_with_their_curation_trail() {
    let fx = Fixture::build().await;
    let id = fx.seed_intake("sha-override-visibility");
    let mut base = NewPublicationAttrs::new(id, ItemKind::Book);
    base.title = Some("Base Title".to_string());
    fx.catalog().upsert_publication_attrs(&base).expect("base");

    let detail = show_book(fx.ops(), &Caller::cli(), id).expect("show before");
    assert!(detail.overrides.is_empty());

    set_metadata_field(
        &mut fx.session(),
        ItemKind::Book,
        SetMetadataFieldRequest {
            intake_id: id,
            field: "title".to_string(),
            value: "Curated Title".to_string(),
            reason: Some("matches the title page".to_string()),
            confirmed: false,
        },
    )
    .expect("set");

    let detail = show_book(fx.ops(), &Caller::cli(), id).expect("show after set");
    assert_eq!(detail.overrides.len(), 1);
    let entry = &detail.overrides[0];
    assert_eq!(entry.field, "title");
    assert_eq!(entry.value.as_deref(), Some("Curated Title"));
    assert_eq!(entry.curated_by, "human");
    assert_eq!(
        detail.effective_biblio.get("title").map(String::as_str),
        Some("Curated Title")
    );

    clear_metadata_field(
        &mut fx.session(),
        ItemKind::Book,
        ClearMetadataFieldRequest {
            intake_id: id,
            field: "title".to_string(),
            reason: None,
        },
    )
    .expect("clear");
    let detail = show_book(fx.ops(), &Caller::cli(), id).expect("show after clear");
    assert!(detail.overrides.is_empty());
    assert_eq!(
        detail.effective_biblio.get("title").map(String::as_str),
        Some("Base Title")
    );
}

#[tokio::test]
async fn contributor_add_makes_the_book_findable_by_name() {
    let fx = Fixture::build().await;
    let id = fx.seed_intake("sha-contrib-add");

    let outcome = add_contributor(
        &mut fx.session(),
        ItemKind::Book,
        AddContributorRequest {
            intake_id: id,
            role: "author".to_string(),
            name: "A Missing Author".to_string(),
            nationality: None,
            family: None,
            given: None,
            orcid: None,
            reason: Some("OPF creator element is empty".to_string()),
        },
    )
    .expect("add");

    let detail = show_book(fx.ops(), &Caller::cli(), id).expect("show");
    let entry = detail
        .contributors
        .iter()
        .find(|c| c.name == "A Missing Author")
        .expect("contributor listed");
    assert_eq!(entry.contributor_id, outcome.contributor_id);
    assert_eq!(entry.role, "author");
    assert_eq!(entry.origin, "user");

    let filter = bookrack_ops::dto::BookFilter {
        contributor_name: Some("A Missing Author".to_string()),
        ..Default::default()
    };
    let found = find_books(fx.ops(), &Caller::cli(), filter, 10, 0).expect("find");
    assert!(found.books.iter().any(|b| b.intake_id == id));

    let audit = fx
        .catalog()
        .metadata_audit_for_node(PartitionIdx::new(id).root().get())
        .expect("audit");
    let row = audit
        .iter()
        .find(|r| r.table_name == "node_contributors" && r.action == "insert")
        .expect("insert row");
    assert_eq!(row.new_value.as_deref(), Some("A Missing Author"));
    assert_eq!(row.reason.as_deref(), Some("OPF creator element is empty"));
}

#[tokio::test]
async fn contributor_add_rejects_an_unknown_role() {
    let fx = Fixture::build().await;
    let id = fx.seed_intake("sha-contrib-role");
    let err = add_contributor(
        &mut fx.session(),
        ItemKind::Book,
        AddContributorRequest {
            intake_id: id,
            role: "narrator".to_string(),
            name: "Somebody".to_string(),
            nationality: None,
            family: None,
            given: None,
            orcid: None,
            reason: None,
        },
    )
    .expect_err("unknown role must be rejected");
    assert!(matches!(
        &err,
        bookrack_ops::OpsError::UnknownContributorRole { role } if role == "narrator"
    ));
    assert!(
        err.to_string().contains("author"),
        "error lists the role set"
    );
}

#[tokio::test]
async fn contributor_remove_strips_a_wrong_extracted_attribution() {
    let fx = Fixture::build().await;
    let id = fx.seed_intake("sha-contrib-remove");
    let wrong_id = fx
        .catalog()
        .add_contributor(&bookrack_catalog::NewContributor::new(
            id,
            ItemKind::Book,
            "author",
            0,
            "extracted",
            "An Ebook Packager",
        ))
        .expect("seed extracted contributor");

    let outcome = remove_contributor(
        &mut fx.session(),
        ItemKind::Book,
        RemoveContributorRequest {
            intake_id: id,
            contributor_id: wrong_id,
            reason: Some("packager credit, not an author".to_string()),
        },
    )
    .expect("remove");
    assert!(outcome.changed);

    let detail = show_book(fx.ops(), &Caller::cli(), id).expect("show");
    assert!(detail.contributors.is_empty());

    let audit = fx
        .catalog()
        .metadata_audit_for_node(PartitionIdx::new(id).root().get())
        .expect("audit");
    let row = audit
        .iter()
        .find(|r| r.table_name == "node_contributors" && r.action == "delete")
        .expect("delete row");
    assert_eq!(row.old_value.as_deref(), Some("An Ebook Packager"));
    assert_eq!(
        row.reason.as_deref(),
        Some("packager credit, not an author")
    );

    let err = remove_contributor(
        &mut fx.session(),
        ItemKind::Book,
        RemoveContributorRequest {
            intake_id: id,
            contributor_id: wrong_id,
            reason: None,
        },
    )
    .expect_err("already removed");
    assert!(matches!(
        err,
        bookrack_ops::OpsError::ContributorNotFound {
            kind: ItemKind::Book,
            ..
        }
    ));
}

#[tokio::test]
async fn void_suppresses_the_extracted_value_until_cleared() {
    let fx = Fixture::build().await;
    let id = fx.seed_intake("sha-void");
    let mut base = NewPublicationAttrs::new(id, ItemKind::Book);
    base.publisher = Some("Wrong Publisher".to_string());
    fx.catalog().upsert_publication_attrs(&base).expect("base");

    let outcome = void_metadata_field(
        &mut fx.session(),
        ItemKind::Book,
        VoidMetadataFieldRequest {
            intake_id: id,
            field: "publisher".to_string(),
            reason: Some("extracted value is not a publisher".to_string()),
        },
    )
    .expect("void");
    assert!(outcome.changed);

    let effective = fx
        .catalog()
        .effective_publication_attrs(id, ItemKind::Book)
        .expect("effective");
    assert!(effective.get("publisher").is_none());

    let detail = show_book(fx.ops(), &Caller::cli(), id).expect("show");
    let entry = detail
        .overrides
        .iter()
        .find(|o| o.field == "publisher")
        .expect("tombstone entry");
    assert!(entry.value.is_none());

    let audit = fx
        .catalog()
        .metadata_audit_for_node(PartitionIdx::new(id).root().get())
        .expect("audit");
    let row = audit.iter().find(|r| r.action == "void").expect("void row");
    assert_eq!(row.old_value.as_deref(), Some("Wrong Publisher"));
    assert!(row.new_value.is_none());
    assert_eq!(
        row.reason.as_deref(),
        Some("extracted value is not a publisher")
    );

    let cleared = clear_metadata_field(
        &mut fx.session(),
        ItemKind::Book,
        ClearMetadataFieldRequest {
            intake_id: id,
            field: "publisher".to_string(),
            reason: None,
        },
    )
    .expect("clear");
    assert!(cleared.changed);
    let effective = fx
        .catalog()
        .effective_publication_attrs(id, ItemKind::Book)
        .expect("effective");
    assert_eq!(effective.get("publisher"), Some("Wrong Publisher"));
}

#[tokio::test]
async fn void_rejects_a_field_name_outside_the_editable_set() {
    let fx = Fixture::build().await;
    let id = fx.seed_intake("sha-void-unknown");
    for field in ["tittle", "confidence"] {
        let err = void_metadata_field(
            &mut fx.session(),
            ItemKind::Book,
            VoidMetadataFieldRequest {
                intake_id: id,
                field: field.to_string(),
                reason: None,
            },
        )
        .expect_err("unknown field must be rejected");
        assert!(matches!(
            err,
            bookrack_ops::OpsError::UnknownMetadataField { .. }
        ));
    }
}

#[tokio::test]
async fn set_rejects_a_field_name_outside_the_editable_set() {
    // A typo ("tittle") and a pipeline-owned bookkeeping column
    // ("confidence") are both rejected before anything is written: no
    // override row, no audit row.
    let fx = Fixture::build().await;
    let id = fx.seed_intake("sha-unknown-set");
    for field in ["tittle", "confidence"] {
        let err = set_metadata_field(
            &mut fx.session(),
            ItemKind::Book,
            SetMetadataFieldRequest {
                intake_id: id,
                field: field.to_string(),
                value: "x".to_string(),
                reason: None,
                confirmed: false,
            },
        )
        .expect_err("unknown field must be rejected");
        assert!(matches!(
            &err,
            bookrack_ops::OpsError::UnknownMetadataField { field: f, .. } if f == field
        ));
        assert!(
            err.to_string().contains("title"),
            "error lists the editable set"
        );
    }
    let effective = fx
        .catalog()
        .effective_publication_attrs(id, ItemKind::Book)
        .expect("effective");
    assert!(effective.get("tittle").is_none());
    let audit = fx
        .catalog()
        .metadata_audit_for_node(PartitionIdx::new(id).root().get())
        .expect("audit");
    assert!(audit.is_empty(), "a rejected set leaves no audit row");
}

#[tokio::test]
async fn clear_rejects_an_unknown_field_with_no_override_row() {
    let fx = Fixture::build().await;
    let id = fx.seed_intake("sha-unknown-clear");
    let err = clear_metadata_field(
        &mut fx.session(),
        ItemKind::Book,
        ClearMetadataFieldRequest {
            intake_id: id,
            field: "tittle".to_string(),
            reason: None,
        },
    )
    .expect_err("unknown field with nothing to clear must be rejected");
    assert!(matches!(
        err,
        bookrack_ops::OpsError::UnknownMetadataField { .. }
    ));
}

#[tokio::test]
async fn clear_removes_a_stale_override_with_an_unknown_field_name() {
    // Override rows that predate field validation must stay removable:
    // when a row with the unknown key exists, clear takes it out and
    // audits the delete instead of rejecting the name.
    let fx = Fixture::build().await;
    let id = fx.seed_intake("sha-stale-clear");
    fx.catalog()
        .set_override(&NewOverride::new(
            id,
            ItemKind::Book,
            "tittle",
            Some("A Typo'd Title".to_string()),
            "human",
        ))
        .expect("seed stale override");

    let outcome = clear_metadata_field(
        &mut fx.session(),
        ItemKind::Book,
        ClearMetadataFieldRequest {
            intake_id: id,
            field: "tittle".to_string(),
            reason: None,
        },
    )
    .expect("stale override must be clearable");
    assert!(outcome.changed);

    let effective = fx
        .catalog()
        .effective_publication_attrs(id, ItemKind::Book)
        .expect("effective");
    assert!(effective.get("tittle").is_none());
}

#[tokio::test]
async fn a_metadata_write_on_a_behind_catalog_backs_it_up_before_migrating() {
    use bookrack_catalog::fixtures;

    let fx = Fixture::build().await;
    let id = fx.seed_intake("sha-behind");
    fixtures::step_back_one_version(&fx.catalog_db);
    let behind = fixtures::CURRENT_VERSION - 1;

    set_metadata_field(
        &mut fx.session(),
        ItemKind::Book,
        SetMetadataFieldRequest {
            intake_id: id,
            field: "title".to_string(),
            value: "A New Title".to_string(),
            reason: None,
            confirmed: false,
        },
    )
    .expect("the write migrates the catalog and lands");
    assert_eq!(
        fixtures::user_version(&fx.catalog_db),
        fixtures::CURRENT_VERSION
    );

    let suffix = format!("-from-v{behind}.bak");
    let backups: Vec<String> = std::fs::read_dir(&fx.backup_dir)
        .map(|entries| {
            entries
                .filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    assert!(
        backups
            .iter()
            .any(|name| name.starts_with("catalog-") && name.ends_with(&suffix)),
        "a populated catalog was migrated with no snapshot; backup dir holds {backups:?}",
    );
}

/// The daemon shares one library handle across surfaces, and each
/// surface opens its write session with its own caller. Two edits of
/// one item on that one handle — one per surface — must be told apart
/// in the trail.
///
/// Asserting only "not human" would pass on a handler that hard-coded
/// any single string, so the assertion is that the two rows *differ*.
#[tokio::test]
async fn two_surfaces_editing_one_item_are_distinguishable_in_the_trail() {
    let fx = Fixture::build().await;
    for kind in KINDS {
        let intake_id = fx.seed(kind, "sha-attribution");

        let direct = set_metadata_field(
            &mut fx.session_as(Caller::cli()),
            kind,
            SetMetadataFieldRequest {
                intake_id,
                field: "title".to_string(),
                value: "Edited from the CLI".to_string(),
                reason: None,
                confirmed: false,
            },
        )
        .expect("set in a CLI session");

        let hosted = set_metadata_field(
            &mut fx.session_as(Caller::mcp()),
            kind,
            SetMetadataFieldRequest {
                intake_id,
                field: "title".to_string(),
                value: "Edited from MCP".to_string(),
                reason: None,
                confirmed: false,
            },
        )
        .expect("set in an MCP session");

        assert_ne!(
            direct.actor_kind, hosted.actor_kind,
            "the two surfaces must not report the same actor kind"
        );

        let rows = fx.audit_rows(kind, intake_id);
        assert_eq!(rows.len(), 2, "each edit appends its own row");
        assert_ne!(
            rows[0].actor_kind, rows[1].actor_kind,
            "the trail must tell the two surfaces apart, not just the return value"
        );
        assert_eq!(rows[0].actor_detail.as_deref(), Some("cli"));
        assert_eq!(rows[1].actor_detail.as_deref(), Some("mcp"));
    }
}

/// The reason a curator supplies reaches the audit row, and the row
/// carries the value the edit replaced.
#[tokio::test]
async fn an_edit_records_its_reason_and_the_value_it_replaced() {
    let fx = Fixture::build().await;
    for kind in KINDS {
        let intake_id = fx.seed(kind, "sha-reason-replaced");

        for (value, reason) in [
            ("First", "the extracted title was the running header"),
            ("Second", "checked against the published version"),
        ] {
            set_metadata_field(
                &mut fx.session(),
                kind,
                SetMetadataFieldRequest {
                    intake_id,
                    field: "title".to_string(),
                    value: value.to_string(),
                    reason: Some(reason.to_string()),
                    confirmed: false,
                },
            )
            .expect("set");
        }

        let rows = fx.audit_rows(kind, intake_id);
        assert_eq!(rows.len(), 2);
        assert_eq!(
            rows[0].reason.as_deref(),
            Some("the extracted title was the running header")
        );
        assert_eq!(rows[1].old_value.as_deref(), Some("First"));
        assert_eq!(rows[1].new_value.as_deref(), Some("Second"));
    }
}

/// A field outside the paper editable set is refused, and the refusal
/// names the paper set rather than the book one — `isbn` is editable on
/// a book and is not a paper column, so a message listing it would send
/// the caller at a write this surface refuses.
#[tokio::test]
async fn an_unknown_paper_field_is_refused_and_names_the_paper_set() {
    let fx = Fixture::build().await;
    let intake_id = fx.seed(ItemKind::Paper, "sha-field");

    let err = set_metadata_field(
        &mut fx.session(),
        ItemKind::Paper,
        SetMetadataFieldRequest {
            intake_id,
            field: "isbn".to_string(),
            value: "irrelevant".to_string(),
            reason: None,
            confirmed: false,
        },
    )
    .expect_err("isbn is not a paper field");
    assert!(matches!(err, OpsError::UnknownMetadataField { .. }));
    let message = err.to_string();
    assert!(
        message.contains("container_title"),
        "the message must list the paper set: {message}"
    );
    assert!(
        !message.contains("isbn, "),
        "the message must not offer a book-only field as a repair: {message}"
    );
    assert!(
        fx.audit_rows(ItemKind::Paper, intake_id).is_empty(),
        "a refused field must not leave an audit row"
    );
}

/// Removing a contributor by surrogate id is bounded by the item the
/// caller named: the id alone addresses a row anywhere in the catalog.
#[tokio::test]
async fn removing_a_contributor_is_bounded_by_the_item_that_owns_it() {
    let fx = Fixture::build().await;
    for kind in KINDS {
        let owner = fx.seed(kind, "sha-owner");
        let bystander = fx.seed(kind, "sha-bystander");

        let added = add_contributor(
            &mut fx.session(),
            kind,
            AddContributorRequest {
                intake_id: owner,
                role: "author".to_string(),
                name: "Alex Sample".to_string(),
                nationality: None,
                family: Some("Sample".to_string()),
                given: Some("Alex".to_string()),
                orcid: None,
                reason: None,
            },
        )
        .expect("add contributor");

        let err = remove_contributor(
            &mut fx.session(),
            kind,
            RemoveContributorRequest {
                intake_id: bystander,
                contributor_id: added.contributor_id,
                reason: None,
            },
        )
        .expect_err("a row on another item must not be removable");
        assert!(matches!(err, OpsError::ContributorNotFound { kind: k, .. } if k == kind));

        assert_eq!(
            fx.catalog_of(kind)
                .contributors_for_address(owner, kind)
                .expect("read contributors")
                .len(),
            1,
            "the refused removal must leave the row in place"
        );

        // The same call against the owning item succeeds, so the
        // refusal above is the ownership check and not a broken lookup.
        let outcome = remove_contributor(
            &mut fx.session(),
            kind,
            RemoveContributorRequest {
                intake_id: owner,
                contributor_id: added.contributor_id,
                reason: Some("wrong attribution".to_string()),
            },
        )
        .expect("the owning item may remove its own row");
        assert!(outcome.changed);
    }
}

/// A contributor added after a removal takes the next free ordinal, so
/// the insert does not collide on the UNIQUE key.
#[tokio::test]
async fn a_contributor_added_after_a_removal_takes_the_next_free_ordinal() {
    let fx = Fixture::build().await;
    for kind in KINDS {
        let intake_id = fx.seed(kind, "sha-ordinal");

        let catalog = fx.catalog_of(kind);
        let mut ids = Vec::new();
        for (ordinal, name) in [(0, "a"), (1, "b"), (2, "c")] {
            ids.push(
                catalog
                    .add_contributor(&NewContributor::new(
                        intake_id, kind, "author", ordinal, "user", name,
                    ))
                    .expect("seed contributor"),
            );
        }
        remove_contributor(
            &mut fx.session(),
            kind,
            RemoveContributorRequest {
                intake_id,
                contributor_id: ids[0],
                reason: None,
            },
        )
        .expect("remove the first row");

        add_contributor(
            &mut fx.session(),
            kind,
            AddContributorRequest {
                intake_id,
                role: "author".to_string(),
                name: "d".to_string(),
                nationality: None,
                family: None,
                given: None,
                orcid: None,
                reason: None,
            },
        )
        .expect("add after remove must not collide on the UNIQUE key");
    }
}

/// A contributor attribution records the fields of its kind's shape on
/// its call row: a book's nationality, a paper's name parts and ORCID,
/// and neither the other's. The call row of either kind lands in the
/// book catalog, under the kind's own tool name.
#[tokio::test]
async fn a_contributor_call_row_records_the_fields_of_its_kind() {
    let fx = Fixture::build().await;
    for (kind, tool, keys) in [
        (
            ItemKind::Book,
            "library.metadata.contributor_add",
            ["intake_id", "name", "nationality", "reason", "role"].as_slice(),
        ),
        (
            ItemKind::Paper,
            "papers.metadata.contributor_add",
            [
                "family",
                "given",
                "intake_id",
                "name",
                "orcid",
                "reason",
                "role",
            ]
            .as_slice(),
        ),
    ] {
        let intake_id = fx.seed(kind, "sha-call-args");
        add_contributor(
            &mut fx.session(),
            kind,
            AddContributorRequest {
                intake_id,
                role: "author".to_string(),
                name: "Gil Sample".to_string(),
                nationality: Some("UK".to_string()),
                family: Some("Sample".to_string()),
                given: Some("Gil".to_string()),
                orcid: Some("0000-0002-1825-0097".to_string()),
                reason: None,
            },
        )
        .expect("add contributor");

        let rows = fx.catalog().tool_calls_for_tool(tool).expect("call rows");
        assert_eq!(rows.len(), 1, "{kind:?}: one call row under {tool}");
        let args: serde_json::Value =
            serde_json::from_str(rows[0].args.as_deref().expect("args")).expect("args JSON");
        let recorded: Vec<&str> = args
            .as_object()
            .expect("an object")
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(recorded, keys, "{kind:?}");
    }
}
