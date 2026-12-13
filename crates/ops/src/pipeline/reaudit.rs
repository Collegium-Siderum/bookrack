// SPDX-License-Identifier: Apache-2.0

//! Offline metadata re-audit, for books and papers: re-run the
//! plausibility audit against an item's current effective metadata,
//! using the extraction cached in its intake-store envelope.
//!
//! No source file is re-extracted and nothing bibliographic is written:
//! the base attrs, the contributors, the overrides, and the review
//! status all stay as they are. What is written is the judgement. For
//! either kind that is the `confidence` / `audit_verdict` rollup on
//! `node_publication_attrs` and one pipeline-audit row; a paper also
//! keeps the `node_paper_audit` projection row and the report JSON in
//! its review row's `notes`. So after correcting fields through the
//! metadata write surface, every read surface catches up with the
//! corrections instead of reporting the ingest-time outcome forever.
//!
//! [`build_audit_report`] runs the same computation with no write at
//! all, for read surfaces that need the per-field grades, flags, and
//! hints rather than the two-scalar rollup.
//!
//! The kind is the audit profile's type: [`KindAudit`] is implemented
//! for the book's [`AuditProfile`] and the paper's
//! [`PaperAuditProfile`], and carries what differs between the two —
//! the audit itself, its report, the kind's pipeline error, the run-id
//! prefix of the trail row, and what is stored beyond the rollup.

use std::path::Path;
use std::time::Instant;

use bookrack_catalog::{Catalog, CatalogError, EffectiveAttrs, Intake};
use bookrack_core::{ItemKind, PartitionIdx};
use bookrack_extract::Extraction;
use bookrack_extract::envelope::{self, EnvelopeError};
use bookrack_metadata::paper::{
    PaperAuditData, PaperAuditInput, PaperAuditProfile, PaperReport, PaperVerdict, audit_paper,
    csl_type_token,
};
use bookrack_metadata::{AuditData, AuditProfile, MetadataReport, Verdict};

use crate::pipeline::book::{self, IngestError, maintenance_run_id};
use crate::pipeline::common::trail::audit_as;
use crate::pipeline::paper::{self, GleanError, audit::paper_report_to_audit_row};

/// What one [`reaudit_item`] call computed and stored.
#[derive(Debug, Clone)]
pub struct ReauditOutcome {
    /// The item that was re-audited.
    pub intake_id: i64,
    /// The stored verdict before this re-audit, if any.
    pub previous_verdict: Option<String>,
    /// The stored confidence before this re-audit, if any.
    pub previous_confidence: Option<String>,
    /// The verdict this re-audit computed and stored.
    pub verdict: String,
    /// The confidence this re-audit computed and stored.
    pub confidence: String,
}

/// Why an item cannot be audited from its cached extraction. Each
/// kind's pipeline error has a variant of the same name for each case.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unauditable {
    /// No intake row has the id.
    UnknownIntake(i64),
    /// The intake has no readable intake-store envelope, so its cached
    /// extraction cannot be loaded without re-extracting the source.
    MissingEnvelope(i64),
    /// The envelope names a different source hash than the registry
    /// row, so its cached extraction cannot be trusted.
    EnvelopeMismatch(i64),
}

impl From<Unauditable> for IngestError {
    fn from(reason: Unauditable) -> Self {
        match reason {
            Unauditable::UnknownIntake(id) => IngestError::UnknownIntake(id),
            Unauditable::MissingEnvelope(id) => IngestError::MissingEnvelope(id),
            Unauditable::EnvelopeMismatch(id) => IngestError::EnvelopeMismatch(id),
        }
    }
}

impl From<Unauditable> for GleanError {
    fn from(reason: Unauditable) -> Self {
        match reason {
            Unauditable::UnknownIntake(id) => GleanError::UnknownIntake(id),
            Unauditable::MissingEnvelope(id) => GleanError::MissingEnvelope(id),
            Unauditable::EnvelopeMismatch(id) => GleanError::EnvelopeMismatch(id),
        }
    }
}

/// What an audit grades: one intake's effective metadata next to the
/// extraction its envelope caches.
pub struct AuditSubject<'a> {
    /// The catalog the intake is registered in.
    pub catalog: &'a Catalog,
    /// The intake under audit.
    pub intake: &'a Intake,
    /// The extraction read back from the intake's envelope.
    pub extraction: &'a Extraction,
    /// The base attrs merged with the curator's overrides.
    pub effective: &'a EffectiveAttrs,
    /// The source file's stem, when it describes the item.
    pub source_stem: Option<&'a str>,
}

/// The `confidence` / `audit_verdict` rollup a judgement leaves on
/// `node_publication_attrs`, as stored tokens.
pub struct Rollup {
    /// The confidence token.
    pub confidence: String,
    /// The verdict token.
    pub verdict: String,
    /// Whether the verdict is clean; the trail row records `ok` for a
    /// clean verdict and `partial` otherwise.
    pub clean: bool,
}

/// One kind's half of a metadata re-audit, implemented on the kind's
/// audit profile.
pub trait KindAudit {
    /// The kind whose catalog rows the audit reads and writes.
    const KIND: ItemKind;
    /// Prefix of the run id the trail row is written under. A
    /// per-item re-audit stays out of the `pipeline_runs` registry,
    /// which records whole-library passes; the id lives in
    /// `item_pipeline_audit`'s own namespace.
    const RUN_PREFIX: &'static str;
    /// The data set the profile grades with.
    type Data;
    /// What the audit returns for one item.
    type Report;
    /// The kind's pipeline error, which callers classify by its type.
    type Error: From<CatalogError> + From<EnvelopeError> + From<Unauditable>;

    /// The intake id `error` reports as unknown, when it is the error
    /// [`Unauditable::UnknownIntake`] converts into.
    fn unknown_intake(error: &Self::Error) -> Option<i64>;

    /// Grade the subject's effective metadata against its extraction.
    fn grade(
        &self,
        data: &Self::Data,
        subject: &AuditSubject<'_>,
    ) -> Result<Self::Report, Self::Error>;

