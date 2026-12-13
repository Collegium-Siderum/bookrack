// SPDX-License-Identifier: Apache-2.0

//! Metadata curation writes for books and papers: override edits,
//! contributor attribution, re-audits, and review-status transitions.
//!
//! Each op takes the kind of the item it writes. Every op runs inside a
//! write session: it opens that kind's catalog read-write through
//! [`Catalog::open_for_write`], which takes a backup before a migration
//! runs, applies its change, and appends one
//! [`bookrack_catalog::MetadataAudit`] row stamped with the session's
//! [`crate::Caller`], so edits from different surfaces are
//! distinguishable by `actor_kind` / `actor_detail` in the audit trail.
//! The call itself is recorded under a tool name of the kind's own
//! namespace: `library.metadata.*` for a book, `papers.metadata.*` for a
//! paper.
//!
//! What differs between the kinds is the catalog, the editable fields
//! ([`EDITABLE_FIELDS`] for a book, the narrower
//! [`PAPER_EDITABLE_FIELDS`] for a paper), and the shape of a
//! contributor: a book's may carry a nationality, a paper's the name
//! parts and ORCID a citation needs.

use std::path::Path;

use bookrack_catalog::{
    CONTRIBUTOR_ROLES, Catalog, EDITABLE_FIELDS, NewContributor, NewOverride, NodeContributor,
    STATUS_ACKNOWLEDGED, STATUS_APPROVED, STATUS_PENDING, STATUS_REJECTED,
};
use bookrack_core::ItemKind;
use bookrack_embed::Embedder;

use crate::Ops;
use crate::OpsError;
use crate::Result;
use crate::dto::writes::{
    AcknowledgeMetadataGapRequest, AddContributorOutcome, AddContributorRequest,
    ApproveMetadataRequest, ClearMetadataFieldRequest, ReauditMetadataRequest, ReauditOutcome,
    RejectMetadataRequest, RemoveContributorRequest, ReopenReviewRequest, SetMetadataFieldRequest,
    VoidMetadataFieldRequest, WriteOutcome,
};
use crate::pipeline::reaudit::KindAudit;
use crate::recorder::record_call_with_caller_sync;
use crate::write_session::WriteSession;
use crate::writes::{build_audit, require_intake, write_outcome, write_review_status_inner};

/// Fields a paper's curation accepts under [`set_metadata_field`] and
/// [`void_metadata_field`].
///
/// A strict subset of [`bookrack_catalog::EDITABLE_FIELDS`]: the paper
/// pipeline stores no `isbn`, `edition`, or `pub_place`, and an
/// override on a column the paper effective view never reads would be
/// invisible to every consumer, the audit included.
pub const PAPER_EDITABLE_FIELDS: &[&str] = &[
    "title",
    "subtitle",
    "publisher",
    "year",
    "language",
    "series",
    "doi",
    "arxiv_id",
    "issn",
    "container_title",
    "abstract_text",
    "csl_type",
];

/// The two kinds that carry a curated record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Side {
    Book,
    Paper,
}

/// One curation write, as the call recorder names it.
#[derive(Debug, Clone, Copy)]
enum Verb {
    Set,
    Clear,
    Void,
    Reaudit,
    ContributorAdd,
    ContributorRemove,
    Ack,
    Approve,
    Reject,
    Reopen,
}

impl Side {
    /// The side `kind` names. A reference book's entries are edited
    /// through the reference overlay, not here.
    fn of(kind: ItemKind) -> Result<Side> {
        match kind {
            ItemKind::Book => Ok(Side::Book),
            ItemKind::Paper => Ok(Side::Paper),
            ItemKind::Reference => Err(OpsError::Other(eyre::eyre!(
                "a reference entry carries no curated record"
            ))),
        }
    }

    /// The fields [`set_metadata_field`] and [`void_metadata_field`]
    /// accept on this side.
    fn editable_fields(self) -> &'static [&'static str] {
        match self {
            Side::Book => EDITABLE_FIELDS,
            Side::Paper => PAPER_EDITABLE_FIELDS,
        }
    }

    /// The tool name the call row of `verb` is recorded under.
    fn tool(self, verb: Verb) -> &'static str {
        match (self, verb) {
            (Side::Book, Verb::Set) => "library.metadata.set",
            (Side::Book, Verb::Clear) => "library.metadata.clear",
            (Side::Book, Verb::Void) => "library.metadata.void",
            (Side::Book, Verb::Reaudit) => "library.metadata.reaudit",
            (Side::Book, Verb::ContributorAdd) => "library.metadata.contributor_add",
            (Side::Book, Verb::ContributorRemove) => "library.metadata.contributor_remove",
            (Side::Book, Verb::Ack) => "library.metadata.ack",
            (Side::Book, Verb::Approve) => "library.metadata.approve",
            (Side::Book, Verb::Reject) => "library.metadata.reject",
            (Side::Book, Verb::Reopen) => "library.metadata.reopen",
            (Side::Paper, Verb::Set) => "papers.metadata.set",
            (Side::Paper, Verb::Clear) => "papers.metadata.clear",
            (Side::Paper, Verb::Void) => "papers.metadata.void",
            (Side::Paper, Verb::Reaudit) => "papers.metadata.reaudit",
            (Side::Paper, Verb::ContributorAdd) => "papers.metadata.contributor_add",
            (Side::Paper, Verb::ContributorRemove) => "papers.metadata.contributor_remove",
            (Side::Paper, Verb::Ack) => "papers.metadata.ack",
            (Side::Paper, Verb::Approve) => "papers.metadata.approve",
            (Side::Paper, Verb::Reject) => "papers.metadata.reject",
            (Side::Paper, Verb::Reopen) => "papers.metadata.reopen",
        }
    }

    /// This side's catalog on `ops`. A paper's is
    /// [`OpsError::PapersBackendNotConfigured`] on a handle built
    /// without a papers backend.
    fn catalog_db<E: Embedder>(self, ops: &Ops<E>) -> Result<&Path> {
        match self {
            Side::Book => Ok(ops.catalog_db()),
            Side::Paper => ops
                .papers_catalog_db()
                .ok_or(OpsError::PapersBackendNotConfigured),
        }
    }

    /// Refuse a field outside this side's editable set, naming the set.
    fn require_editable(self, field: &str) -> Result<()> {
        let editable = self.editable_fields();
        if !editable.contains(&field) {
            return Err(OpsError::UnknownMetadataField {
                field: field.to_string(),
                editable: editable.iter().map(|f| f.to_string()).collect(),
            });
        }
        Ok(())
    }
}

/// Open `side`'s catalog read-write.
fn open_catalog_for_write<E: Embedder>(ops: &Ops<E>, side: Side) -> Result<Catalog> {
    Ok(Catalog::open_for_write(
        side.catalog_db(ops)?,
        ops.backup_dir(),
    )?)
}

/// Set an override on one bibliographic field of a book or paper root,
/// writing the audit row that records the change. The field must be
/// one of the kind's editable fields; an unknown name is rejected
/// before anything is written.
pub fn set_metadata_field<E: Embedder>(
    session: &mut WriteSession<E>,
    kind: ItemKind,
    req: SetMetadataFieldRequest,
) -> Result<WriteOutcome> {
    let side = Side::of(kind)?;
    let ops = session.ops();
    let caller = session.caller();
    let args = serde_json::json!({
        "intake_id": req.intake_id,
        "field": req.field,
        "value": req.value,
        "reason": req.reason,
        "confirmed": req.confirmed,
    });
    record_call_with_caller_sync!(ops, caller, side.tool(Verb::Set), args, {
        side.require_editable(&req.field)?;
        let catalog = open_catalog_for_write(ops, side)?;
        require_intake(&catalog, kind, req.intake_id)?;

        let effective = catalog.effective_publication_attrs(req.intake_id, kind)?;
        let old_value = effective.get(&req.field).map(str::to_string);

        catalog.set_override(
            &NewOverride::new(
                req.intake_id,
                kind,
                req.field.clone(),
                Some(req.value.clone()),
                caller.actor_kind.as_str(),
            )
            .confirmed(req.confirmed),
        )?;

        let audit = build_audit(
            caller,
            "node_publication_attrs",
            "update",
            Some(req.intake_id),
            Some(req.field.clone()),
            old_value,
            Some(req.value.clone()),
            req.reason.clone(),
        );
        let audit_id = catalog.record_metadata_audit(&audit)?;

        Ok(write_outcome(caller, audit_id, true))
    })
}