    /// The rollup the report leaves on `node_publication_attrs`.
    fn rollup(report: &Self::Report) -> Rollup;

    /// The trail row's `metric_summary`.
    fn metric_summary(report: &Self::Report) -> String;

    /// Store what the kind keeps of a judgement beyond the rollup.
    /// `extractor_version` is the one recorded in the envelope the audit
    /// read, not the running binary's: the judgement is about that
    /// extraction.
    fn store(
        &self,
        catalog: &Catalog,
        intake_id: i64,
        report: &Self::Report,
        extractor_version: &str,
    ) -> Result<(), Self::Error>;
}

/// The book's audit stores the rollup only.
impl KindAudit for AuditProfile {
    const KIND: ItemKind = ItemKind::Book;
    const RUN_PREFIX: &'static str = "reaudit";
    type Data = AuditData;
    type Report = MetadataReport;
    type Error = IngestError;

    fn unknown_intake(error: &IngestError) -> Option<i64> {
        match error {
            IngestError::UnknownIntake(id) => Some(*id),
            _ => None,
        }
    }

    fn grade(&self, data: &AuditData, subject: &AuditSubject<'_>) -> book::Result<MetadataReport> {
        let extraction = subject.extraction;
        let origins = book::field_origins(subject.catalog, subject.intake.intake_id)?;
        let toc_stats = book::toc_stats(extraction, &self.toc_shape);
        let sample = book::body_sample(extraction);
        let input = bookrack_metadata::AuditInput {
            biblio: &extraction.biblio,
            provenance: &extraction.provenance,
            effective: subject.effective,
            toc_stats: &toc_stats,
            body_sample: &sample,
            total_blocks: extraction.blocks.len(),
            source_stem: subject.source_stem,
            data,
            origins,
        };
        Ok(bookrack_metadata::audit(&input, self))
    }

    fn rollup(report: &MetadataReport) -> Rollup {
        Rollup {
            confidence: report.confidence.as_str().to_string(),
            verdict: report.verdict.as_token().to_string(),
            clean: report.verdict == Verdict::Clean,
        }
    }

    fn metric_summary(report: &MetadataReport) -> String {
        book::audit_metric_summary(report)
    }

    fn store(&self, _: &Catalog, _: i64, _: &MetadataReport, _: &str) -> book::Result<()> {
        Ok(())
    }
}

/// The paper's audit also stores the projection row and the review
/// notes.
impl KindAudit for PaperAuditProfile {
    const KIND: ItemKind = ItemKind::Paper;
    const RUN_PREFIX: &'static str = "glean-reaudit";
    type Data = PaperAuditData;
    type Report = PaperReport;
    type Error = GleanError;

    fn unknown_intake(error: &GleanError) -> Option<i64> {
        match error {
            GleanError::UnknownIntake(id) => Some(*id),
            _ => None,
        }
    }

    fn grade(
        &self,
        data: &PaperAuditData,
        subject: &AuditSubject<'_>,
    ) -> paper::Result<PaperReport> {
        let extraction = subject.extraction;
        let body_sample = paper::paper_body_sample(&extraction.blocks);
        let input = PaperAuditInput {
            biblio: &extraction.biblio,
            provenance: &extraction.provenance,
            effective: subject.effective,
            body_sample: &body_sample,
            source_stem: subject.source_stem,
        };
        Ok(audit_paper(&input, self, data))
    }

    fn rollup(report: &PaperReport) -> Rollup {
        Rollup {
            confidence: report.confidence.as_token().to_string(),
            verdict: report.verdict.as_token().to_string(),
            clean: report.verdict == PaperVerdict::Clean,
        }
    }

    fn metric_summary(report: &PaperReport) -> String {
        format!(
            r#"{{"verdict":"{}","confidence":"{}","fields":{}}}"#,
            report.verdict.as_token(),
            report.confidence.as_token(),
            report.fields.len(),
        )
    }

    /// Write the whole `node_paper_audit` projection row and the report
    /// JSON in the review row's `notes`.
    ///
    /// The projection row's `pipeline_run_id` is always NULL: a per-item
    /// re-audit does not open a `pipeline_runs` row, and neither reusing
    /// the run that first judged the paper — the judgement is not that
    /// run's — nor minting an id no run registry holds would be true.
    ///
    /// The notes refresh goes through [`Catalog::update_review_notes`]
    /// rather than an upsert precisely so a re-audit cannot walk an
    /// `approved` row back to `pending`.
    fn store(
        &self,
        catalog: &Catalog,
        intake_id: i64,
        report: &PaperReport,
        extractor_version: &str,
    ) -> paper::Result<()> {
        let audited_at = catalog.now_iso()?;
        let row = paper_report_to_audit_row(
            report,
            intake_id,
            ItemKind::Paper.as_scope_str(),
            self,
            report.csl_type.map(csl_type_token),
            &audited_at,
            extractor_version,
            None,
        );
        catalog.upsert_node_paper_audit(&row)?;
        catalog.update_review_notes(intake_id, ItemKind::Paper, &report.to_json())?;
        Ok(())
    }
}