/// Remove an override on one field, reverting to the extracted value.
///
/// The field name is looser here than on [`set_metadata_field`]: a name
/// outside the kind's editable fields is accepted when an override row
/// with that key exists — rows that predate validation must stay
/// removable — and rejected when there is nothing to remove.
pub fn clear_metadata_field<E: Embedder>(
    session: &mut WriteSession<E>,
    kind: ItemKind,
    req: ClearMetadataFieldRequest,
) -> Result<WriteOutcome> {
    let side = Side::of(kind)?;
    let ops = session.ops();
    let caller = session.caller();
    let args = serde_json::json!({
        "intake_id": req.intake_id,
        "field": req.field,
        "reason": req.reason,
    });
    record_call_with_caller_sync!(ops, caller, side.tool(Verb::Clear), args, {
        let catalog = open_catalog_for_write(ops, side)?;
        require_intake(&catalog, kind, req.intake_id)?;

        let effective = catalog.effective_publication_attrs(req.intake_id, kind)?;
        let old_value = effective.get(&req.field).map(str::to_string);

        let existed = catalog.clear_override(req.intake_id, kind, &req.field)?;
        if !existed {
            side.require_editable(&req.field)?;
        }

        // Audit either way: the trail records that someone tried.
        let audit = build_audit(
            caller,
            "node_publication_attrs",
            "delete",
            Some(req.intake_id),
            Some(req.field),
            if existed { old_value } else { None },
            None,
            req.reason,
        );
        let audit_id = catalog.record_metadata_audit(&audit)?;

        Ok(write_outcome(caller, audit_id, existed))
    })
}

/// Suppress one field's extracted value without supplying a
/// replacement: writes a NULL override (a tombstone), so the field has
/// no effective value until a correct one is set. For the case where
/// the extracted value is known to be wrong and no right value is at
/// hand. The field must be one of the kind's editable fields;
/// [`clear_metadata_field`] removes the tombstone and restores the
/// extracted value.
pub fn void_metadata_field<E: Embedder>(
    session: &mut WriteSession<E>,
    kind: ItemKind,
    req: VoidMetadataFieldRequest,
) -> Result<WriteOutcome> {
    let side = Side::of(kind)?;
    let ops = session.ops();
    let caller = session.caller();
    let args = serde_json::json!({
        "intake_id": req.intake_id,
        "field": req.field,
        "reason": req.reason,
    });
    record_call_with_caller_sync!(ops, caller, side.tool(Verb::Void), args, {
        side.require_editable(&req.field)?;
        let catalog = open_catalog_for_write(ops, side)?;
        require_intake(&catalog, kind, req.intake_id)?;

        let effective = catalog.effective_publication_attrs(req.intake_id, kind)?;
        let old_value = effective.get(&req.field).map(str::to_string);

        catalog.set_override(&NewOverride::new(
            req.intake_id,
            kind,
            req.field.clone(),
            None,
            caller.actor_kind.as_str(),
        ))?;

        // `changed` reflects the effective view: voiding a field that
        // already had no effective value still records the tombstone
        // (it suppresses what a future rebuild would re-extract) but
        // changed nothing visible.
        let changed = old_value.is_some();
        let audit = build_audit(
            caller,
            "node_publication_attrs",
            "void",
            Some(req.intake_id),
            Some(req.field),
            old_value,
            None,
            req.reason,
        );
        let audit_id = catalog.record_metadata_audit(&audit)?;

        Ok(write_outcome(caller, audit_id, changed))
    })
}

/// Next free ordinal for a curator-added contributor in `role`.
///
/// The `(intake_id, scope, role, ordinal, origin)` UNIQUE key on
/// `node_contributors` makes any `existing.len()`-based formula unsafe
/// once a row in `role` has been removed: with `[0, 1, 2]` and `0`
/// gone, the length is still `2`, so the next insert would collide on
/// `ordinal = 2`.
fn next_contributor_ordinal(existing: &[NodeContributor], role: &str) -> i64 {
    existing
        .iter()
        .filter(|c| c.role == role)
        .map(|c| c.ordinal)
        .max()
        .map_or(0, |m| m + 1)
}