/// Re-run the metadata audit for one item from its cached extraction
/// and store the judgement: the rollup and one trail row for either
/// kind, and whatever [`KindAudit::store`] keeps for the kind.
///
/// The audit grades the *effective* metadata — base attrs merged with
/// the curator's overrides — against the same extraction-time signals
/// the ingest audit used, read back from the envelope. Fails with the
/// kind's [`Unauditable`] variant when no intake has the id, when the
/// intake has no readable envelope, or when the envelope belongs to a
/// different source file.
///
/// A failed write of the judgement propagates, unlike the ingest path,
/// where an audit-row failure is a warning that must not roll back an
/// ingest. This verb's entire product is the recomputed judgement:
/// reporting success while the read surfaces still show the old one is
/// the exact disagreement it exists to end. The trail row is
/// best-effort, as every pipeline-audit row is.
pub fn reaudit_item<P: KindAudit>(
    catalog: &Catalog,
    intake_id: i64,
    profile: &P,
    data: &P::Data,
) -> Result<ReauditOutcome, P::Error> {
    let intake = catalog
        .intake_by_id(intake_id)?
        .ok_or(Unauditable::UnknownIntake(intake_id))?;

    let root_id = PartitionIdx::new(intake_id).root().get();
    let started = Instant::now();
    let run_id = maintenance_run_id(P::RUN_PREFIX);

    let previous = catalog.publication_attrs(intake_id, P::KIND)?;
    let previous_verdict = previous.as_ref().and_then(|a| a.audit_verdict.clone());
    let previous_confidence = previous.as_ref().and_then(|a| a.confidence.clone());

    let audited = audit_intake(catalog, &intake, profile, data)?;
    let rollup = P::rollup(&audited.report);
    catalog.update_audit_rollup(intake_id, P::KIND, &rollup.confidence, &rollup.verdict)?;
    profile.store(
        catalog,
        intake_id,
        &audited.report,
        &audited.extractor_version,
    )?;

    let outcome = if rollup.clean { "ok" } else { "partial" };
    audit_as(
        catalog,
        "reaudit",
        &run_id,
        &intake.source_sha256,
        Some(root_id),
        "metadata",
        "audit",
        outcome,
        started,
        Some(P::metric_summary(&audited.report)),
        None,
    );

    Ok(ReauditOutcome {
        intake_id,
        previous_verdict,
        previous_confidence,
        verdict: rollup.verdict,
        confidence: rollup.confidence,
    })
}

/// Rebuild the metadata audit report for one item from its cached
/// extraction, with no write-back: the rollup, the review row, the
/// projection, and the pipeline trail all stay as they are.
///
/// Grades the same *effective* metadata view as [`reaudit_item`] and
/// fails the same ways.
pub fn build_audit_report<P: KindAudit>(
    catalog: &Catalog,
    intake_id: i64,
    profile: &P,
    data: &P::Data,
) -> Result<P::Report, P::Error> {
    let intake = catalog
        .intake_by_id(intake_id)?
        .ok_or(Unauditable::UnknownIntake(intake_id))?;
    Ok(audit_intake(catalog, &intake, profile, data)?.report)
}

/// One audit of one intake, with the extractor version recorded in the
/// envelope it read.
struct Audited<R> {
    report: R,
    extractor_version: String,
}