/// Attribute a contributor to a book or paper root with
/// `origin = "user"`, appended after the role's existing contributors.
/// The role must be one of [`CONTRIBUTOR_ROLES`]. User-origin rows
/// survive a re-ingest: the pipeline's contributor refresh replaces
/// only extracted rows.
///
/// The call row records the fields of the kind's own shape: the
/// nationality for a book, the name parts and ORCID for a paper.
pub fn add_contributor<E: Embedder>(
    session: &mut WriteSession<E>,
    kind: ItemKind,
    req: AddContributorRequest,
) -> Result<AddContributorOutcome> {
    let side = Side::of(kind)?;
    let ops = session.ops();
    let caller = session.caller();
    let args = match side {
        Side::Book => serde_json::json!({
            "intake_id": req.intake_id,
            "role": req.role,
            "name": req.name,
            "nationality": req.nationality,
            "reason": req.reason,
        }),
        Side::Paper => serde_json::json!({
            "intake_id": req.intake_id,
            "role": req.role,
            "name": req.name,
            "family": req.family,
            "given": req.given,
            "orcid": req.orcid,
            "reason": req.reason,
        }),
    };
    record_call_with_caller_sync!(ops, caller, side.tool(Verb::ContributorAdd), args, {
        if !CONTRIBUTOR_ROLES.contains(&req.role.as_str()) {
            return Err(OpsError::UnknownContributorRole { role: req.role });
        }
        let name = req.name.trim();
        if name.is_empty() {
            return Err(OpsError::Other(eyre::eyre!(
                "contributor name must not be empty"
            )));
        }
        let catalog = open_catalog_for_write(ops, side)?;
        require_intake(&catalog, kind, req.intake_id)?;

        let existing = catalog.contributors_for_address(req.intake_id, kind)?;
        let ordinal = next_contributor_ordinal(&existing, &req.role);

        let mut new = NewContributor::new(req.intake_id, kind, &req.role, ordinal, "user", name);
        if let Some(nationality) = req.nationality.as_deref() {
            new = new.nationality(nationality);
        }
        if let Some(family) = req.family.as_deref() {
            new = new.family(family);
        }
        if let Some(given) = req.given.as_deref() {
            new = new.given(given);
        }
        if let Some(orcid) = req.orcid.as_deref() {
            new = new.orcid(orcid);
        }
        let contributor_id = catalog.add_contributor(&new)?;

        let audit = build_audit(
            caller,
            "node_contributors",
            "insert",
            Some(req.intake_id),
            Some(req.role.clone()),
            None,
            Some(name.to_string()),
            req.reason,
        );
        let audit_id = catalog.record_metadata_audit(&audit)?;

        Ok(AddContributorOutcome {
            contributor_id,
            write: write_outcome(caller, audit_id, true),
        })
    })
}

/// Remove one contributor row by its surrogate id, whatever its origin
/// — removing a wrong extracted attribution (e.g. an ebook packager
/// credited as the author) is the point. The row must belong to the
/// named item: the id alone addresses a row anywhere in the catalog. A
/// forced re-ingest re-seeds extracted rows, so a removal of one may
/// need repeating after it; user-origin rows are unaffected.
pub fn remove_contributor<E: Embedder>(
    session: &mut WriteSession<E>,
    kind: ItemKind,
    req: RemoveContributorRequest,
) -> Result<WriteOutcome> {
    let side = Side::of(kind)?;
    let ops = session.ops();
    let caller = session.caller();
    let args = serde_json::json!({
        "intake_id": req.intake_id,
        "contributor_id": req.contributor_id,
        "reason": req.reason,
    });
    record_call_with_caller_sync!(ops, caller, side.tool(Verb::ContributorRemove), args, {
        let catalog = open_catalog_for_write(ops, side)?;
        require_intake(&catalog, kind, req.intake_id)?;

        let existing = catalog.contributors_for_address(req.intake_id, kind)?;
        let Some(row) = existing
            .into_iter()
            .find(|c| c.contributor_id == req.contributor_id)
        else {
            return Err(OpsError::ContributorNotFound {
                contributor_id: req.contributor_id,
                intake_id: req.intake_id,
                kind,
            });
        };

        let removed = catalog.remove_contributor(req.contributor_id)?;

        let audit = build_audit(
            caller,
            "node_contributors",
            "delete",
            Some(req.intake_id),
            Some(row.role),
            Some(row.name),
            None,
            req.reason,
        );
        let audit_id = catalog.record_metadata_audit(&audit)?;

        Ok(write_outcome(caller, audit_id, removed))
    })
}