/// Audit one intake's effective metadata against its cached extraction
/// envelope: read and verify the envelope, gather the effective view,
/// and run the kind's audit.
fn audit_intake<P: KindAudit>(
    catalog: &Catalog,
    intake: &Intake,
    profile: &P,
    data: &P::Data,
) -> Result<Audited<P::Report>, P::Error> {
    let intake_id = intake.intake_id;
    let stored_path = intake
        .stored_path
        .as_deref()
        .ok_or(Unauditable::MissingEnvelope(intake_id))?;
    let envelope = match envelope::read_envelope_with_fallback(Path::new(stored_path)) {
        Ok(env) => env,
        Err(EnvelopeError::Io(_)) => return Err(Unauditable::MissingEnvelope(intake_id).into()),
        Err(e) => return Err(e.into()),
    };
    if envelope.source_sha256 != intake.source_sha256 {
        return Err(Unauditable::EnvelopeMismatch(intake_id).into());
    }

    let effective = catalog.effective_publication_attrs(intake_id, P::KIND)?;
    // A rule row's `original_path` is the rule file, whose name does
    // not describe the item: the audit is offered no stem for it.
    let source_stem = intake
        .original_path
        .as_deref()
        .filter(|_| intake.adapter.as_deref() != Some(bookrack_extract::rule::ADAPTER))
        .and_then(|p| Path::new(p).file_stem())
        .map(|s| s.to_string_lossy().into_owned());
    let subject = AuditSubject {
        catalog,
        intake,
        extraction: &envelope.extraction,
        effective: &effective,
        source_stem: source_stem.as_deref(),
    };
    Ok(Audited {
        report: profile.grade(data, &subject)?,
        extractor_version: envelope.extraction.provenance.extractor_version.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    use bookrack_catalog::{NewIntake, NewOverride, NewPublicationAttrs};
    use bookrack_extract::envelope::{envelope_filename, write_envelope};
    use bookrack_extract::{
        Biblio, Block, BlockKind, Contributor, ContributorRole, CslType, Provenance, SkippedUnit,
        TextLayerQuality, Toc,
    };
    use tempfile::TempDir;

    /// One kind's fixture for the tests both kinds run.
    trait Fixture: KindAudit + Sized {
        /// The profile and data the kind's tests grade with.
        fn rules() -> (Self, Self::Data);
        /// Register an intake for `sha` with a cached envelope in `dir`.
        fn seed(catalog: &mut Catalog, dir: &Path, sha: &str) -> i64;
        /// The case `err` is, when it is one of the cases every kind
        /// refuses.
        fn unauditable(err: &Self::Error) -> Option<Unauditable>;
        /// The run-id prefix of the kind's trail rows.
        fn trail_prefix() -> &'static str;
    }

    impl Fixture for AuditProfile {
        fn rules() -> (Self, AuditData) {
            (AuditProfile::default(), AuditData::default_data())
        }
        fn seed(catalog: &mut Catalog, dir: &Path, sha: &str) -> i64 {
            seed_book(catalog, dir, sha)
        }
        fn unauditable(err: &IngestError) -> Option<Unauditable> {
            match err {
                IngestError::UnknownIntake(id) => Some(Unauditable::UnknownIntake(*id)),
                IngestError::MissingEnvelope(id) => Some(Unauditable::MissingEnvelope(*id)),
                IngestError::EnvelopeMismatch(id) => Some(Unauditable::EnvelopeMismatch(*id)),
                _ => None,
            }
        }
        fn trail_prefix() -> &'static str {
            "reaudit-"
        }
    }

    impl Fixture for PaperAuditProfile {
        fn rules() -> (Self, PaperAuditData) {
            (
                PaperAuditProfile::default_profile(),
                PaperAuditData::default_data(),
            )
        }
        fn seed(catalog: &mut Catalog, dir: &Path, sha: &str) -> i64 {
            seed_paper_with_sha(catalog, dir, Some("10.5555/example"), sha).0
        }
        fn unauditable(err: &GleanError) -> Option<Unauditable> {
            match err {
                GleanError::UnknownIntake(id) => Some(Unauditable::UnknownIntake(*id)),
                GleanError::MissingEnvelope(id) => Some(Unauditable::MissingEnvelope(*id)),
                GleanError::EnvelopeMismatch(id) => Some(Unauditable::EnvelopeMismatch(*id)),
                _ => None,
            }
        }
        fn trail_prefix() -> &'static str {
            "glean-reaudit-"
        }
    }

    fn book_extraction() -> Extraction {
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
                    text: "Some sample prose for the audit body sample.".into(),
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

    fn seed_book(catalog: &mut Catalog, books_dir: &Path, sha: &str) -> i64 {
        let intake_id = catalog
            .register_intake(
                ItemKind::Book,
                &NewIntake::new(sha.to_string()).format("txt").byte_size(1),
            )
            .expect("register")
            .intake()
            .intake_id;
        let path = books_dir.join(envelope_filename(ItemKind::Book, intake_id));
        write_envelope(&path, &book_extraction(), intake_id, sha).expect("write envelope");
        catalog
            .set_stored_path(ItemKind::Book, intake_id, &path.to_string_lossy())
            .expect("stored path");
        intake_id
    }

    fn paper_extraction(doi: Option<&str>) -> Extraction {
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
                contributors: vec![Contributor {
                    name: "First Author".to_string(),
                    role: ContributorRole::Author,
                    family: Some("Author".to_string()),
                    given: Some("First".to_string()),
                    orcid: None,
                }],
                doi: doi.map(|s| s.to_string()),
                arxiv_id: Some("0000.00001".to_string()),
                issn: None,
                container_title: Some("Proceedings of the Synthetic Conference".to_string()),
                abstract_text: Some(
                    "This synthetic abstract describes a deliberately fictional study \
                     of test spaces. We introduce a placeholder method, evaluate it on \
                     invented data, and report results that exist only to give the \
                     extraction pipeline a realistically shaped abstract to carry \
                     through its stages."
                        .to_string(),
                ),
                csl_type: Some(CslType::PaperConference),
            },
            blocks: vec![Block {
                kind: BlockKind::Body,
                text: "Body sample for language signal".to_string(),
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

    fn seed_paper(
        catalog: &mut Catalog,
        dir: &Path,
        doi: Option<&str>,
    ) -> (i64, std::path::PathBuf) {
        seed_paper_with_sha(catalog, dir, doi, "deadbeef")
    }

    fn seed_paper_with_sha(
        catalog: &mut Catalog,
        dir: &Path,
        doi: Option<&str>,
        sha: &str,
    ) -> (i64, std::path::PathBuf) {
        let extraction = paper_extraction(doi);
        let sha = sha.to_string();
        let intake = catalog
            .register_intake(
                ItemKind::Paper,
                &NewIntake::new(sha.clone()).format("pdf".to_string()),
            )
            .expect("register intake");
        let intake_id = intake.intake().intake_id;
        let envelope_path = dir.join(envelope_filename(ItemKind::Paper, intake_id));
        write_envelope(&envelope_path, &extraction, intake_id, &sha).expect("write envelope");
        catalog
            .set_stored_path(ItemKind::Paper, intake_id, &envelope_path.to_string_lossy())
            .expect("set stored path");
        let mut attrs = NewPublicationAttrs::new(intake_id, ItemKind::Paper);
        attrs.title = extraction.biblio.title.clone();
        attrs.year = extraction.biblio.year.map(|y| y.to_string());
        attrs.doi = extraction.biblio.doi.clone();
        attrs.arxiv_id = extraction.biblio.arxiv_id.clone();
        attrs.container_title = extraction.biblio.container_title.clone();
        attrs.abstract_text = extraction.biblio.abstract_text.clone();
        attrs.language = extraction.biblio.language.clone();
        catalog.upsert_publication_attrs(&attrs).expect("attrs");
        (intake_id, envelope_path)
    }

    // ── Both kinds ───────────────────────────────────────────────────

    #[test]
    fn reaudit_refreshes_the_rollup_and_appends_a_trail_row() {
        refreshes_the_rollup_and_appends_a_trail_row::<AuditProfile>();
        refreshes_the_rollup_and_appends_a_trail_row::<PaperAuditProfile>();
    }

    fn refreshes_the_rollup_and_appends_a_trail_row<K: Fixture>() {
        let kind = K::KIND;
        let dir = tempfile::tempdir().expect("tempdir");
        let mut catalog = Catalog::open_in_memory().expect("catalog");
        let id = K::seed(&mut catalog, dir.path(), "sha-reaudit");

        // Seed a stale ingest-time rollup the re-audit must replace.
        let mut attrs = NewPublicationAttrs::new(id, kind);
        attrs.title = Some("A Plain Title".to_string());
        attrs.confidence = Some("low".to_string());
        attrs.audit_verdict = Some("needs_work".to_string());
        catalog.upsert_publication_attrs(&attrs).expect("attrs");
        // A curated field must reach the audit through the effective view.
        catalog
            .set_override(&NewOverride::new(
                id,
                kind,
                "publisher",
                Some("A Curated Publisher".to_string()),
                "human",
            ))
            .expect("override");

        let (profile, data) = K::rules();
        let outcome = reaudit_item(&catalog, id, &profile, &data)
            .unwrap_or_else(|_| panic!("{kind:?}: reaudit"));
        assert_eq!(outcome.intake_id, id, "{kind:?}");
        assert_eq!(
            outcome.previous_verdict.as_deref(),
            Some("needs_work"),
            "{kind:?}"
        );
        assert_eq!(
            outcome.previous_confidence.as_deref(),
            Some("low"),
            "{kind:?}"
        );
        assert!(
            matches!(outcome.verdict.as_str(), "clean" | "needs_work"),
            "{kind:?}: {}",
            outcome.verdict
        );
        assert!(
            matches!(outcome.confidence.as_str(), "high" | "medium" | "low"),
            "{kind:?}: {}",
            outcome.confidence
        );

        // The stored rollup now matches what the re-audit computed, and
        // the bibliographic columns survived the targeted update.
        let stored = catalog
            .publication_attrs(id, kind)
            .expect("read attrs")
            .expect("attrs row");
        assert_eq!(
            stored.audit_verdict.as_deref(),
            Some(outcome.verdict.as_str()),
            "{kind:?}"
        );
        assert_eq!(
            stored.confidence.as_deref(),
            Some(outcome.confidence.as_str()),
            "{kind:?}"
        );
        assert_eq!(stored.title.as_deref(), Some("A Plain Title"), "{kind:?}");

        // One trail row from the reaudit entry point.
        let rows = catalog
            .pipeline_audit_for_book(PartitionIdx::new(id).root().get())
            .expect("trail");
        let last = rows.last().expect("trail rows");
        assert_eq!(last.stage, "metadata", "{kind:?}");
        assert_eq!(last.actor_detail.as_deref(), Some("reaudit"), "{kind:?}");
        assert!(
            last.pipeline_run_id.starts_with(K::trail_prefix()),
            "{kind:?}: the trail row's run id is {}",
            last.pipeline_run_id
        );
        // A clean judgement is an `ok` row; any other a `partial` one.
        let expected_outcome = if outcome.verdict == "clean" {
            "ok"
        } else {
            "partial"
        };
        assert_eq!(last.outcome, expected_outcome, "{kind:?}: {last:?}");
        // The metrics name the judgement the re-audit stored.
        let metrics: serde_json::Value = serde_json::from_str(
            last.metric_summary
                .as_deref()
                .unwrap_or_else(|| panic!("{kind:?}: the trail row has no metrics")),
        )
        .unwrap_or_else(|e| panic!("{kind:?}: the metrics are not JSON: {e}: {last:?}"));
        assert_eq!(metrics["verdict"], outcome.verdict.as_str(), "{kind:?}");
        assert_eq!(
            metrics["confidence"],
            outcome.confidence.as_str(),
            "{kind:?}"
        );
        assert!(
            metrics["fields"].as_u64().is_some_and(|n| n > 0),
            "{kind:?}: {metrics}"
        );
    }

    #[test]
    fn reaudit_requires_a_readable_envelope() {
        requires_a_readable_envelope::<AuditProfile>();
        requires_a_readable_envelope::<PaperAuditProfile>();
    }

    fn requires_a_readable_envelope<K: Fixture>() {
        let kind = K::KIND;
        let mut catalog = Catalog::open_in_memory().expect("catalog");
        let id = catalog
            .register_intake(
                kind,
                &NewIntake::new("sha-no-envelope").format("txt").byte_size(1),
            )
            .expect("register")
            .intake()
            .intake_id;
        let (profile, data) = K::rules();
        let Err(err) = reaudit_item(&catalog, id, &profile, &data) else {
            panic!("{kind:?}: no envelope");
        };
        assert_eq!(
            K::unauditable(&err),
            Some(Unauditable::MissingEnvelope(id)),
            "{kind:?}"
        );

        let _ = &mut catalog;
        let Err(err) = reaudit_item(&catalog, 9999, &profile, &data) else {
            panic!("{kind:?}: no intake");
        };
        assert_eq!(
            K::unauditable(&err),
            Some(Unauditable::UnknownIntake(9999)),
            "{kind:?}"
        );
    }

    /// An envelope written for another source is not read as this
    /// intake's extraction, by either entry point.
    #[test]
    fn an_envelope_of_another_source_is_refused() {
        envelope_of_another_source_is_refused::<AuditProfile>();
        envelope_of_another_source_is_refused::<PaperAuditProfile>();
    }

    fn envelope_of_another_source_is_refused<K: Fixture>() {
        let kind = K::KIND;
        let dir = tempfile::tempdir().expect("tempdir");
        let mut catalog = Catalog::open_in_memory().expect("catalog");
        let id = K::seed(&mut catalog, dir.path(), "sha-registered");
        let path = catalog
            .intake_by_id(id)
            .expect("lookup")
            .expect("intake")
            .stored_path
            .expect("stored path");
        write_envelope(Path::new(&path), &book_extraction(), id, "sha-other").expect("rewrite");

        let (profile, data) = K::rules();
        let Err(err) = reaudit_item(&catalog, id, &profile, &data) else {
            panic!("{kind:?}: a foreign envelope");
        };
        assert_eq!(
            K::unauditable(&err),
            Some(Unauditable::EnvelopeMismatch(id)),
            "{kind:?}"
        );
        let Err(err) = build_audit_report(&catalog, id, &profile, &data) else {
            panic!("{kind:?}: a foreign envelope");
        };
        assert_eq!(
            K::unauditable(&err),
            Some(Unauditable::EnvelopeMismatch(id)),
            "{kind:?}"
        );
        assert_eq!(
            catalog
                .publication_attrs(id, kind)
                .expect("read attrs")
                .and_then(|a| a.audit_verdict),
            None,
            "{kind:?}: a refused re-audit stores nothing"
        );
    }

    #[test]
    fn build_report_writes_nothing() {
        report_writes_nothing::<AuditProfile>();
        report_writes_nothing::<PaperAuditProfile>();
    }

    fn report_writes_nothing<K: Fixture>() {
        let kind = K::KIND;
        let dir = tempfile::tempdir().expect("tempdir");
        let mut catalog = Catalog::open_in_memory().expect("catalog");
        let id = K::seed(&mut catalog, dir.path(), "sha-report");

        let mut attrs = NewPublicationAttrs::new(id, kind);
        attrs.title = Some("A Plain Title".to_string());
        catalog.upsert_publication_attrs(&attrs).expect("attrs");

        let (profile, data) = K::rules();
        if build_audit_report(&catalog, id, &profile, &data).is_err() {
            panic!("{kind:?}: report");
        }

        // No write-back: the rollup stays unset and the trail stays
        // empty.
        let stored = catalog
            .publication_attrs(id, kind)
            .expect("read attrs")
            .expect("attrs row");
        assert_eq!(stored.audit_verdict, None, "{kind:?}");
        assert_eq!(stored.confidence, None, "{kind:?}");
        let rows = catalog
            .pipeline_audit_for_book(PartitionIdx::new(id).root().get())
            .expect("trail");
        assert!(rows.is_empty(), "{kind:?}");
        assert_eq!(
            catalog
                .node_paper_audit(id, kind.as_scope_str())
                .expect("read projection"),
            None,
            "{kind:?}"
        );
        assert_eq!(
            catalog.review(id, kind).expect("read review"),
            None,
            "{kind:?}"
        );

        let Err(err) = build_audit_report(&catalog, 9999, &profile, &data) else {
            panic!("{kind:?}: no intake");
        };
        assert_eq!(
            K::unauditable(&err),
            Some(Unauditable::UnknownIntake(9999)),
            "{kind:?}"
        );
    }

    // ── Book ─────────────────────────────────────────────────────────

    /// A book's judgement is the rollup alone: the review row, its
    /// notes, and the paper projection are not the book re-audit's to
    /// write.
    #[test]
    fn a_book_reaudit_leaves_the_review_row_and_the_projection_alone() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut catalog = Catalog::open_in_memory().expect("catalog");
        let id = seed_book(&mut catalog, dir.path(), "sha-review");
        catalog
            .upsert_review(
                &bookrack_catalog::NewReview::new(
                    id,
                    ItemKind::Book,
                    "human:curator",
                    bookrack_catalog::STATUS_APPROVED,
                )
                .notes("audit verdict=clean, all audited fields clean"),
            )
            .expect("review");
        let before = catalog
            .review(id, ItemKind::Book)
            .expect("read")
            .expect("row");

        reaudit_item(
            &catalog,
            id,
            &AuditProfile::default(),
            &AuditData::default_data(),
        )
        .expect("reaudit");

        let after = catalog
            .review(id, ItemKind::Book)
            .expect("read")
            .expect("row");
        assert_eq!(after.status, before.status);
        assert_eq!(after.reviewed_by, before.reviewed_by);
        assert_eq!(after.notes, before.notes);
        assert_eq!(
            catalog
                .node_paper_audit(id, ItemKind::Book.as_scope_str())
                .expect("read"),
            None
        );
    }

    #[test]
    fn build_report_returns_field_rows_without_writing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut catalog = Catalog::open_in_memory().expect("catalog");
        let id = seed_book(&mut catalog, dir.path(), "sha-report");

        let mut attrs = NewPublicationAttrs::new(id, ItemKind::Book);
        attrs.title = Some("A Plain Title".to_string());
        catalog.upsert_publication_attrs(&attrs).expect("attrs");
        catalog
            .set_override(&NewOverride::new(
                id,
                ItemKind::Book,
                "publisher",
                Some("A Curated Publisher".to_string()),
                "human",
            ))
            .expect("override");

        let report = build_audit_report(
            &catalog,
            id,
            &AuditProfile::default(),
            &AuditData::default_data(),
        )
        .expect("report");

        // The report grades the effective view, so the curated
        // publisher appears as a graded row; every row carries a hint.
        let publisher = report
            .fields
            .iter()
            .find(|f| f.field == "publisher")
            .expect("publisher row");
        assert!(!matches!(
            publisher.grade,
            bookrack_metadata::FieldGrade::Missing
        ));
        assert!(report.fields.iter().all(|f| !f.hint.is_empty()));
    }

    #[test]
    fn build_report_reads_override_origins() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut catalog = Catalog::open_in_memory().expect("catalog");
        let id = seed_book(&mut catalog, dir.path(), "sha-origins");

        let mut attrs = NewPublicationAttrs::new(id, ItemKind::Book);
        attrs.title = Some("A Plain Title".to_string());
        attrs.year = Some("2005".to_string());
        catalog.upsert_publication_attrs(&attrs).expect("attrs");
        catalog
            .set_override(&NewOverride::new(
                id,
                ItemKind::Book,
                "publisher",
                Some("A Curated Publisher".to_string()),
                "human",
            ))
            .expect("override");
        catalog
            .set_override(&NewOverride::new(id, ItemKind::Book, "year", None, "human"))
            .expect("void");

        let report = build_audit_report(
            &catalog,
            id,
            &AuditProfile::default(),
            &AuditData::default_data(),
        )
        .expect("report");

        // The fixture extraction is txt, the weakest prior: extracted
        // fields are downgraded, the curated publisher is not, and the
        // voided year reads as a deliberate gap.
        let by_name = |name: &str| {
            report
                .fields
                .iter()
                .find(|f| f.field == name)
                .unwrap_or_else(|| panic!("{name} row"))
        };
        let title = by_name("title");
        assert!(
            title
                .flags
                .contains(&bookrack_metadata::Flag::SourcePriorWeak)
        );
        let publisher = by_name("publisher");
        assert!(
            !publisher
                .flags
                .contains(&bookrack_metadata::Flag::SourcePriorWeak)
        );
        assert_eq!(publisher.grade, bookrack_metadata::FieldGrade::Strong);
        let year = by_name("year");
        assert_eq!(year.grade, bookrack_metadata::FieldGrade::Medium);
        assert_eq!(year.flags, vec![bookrack_metadata::Flag::Voided]);
    }

    /// Each kind of override row reads alike to the grade and to the
    /// report's origin label: a plain value is graded as the curator's
    /// and labelled `override`, a confirmed value is pinned strong and
    /// labelled `override_confirmed`, and a row with no value is graded
    /// and labelled voided whether or not it is confirmed.
    #[test]
    fn the_grade_and_the_report_label_read_each_override_row_alike() {
        use bookrack_metadata::{FieldGrade, Flag};

        let dir = TempDir::new().unwrap();
        let mut catalog = Catalog::open_in_memory().expect("catalog");
        let id = seed_book(&mut catalog, dir.path(), "sha-labels");
        let mut attrs = NewPublicationAttrs::new(id, ItemKind::Book);
        attrs.title = Some("A Plain Title".to_string());
        attrs.year = Some("2005".to_string());
        attrs.language = Some("en".to_string());
        catalog.upsert_publication_attrs(&attrs).expect("attrs");
        for (field, value, confirmed) in [
            ("publisher", Some("A Curated Publisher"), false),
            ("title", Some("A Curated Title"), true),
            ("year", None, false),
            ("language", None, true),
        ] {
            let row = NewOverride::new(
                id,
                ItemKind::Book,
                field,
                value.map(str::to_string),
                "human",
            )
            .confirmed(confirmed);
            catalog.set_override(&row).expect("override");
        }

        let report = build_audit_report(
            &catalog,
            id,
            &AuditProfile::default(),
            &AuditData::default_data(),
        )
        .expect("report");
        let overrides = catalog
            .overrides_for_address(id, ItemKind::Book)
            .expect("overrides");
        let labelled = crate::dto::metadata_report::MetadataAuditReport::build(
            id, "default", &report, &overrides, None, None, None,
        );
        let label = |name: &str| {
            labelled
                .fields
                .iter()
                .find(|f| f.field == name)
                .map(|f| f.origin.clone())
        };
        let graded = |name: &str| {
            report
                .fields
                .iter()
                .find(|f| f.field == name)
                .unwrap_or_else(|| panic!("{name} row"))
                .clone()
        };

        assert_eq!(label("publisher").as_deref(), Some("override"));
        let publisher = graded("publisher");
        assert!(
            !publisher.flags.contains(&Flag::SourcePriorWeak)
                && !publisher.flags.contains(&Flag::Voided),
            "{publisher:?}"
        );
        assert_eq!(label("title").as_deref(), Some("override_confirmed"));
        assert_eq!(graded("title").grade, FieldGrade::Strong);
        for field in ["year", "language"] {
            assert_eq!(label(field).as_deref(), Some("voided"), "{field}");
            assert_eq!(graded(field).flags, vec![Flag::Voided], "{field}");
        }
    }

    // ── Paper ────────────────────────────────────────────────────────

    fn reaudit_paper(
        catalog: &Catalog,
        intake_id: i64,
        profile: &PaperAuditProfile,
        data: &PaperAuditData,
    ) -> paper::Result<ReauditOutcome> {
        reaudit_item(catalog, intake_id, profile, data)
    }

    #[test]
    fn override_flips_the_audit_outcome_on_re_run() {
        let dir = TempDir::new().unwrap();
        let mut catalog = Catalog::open_in_memory().expect("catalog");
        // Seed with no DOI so the audit should not floor on
        // identifier (arxiv_id is present).
        let (intake_id, _) = seed_paper(&mut catalog, dir.path(), None);
        let profile = PaperAuditProfile::default_profile();
        let data = PaperAuditData::default_data();
        let first = reaudit_paper(&catalog, intake_id, &profile, &data).expect("first");

        // Void the arxiv_id through an override; now neither DOI nor
        // arxiv is present, so the verdict floors.
        catalog
            .set_override(&NewOverride::new(
                intake_id,
                ItemKind::Paper,
                "arxiv_id",
                None,
                "human",
            ))
            .expect("void");
        let second = reaudit_paper(&catalog, intake_id, &profile, &data).expect("second");
        assert_eq!(
            second.previous_verdict.as_deref(),
            Some(first.verdict.as_str())
        );
        assert_eq!(second.verdict, "needs_work");
    }

    /// Seed the audit projection and the review row the way glean
    /// does at ingest, so the re-audit under test has the state a real
    /// paper carries rather than an empty table.
    fn seed_glean_time_audit(catalog: &Catalog, intake_id: i64) {
        let profile = PaperAuditProfile::default_profile();
        let data = PaperAuditData::default_data();
        let intake = catalog
            .intake_by_id(intake_id)
            .expect("lookup")
            .expect("intake");
        let audited = audit_intake(catalog, &intake, &profile, &data).expect("first audit");
        let audited_at = catalog.now_iso().expect("now");
        let row = paper_report_to_audit_row(
            &audited.report,
            intake_id,
            ItemKind::Paper.as_scope_str(),
            &profile,
            audited.report.csl_type.map(csl_type_token),
            &audited_at,
            &audited.extractor_version,
            Some("glean_paper-2026-08-04T00:00:00Z-seed"),
        );
        catalog.upsert_node_paper_audit(&row).expect("seed row");
        catalog
            .upsert_review(
                &bookrack_catalog::NewReview::new(
                    intake_id,
                    ItemKind::Paper,
                    "pipeline",
                    bookrack_catalog::STATUS_PENDING,
                )
                .notes(audited.report.to_json()),
            )
            .expect("seed review");
    }

    /// The defect this verb existed to have and did not: the rollup
    /// moved and the projection row — what `papers show` reads — kept
    /// the ingest-time judgement forever.
    #[test]
    fn reaudit_rewrites_the_audit_projection_row() {
        let dir = TempDir::new().unwrap();
        let mut catalog = Catalog::open_in_memory().expect("catalog");
        let (intake_id, _) = seed_paper(&mut catalog, dir.path(), None);
        seed_glean_time_audit(&catalog, intake_id);

        let before = catalog
            .node_paper_audit(intake_id, ItemKind::Paper.as_scope_str())
            .expect("read")
            .expect("seeded row");
        assert_eq!(
            before.verdict, "clean",
            "the fixture must start clean or the flip proves nothing",
        );

        // Void the one identifier the paper has; the verdict floors.
        catalog
            .set_override(&NewOverride::new(
                intake_id,
                ItemKind::Paper,
                "arxiv_id",
                None,
                "human",
            ))
            .expect("void");
        let outcome = reaudit_paper(
            &catalog,
            intake_id,
            &PaperAuditProfile::default_profile(),
            &PaperAuditData::default_data(),
        )
        .expect("reaudit");
        assert_eq!(outcome.verdict, "needs_work");

        let after = catalog
            .node_paper_audit(intake_id, ItemKind::Paper.as_scope_str())
            .expect("read")
            .expect("row");
        assert_eq!(
            after.verdict, "needs_work",
            "the projection still reports the ingest-time judgement",
        );
        assert_eq!(
            after.confidence, outcome.confidence,
            "the projection and the rollup must agree after a re-audit",
        );
        let flag_idx = bookrack_catalog::FLAG_COLUMNS
            .iter()
            .position(|c| *c == "flag_no_stable_identifier")
            .expect("column");
        assert_eq!(
            (before.flags[flag_idx], after.flags[flag_idx]),
            (0, 1),
            "the flag columns must move with the judgement, not only the verdict",
        );
    }

    /// Layer 2: the row a per-item re-audit writes belongs to no run.
    /// Reusing the run that first judged the paper would attribute a
    /// later judgement to it; minting an id would name a run the
    /// registry does not hold.
    #[test]
    fn a_reaudited_row_is_attributed_to_no_pipeline_run() {
        let dir = TempDir::new().unwrap();
        let mut catalog = Catalog::open_in_memory().expect("catalog");
        let (intake_id, _) = seed_paper(&mut catalog, dir.path(), Some("10.5555/example"));
        seed_glean_time_audit(&catalog, intake_id);
        assert!(
            catalog
                .node_paper_audit(intake_id, ItemKind::Paper.as_scope_str())
                .expect("read")
                .expect("row")
                .pipeline_run_id
                .is_some(),
            "the fixture must start attributed, or the NULL proves nothing",
        );

        reaudit_paper(
            &catalog,
            intake_id,
            &PaperAuditProfile::default_profile(),
            &PaperAuditData::default_data(),
        )
        .expect("reaudit");

        assert_eq!(
            catalog
                .node_paper_audit(intake_id, ItemKind::Paper.as_scope_str())
                .expect("read")
                .expect("row")
                .pipeline_run_id,
            None,
        );
    }

    /// The high-risk half of the write: the report JSON refreshes
    /// while the reviewer's own verdict stays put. An implementation
    /// that reached for `upsert_review` would walk `approved` back to
    /// whatever status it passed.
    #[test]
    fn reaudit_refreshes_the_report_notes_without_touching_the_review_status() {
        let dir = TempDir::new().unwrap();
        let mut catalog = Catalog::open_in_memory().expect("catalog");
        let (intake_id, _) = seed_paper(&mut catalog, dir.path(), Some("10.5555/example"));
        seed_glean_time_audit(&catalog, intake_id);

        // A human approves the paper, the way the review verbs do.
        catalog
            .upsert_review(&bookrack_catalog::NewReview::new(
                intake_id,
                ItemKind::Paper,
                "human:curator",
                bookrack_catalog::STATUS_APPROVED,
            ))
            .expect("approve");
        let before = catalog
            .review(intake_id, ItemKind::Paper)
            .expect("read")
            .expect("row");
        assert!(
            before.notes.as_deref().is_some_and(|n| n.contains("clean")),
            "the approve must have preserved the ingest report: {before:?}",
        );

        catalog
            .set_override(&NewOverride::new(
                intake_id,
                ItemKind::Paper,
                "title",
                None,
                "human",
            ))
            .expect("void title");
        reaudit_paper(
            &catalog,
            intake_id,
            &PaperAuditProfile::default_profile(),
            &PaperAuditData::default_data(),
        )
        .expect("reaudit");

        let after = catalog
            .review(intake_id, ItemKind::Paper)
            .expect("read")
            .expect("row");
        assert_eq!(
            after.status,
            bookrack_catalog::STATUS_APPROVED,
            "a re-audit must not reopen a reviewed paper",
        );
        assert_eq!(after.reviewed_by, "human:curator");
        assert_ne!(
            after.notes, before.notes,
            "the stored report must be the one this re-audit computed",
        );
        assert!(
            after
                .notes
                .as_deref()
                .is_some_and(|n| n.contains("needs_work")),
            "the refreshed report must carry the new verdict: {after:?}",
        );
    }

    /// The `grade_*` columns move with the re-audit, which is the
    /// specific claim a curator acts on when correcting a field and
    /// re-running.
    #[test]
    fn reaudit_updates_the_per_field_grades_and_the_judged_csl_type() {
        let dir = TempDir::new().unwrap();
        let mut catalog = Catalog::open_in_memory().expect("catalog");
        let (intake_id, _) = seed_paper(&mut catalog, dir.path(), Some("10.5555/example"));
        seed_glean_time_audit(&catalog, intake_id);

        let title_idx = bookrack_catalog::GRADE_COLUMNS
            .iter()
            .position(|(col, _)| *col == "grade_title")
            .expect("grade_title column");
        let before = catalog
            .node_paper_audit(intake_id, ItemKind::Paper.as_scope_str())
            .expect("read")
            .expect("row");
        assert_ne!(before.grades[title_idx], "missing");
        assert_eq!(before.csl_type.as_deref(), Some("paper-conference"));

        catalog
            .set_override(&NewOverride::new(
                intake_id,
                ItemKind::Paper,
                "title",
                None,
                "human",
            ))
            .expect("void title");
        catalog
            .set_override(&NewOverride::new(
                intake_id,
                ItemKind::Paper,
                "csl_type",
                Some("thesis".to_string()),
                "human",
            ))
            .expect("retype");
        reaudit_paper(
            &catalog,
            intake_id,
            &PaperAuditProfile::default_profile(),
            &PaperAuditData::default_data(),
        )
        .expect("reaudit");

        let after = catalog
            .node_paper_audit(intake_id, ItemKind::Paper.as_scope_str())
            .expect("read")
            .expect("row");
        assert_eq!(after.grades[title_idx], "missing");
        assert_eq!(
            after.csl_type.as_deref(),
            Some("thesis"),
            "the column must name the type the judgement actually used",
        );
    }
}