/// Re-run the metadata plausibility audit for one item of `P`'s kind
/// from its cached extraction envelope, refreshing what the kind keeps
/// of the judgement so it reflects the current effective metadata
/// (overrides included). The review status is untouched: the audit is
/// machine plausibility, review is human (or LLM) confirmation.
///
/// No `metadata_audit` row is written. That table records curation
/// edits, and the review queue and the audit trail both read it on
/// that understanding; a recomputation is not an edit.
pub fn reaudit_metadata<E, P>(
    session: &mut WriteSession<E>,
    req: ReauditMetadataRequest,
    audit_data: &P::Data,
    audit_profile: &P,
) -> Result<ReauditOutcome>
where
    E: Embedder,
    P: KindAudit,
    P::Error: std::error::Error + Send + Sync + 'static,
{
    let side = Side::of(P::KIND)?;
    let ops = session.ops();
    let caller = session.caller();
    let args = serde_json::json!({ "intake_id": req.intake_id });
    record_call_with_caller_sync!(ops, caller, side.tool(Verb::Reaudit), args, {
        let catalog = open_catalog_for_write(ops, side)?;
        let outcome = crate::pipeline::reaudit::reaudit_item(
            &catalog,
            req.intake_id,
            audit_profile,
            audit_data,
        )
        .map_err(|e| match P::unknown_intake(&e) {
            Some(intake_id) => OpsError::IntakeNotFound {
                intake_id,
                kind: P::KIND,
            },
            None => OpsError::Other(eyre::Report::new(e)),
        })?;
        Ok(ReauditOutcome {
            intake_id: outcome.intake_id,
            previous_verdict: outcome.previous_verdict,
            previous_confidence: outcome.previous_confidence,
            verdict: outcome.verdict,
            confidence: outcome.confidence,
        })
    })
}

/// Acknowledge a metadata gap: leaves the audit verdict alone but flips
/// the review row to `acknowledged` with a recorded reason.
pub fn acknowledge_metadata_gap<E: Embedder>(
    session: &mut WriteSession<E>,
    kind: ItemKind,
    req: AcknowledgeMetadataGapRequest,
) -> Result<WriteOutcome> {
    review(
        session,
        kind,
        Verb::Ack,
        req.intake_id,
        STATUS_ACKNOWLEDGED,
        "acknowledge_gate",
        Some(req.reason),
    )
}

/// Approve the record. The audit verdict is unchanged; the review row
/// is flipped to `approved`. The reason lands on the audit row only:
/// `node_reviews.notes` (the ingest audit's note) stays in place.
pub fn approve_metadata<E: Embedder>(
    session: &mut WriteSession<E>,
    kind: ItemKind,
    req: ApproveMetadataRequest,
) -> Result<WriteOutcome> {
    review(
        session,
        kind,
        Verb::Approve,
        req.intake_id,
        STATUS_APPROVED,
        "approve",
        req.reason,
    )
}

/// Reject the item. Pipeline rows stay in place so downstream consumers
/// can filter on `rejected`. The reason lands on the audit row only:
/// `node_reviews.notes` (the ingest audit's note) stays in place.
pub fn reject_metadata<E: Embedder>(
    session: &mut WriteSession<E>,
    kind: ItemKind,
    req: RejectMetadataRequest,
) -> Result<WriteOutcome> {
    review(
        session,
        kind,
        Verb::Reject,
        req.intake_id,
        STATUS_REJECTED,
        "reject",
        Some(req.reason),
    )
}

/// Return the review row to `pending`, so the item is on the review
/// queue again. The audit verdict is unchanged; the reason lands on
/// the audit row only.
pub fn reopen_review<E: Embedder>(
    session: &mut WriteSession<E>,
    kind: ItemKind,
    req: ReopenReviewRequest,
) -> Result<WriteOutcome> {
    review(
        session,
        kind,
        Verb::Reopen,
        req.intake_id,
        STATUS_PENDING,
        "reopen",
        req.reason,
    )
}

/// Move one item's review row to `status`, recording the call under
/// `verb`'s tool name.
fn review<E: Embedder>(
    session: &mut WriteSession<E>,
    kind: ItemKind,
    verb: Verb,
    intake_id: i64,
    status: &'static str,
    action: &'static str,
    reason: Option<String>,
) -> Result<WriteOutcome> {
    let side = Side::of(kind)?;
    let ops = session.ops();
    let caller = session.caller();
    let args = serde_json::json!({
        "intake_id": intake_id,
        "reason": reason,
    });
    record_call_with_caller_sync!(ops, caller, side.tool(verb), args, {
        let catalog = open_catalog_for_write(ops, side)?;
        write_review_status_inner(caller, &catalog, kind, intake_id, status, action, reason)
    })
}

#[cfg(test)]
mod tests {
    use bookrack_catalog::{Catalog, NewContributor, NodeContributor};
    use bookrack_core::ItemKind;

    use super::{PAPER_EDITABLE_FIELDS, next_contributor_ordinal};

    /// Every field the paper side accepts must name a real
    /// effective-attrs field, or the stored override is invisible to
    /// every effective-view consumer (including the audit).
    #[test]
    fn paper_editable_fields_are_a_subset_of_the_catalog_editable_set() {
        for field in PAPER_EDITABLE_FIELDS {
            assert!(
                bookrack_catalog::EDITABLE_FIELDS.contains(field),
                "{field} is not a catalog editable field",
            );
        }
    }

    /// End-to-end against a catalog, for each kind: insert three author
    /// rows in (0, 1, 2), remove the one at `ordinal = 0`, then add a
    /// fourth. An `existing.len()` formula picks `ordinal = 2` (the
    /// new length) and the insert fails on the UNIQUE key; the
    /// max-plus-one formula picks `ordinal = 3` and the insert
    /// succeeds.
    #[test]
    fn add_after_remove_does_not_collide_with_surviving_ordinal() {
        for kind in [ItemKind::Book, ItemKind::Paper] {
            let catalog = Catalog::open_in_memory().expect("open in-memory catalog");
            let intake = 1_i64;
            let role = "author";
            let origin = "user";

            let mut ids = Vec::with_capacity(3);
            for (ord, name) in [(0, "a"), (1, "b"), (2, "c")] {
                let id = catalog
                    .add_contributor(&NewContributor::new(intake, kind, role, ord, origin, name))
                    .expect("seed contributor");
                ids.push(id);
            }

            assert!(
                catalog.remove_contributor(ids[0]).expect("remove ord=0"),
                "remove must report a deleted row"
            );

            let existing = catalog
                .contributors_for_address(intake, kind)
                .expect("read existing");
            let ordinal = next_contributor_ordinal(&existing, role);
            assert_eq!(ordinal, 3, "next ordinal must be max(1, 2) + 1");

            catalog
                .add_contributor(&NewContributor::new(
                    intake, kind, role, ordinal, origin, "d",
                ))
                .expect("add after remove must not collide on the UNIQUE key");
        }
    }

    #[test]
    fn next_ordinal_is_scoped_to_the_role_and_starts_at_zero() {
        let rows = |specs: &[(&str, i64)]| -> Vec<NodeContributor> {
            specs
                .iter()
                .map(|(role, ordinal)| NodeContributor {
                    contributor_id: 0,
                    intake_id: 0,
                    scope: ItemKind::Paper.as_scope_str().to_string(),
                    role: (*role).to_string(),
                    ordinal: *ordinal,
                    origin: "user".to_string(),
                    name: "x".to_string(),
                    nationality: None,
                    inheritable: true,
                    family: None,
                    given: None,
                    orcid: None,
                })
                .collect()
        };
        let existing = rows(&[("author", 0), ("author", 1), ("editor", 5), ("editor", 7)]);
        assert_eq!(next_contributor_ordinal(&existing, "author"), 2);
        assert_eq!(next_contributor_ordinal(&existing, "editor"), 8);
        assert_eq!(next_contributor_ordinal(&existing, "translator"), 0);
    }
}
