// SPDX-License-Identifier: Apache-2.0

//! The dry run, for books and papers: what an ingest or a glean would
//! produce, up to but not including embedding, with nothing written to
//! the library's stores.
//!
//! Each file runs its kind's pre-vector stages against stores held in
//! memory and dropped when the file is done. A book goes through
//! extract, structure, the metadata audit, and chunk planning
//! ([`DryrunBookReport`]); a paper through extract, identify, structure,
//! and chunk planning of its abstract ([`DryrunPaperReport`]), with no
//! metadata audit. Either way the tree is built by the code the real
//! run uses, so the node counts a report gives are the ones that run
//! would write. Embedding is the one stage left out: it costs minutes
//! per item and calls an external service, while every stage before it
//! is a function of the source alone.
//!
//! [`run`] walks a path, simulates every file the walk accepts, and
//! writes a JSONL of per-file reports plus a `.summary.json` sidecar of
//! the aggregate. By default the artifacts live under
//! `<data_root>/dryruns/`, a directory both kinds write into; after a
//! run that writes there, that kind's own artifacts are pruned to the
//! newest [`DRYRUN_KEEP`] (books) or [`PAPERS_DRYRUN_KEEP`] (papers).
//!
//! A dry run opens none of the library's stores, so it runs beside a
//! write in flight, and it registers no `pipeline_runs` row: the
//! registry lists the runs that wrote.
//!
//! The walk and the simulate-write-prune sequence are shared. What each
//! kind does its own way — the artifact names its sweep matches, the
//! wording of its errors — is held in [`Side`]; what it simulates and
//! logs per file, in its report type's [`Simulated`] impl.
//!
//! Progress is logged, not printed: the walk and every twentieth of it
//! at info, each simulated file at debug. A dry run runs inside the
//! daemon, so its events land in the daemon's log, never on a client.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use bookrack_audit_profile::{AuditProfile, HeadingPatterns};
use bookrack_catalog::{Catalog, NewIntake};
use bookrack_config::Config;
use bookrack_core::{ItemKind, NodeId, NodeType};
use bookrack_corpus::Corpus;
use bookrack_extract::{
    Biblio, Block, BlockKind, ExtractError, ExtractOutcome, Extraction, extract,
};
use bookrack_metadata::{AuditInput, FilenameBiblio, MetadataReport, audit, parse_filename};
use bookrack_text::{ChunkLeaf, plan_chunks};
use eyre::{Context, Result, eyre};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::audit_overlay;
use crate::input_error::CmdInputError;
use crate::pipeline::book::{
    self, ChunkParams, IngestError, StructureParams, body_sample, build_base_attrs,
    ingest_structure, plan_book_chunks,
};
use crate::pipeline::paper::{self, AbstractStrategy, build_structure, identify};

/// How many book dryrun JSONL artifacts to keep under
/// `<data_root>/dryruns/` before pruning the oldest. Matches the
/// catalog backup retention so the two operational artifact
/// directories age out at the same cadence.
// setting: dryrun.reports_kept
pub(crate) const DRYRUN_KEEP: usize = 5;

/// How many paper dryrun JSONL artifacts to keep under
/// `<data_root>/dryruns/` before pruning the oldest. Independent of
/// the book-side retention so a heavy book sweep does not displace a
/// recent paper dryrun.
// setting: dryrun.paper_reports_kept
pub(crate) const PAPERS_DRYRUN_KEEP: usize = 5;

bookrack_core::fixed_settings! {
    owner = "ops";
    "dryrun.paper_reports_kept" = PAPERS_DRYRUN_KEEP,
        "paper dry-run reports kept under the data root before the oldest is pruned",
        acts on "papers dryrun";
    "dryrun.reports_kept" = DRYRUN_KEEP,
        "book dry-run reports kept under the data root before the oldest is pruned",
        acts on "dryrun";
}

/// What one dry run produced. The JSONL itself always lives on disk,
/// under `<data_root>/dryruns/` or the caller's `out`; this carries
/// where, with the aggregate, so a caller can render its own summary
/// and stream the JSONL where it likes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DryrunOutcome<S> {
    pub jsonl_path: PathBuf,
    pub summary_path: PathBuf,
    pub summary: S,
    pub file_count: usize,
}

/// A dry run's outcome, by the pipeline it simulated. Serializes as
/// the outcome it carries, so each kind's reply keeps its own shape.
#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum KindDryrunOutcome {
    Book(DryrunOutcome<DryrunSummary>),
    Paper(DryrunOutcome<DryrunPaperSummary>),
}

/// Run `kind`'s pre-vector simulation over every file under `path`.
///
/// `out` names the JSONL to write in place of a new one under
/// `<data_root>/dryruns/`; a run given one prunes nothing. `no_chunk`
/// skips the chunking step. `profile_name` selects the book side's
/// audit profile and is not read by a paper run.
///
/// Either kind reads the library's overlays under
/// `<data_root>/audit-rules/` the way its real run does: a book run
/// the audit data, the audit profile (`profile_name`, or the overlaid
/// default), and the heading patterns; a paper run, as a glean does,
/// the overlaid default audit profile and the heading patterns for its
/// extraction.
///
/// The reference kind has no dry run: asking for one fails before
/// anything is read or written.
pub fn run(
    cfg: &Config,
    kind: ItemKind,
    path: &Path,
    out: Option<&Path>,
    no_chunk: bool,
    profile_name: Option<&str>,
) -> Result<KindDryrunOutcome> {
    let side = Side::of(kind)?;
    match side {
        Side::Book => {
            let audit_data: bookrack_metadata::AuditData = audit_overlay::load_table(cfg);
            let files = collect_files(path, &audit_data.book_extensions);
            announce(side, path, &files, &audit_data.book_extensions)?;
            let params = DryrunParams {
                skip_chunks: no_chunk,
                audit_data,
                audit_profile: audit_overlay::load_audit_profile(cfg, profile_name),
                heading_patterns: audit_overlay::load_table(cfg),
                ..Default::default()
            };
            simulate_files::<DryrunBookReport>(cfg, path, out, &files, &params)
                .map(KindDryrunOutcome::Book)
        }
        Side::Paper => {
            let files = collect_files(path, PAPER_EXTENSIONS);
            announce(side, path, &files, PAPER_EXTENSIONS)?;
            // The extraction tables a glean on this library reads.
            let params = DryrunPaperParams {
                skip_chunks: no_chunk,
                extract_profile: audit_overlay::load_audit_profile(cfg, None),
                heading_patterns: audit_overlay::load_table(cfg),
                ..Default::default()
            };
            simulate_files::<DryrunPaperReport>(cfg, path, out, &files, &params)
                .map(KindDryrunOutcome::Paper)
        }
    }
}

/// Refuse a walk that found nothing to simulate, naming the extensions
/// it accepts; otherwise log how many files it found.
fn announce<E: AsRef<str>>(
    side: Side,
    path: &Path,
    files: &[PathBuf],
    extensions: &[E],
) -> Result<()> {
    if files.is_empty() {
        let accepted: Vec<&str> = extensions.iter().map(AsRef::as_ref).collect();
        return Err(CmdInputError::NothingToDo {
            summary: format!("{} {}", side.nothing_found(), path.display()),
            hint: format!(
                "Point the command at a directory holding one of: {}.",
                accepted.join(", ")
            ),
        }
        .into());
    }
    tracing::info!(
        kind = side.kind().as_scope_str(),
        files = files.len(),
        path = %path.display(),
        "dry run walking files",
    );
    Ok(())
}

/// Simulate every file, write the artifacts, and prune the kind's own
/// when they went to the default directory.
fn simulate_files<R: Simulated>(
    cfg: &Config,
    path: &Path,
    out: Option<&Path>,
    files: &[PathBuf],
    params: &R::Params,
) -> Result<DryrunOutcome<R::Summary>> {
    let side = R::SIDE;
    let mut reports = Vec::with_capacity(files.len());
    let report_step = (files.len() / 20).max(1);
    for (i, file) in files.iter().enumerate() {
        let rec = R::simulate(file, params);
        rec.log_simulated();
        reports.push(rec);
        if (i + 1).is_multiple_of(report_step) && i + 1 < files.len() {
            tracing::info!(
                kind = side.kind().as_scope_str(),
                done = i + 1,
                files = files.len(),
                "dry run progress",
            );
        }
    }
    let summary = R::summarize(&reports);

    let (jsonl_path, summary_path) = resolve_output_paths(cfg, side, path, out)?;
    write_artifact(side, &jsonl_path, &summary_path, &reports, &summary)?;
    if out.is_none() {
        prune_old_dryruns(side, jsonl_path.parent().expect("parent exists"))?;
    }
    Ok(DryrunOutcome {
        jsonl_path,
        summary_path,
        summary,
        file_count: reports.len(),
    })
}

/// A per-file report: how one kind simulates a file, and how the shared
/// driver logs and folds the result.
trait Simulated: Serialize + Sized {
    /// The knobs one run hands every file.
    type Params;
    /// The aggregate the summary sidecar holds.
    type Summary: Serialize;
    /// The kind whose names and wording a run of these reports takes.
    const SIDE: Side;
    /// Simulate the source at `file`. Never panics and never returns an
    /// error: a source that cannot be extracted, or a stage that fails
    /// after extraction, is recorded in the report.
    fn simulate(file: &Path, params: &Self::Params) -> Self;
    /// Log the simulated file at debug, with its stem, format, and
    /// time, and the kind's own key facts.
    fn log_simulated(&self);
    /// Fold the reports into the sidecar's aggregate.
    fn summarize(reports: &[Self]) -> Self::Summary;
}

/// The kinds a dry run exists for, and what each does its own way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Side {
    Book,
    Paper,
}

impl Side {
    fn of(kind: ItemKind) -> Result<Self> {
        match kind {
            ItemKind::Book => Ok(Self::Book),
            ItemKind::Paper => Ok(Self::Paper),
            ItemKind::Reference => Err(eyre!("the reference kind has no dry run")),
        }
    }

    /// The kind this side simulates.
    fn kind(self) -> ItemKind {
        match self {
            Self::Book => ItemKind::Book,
            Self::Paper => ItemKind::Paper,
        }
    }

    /// The summary of an empty walk, ahead of the path.
    fn nothing_found(self) -> &'static str {
        match self {
            Self::Book => "no supported files found under",
            Self::Paper => "no supported paper files found under",
        }
    }

    /// The context of a failure to create the directory of an `out`.
    fn out_dir_context(self) -> &'static str {
        match self {
            Self::Book => "create dryrun output directory",
            Self::Paper => "create papers dryrun output directory",
        }
    }

    /// The context of a failure to write one JSONL record.
    fn record_context(self) -> &'static str {
        match self {
            Self::Book => "serialize dryrun record",
            Self::Paper => "write JSONL record",
        }
    }

    /// The artifacts of this kind a sweep keeps.
    fn keep(self) -> usize {
        match self {
            Self::Book => DRYRUN_KEEP,
            Self::Paper => PAPERS_DRYRUN_KEEP,
        }
    }

    /// The name a default artifact starts with, ahead of its timestamp.
    fn artifact_prefix(self) -> &'static str {
        match self {
            Self::Book => "dryrun-",
            Self::Paper => "dryrun-paper-",
        }
    }

    /// Whether `name` is one of this kind's JSONL artifacts. The paper
    /// prefix extends the book one, so the book side excludes it: each
    /// kind's sweep sees only what it wrote, and neither counts nor
    /// deletes the other's runs.
    fn owns_artifact(self, name: &str) -> bool {
        match self {
            Self::Book => {
                name.starts_with("dryrun-")
                    && !name.starts_with("dryrun-paper-")
                    && name.ends_with(".jsonl")
            }
            Self::Paper => name.starts_with("dryrun-paper-") && name.ends_with(".jsonl"),
        }
    }

    /// The timestamp a default artifact name carries:
    /// `YYYY-MM-DDTHH-MM-SSZ` for a book, `YYYYMMDDTHHMMSSZ` for a
    /// paper. Both sort lexically in time order, which pruning relies
    /// on.
    fn timestamp(self) -> String {
        match self {
            Self::Book => utc_timestamp_for_filename(),
            Self::Paper => chrono::Utc::now().format("%Y%m%dT%H%M%SZ").to_string(),
        }
    }

    /// The input path's fingerprint in a default artifact name: the
    /// first eight hex digits of a SHA-256. The kinds hash different
    /// bytes, which differ only for a path that is not UTF-8: the book
    /// side its lossy rendering, the paper side its OS bytes.
    fn input_hash(self, path: &Path) -> String {
        match self {
            Self::Book => {
                let mut h = Sha256::new();
                h.update(path.to_string_lossy().as_bytes());
                let digest = format!("{:x}", h.finalize());
                digest[..8].to_string()
            }
            Self::Paper => {
                let mut hasher = Sha256::new();
                hasher.update(path.as_os_str().as_encoded_bytes());
                let digest = hasher.finalize();
                digest.iter().take(4).map(|b| format!("{b:02x}")).collect()
            }
        }
    }

    /// The summary sidecar beside `jsonl`. The kinds agree on a name
    /// ending in `.jsonl` and differ on any other `out`: the book side
    /// appends `.summary.json` to the whole name, the paper side
    /// replaces its last extension with it.
    fn sidecar_summary_path(self, jsonl: &Path) -> PathBuf {
        match self {
            Self::Book => {
                let mut name = jsonl
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "dryrun.jsonl".to_string());
                if let Some(stripped) = name.strip_suffix(".jsonl") {
                    name = stripped.to_string();
                }
                let mut summary = jsonl.to_path_buf();
                summary.set_file_name(format!("{name}.summary.json"));
                summary
            }
            Self::Paper => jsonl.with_extension("summary.json"),
        }
    }
}

fn resolve_output_paths(
    cfg: &Config,
    side: Side,
    input: &Path,
    out: Option<&Path>,
) -> Result<(PathBuf, PathBuf)> {
    if let Some(o) = out {
        let summary = side.sidecar_summary_path(o);
        if let Some(parent) = o.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)
                .with_context(|| format!("{} {}", side.out_dir_context(), parent.display()))?;
        }
        Ok((o.to_path_buf(), summary))
    } else {
        let dir = cfg.data_dir().join("dryruns");
        fs::create_dir_all(&dir)
            .with_context(|| format!("create dryrun output directory {}", dir.display()))?;
        let stamp = side.timestamp();
        let sha = side.input_hash(input);
        let base = dir.join(format!("{}{stamp}-{sha}", side.artifact_prefix()));
        let jsonl = base.with_extension("jsonl");
        let summary = side.sidecar_summary_path(&jsonl);
        Ok((jsonl, summary))
    }
}

fn write_artifact<R: Serialize, S: Serialize>(
    side: Side,
    jsonl_path: &Path,
    summary_path: &Path,
    reports: &[R],
    summary: &S,
) -> Result<()> {
    let file =
        File::create(jsonl_path).with_context(|| format!("create {}", jsonl_path.display()))?;
    let mut writer = BufWriter::new(file);
    for rec in reports {
        serde_json::to_writer(&mut writer, rec).context(side.record_context())?;
        writer.write_all(b"\n")?;
    }
    writer.flush()?;

    let summary_file =
        File::create(summary_path).with_context(|| format!("create {}", summary_path.display()))?;
    let mut summary_writer = BufWriter::new(summary_file);
    serde_json::to_writer_pretty(&mut summary_writer, summary).context("write summary JSON")?;
    summary_writer.write_all(b"\n")?;
    summary_writer.flush()?;
    Ok(())
}

/// A timestamp safe to embed in a filename: `YYYY-MM-DDTHH-MM-SSZ`.
fn utc_timestamp_for_filename() -> String {
    // There is no database open at this point to take an ISO timestamp
    // from, so the system clock is read directly, with the `:`s
    // replaced for filesystem portability.
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let (y, mo, d, h, mi, s) = unix_to_ymdhms(secs);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}-{mi:02}-{s:02}Z")
}

/// Convert a Unix timestamp (seconds, UTC) into a broken-down
/// year/month/day/hour/minute/second tuple.
fn unix_to_ymdhms(secs: i64) -> (i64, u32, u32, u32, u32, u32) {
    let mut days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let h = (rem / 3600) as u32;
    let mi = ((rem % 3600) / 60) as u32;
    let s = (rem % 60) as u32;
    // 1970-01-01 is the epoch; walk forward year by year.
    let mut year = 1970i64;
    loop {
        let dy = if is_leap_year(year) { 366 } else { 365 };
        if days < dy {
            break;
        }
        days -= dy;
        year += 1;
    }
    let days_in_month: [i64; 12] = if is_leap_year(year) {
        [31, 29, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31]
    } else {
        [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31]
    };
    let mut month = 1u32;
    for &dim in days_in_month.iter() {
        if days < dim {
            break;
        }
        days -= dim;
        month += 1;
    }
    let day = days as u32 + 1;
    (year, month, day, h, mi, s)
}

fn is_leap_year(y: i64) -> bool {
    (y % 4 == 0 && y % 100 != 0) || (y % 400 == 0)
}

/// Keep the newest [`Side::keep`] artifacts of `side` (plus their
/// summary sidecars); delete the rest. Filenames lead with a sortable
/// timestamp, so lexical order is chronological. Membership is
/// [`Side::owns_artifact`], not the bare `dryrun-` prefix — the shared
/// directory holds the other kind's runs too.
fn prune_old_dryruns(side: Side, dir: &Path) -> Result<()> {
    let entries = fs::read_dir(dir).with_context(|| format!("read {}", dir.display()))?;
    let mut jsonls: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| side.owns_artifact(n))
        })
        .collect();
    jsonls.sort();
    let excess = jsonls.len().saturating_sub(side.keep());
    for jsonl in &jsonls[..excess] {
        let _ = fs::remove_file(jsonl);
        let _ = fs::remove_file(side.sidecar_summary_path(jsonl));
    }
    Ok(())
}

/// Recursively collect every file under `path` whose extension is in
/// `extensions` (case-insensitive), sorted. A single-file `path`
/// returns that file when its extension matches and an empty list
/// otherwise.
// Parallel implementation: recursive-walk.
pub fn collect_files<E: AsRef<str>>(path: &Path, extensions: &[E]) -> Vec<PathBuf> {
    fn matches<E: AsRef<str>>(p: &Path, extensions: &[E]) -> bool {
        let Some(ext) = p.extension().and_then(|e| e.to_str()) else {
            return false;
        };
        let lower = ext.to_ascii_lowercase();
        extensions
            .iter()
            .any(|e| e.as_ref().eq_ignore_ascii_case(&lower))
    }
    fn visit<E: AsRef<str>>(dir: &Path, out: &mut Vec<PathBuf>, extensions: &[E]) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                visit(&p, out, extensions);
            } else if matches(&p, extensions) {
                out.push(p);
            }
        }
    }
    let mut out = Vec::new();
    if path.is_dir() {
        visit(path, &mut out, extensions);
        out.sort();
    } else if matches(path, extensions) {
        out.push(path.to_path_buf());
    }
    out
}

/// What a report says of its source before anything runs: the file
/// stem, the lowercased extension as the format key, and the size in
/// bytes.
fn source_facts(path: &Path) -> (String, String, u64) {
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_string();
    let format = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    let bytes = path.metadata().map(|m| m.len()).unwrap_or(0);
    (stem, format, bytes)
}

/// Extract the source at `path`, or say why it could not be: the
/// outcome a report records (`needs_ocr`, `unsupported`, or `error`)
/// and the message. An unsupported format is not a per-file failure —
/// it is expected for a format this build has no adapter for — so it
/// keeps its own outcome.
fn extract_source(
    path: &Path,
    profile: &AuditProfile,
    patterns: &HeadingPatterns,
) -> std::result::Result<Extraction, (&'static str, String)> {
    match extract(path, profile, patterns) {
        Ok(ExtractOutcome::Extracted(extraction)) => Ok(extraction),
        Ok(ExtractOutcome::NeedsOcr { reason }) => Err(("needs_ocr", reason)),
        Err(e) => {
            let outcome = if matches!(e, ExtractError::UnsupportedFormat { .. }) {
                "unsupported"
            } else {
                "error"
            };
            Err((outcome, bookrack_core::error_chain(&e)))
        }
    }
}

// ---------------------------------------------------------------------
// Books: the stages `ingest_book` runs before embedding.
// ---------------------------------------------------------------------

/// Knobs for one book dry run.
#[derive(Debug, Clone)]
pub struct DryrunParams {
    /// STRUCTURE tuning.
    pub structure: StructureParams,
    /// CHUNK tuning.
    pub chunk: ChunkParams,
    /// When true, the CHUNK step is skipped and `chunks` stays `None` in
    /// every book report. Useful if a caller only needs the audit verdict.
    pub skip_chunks: bool,
    /// Runtime-loaded data set the metadata audit consults. Defaults
    /// to [`bookrack_metadata::AuditData::default_data`]; load the
    /// runtime overlay from `Config::audit_rules_dir()` for
    /// operator-curated lists.
    pub audit_data: bookrack_metadata::AuditData,
    /// Active audit profile. Drives the toggle and threshold reads in
    /// the EPUB / TXT half-rules, the filename parser, and the
    /// downstream audit. Defaults to the shipped profile.
    pub audit_profile: bookrack_metadata::AuditProfile,
    /// Multi-language chapter / volume marker patterns the TXT
    /// adapter consults. Defaults to the shipped `headings.toml`.
    pub heading_patterns: bookrack_audit_profile::HeadingPatterns,
}

impl Default for DryrunParams {
    fn default() -> DryrunParams {
        DryrunParams {
            structure: StructureParams::default(),
            chunk: ChunkParams::default(),
            skip_chunks: false,
            audit_data: bookrack_metadata::AuditData::default_data(),
            audit_profile: bookrack_metadata::AuditProfile::default(),
            heading_patterns: bookrack_audit_profile::HeadingPatterns::default(),
        }
    }
}

/// One book's dryrun outcome.
///
/// Every payload field is optional so a record can describe a successful
/// run, a NeedsOcr route, an unsupported format, or any extraction error
/// without changing shape.
#[derive(Debug, Clone, Serialize)]
pub struct DryrunBookReport {
    /// The file's stem, identifying it within the report.
    pub stem: String,
    /// Lowercased extension as the format key.
    pub format: String,
    /// File size in bytes.
    pub bytes: u64,
    /// `extracted` / `needs_ocr` / `unsupported` / `error`.
    pub extract_outcome: String,
    /// Adapter the extract layer reported (when extracted).
    pub adapter: Option<String>,
    /// Total `Extraction::blocks.len()`.
    pub blocks: Option<usize>,
    /// TOC shape statistics computed by STRUCTURE.
    pub toc_stats: Option<TocStatsOut>,
    /// How many corpus nodes / leaves STRUCTURE produced.
    pub structure: Option<StructureOut>,
    /// CHUNK plan statistics. `None` if [`DryrunParams::skip_chunks`].
    pub chunks: Option<ChunkStatsOut>,
    /// The base-attrs `source` tag chosen for this record.
    pub source_tag: Option<String>,
    /// Whether a Calibre-style filename template matched the stem.
    pub filename_template: Option<String>,
    /// Extracted biblio fields, mirrored for quick comparison.
    pub biblio: Option<BiblioOut>,
    /// Per-field values the filename parser recovered, separate from the
    /// label in [`Self::filename_template`]. `None` when no template
    /// matched; otherwise carries the parsed fields, any of which may be
    /// `None` on their own.
    pub filename_biblio: Option<FilenameBiblioOut>,
    /// The base-layer attributes [`build_base_attrs`] assembled from the
    /// extraction and the filename fallback, just before they are
    /// written to `node_publication_attrs`.
    pub base_attrs: Option<BaseAttrsOut>,
    /// Program-level overrides applied while assembling the base
    /// attrs — `drop_invalid_isbn`, `drop_stale_year`, and per-field
    /// `filename_fallback:<field>`. Empty when nothing was touched.
    pub base_attrs_actions: Vec<String>,
    /// The merged base-plus-overrides view the audit consumed. Carries
    /// every field the effective view holds, alongside any override rows
    /// that displaced a base value. In the in-memory dryrun catalog
    /// `overrides_applied` is always empty; a future `--from-catalog`
    /// path would seed it from real `node_overrides` rows.
    pub effective: Option<EffectiveOut>,
    /// Fields the volume→set inheritance rule (Q2-4.3) carried down from
    /// a parent node. `None` while the dryrun does not walk a multi-volume
    /// chain; reserved for the inherit-from path that lands with the
    /// multi-volume metadata feature.
    pub inherited_from_parent: Option<Vec<String>>,
    /// The active audit profile's name. Mirrored on every report so a
    /// mixed run is distinguishable per book; it is also the marker
    /// downstream consumers use to recognise a trust-source report
    /// where the audit-derived fields are deliberately absent.
    pub audit_profile: String,
    /// Per-field grades and flags from the metadata audit. `None`
    /// under a profile whose `audit_enabled` is false.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audit_fields: Option<Vec<FieldOut>>,
    /// Shape-level flag tokens the audit raised against the TOC. Held
    /// separately from [`Self::audit_fields`] so the seven publication-
    /// field histograms downstream consumers count are unchanged. Each
    /// token carries a `toc:` prefix. `None` under a profile whose
    /// `audit_enabled` is false.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audit_shape_flags: Option<Vec<String>>,
    /// Aggregated audit verdict (`clean` / `needs_work`).
    pub verdict: Option<String>,
    /// Row-level confidence (`high` / `medium` / `low`).
    pub confidence: Option<String>,
    /// Wall time spent inside the dryrun, in milliseconds.
    pub elapsed_ms: u64,
    /// Carried only when extract returned an error or NeedsOcr, or a
    /// stage after it failed.
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct StructureOut {
    pub nodes_written: usize,
    pub prose_leaves: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct TocStatsOut {
    pub total_toc_entries: usize,
    pub unanchored_toc_entries: usize,
    pub suspicious_flat: bool,
    pub heading_block_skew: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ChunkStatsOut {
    pub count: usize,
    pub total_chars: usize,
    pub min_chars: usize,
    pub max_chars: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct BiblioOut {
    pub title: Option<String>,
    pub subtitle: Option<String>,
    pub publisher: Option<String>,
    pub year: Option<String>,
    pub isbn: Option<String>,
    pub language: Option<String>,
    pub series: Option<String>,
}

/// Fields the filename parser recovered for one book. Every field is
/// optional: a template match leaves the report `Some(..)` even when only
/// part of the shape filled in.
#[derive(Debug, Clone, Serialize)]
pub struct FilenameBiblioOut {
    pub title: Option<String>,
    pub author: Option<String>,
    pub year: Option<String>,
    pub publisher: Option<String>,
    pub isbn: Option<String>,
    pub series: Option<String>,
}

/// The base-layer attributes the dryrun would have written to
/// `node_publication_attrs`, surfaced for visibility into how the
/// extracted biblio plus the filename fallback combined.
#[derive(Debug, Clone, Serialize)]
pub struct BaseAttrsOut {
    pub title: Option<String>,
    pub subtitle: Option<String>,
    pub publisher: Option<String>,
    pub year: Option<String>,
    pub publication_date: Option<String>,
    pub isbn: Option<String>,
    pub series: Option<String>,
    pub series_number: Option<String>,
    pub edition: Option<String>,
    pub language: Option<String>,
    pub original_title: Option<String>,
    pub original_language: Option<String>,
    pub source_format: Option<String>,
    pub source: Option<String>,
}

/// The effective view a downstream consumer would see, surfaced for
/// visibility so a JSONL diff can distinguish base values from
/// override values.
#[derive(Debug, Clone, Serialize)]
pub struct EffectiveOut {
    /// Effective field values keyed by field name. Mirrors what
    /// `EffectiveAttrs::iter` exposes.
    pub fields: std::collections::BTreeMap<String, String>,
    /// Each override that displaced a base value for a field. Empty in
    /// the in-memory dryrun catalog; reserved for a future
    /// `--from-catalog` path.
    pub overrides_applied: Vec<OverrideApplied>,
}

/// One override the effective view carried over the base layer.
#[derive(Debug, Clone, Serialize)]
pub struct OverrideApplied {
    pub field: String,
    pub base_value: Option<String>,
    pub override_value: Option<String>,
}

impl From<&bookrack_catalog::NewPublicationAttrs> for BaseAttrsOut {
    fn from(a: &bookrack_catalog::NewPublicationAttrs) -> BaseAttrsOut {
        BaseAttrsOut {
            title: a.title.clone(),
            subtitle: a.subtitle.clone(),
            publisher: a.publisher.clone(),
            year: a.year.clone(),
            publication_date: a.publication_date.clone(),
            isbn: a.isbn.clone(),
            series: a.series.clone(),
            series_number: a.series_number.clone(),
            edition: a.edition.clone(),
            language: a.language.clone(),
            original_title: a.original_title.clone(),
            original_language: a.original_language.clone(),
            source_format: a.source_format.clone(),
            source: a.source.clone(),
        }
    }
}

impl From<&FilenameBiblio> for FilenameBiblioOut {
    fn from(b: &FilenameBiblio) -> FilenameBiblioOut {
        FilenameBiblioOut {
            title: b.title.clone(),
            author: b.author.clone(),
            year: b.year.clone(),
            publisher: b.publisher.clone(),
            isbn: b.isbn.clone(),
            series: b.series.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct FieldOut {
    pub field: String,
    pub grade: String,
    pub flags: Vec<String>,
}

/// The aggregate over a set of [`DryrunBookReport`]s.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DryrunSummary {
    /// Total files considered.
    pub n_files: usize,
    /// Files for each lowercased extension.
    pub formats: std::collections::BTreeMap<String, usize>,
    /// `extracted` / `needs_ocr` / `unsupported` / `error` counts.
    pub extract_outcomes: std::collections::BTreeMap<String, usize>,
    /// Verdict histogram over the books that produced an audit.
    pub verdicts: std::collections::BTreeMap<String, usize>,
    /// Confidence histogram over the books that produced an audit.
    pub confidence: std::collections::BTreeMap<String, usize>,
    /// Per-field grade histogram (field → grade → count).
    pub field_grades: std::collections::BTreeMap<String, std::collections::BTreeMap<String, usize>>,
    /// Per-field flag histogram (field → flag → count).
    pub flag_counts: std::collections::BTreeMap<String, std::collections::BTreeMap<String, usize>>,
    /// Base-attrs action histogram (action token → count). Sourced from
    /// [`DryrunBookReport::base_attrs_actions`]; the keys are stable
    /// tokens like `drop_invalid_isbn`, `drop_stale_year`, and
    /// `filename_fallback:<field>`.
    pub base_attrs_action_counts: std::collections::BTreeMap<String, usize>,
    /// TOC anomaly histogram (shape-flag token -> count). Sourced from
    /// [`DryrunBookReport::audit_shape_flags`]; keys carry a `toc:`
    /// prefix and stay on a separate axis from the per-field flag
    /// histogram in [`Self::flag_counts`].
    pub toc_anomaly_counts: std::collections::BTreeMap<String, usize>,
}

impl Simulated for DryrunBookReport {
    type Params = DryrunParams;
    type Summary = DryrunSummary;
    const SIDE: Side = Side::Book;

    fn simulate(path: &Path, params: &DryrunParams) -> DryrunBookReport {
        let started = Instant::now();
        let mut record = blank_report(path, params);
        let extracted = extract_source(path, &params.audit_profile, &params.heading_patterns);
        let extraction = match extracted {
            Ok(extraction) => extraction,
            Err((outcome, message)) => {
                record.extract_outcome = outcome.to_string();
                record.error = Some(message);
                record.elapsed_ms = started.elapsed().as_millis() as u64;
                return record;
            }
        };
        let stem = record.stem.clone();
        finish_report(&extraction, Some(&stem), path, params, &mut record);
        record.elapsed_ms = started.elapsed().as_millis() as u64;
        record
    }

    fn log_simulated(&self) {
        tracing::debug!(
            kind = ItemKind::Book.as_scope_str(),
            stem = %self.stem,
            format = %self.format,
            outcome = %self.extract_outcome,
            verdict = self.verdict.as_deref(),
            confidence = self.confidence.as_deref(),
            elapsed_ms = self.elapsed_ms,
            "dry run simulated file",
        );
    }

    /// Count the verdicts, confidences, per-field grades and flags,
    /// base-attrs actions, and TOC anomaly tokens over `books`.
    fn summarize(books: &[Self]) -> DryrunSummary {
        let mut summary = DryrunSummary {
            n_files: books.len(),
            ..DryrunSummary::default()
        };
        for book in books {
            *summary.formats.entry(book.format.clone()).or_default() += 1;
            *summary
                .extract_outcomes
                .entry(book.extract_outcome.clone())
                .or_default() += 1;
            if let Some(v) = &book.verdict {
                *summary.verdicts.entry(v.clone()).or_default() += 1;
            }
            if let Some(c) = &book.confidence {
                *summary.confidence.entry(c.clone()).or_default() += 1;
            }
            if let Some(audit_fields) = book.audit_fields.as_ref() {
                for field in audit_fields {
                    *summary
                        .field_grades
                        .entry(field.field.clone())
                        .or_default()
                        .entry(field.grade.clone())
                        .or_default() += 1;
                    for flag in &field.flags {
                        *summary
                            .flag_counts
                            .entry(field.field.clone())
                            .or_default()
                            .entry(flag.clone())
                            .or_default() += 1;
                    }
                }
            }
            for action in &book.base_attrs_actions {
                *summary
                    .base_attrs_action_counts
                    .entry(action.clone())
                    .or_default() += 1;
            }
            if let Some(shape_flags) = book.audit_shape_flags.as_ref() {
                for token in shape_flags {
                    *summary.toc_anomaly_counts.entry(token.clone()).or_default() += 1;
                }
            }
        }
        summary
    }
}

/// Dryrun an extraction already in hand, for a source `extract` does not
/// read by path. `path` names the source in the report.
///
/// `filename_stem` is the stem offered to the filename parser and the
/// audit; `None` for a source whose file name does not describe the
/// book, which then gets no filename layer. Like a dry run of a file,
/// never panics and never returns an error: a failure after extraction
/// is recorded in the report.
pub fn dryrun_extraction(
    extraction: &Extraction,
    filename_stem: Option<&str>,
    path: &Path,
    params: &DryrunParams,
) -> DryrunBookReport {
    let started = Instant::now();
    let mut record = blank_report(path, params);
    finish_report(extraction, filename_stem, path, params, &mut record);
    record.elapsed_ms = started.elapsed().as_millis() as u64;
    record
}

/// Run the pre-vector pipeline over `extraction` and set the report's
/// outcome from it.
fn finish_report(
    extraction: &Extraction,
    filename_stem: Option<&str>,
    path: &Path,
    params: &DryrunParams,
    record: &mut DryrunBookReport,
) {
    // Past this point the extract succeeded. Any failure now is a bug,
    // not user data — surface it as an error rather than panicking.
    match run_pipeline(extraction, filename_stem, path, params, record) {
        Ok(()) => record.extract_outcome = "extracted".to_string(),
        Err(e) => {
            record.extract_outcome = "error".to_string();
            record.error = Some(bookrack_core::error_chain(&e));
        }
    }
}

/// A report for the source at `path` with nothing run yet: its stem,
/// extension, and size, and an `error` outcome.
fn blank_report(path: &Path, params: &DryrunParams) -> DryrunBookReport {
    let (stem, format, bytes) = source_facts(path);
    DryrunBookReport {
        stem,
        format,
        bytes,
        extract_outcome: "error".to_string(),
        adapter: None,
        blocks: None,
        toc_stats: None,
        structure: None,
        chunks: None,
        source_tag: None,
        filename_template: None,
        biblio: None,
        filename_biblio: None,
        base_attrs: None,
        base_attrs_actions: vec![],
        effective: None,
        inherited_from_parent: None,
        audit_profile: params.audit_profile.name.clone(),
        audit_fields: None,
        audit_shape_flags: None,
        verdict: None,
        confidence: None,
        elapsed_ms: 0,
        error: None,
    }
}

/// Drive the pre-vector pipeline against fresh in-memory databases and
/// fill `record` with what each step produced. Separated from
/// [`finish_report`] so the success path can use `?` without sacrificing
/// the caller's "never returns an Err" guarantee.
///
/// `stem` is the file stem the filename parser and the audit read; with
/// `None` the report carries no filename layer.
fn run_pipeline(
    extraction: &Extraction,
    stem: Option<&str>,
    path: &Path,
    params: &DryrunParams,
    record: &mut DryrunBookReport,
) -> Result<(), IngestError> {
    record.adapter = Some(extraction.provenance.adapter.clone());
    record.blocks = Some(extraction.blocks.len());

    let mut catalog = Catalog::open_in_memory()?;
    let mut corpus = Corpus::open_in_memory()?;
    let registration = catalog.register_intake(
        ItemKind::Book,
        &NewIntake::new(synthetic_sha(stem.unwrap_or(&path.to_string_lossy())))
            .format(extraction.provenance.adapter.clone())
            .byte_size(extraction.blocks.iter().map(|b| b.text.len() as i64).sum())
            .original_path(path.to_string_lossy().into_owned()),
    )?;
    let intake_id = registration.intake().intake_id;
    catalog.set_extraction(
        ItemKind::Book,
        intake_id,
        &extraction.provenance.adapter,
        extraction.provenance.extractor_version,
    )?;

    // STRUCTURE.
    let structure_report = ingest_structure(
        &mut corpus,
        intake_id,
        NodeType::Work,
        extraction,
        &params.structure,
    )?;
    record.structure = Some(StructureOut {
        nodes_written: structure_report.nodes_written,
        prose_leaves: structure_report.prose_leaves,
    });
    let toc = structure_report.toc_stats;
    record.toc_stats = Some(TocStatsOut {
        total_toc_entries: toc.total_toc_entries,
        unanchored_toc_entries: toc.unanchored_toc_entries,
        suspicious_flat: toc.suspicious_flat,
        heading_block_skew: toc.heading_block_skew,
    });

    // METADATA — seed base attrs, then audit over the effective view.
    let filename_biblio =
        stem.map(|stem| parse_filename(stem, &params.audit_profile.filename_parser));
    record.filename_template = filename_biblio.as_ref().and_then(filename_template_label);
    record.filename_biblio = filename_biblio
        .as_ref()
        .filter(|_| record.filename_template.is_some())
        .map(FilenameBiblioOut::from);
    let outcome = build_base_attrs(
        intake_id,
        extraction,
        filename_biblio.as_ref(),
        &params.audit_data,
        &params.audit_profile,
    );
    let mut attrs = outcome.attrs;
    record.source_tag = attrs.source.clone();
    record.base_attrs = Some(BaseAttrsOut::from(&attrs));
    record.base_attrs_actions = outcome.actions.iter().map(|a| a.token()).collect();
    catalog.upsert_publication_attrs(&attrs)?;
    let effective = catalog.effective_publication_attrs(intake_id, ItemKind::Book)?;
    record.effective = Some(EffectiveOut {
        fields: effective
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
        overrides_applied: Vec::new(),
    });
    let body = body_sample(extraction);
    let report = audit(
        &AuditInput {
            biblio: &extraction.biblio,
            provenance: &extraction.provenance,
            effective: &effective,
            toc_stats: &structure_report.toc_stats,
            body_sample: &body,
            total_blocks: extraction.blocks.len(),
            source_stem: stem,
            data: &params.audit_data,
            // The dryrun catalog is freshly created in memory; no
            // override can exist on it.
            origins: bookrack_metadata::FieldOrigins::empty(),
        },
        &params.audit_profile,
    );
    // Re-write the row with the confidence rollup, like ingest does, so
    // any downstream caller that opens the in-memory catalog sees the
    // post-audit value.
    attrs.confidence = Some(report.confidence.as_str().to_string());
    catalog.upsert_publication_attrs(&attrs)?;
    let reviewer = format!("bookrack-ingest:{}", params.audit_profile.name);
    let _ = catalog.record_pipeline_review(intake_id, ItemKind::Book, &reviewer, "");

    record.biblio = Some(biblio_out(&extraction.biblio));
    record.audit_fields = Some(report_fields(&report));
    record.audit_shape_flags = Some(
        report
            .shape_flags
            .iter()
            .map(|f| f.token().to_string())
            .collect(),
    );
    record.verdict = Some(report.verdict.as_token().to_string());
    record.confidence = Some(report.confidence.as_str().to_string());

    // CHUNK — the last pre-vector step. Skipped on request.
    if !params.skip_chunks {
        let plans = plan_book_chunks(&corpus, structure_report.book_root_id, &params.chunk)?;
        record.chunks = Some(chunk_stats(&plans));
    }

    Ok(())
}

fn synthetic_sha(stem: &str) -> String {
    let mut h = Sha256::new();
    h.update(stem.as_bytes());
    format!("{:x}", h.finalize())
}

fn biblio_out(b: &Biblio) -> BiblioOut {
    BiblioOut {
        title: b.title.clone(),
        subtitle: b.subtitle.clone(),
        publisher: b.publisher.clone(),
        year: b.year.map(|y| y.to_string()),
        isbn: b.isbn.clone(),
        language: b.language.clone(),
        series: b.series.clone(),
    }
}

fn filename_template_label(fb: &FilenameBiblio) -> Option<String> {
    let anything = fb.title.is_some()
        || fb.author.is_some()
        || fb.year.is_some()
        || fb.publisher.is_some()
        || fb.isbn.is_some();
    anything.then(|| "calibre".to_string())
}

fn report_fields(report: &MetadataReport) -> Vec<FieldOut> {
    report
        .fields
        .iter()
        .map(|f| FieldOut {
            field: f.field.clone(),
            grade: format!("{:?}", f.grade).to_ascii_lowercase(),
            flags: f.flags.iter().map(|fl| fl.token().to_string()).collect(),
        })
        .collect()
}

fn chunk_stats(plans: &[book::ChunkPlan]) -> ChunkStatsOut {
    if plans.is_empty() {
        return ChunkStatsOut {
            count: 0,
            total_chars: 0,
            min_chars: 0,
            max_chars: 0,
        };
    }
    let mut total = 0usize;
    let mut min = usize::MAX;
    let mut max = 0usize;
    for p in plans {
        let n = p.text.chars().count();
        total += n;
        min = min.min(n);
        max = max.max(n);
    }
    ChunkStatsOut {
        count: plans.len(),
        total_chars: total,
        min_chars: min,
        max_chars: max,
    }
}

/// What a rule file would produce as a book, without a library.
#[derive(Debug, Clone, Serialize)]
pub struct RuleDryrunReport {
    /// The book-side report over the rule's extraction. Its `stem`,
    /// `format`, and `bytes` describe the rule file itself.
    pub book: DryrunBookReport,
    /// How many units the rule cut its members into.
    pub units: usize,
    /// The unit numbers measured against the rule's `[completeness]`.
    pub completeness: RuleCompletenessOut,
    /// Every fallback the extraction recorded, in the order it took
    /// them.
    pub fallbacks: Vec<RuleFallbackOut>,
}

/// The numbering of a rule's units.
#[derive(Debug, Clone, Serialize)]
pub struct RuleCompletenessOut {
    /// Count of units that carried a number.
    pub numbered: usize,
    /// Lowest unit number seen.
    pub min: Option<u32>,
    /// Highest unit number seen.
    pub max: Option<u32>,
    /// Numbers missing between `min` and `max`.
    pub gaps: Vec<u32>,
    /// Numbers that appeared more than once.
    pub duplicates: Vec<u32>,
    /// Whether the numbers never decreased in reading order.
    pub ordered: bool,
}

/// One fallback an extraction recorded.
#[derive(Debug, Clone, Serialize)]
pub struct RuleFallbackOut {
    /// The fallback's namespaced identifier.
    pub kind: String,
    /// What the fallback was taken over, when the kind alone does not
    /// say.
    pub detail: Option<String>,
}

/// Dryrun the book a rule file describes: read its members, extract
/// them under the rule, and run the stages [`dryrun_extraction`] runs.
///
/// Opens no database and writes nothing. A rule that cannot be read,
/// does not describe a book, or cannot be cut into units is an error
/// rather than a report, the same refusal a submission of it meets.
pub fn dryrun_rule(rule_path: &Path, params: &DryrunParams) -> book::Result<RuleDryrunReport> {
    let rule = bookrack_extract::rule::RuleFile::load(rule_path)?;
    if rule.rule().kind != bookrack_extract::rule::RuleKind::Book {
        return Err(IngestError::RuleKindNotBook {
            rule: rule_path.to_path_buf(),
        });
    }
    let source = rule.read()?;
    let (extraction, completeness) = rule.extract_with_report(&source, &params.heading_patterns)?;
    let units = extraction
        .provenance
        .rule
        .as_ref()
        .map_or(0, |origin| origin.units.len());
    let fallbacks = extraction
        .provenance
        .fallbacks
        .iter()
        .map(|fallback| RuleFallbackOut {
            kind: fallback.kind.clone(),
            detail: fallback.detail.clone(),
        })
        .collect();
    Ok(RuleDryrunReport {
        book: dryrun_extraction(&extraction, None, rule_path, params),
        units,
        completeness: RuleCompletenessOut {
            numbered: completeness.numbered,
            min: completeness.min,
            max: completeness.max,
            gaps: completeness.gaps,
            duplicates: completeness.duplicates,
            ordered: completeness.ordered,
        },
        fallbacks,
    })
}

// ---------------------------------------------------------------------
// Papers: the stages `glean_paper` runs before embedding, without the
// metadata audit.
// ---------------------------------------------------------------------

/// Knobs for one paper dry run.
#[derive(Debug, Clone, Default)]
pub struct DryrunPaperParams {
    /// Which abstract strategy the IDENTIFY pass uses. Mirrors the
    /// matching field on [`crate::pipeline::paper::GleanParams`].
    pub abstract_strategy: AbstractStrategy,
    /// CHUNK tuning. The abstract is almost always a single chunk
    /// under the default 1000-character target.
    pub chunk: ChunkParams,
    /// When true, the CHUNK preview is skipped and
    /// [`DryrunPaperReport::predicted_chunks`] stays `None`.
    pub skip_chunks: bool,
    /// Extraction-side audit profile. Mirrors the matching field on
    /// [`crate::pipeline::paper::GleanParams`]; defaults to the shipped
    /// profile.
    pub extract_profile: AuditProfile,
    /// Chapter / volume marker patterns the TXT adapter consults.
    /// Mirrors the matching field on
    /// [`crate::pipeline::paper::GleanParams`]; defaults to the shipped
    /// `headings.toml`.
    pub heading_patterns: HeadingPatterns,
}

/// One paper's dryrun outcome.
///
/// Every payload field is optional so a record can describe a
/// successful run, a NeedsOcr route, an unsupported format, or an
/// extract error without changing shape.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DryrunPaperReport {
    /// The file's stem, identifying it within the report.
    pub stem: String,
    /// Lowercased extension as the format key.
    pub format: String,
    /// File size in bytes.
    pub bytes: u64,
    /// `extracted` / `needs_ocr` / `unsupported` / `error`.
    pub extract_outcome: String,
    /// Adapter the extract layer reported (when extracted).
    pub adapter: Option<String>,
    /// Total `Extraction::blocks.len()`.
    pub blocks: Option<usize>,
    /// Heading-kind block count after the paper structuring pass.
    pub heading_blocks: Option<usize>,
    /// Body-kind block count.
    pub body_blocks: Option<usize>,
    /// Corpus nodes a glean would write: the Work root plus every
    /// organizer and leaf STRUCTURE emits. This and the five counts
    /// below are taken from the tree STRUCTURE built in memory.
    pub predicted_nodes: Option<usize>,
    /// Section organizers under the Work root.
    pub predicted_sections: Option<usize>,
    /// Subsection organizers.
    pub predicted_subsections: Option<usize>,
    /// Heading leaves.
    pub predicted_heading_leaves: Option<usize>,
    /// Body paragraph leaves, the abstract leaf not counted.
    pub predicted_body_leaves: Option<usize>,
    /// Figure caption leaves.
    pub predicted_caption_leaves: Option<usize>,
    /// DOI surfaced by IDENTIFY (envelope biblio first, then the
    /// regex fallback). `None` when no DOI matched.
    pub doi: Option<String>,
    /// arXiv id in canonical form.
    pub arxiv_id: Option<String>,
    /// ISSN in dashed canonical form.
    pub issn: Option<String>,
    /// Container title — journal, conference proceedings, or book
    /// series. Populated from `Biblio::container_title` or the venue
    /// cue scan.
    pub venue: Option<String>,
    /// Source label of the abstract pick. The PDF paper path reports
    /// `"heading-cn" | "heading-en" | "fallback-first-pages"`; the
    /// block-level fallback reports
    /// `"heading" | "first_page_long_para" | "first_long_para"`.
    /// `None` when no body block could serve as the abstract.
    pub abstract_source: Option<String>,
    /// Character count of the picked abstract body, after trimming.
    pub abstract_chars: Option<usize>,
    /// Title after the title-sniff pass.
    pub title: Option<String>,
    /// Publication year IDENTIFY recovered.
    pub year: Option<i32>,
    /// Number of contributors the extractor carried in `Biblio`.
    pub contributor_count: Option<usize>,
    /// Predicted CHUNK count for the abstract under the active
    /// [`ChunkParams`]. `None` when [`DryrunPaperParams::skip_chunks`]
    /// is set; `Some(0)` when there is no abstract to chunk.
    pub predicted_chunks: Option<usize>,
    /// Wall time spent inside the dryrun, in milliseconds.
    pub elapsed_ms: u64,
    /// Carried only when extract returned an error or NeedsOcr, or a
    /// stage after it failed.
    pub error: Option<String>,
}

/// The aggregate over a set of [`DryrunPaperReport`]s.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DryrunPaperSummary {
    /// Total files considered.
    pub n_files: usize,
    /// Files for each lowercased extension.
    pub formats: BTreeMap<String, usize>,
    /// `extracted` / `needs_ocr` / `unsupported` / `error` counts.
    pub extract_outcomes: BTreeMap<String, usize>,
    /// Files for which the IDENTIFY pass found a DOI.
    pub doi_hits: usize,
    /// Files for which IDENTIFY found an arXiv id.
    pub arxiv_hits: usize,
    /// Files for which IDENTIFY found a venue / container title.
    pub venue_hits: usize,
    /// Files for which IDENTIFY found an ISSN.
    pub issn_hits: usize,
    /// Files for which the abstract pick succeeded.
    pub abstract_hits: usize,
    /// Abstract pick source histogram.
    pub abstract_sources: BTreeMap<String, usize>,
    /// Files for which IDENTIFY recovered a title.
    pub title_hits: usize,
    /// Files for which IDENTIFY recovered a publication year.
    pub year_hits: usize,
}

/// File extensions the paper dryrun walker considers. Matches the
/// formats `bookrack-extract` understands in paper-shaped layouts.
pub const PAPER_EXTENSIONS: &[&str] = &["pdf", "epub", "html", "htm", "txt"];

impl Simulated for DryrunPaperReport {
    type Params = DryrunPaperParams;
    type Summary = DryrunPaperSummary;
    const SIDE: Side = Side::Paper;

    fn simulate(file: &Path, params: &DryrunPaperParams) -> DryrunPaperReport {
        let started = Instant::now();
        let (stem, format, bytes) = source_facts(file);
        let mut record = DryrunPaperReport {
            stem,
            format,
            bytes,
            extract_outcome: "error".to_string(),
            ..Default::default()
        };
        let extracted = extract_source(file, &params.extract_profile, &params.heading_patterns);
        let mut extraction = match extracted {
            Ok(extraction) => extraction,
            Err((outcome, message)) => {
                record.extract_outcome = outcome.to_string();
                record.error = Some(message);
                record.elapsed_ms = started.elapsed().as_millis() as u64;
                return record;
            }
        };

        // Paper-side structuring pass: color the block stream with
        // heading and caption classifications. PDF only; other adapters
        // pass through with `SourceOfStructure::None`.
        if extraction.provenance.adapter == "pdf" {
            bookrack_extract::pdf_paper::extract_paper_structured(
                &mut extraction.blocks,
                &extraction.toc,
            );
        }

        // Past this point the extract succeeded. A failure now is a
        // store fault, not user data: it is recorded, not raised.
        match identify_and_structure(file, &extraction, params, &mut record) {
            Ok(()) => record.extract_outcome = "extracted".to_string(),
            Err(e) => {
                record.extract_outcome = "error".to_string();
                record.error = Some(bookrack_core::error_chain(&e));
            }
        }
        record.elapsed_ms = started.elapsed().as_millis() as u64;
        record
    }

    fn log_simulated(&self) {
        tracing::debug!(
            kind = ItemKind::Paper.as_scope_str(),
            stem = %self.stem,
            format = %self.format,
            outcome = %self.extract_outcome,
            abstract_source = self.abstract_source.as_deref(),
            doi = self.doi.is_some(),
            arxiv = self.arxiv_id.is_some(),
            elapsed_ms = self.elapsed_ms,
            "dry run simulated file",
        );
    }

    /// Count the formats, extract outcomes, identifier and abstract
    /// hits, and abstract sources over `reports`.
    fn summarize(reports: &[Self]) -> DryrunPaperSummary {
        let mut s = DryrunPaperSummary {
            n_files: reports.len(),
            ..Default::default()
        };
        for r in reports {
            *s.formats.entry(r.format.clone()).or_insert(0) += 1;
            *s.extract_outcomes
                .entry(r.extract_outcome.clone())
                .or_insert(0) += 1;
            if r.doi.is_some() {
                s.doi_hits += 1;
            }
            if r.arxiv_id.is_some() {
                s.arxiv_hits += 1;
            }
            if r.venue.is_some() {
                s.venue_hits += 1;
            }
            if r.issn.is_some() {
                s.issn_hits += 1;
            }
            if let Some(source) = r.abstract_source.as_deref() {
                s.abstract_hits += 1;
                *s.abstract_sources.entry(source.to_string()).or_insert(0) += 1;
            }
            if r.title.is_some() {
                s.title_hits += 1;
            }
            if r.year.is_some() {
                s.year_hits += 1;
            }
        }
        s
    }
}

/// Run IDENTIFY, STRUCTURE, and the abstract's CHUNK plan over
/// `extraction` and fill `record` with what each produced. Separated
/// from [`Simulated::simulate`] so a failure after extraction can use
/// `?` and still end up in the report.
fn identify_and_structure(
    file: &Path,
    extraction: &Extraction,
    params: &DryrunPaperParams,
    record: &mut DryrunPaperReport,
) -> paper::Result<()> {
    record.adapter = Some(extraction.provenance.adapter.clone());
    record.blocks = Some(extraction.blocks.len());
    record.heading_blocks = Some(count_blocks(&extraction.blocks, |k| {
        matches!(k, BlockKind::Heading { .. })
    }));
    record.body_blocks = Some(count_blocks(&extraction.blocks, |k| {
        matches!(k, BlockKind::Body)
    }));

    // The IDENTIFY pass `glean_paper` runs.
    let identify::Identification {
        biblio,
        abstract_pick,
    } = identify::identify(file, extraction, params.abstract_strategy);
    let abstract_text = abstract_pick.as_ref().map(|(text, _)| text.clone());
    record.abstract_source = abstract_pick.as_ref().map(|(_, src)| (*src).to_string());
    record.abstract_chars = abstract_text
        .as_deref()
        .map(|t| t.trim().chars().count())
        .filter(|n| *n > 0);

    record.doi = biblio.doi;
    record.arxiv_id = biblio.arxiv_id;
    record.issn = biblio.issn;
    record.venue = biblio.container_title;
    record.title = biblio.title;
    record.year = biblio.year;
    record.contributor_count = Some(biblio.contributors.len());

    // The tree is built in a corpus held in memory, dropped on return.
    let mut corpus = Corpus::open_in_memory()?;
    record_structure(
        &mut corpus,
        record,
        abstract_text.clone(),
        &extraction.blocks,
    )?;

    if !params.skip_chunks {
        record.predicted_chunks = Some(match abstract_text.as_deref() {
            Some(text) if !text.trim().is_empty() => {
                // `plan_chunks` is a pure function — the leaf id is
                // only stamped onto each planned chunk, never dereferenced.
                plan_chunks(
                    &[ChunkLeaf {
                        node_id: NodeId::new(0),
                        parent_id: None,
                        text,
                    }],
                    &params.chunk,
                )
                .len()
            }
            _ => 0,
        });
    }
    Ok(())
}

/// The intake id the dry run's tree is built under. It reaches the
/// partition and the leaves' content namespaces, neither of which the
/// report carries.
// setting: internal -- a placeholder for the throwaway tree, never stored or shown
const SIMULATED_INTAKE_ID: i64 = 1;

/// Build the tree for `blocks` in `corpus` with [`build_structure`] — the
/// STRUCTURE step `glean_paper` runs — under [`SIMULATED_INTAKE_ID`], and
/// record what it wrote by node type.
fn record_structure(
    corpus: &mut Corpus,
    record: &mut DryrunPaperReport,
    abstract_text: Option<String>,
    blocks: &[Block],
) -> paper::Result<()> {
    let tree = build_structure(corpus, SIMULATED_INTAKE_ID, abstract_text, blocks)?;
    record.predicted_nodes = Some(tree.nodes_written);
    record.predicted_sections = Some(tree.section_count);
    record.predicted_subsections = Some(tree.subsection_count);
    record.predicted_heading_leaves = Some(tree.heading_leaves);
    record.predicted_body_leaves = Some(tree.body_leaves);
    record.predicted_caption_leaves = Some(tree.caption_leaves);
    Ok(())
}

fn count_blocks(blocks: &[Block], mut pred: impl FnMut(&BlockKind) -> bool) -> usize {
    blocks.iter().filter(|b| pred(&b.kind)).count()
}

#[cfg(test)]
mod tests {
    use super::*;
    use bookrack_catalog::CatalogError;
    use tempfile::tempdir;

    const KINDS: [ItemKind; 2] = [ItemKind::Book, ItemKind::Paper];

    fn side(kind: ItemKind) -> Side {
        Side::of(kind).expect("a kind with a dry run")
    }

    fn other(kind: ItemKind) -> ItemKind {
        match kind {
            ItemKind::Book => ItemKind::Paper,
            _ => ItemKind::Book,
        }
    }

    /// The catalog that holds a kind's items.
    fn own_catalog(cfg: &Config, kind: ItemKind) -> PathBuf {
        match kind {
            ItemKind::Book => cfg.catalog_db(),
            _ => cfg.papers_catalog_db(),
        }
    }

    fn keep(kind: ItemKind) -> usize {
        match kind {
            ItemKind::Book => DRYRUN_KEEP,
            _ => PAPERS_DRYRUN_KEEP,
        }
    }

    /// The `i`th second's default artifact name of `kind`, in the shape
    /// each kind writes.
    fn artifact(kind: ItemKind, i: usize) -> String {
        match kind {
            ItemKind::Book => format!("dryrun-2026-06-03T00-00-{i:02}Z-abcdef01.jsonl"),
            _ => format!("dryrun-paper-20260602T0000{i:02}Z-abcdef01.jsonl"),
        }
    }

    /// Lay down one artifact and its sidecar.
    fn lay(dir: &Path, name: &str) -> PathBuf {
        let jsonl = dir.join(name);
        fs::write(&jsonl, b"{}\n").expect("write jsonl");
        let stem = name.strip_suffix(".jsonl").expect("a .jsonl name");
        fs::write(dir.join(format!("{stem}.summary.json")), b"{}").expect("write summary");
        jsonl
    }

    fn surviving_names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .expect("read dir")
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".jsonl"))
            .collect();
        names.sort();
        names
    }

    fn run_commands(db: &Path) -> Vec<String> {
        let catalog = Catalog::open_read_only(db).expect("open catalog read-only");
        catalog
            .list_pipeline_runs(None, None)
            .expect("list pipeline_runs")
            .into_iter()
            .map(|run| run.command)
            .collect()
    }

    /// A kind's catalog that an open for writing would migrate is left
    /// without a schema. The fixture is an empty file, which reads as
    /// schema revision 0 and so takes the same verdict an outdated
    /// database takes — without pinning a historical schema into the
    /// test. The witness is that a read-only open still finds no
    /// tables: a migrated file opens cleanly here.
    #[test]
    fn a_catalog_that_would_need_migrating_is_left_untouched() {
        for kind in KINDS {
            let dir = tempdir().expect("tempdir");
            let cfg = Config::new(dir.path().to_path_buf());
            let catalog_db = own_catalog(&cfg, kind);
            fs::write(&catalog_db, b"").expect("seed an uninitialised catalog");
            let input = dir.path().join("no-items");
            fs::create_dir_all(&input).expect("create input dir");

            // No supported files under the input path, so the run
            // fails once its walk is done.
            let _ = run(&cfg, kind, &input, None, false, None);

            let err = Catalog::open_read_only(&catalog_db)
                .err()
                .unwrap_or_else(|| panic!("{kind:?} preview migrated its catalog"));
            assert!(
                matches!(err, CatalogError::SchemaTooOld { .. }),
                "{kind:?}: {err:?}"
            );
        }
    }

    /// Neither kind registers a run, on a data root where both catalogs
    /// could take the row: not for a run that simulated a file, nor for
    /// one that found nothing to simulate.
    #[test]
    fn dryrun_writes_no_pipeline_run_row_to_existing_catalogs_for_either_kind() {
        for kind in KINDS {
            let tmp = tempdir().expect("tempdir");
            let cfg = Config::new(tmp.path().to_path_buf());
            for db in [cfg.catalog_db(), cfg.papers_catalog_db()] {
                drop(Catalog::open_for_write_unbacked(&db).expect("seed catalog"));
            }
            let items = tmp.path().join("items");
            fs::create_dir_all(&items).expect("create input dir");
            fs::write(items.join("a.txt"), b"A title\n\nA paragraph.\n").expect("write input");
            let empty = tmp.path().join("no-items");
            fs::create_dir_all(&empty).expect("create empty dir");

            let simulated = run(&cfg, kind, &items, None, false, None)
                .unwrap_or_else(|e| panic!("{kind:?}: {e:#}"));
            let file_count = match simulated {
                KindDryrunOutcome::Book(outcome) => outcome.file_count,
                KindDryrunOutcome::Paper(outcome) => outcome.file_count,
            };
            assert_eq!(file_count, 1, "{kind:?}");
            let refused = run(&cfg, kind, &empty, None, false, None)
                .expect_err("an empty directory is nothing to simulate");
            assert!(
                refused.downcast_ref::<CmdInputError>().is_some(),
                "{kind:?}: {refused:#}"
            );

            for db in [cfg.catalog_db(), cfg.papers_catalog_db()] {
                assert!(
                    run_commands(&db).is_empty(),
                    "{kind:?}: {} carries {:?}",
                    db.display(),
                    run_commands(&db)
                );
            }
        }
    }

    /// A data root whose catalog does not exist yet keeps the preview
    /// side-effect-free: no database is materialised.
    #[test]
    fn a_missing_catalog_is_not_created() {
        for kind in KINDS {
            let tmp = tempdir().expect("tempdir");
            let cfg = Config::new(tmp.path().to_path_buf());
            let empty = tmp.path().join("no-items");
            fs::create_dir_all(&empty).expect("create input dir");

            let _ = run(&cfg, kind, &empty, None, false, None);

            assert!(
                !own_catalog(&cfg, kind).exists(),
                "{kind:?} preview must not materialise its catalog",
            );
        }
    }

    /// The reference kind has no pipeline a dry run could simulate; the
    /// call fails before it touches a catalog or creates the artifact
    /// directory.
    #[test]
    fn a_reference_dry_run_is_refused_before_anything_is_opened() {
        let tmp = tempdir().expect("tempdir");
        let cfg = Config::new(tmp.path().to_path_buf());
        drop(Catalog::open_for_write_unbacked(&cfg.catalog_db()).expect("seed book catalog"));
        let input = tmp.path().join("items");
        fs::create_dir_all(&input).expect("create input dir");
        fs::write(input.join("a.txt"), b"text").expect("write input");

        let err = run(&cfg, ItemKind::Reference, &input, None, false, None)
            .expect_err("a reference dry run runs");

        assert!(err.to_string().contains("reference"), "{err:#}");
        assert!(run_commands(&cfg.catalog_db()).is_empty());
        assert!(!cfg.papers_catalog_db().exists());
        assert!(!cfg.data_dir().join("dryruns").exists());
    }

    #[test]
    fn unix_epoch_renders_as_1970_01_01() {
        assert_eq!(unix_to_ymdhms(0), (1970, 1, 1, 0, 0, 0));
        // 1234567890 = 2009-02-13T23:31:30Z.
        assert_eq!(unix_to_ymdhms(1_234_567_890), (2009, 2, 13, 23, 31, 30));
        // 2024-02-29T00:00:00Z = 1709164800 (a leap-day boundary).
        assert_eq!(unix_to_ymdhms(1_709_164_800), (2024, 2, 29, 0, 0, 0));
        // 2024-03-01T00:00:00Z = 1709251200 (the day after the leap day).
        assert_eq!(unix_to_ymdhms(1_709_251_200), (2024, 3, 1, 0, 0, 0));
    }

    /// Each kind's default artifact name: its prefix, its timestamp
    /// shape, and an eight-digit fingerprint. The fingerprint of a
    /// UTF-8 path is the same on both sides.
    #[test]
    fn default_artifact_names_keep_each_kinds_shape() {
        let book =
            regex::Regex::new(r"^dryrun-\d{4}-\d{2}-\d{2}T\d{2}-\d{2}-\d{2}Z-fc81abb1\.jsonl$")
                .expect("regex");
        let paper =
            regex::Regex::new(r"^dryrun-paper-\d{8}T\d{6}Z-fc81abb1\.jsonl$").expect("regex");
        for (kind, shape) in [(ItemKind::Book, &book), (ItemKind::Paper, &paper)] {
            let tmp = tempdir().expect("tempdir");
            let cfg = Config::new(tmp.path().to_path_buf());

            let (jsonl, summary) =
                resolve_output_paths(&cfg, side(kind), Path::new("/tmp/books"), None)
                    .expect("resolve");

            assert_eq!(
                jsonl.parent(),
                Some(cfg.data_dir().join("dryruns").as_path())
            );
            let name = jsonl.file_name().and_then(|n| n.to_str()).expect("name");
            assert!(shape.is_match(name), "{kind:?}: {name}");
            let stem = name.strip_suffix(".jsonl").expect("jsonl");
            assert_eq!(
                summary,
                jsonl.with_file_name(format!("{stem}.summary.json"))
            );
        }
    }

    #[test]
    fn sidecar_path_swaps_extension() {
        for kind in KINDS {
            let p = Path::new("/tmp/dryrun-2026-06-02-deadbeef.jsonl");
            assert_eq!(
                side(kind).sidecar_summary_path(p),
                PathBuf::from("/tmp/dryrun-2026-06-02-deadbeef.summary.json"),
                "{kind:?}"
            );
        }
    }

    /// An `out` that does not end in `.jsonl` is where the two kinds'
    /// sidecar names part.
    #[test]
    fn an_out_without_the_jsonl_extension_keeps_each_kinds_sidecar_name() {
        let out = Path::new("/tmp/report.out");
        assert_eq!(
            side(ItemKind::Book).sidecar_summary_path(out),
            PathBuf::from("/tmp/report.out.summary.json")
        );
        assert_eq!(
            side(ItemKind::Paper).sidecar_summary_path(out),
            PathBuf::from("/tmp/report.summary.json")
        );
    }

    /// Lays a full keep window of the other kind's artifacts beside
    /// three of this kind's own. Both kinds write into the same
    /// directory, and `dryrun-` leads a timestamp on the book side but
    /// `paper-` on the paper side — a digit sorts before a letter, so
    /// every book name sorts ahead of every paper one and an unfiltered
    /// book prune evicts exactly the artifacts it was meant to keep.
    #[test]
    fn pruning_does_not_count_the_other_kinds_artifacts() {
        for kind in KINDS {
            let dir = tempdir().expect("tempdir");
            for i in 0..keep(other(kind)) {
                lay(dir.path(), &artifact(other(kind), i));
            }
            let own: Vec<PathBuf> = (0..3)
                .map(|i| lay(dir.path(), &artifact(kind, i)))
                .collect();

            prune_old_dryruns(side(kind), dir.path()).expect("prune");

            for jsonl in &own {
                assert!(
                    jsonl.exists(),
                    "{kind:?} dry-run {} was pruned; surviving artifacts: {:?}",
                    jsonl.display(),
                    surviving_names(dir.path())
                );
            }
        }
    }

    /// The other half of the same filter: a directory holding nothing
    /// but the other kind's artifacts gives a prune nothing of its own
    /// to age out, so it must delete nothing at all. Widening either
    /// kind's membership to the bare `dryrun-` the two have in common
    /// is what this rules out.
    #[test]
    fn pruning_never_deletes_the_other_kinds_artifacts() {
        for kind in KINDS {
            let dir = tempdir().expect("tempdir");
            let others: Vec<PathBuf> = (0..(keep(other(kind)) + 3))
                .map(|i| lay(dir.path(), &artifact(other(kind), i)))
                .collect();

            prune_old_dryruns(side(kind), dir.path()).expect("prune");

            for jsonl in &others {
                assert!(
                    jsonl.exists(),
                    "{:?} dry-run {} was pruned by the {kind:?} sweep; \
                     surviving artifacts: {:?}",
                    other(kind),
                    jsonl.display(),
                    surviving_names(dir.path())
                );
            }
        }
    }

    #[test]
    fn prune_keeps_the_newest_runs() {
        for kind in KINDS {
            let dir = tempdir().expect("tempdir");
            // Lay down keep + 3 stamped artifacts.
            for i in 0..(keep(kind) + 3) {
                lay(dir.path(), &artifact(kind, i));
            }
            prune_old_dryruns(side(kind), dir.path()).expect("prune");
            let remaining: Vec<String> = fs::read_dir(dir.path())
                .expect("read dir")
                .filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect();
            // Each kept run has two files (jsonl + summary).
            assert_eq!(remaining.len(), keep(kind) * 2, "{kind:?}");
            // The three oldest are gone, the newest stays.
            let names = surviving_names(dir.path());
            assert!(names.contains(&artifact(kind, keep(kind) + 2)), "{kind:?}");
            assert!(!names.contains(&artifact(kind, 0)), "{kind:?}");
        }
    }
    fn write_html(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        let mut f = fs::File::create(&path).expect("create");
        writeln!(
            f,
            "<!doctype html><html><head><title>A Title</title>\
             <meta name=\"author\" content=\"An Author\"></head>\
             <body><h1>Heading</h1><p>{body}</p></body></html>"
        )
        .expect("write");
        path
    }

    #[test]
    fn dryrun_on_a_synthetic_html_produces_a_full_report() {
        let dir = tempdir().expect("tempdir");
        let path = write_html(
            dir.path(),
            "tiny.html",
            "The first paragraph of a tiny synthetic book that has just \
             enough text to chunk into a single window after grouping.",
        );
        let rec = DryrunBookReport::simulate(&path, &DryrunParams::default());
        assert_eq!(rec.extract_outcome, "extracted");
        assert_eq!(rec.format, "html");
        assert!(rec.blocks.unwrap_or(0) >= 1);
        assert!(rec.structure.is_some());
        // The chunk planner runs unless explicitly skipped.
        let chunks = rec.chunks.expect("chunks ran");
        assert!(chunks.count >= 1, "{chunks:?}");
        assert!(
            chunks.max_chars > 0 && chunks.total_chars >= chunks.max_chars,
            "the total counts every chunk's characters: {chunks:?}"
        );
        // The metadata audit produces some field rows even on a minimal file.
        assert!(!rec.audit_fields.as_deref().unwrap_or_default().is_empty());
        assert!(rec.verdict.is_some());
        assert!(rec.confidence.is_some());
        // A tiny HTML fixture cannot raise a TOC shape signal: HTML
        // headings are anchored by construction and the body is too
        // short to trip the large-body bit.
        assert!(
            rec.audit_shape_flags
                .as_deref()
                .unwrap_or_default()
                .is_empty()
        );
    }

    #[test]
    fn a_calibre_template_filename_populates_the_filename_biblio_layer() {
        let dir = tempdir().expect("tempdir");
        let path = write_html(
            dir.path(),
            "An Author - A Title (2020, A Publisher).html",
            "Body.",
        );
        let rec = DryrunBookReport::simulate(&path, &DryrunParams::default());
        assert_eq!(rec.extract_outcome, "extracted");
        assert_eq!(rec.filename_template.as_deref(), Some("calibre"));
        let fb = rec
            .filename_biblio
            .expect("filename_biblio populated when the filename template matched");
        assert_eq!(fb.title.as_deref(), Some("A Title"));
        assert_eq!(fb.author.as_deref(), Some("An Author"));
        assert_eq!(fb.year.as_deref(), Some("2020"));
        assert_eq!(fb.publisher.as_deref(), Some("A Publisher"));
        assert_eq!(fb.isbn, None);
        assert_eq!(fb.series, None);
    }

    #[test]
    fn a_dryrun_of_an_extraction_reads_no_filename_unless_given_a_stem() {
        let dir = tempdir().expect("tempdir");
        std::fs::write(dir.path().join("01.txt"), "A paragraph of prose.\n").expect("member");
        // A rule file whose name the filename parser would read a whole
        // biblio out of.
        let path = dir
            .path()
            .join("An Author - A Title (2020, A Publisher).toml");
        std::fs::write(
            &path,
            "schema = 1\n[members]\ninclude = [\"*.txt\"]\n[units]\nby = \"file\"\n\
             [structure]\nunit_titles = \"none\"\nheadings = \"none\"\n",
        )
        .expect("rule");
        let rule = bookrack_extract::rule::RuleFile::load(&path).expect("load");
        let source = rule.read().expect("read");
        let params = DryrunParams::default();
        let extraction = rule
            .extract(&source, &params.heading_patterns)
            .expect("extract");

        let rec = dryrun_extraction(&extraction, None, &path, &params);
        assert_eq!(rec.extract_outcome, "extracted", "{:?}", rec.error);
        assert_eq!(rec.adapter.as_deref(), Some("rule-text"));
        assert_eq!(rec.source_tag.as_deref(), Some("rule"));
        assert_eq!(rec.filename_template, None);
        assert!(rec.filename_biblio.is_none());
        assert_eq!(rec.base_attrs.expect("base attrs").title, None);
        assert!(rec.chunks.is_some());

        // The same extraction with the stem offered: the parser reads it.
        let stem = path.file_stem().and_then(|s| s.to_str());
        let rec = dryrun_extraction(&extraction, stem, &path, &params);
        assert_eq!(rec.filename_template.as_deref(), Some("calibre"));
        assert_eq!(
            rec.base_attrs.expect("base attrs").title.as_deref(),
            Some("A Title")
        );
    }

    #[test]
    fn a_rule_dryrun_reports_the_book_with_its_units_and_their_numbering() {
        let dir = tempdir().expect("tempdir");
        for name in ["01.txt", "02.txt", "04.txt"] {
            std::fs::write(
                dir.path().join(name),
                "A paragraph of prose long enough to stand as the body of one unit.\n",
            )
            .expect("member");
        }
        let path = dir.path().join("rule.toml");
        std::fs::write(
            &path,
            "schema = 1\n[members]\ninclude = [\"*.txt\"]\n[units]\nby = \"file\"\n\
             [structure]\nunit_titles = \"none\"\nheadings = \"none\"\n\
             [biblio]\ntitle = \"A Field Guide\"\n",
        )
        .expect("rule");

        let report = dryrun_rule(&path, &DryrunParams::default()).expect("dryrun");
        assert_eq!(report.units, 3);
        assert_eq!(report.completeness.numbered, 3);
        assert_eq!(report.completeness.gaps, vec![3]);
        assert!(
            report.fallbacks.iter().any(|f| f.kind == "rule:gap"),
            "{:?}",
            report.fallbacks
        );
        assert_eq!(report.book.extract_outcome, "extracted");
        assert_eq!(report.book.adapter.as_deref(), Some("rule-text"));
        assert_eq!(
            report.book.base_attrs.expect("base attrs").title.as_deref(),
            Some("A Field Guide")
        );
        let json =
            serde_json::to_value(dryrun_rule(&path, &DryrunParams::default()).expect("dryrun"))
                .expect("serialize");
        assert_eq!(json["units"], 3);
        assert_eq!(json["completeness"]["gaps"][0], 3);

        // A rule that cannot run is an error, not a report.
        std::fs::write(&path, "schema = 1\nstray = 1\n").expect("rule");
        let err = dryrun_rule(&path, &DryrunParams::default()).expect_err("an unknown key");
        assert!(
            matches!(
                err,
                crate::pipeline::book::IngestError::Rule(
                    bookrack_extract::rule::RuleError::Parse { .. }
                )
            ),
            "{err:?}"
        );
    }

    #[test]
    fn a_non_calibre_filename_leaves_the_filename_biblio_layer_absent() {
        let dir = tempdir().expect("tempdir");
        let path = write_html(dir.path(), "tiny.html", "Body.");
        let rec = DryrunBookReport::simulate(&path, &DryrunParams::default());
        assert_eq!(rec.extract_outcome, "extracted");
        assert!(rec.filename_template.is_none());
        assert!(rec.filename_biblio.is_none());
    }

    #[test]
    fn the_effective_layer_mirrors_the_view_the_audit_consumed() {
        let dir = tempdir().expect("tempdir");
        let path = write_html(dir.path(), "tiny.html", "Body.");
        let rec = DryrunBookReport::simulate(&path, &DryrunParams::default());
        let effective = rec.effective.expect("effective populated on success");
        // The HTML adapter surfaces `<title>` as the title field, so the
        // effective view carries at least that. The in-memory catalog
        // has no overrides, so the trail stays empty.
        assert_eq!(
            effective.fields.get("title").map(String::as_str),
            Some("A Title")
        );
        assert!(effective.overrides_applied.is_empty());
        assert!(rec.inherited_from_parent.is_none());
    }

    #[test]
    fn dryrun_skips_chunking_on_request() {
        let dir = tempdir().expect("tempdir");
        let path = write_html(dir.path(), "tiny.html", "Some prose body.");
        let params = DryrunParams {
            skip_chunks: true,
            ..Default::default()
        };
        let rec = DryrunBookReport::simulate(&path, &params);
        assert_eq!(rec.extract_outcome, "extracted");
        assert!(rec.chunks.is_none());
        // The metadata audit still runs.
        assert!(rec.verdict.is_some());
    }

    #[test]
    fn dryrun_records_unsupported_format() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("a.mobi");
        fs::write(&path, b"not really a mobi").expect("write");
        let rec = DryrunBookReport::simulate(&path, &DryrunParams::default());
        assert_eq!(rec.extract_outcome, "unsupported");
        assert!(rec.error.as_deref().unwrap_or("").contains("mobi"));
        assert!(rec.verdict.is_none());
    }

    #[test]
    fn summarize_counts_verdicts_and_grades() {
        let dir = tempdir().expect("tempdir");
        let a = write_html(dir.path(), "a.html", "Paragraph one.");
        let b = write_html(dir.path(), "b.html", "Paragraph two.");
        let reports = vec![
            DryrunBookReport::simulate(&a, &DryrunParams::default()),
            DryrunBookReport::simulate(&b, &DryrunParams::default()),
        ];
        let summary = DryrunBookReport::summarize(&reports);
        assert_eq!(summary.n_files, 2);
        assert_eq!(summary.formats.get("html").copied(), Some(2));
        assert_eq!(summary.extract_outcomes.get("extracted").copied(), Some(2));
        assert!(summary.verdicts.values().sum::<usize>() == 2);
        // At least the title field shows up across both books.
        let title_grades = summary.field_grades.get("title").expect("title grades");
        assert_eq!(title_grades.values().sum::<usize>(), 2);
        // The histogram exists, even if both books happened to record zero
        // base-attrs actions on this fixture.
        let _ = summary.base_attrs_action_counts;
        // Two clean synthetic HTML books cannot raise TOC anomaly
        // tokens, so the histogram stays empty here.
        assert!(summary.toc_anomaly_counts.is_empty());
    }

    #[test]
    fn summarize_counts_toc_anomalies() {
        // The synthetic HTML extractor cannot trigger TOC shape signals,
        // so seed two `DryrunBookReport`s directly to drive the
        // histogram. One book raises two shape tokens; the second stays
        // clean.
        let raised = DryrunBookReport {
            stem: "raised".to_string(),
            format: "epub".to_string(),
            bytes: 0,
            extract_outcome: "extracted".to_string(),
            adapter: Some("epub".to_string()),
            blocks: Some(200),
            toc_stats: None,
            structure: None,
            chunks: None,
            source_tag: None,
            filename_template: None,
            biblio: None,
            filename_biblio: None,
            base_attrs: None,
            base_attrs_actions: vec![],
            effective: None,
            inherited_from_parent: None,
            audit_profile: "default".to_string(),
            audit_fields: Some(vec![]),
            audit_shape_flags: Some(vec![
                "toc:unanchored_some".to_string(),
                "toc:unanchored_half".to_string(),
            ]),
            verdict: Some("needs_work".to_string()),
            confidence: Some("low".to_string()),
            elapsed_ms: 0,
            error: None,
        };
        let mut clean = raised.clone();
        clean.stem = "clean".to_string();
        clean.audit_shape_flags = Some(vec![]);
        clean.verdict = Some("clean".to_string());
        clean.confidence = Some("high".to_string());

        let summary = DryrunBookReport::summarize(&[raised, clean]);
        assert_eq!(
            summary
                .toc_anomaly_counts
                .get("toc:unanchored_some")
                .copied(),
            Some(1)
        );
        assert_eq!(
            summary
                .toc_anomaly_counts
                .get("toc:unanchored_half")
                .copied(),
            Some(1)
        );
        assert_eq!(summary.toc_anomaly_counts.len(), 2);
    }

    #[test]
    fn summarize_aggregates_base_attrs_action_counts() {
        // One book triggers the filename fallback for several fields; a
        // second book stays clean. The histogram should reflect both.
        let dir = tempdir().expect("tempdir");
        let triggered = write_html(
            dir.path(),
            "Alice Author - A Sample Title (2006, Sample Press).html",
            "Body.",
        );
        let clean = write_html(dir.path(), "tiny.html", "Body.");
        let reports = vec![
            DryrunBookReport::simulate(&triggered, &DryrunParams::default()),
            DryrunBookReport::simulate(&clean, &DryrunParams::default()),
        ];
        let summary = DryrunBookReport::summarize(&reports);
        let publisher_fallback = summary
            .base_attrs_action_counts
            .get("filename_fallback:publisher")
            .copied()
            .unwrap_or(0);
        let year_fallback = summary
            .base_attrs_action_counts
            .get("filename_fallback:year")
            .copied()
            .unwrap_or(0);
        assert_eq!(publisher_fallback, 1);
        assert_eq!(year_fallback, 1);
    }

    /// One walk serves both kinds: it recurses, sorts, compares
    /// extensions without regard to case, and takes either kind's list.
    #[test]
    fn collect_files_walks_nested_directories_under_either_extension_list() {
        let dir = tempdir().expect("tempdir");
        let sub = dir.path().join("nested");
        fs::create_dir(&sub).expect("mkdir");
        for path in [
            dir.path().join("b.html"),
            dir.path().join("A.HTML"),
            dir.path().join("notes.md"),
            sub.join("c.html"),
        ] {
            fs::write(&path, b"x").expect("write");
        }
        let expected = vec![
            dir.path().join("A.HTML"),
            dir.path().join("b.html"),
            sub.join("c.html"),
        ];

        let book_list = bookrack_metadata::AuditData::default_data().book_extensions;
        assert!(book_list.iter().any(|e| e == "html"), "{book_list:?}");
        assert_eq!(collect_files(dir.path(), &book_list), expected);
        assert_eq!(collect_files(dir.path(), PAPER_EXTENSIONS), expected);

        // A file path is its own walk when its extension is accepted.
        let single = dir.path().join("b.html");
        assert_eq!(collect_files(&single, PAPER_EXTENSIONS), vec![single]);
        assert!(collect_files(&dir.path().join("notes.md"), PAPER_EXTENSIONS).is_empty());
    }

    fn body(text: &str) -> Block {
        Block {
            kind: BlockKind::Body,
            text: text.to_string(),
            source_unit: 1,
            style: None,
        }
    }

    fn heading(level: u8, text: &str) -> Block {
        Block {
            kind: BlockKind::Heading { level },
            text: text.to_string(),
            source_unit: 1,
            style: None,
        }
    }

    fn block(kind: BlockKind, text: &str) -> Block {
        Block {
            kind,
            text: text.to_string(),
            source_unit: 1,
            style: None,
        }
    }

    /// The paper report's tree counts for `blocks`, built as a dry run
    /// builds them.
    fn tree_counts(abstract_text: Option<&str>, blocks: &[Block]) -> DryrunPaperReport {
        let mut corpus = Corpus::open_in_memory().expect("corpus");
        let mut record = DryrunPaperReport::default();
        record_structure(
            &mut corpus,
            &mut record,
            abstract_text.map(str::to_string),
            blocks,
        )
        .expect("structure");
        record
    }

    #[test]
    fn the_tree_counts_section_and_body_leaves() {
        let blocks = vec![
            heading(1, "Introduction"),
            body("Lorem ipsum"),
            heading(1, "Methods"),
            body("Tools we used"),
            body("More on tools"),
        ];
        let p = tree_counts(Some("This is the abstract."), &blocks);
        // Work + abstract + (section + heading_leaf) * 2 + body * 3
        assert_eq!(p.predicted_nodes, Some(1 + 1 + 2 * 2 + 3));
        assert_eq!(p.predicted_sections, Some(2));
        assert_eq!(p.predicted_subsections, Some(0));
        assert_eq!(p.predicted_heading_leaves, Some(2));
        assert_eq!(p.predicted_body_leaves, Some(3));
        assert_eq!(p.predicted_caption_leaves, Some(0));
    }

    #[test]
    fn the_tree_auto_opens_a_section_for_an_orphan_subsection() {
        let blocks = vec![heading(2, "Background"), body("Lorem")];
        let p = tree_counts(None, &blocks);
        // Work + implicit section + subsection organizer + heading leaf + body leaf
        assert_eq!(p.predicted_nodes, Some(1 + 1 + 1 + 1 + 1));
        assert_eq!(p.predicted_sections, Some(1));
        assert_eq!(p.predicted_subsections, Some(1));
        assert_eq!(p.predicted_heading_leaves, Some(1));
        assert_eq!(p.predicted_body_leaves, Some(1));
    }

    #[test]
    fn the_tree_skips_empty_and_abstract_blocks() {
        let blocks = vec![
            block(BlockKind::Abstract, "Already in the abstract"),
            body("   "),
            body("Lorem"),
        ];
        let p = tree_counts(Some("the abstract"), &blocks);
        // Work + abstract + one body
        assert_eq!(p.predicted_nodes, Some(1 + 1 + 1));
        assert_eq!(p.predicted_body_leaves, Some(1));
    }

    /// Every count the report gives matches the rows the tree left in
    /// the dry run's corpus, counted by node type: one block stream
    /// holds each kind of block the paper structure handles, including
    /// the ones it drops.
    #[test]
    fn paper_dryrun_counts_equal_persisted_in_memory_corpus_nodes_across_node_types() {
        let blocks = vec![
            block(BlockKind::Abstract, "The abstract, colored in the stream."),
            heading(2, "1.1 An orphan subsection"),
            body("A paragraph under the orphan."),
            heading(3, "A third-level heading"),
            block(BlockKind::Caption, "Figure 1. A caption."),
            body("   "),
            heading(1, "2 Methods"),
            body("A paragraph under Methods."),
            block(BlockKind::Caption, "Figure 2. Another caption."),
            block(BlockKind::Footnote, "A footnote the paper tree drops."),
        ];
        let mut corpus = Corpus::open_in_memory().expect("corpus");
        let mut record = DryrunPaperReport::default();
        record_structure(
            &mut corpus,
            &mut record,
            Some("An abstract.".to_string()),
            &blocks,
        )
        .expect("structure");

        let root = corpus
            .partition_for_intake(SIMULATED_INTAKE_ID)
            .expect("partition lookup")
            .expect("the tree's partition")
            .book_root_id;
        let nodes = corpus.book_nodes(root).expect("nodes");
        let of = |node_type: NodeType| nodes.iter().filter(|n| n.node_type == node_type).count();
        let anchor = paper::abstract_anchor(SIMULATED_INTAKE_ID);
        let body_leaves = nodes
            .iter()
            .filter(|n| {
                n.node_type == NodeType::Paragraph && n.stable_anchor.as_deref() != Some(&anchor)
            })
            .count();

        // Work, abstract, auto-opened section, subsection and its heading,
        // body, deep heading, caption, Methods section and its heading,
        // body, caption.
        assert_eq!(nodes.len(), 12);
        assert_eq!(record.predicted_nodes, Some(nodes.len()));
        assert_eq!(record.predicted_sections, Some(of(NodeType::Section)));
        assert_eq!(record.predicted_subsections, Some(of(NodeType::Subsection)));
        assert_eq!(record.predicted_heading_leaves, Some(of(NodeType::Heading)));
        assert_eq!(record.predicted_body_leaves, Some(body_leaves));
        assert_eq!(
            record.predicted_caption_leaves,
            Some(of(NodeType::FigureCaption))
        );
        assert_eq!(
            [
                of(NodeType::Section),
                of(NodeType::Subsection),
                of(NodeType::Heading),
                body_leaves,
                of(NodeType::FigureCaption),
            ],
            [2, 1, 3, 2, 2],
        );
    }

    /// A paper file that extracts runs every stage and fills the tree
    /// counts; one that cannot be extracted says why and counts nothing.
    #[test]
    fn a_paper_dry_run_counts_an_extracted_file_and_records_an_unsupported_one() {
        let dir = tempdir().expect("tempdir");
        let path = write_html(
            dir.path(),
            "paper.html",
            "The body of a synthetic paper, one paragraph long.",
        );
        let rec = DryrunPaperReport::simulate(&path, &DryrunPaperParams::default());
        assert_eq!(rec.extract_outcome, "extracted", "{:?}", rec.error);
        assert!(rec.error.is_none());
        assert!(rec.predicted_nodes.is_some_and(|n| n > 1), "{rec:?}");
        assert!(rec.predicted_body_leaves.is_some_and(|n| n >= 1), "{rec:?}");
        assert!(rec.predicted_caption_leaves.is_some());
        assert!(rec.predicted_chunks.is_some());

        let mobi = dir.path().join("a.mobi");
        fs::write(&mobi, b"not really a mobi").expect("write");
        let rec = DryrunPaperReport::simulate(&mobi, &DryrunPaperParams::default());
        assert_eq!(rec.extract_outcome, "unsupported");
        assert!(rec.error.as_deref().unwrap_or("").contains("mobi"));
        assert!(rec.predicted_nodes.is_none());
    }

    #[test]
    fn summarize_aggregates_hit_rates_per_field() {
        let reports = vec![
            DryrunPaperReport {
                format: "pdf".to_string(),
                extract_outcome: "extracted".to_string(),
                doi: Some("10.1/abc".to_string()),
                arxiv_id: Some("2304.00001".to_string()),
                venue: Some("Synthetic Conference".to_string()),
                issn: Some("0000-0000".to_string()),
                abstract_source: Some("heading".to_string()),
                title: Some("Synthetic Findings in Test Spaces".to_string()),
                year: Some(2017),
                ..Default::default()
            },
            DryrunPaperReport {
                format: "pdf".to_string(),
                extract_outcome: "extracted".to_string(),
                doi: None,
                abstract_source: Some("first_page_long_para".to_string()),
                title: Some("Some Other Paper".to_string()),
                ..Default::default()
            },
            DryrunPaperReport {
                format: "pdf".to_string(),
                extract_outcome: "needs_ocr".to_string(),
                error: Some("no text layer".to_string()),
                ..Default::default()
            },
        ];
        let s = DryrunPaperReport::summarize(&reports);
        assert_eq!(s.n_files, 3);
        assert_eq!(s.formats.get("pdf"), Some(&3));
        assert_eq!(s.extract_outcomes.get("extracted"), Some(&2));
        assert_eq!(s.extract_outcomes.get("needs_ocr"), Some(&1));
        assert_eq!(s.doi_hits, 1);
        assert_eq!(s.arxiv_hits, 1);
        assert_eq!(s.venue_hits, 1);
        assert_eq!(s.issn_hits, 1);
        assert_eq!(s.abstract_hits, 2);
        assert_eq!(s.abstract_sources.get("heading"), Some(&1));
        assert_eq!(s.abstract_sources.get("first_page_long_para"), Some(&1));
        assert_eq!(s.title_hits, 2);
        assert_eq!(s.year_hits, 1);
    }

    // -----------------------------------------------------------------
    // A paper dry run extracts with the library's overlays.
    // -----------------------------------------------------------------

    /// A data root whose `audit-rules/` holds `files`.
    fn library_with_rules(files: &[(&str, &str)]) -> (tempfile::TempDir, Config) {
        let tmp = tempdir().expect("tempdir");
        let cfg = Config::new(tmp.path().to_path_buf());
        fs::create_dir_all(cfg.audit_rules_dir()).expect("audit-rules dir");
        for (name, body) in files {
            fs::write(cfg.audit_rules_dir().join(name), body).expect("write overlay");
        }
        (tmp, cfg)
    }

    /// The one report a paper dry run of `body`, laid down as
    /// `paper.txt` under `cfg`'s data root, writes.
    fn paper_report_of(cfg: &Config, body: &str) -> DryrunPaperReport {
        let input = cfg.data_dir().join("items");
        fs::create_dir_all(&input).expect("create input dir");
        fs::write(input.join("paper.txt"), body).expect("write paper");
        paper_report_under(cfg, &input)
    }

    /// The one report a paper dry run of `input`, a directory holding
    /// one paper, writes.
    fn paper_report_under(cfg: &Config, input: &Path) -> DryrunPaperReport {
        let outcome = run(cfg, ItemKind::Paper, input, None, false, None).expect("paper dry run");
        let KindDryrunOutcome::Paper(outcome) = outcome else {
            panic!("a paper dry run answers with a paper outcome");
        };
        let jsonl = fs::read_to_string(&outcome.jsonl_path).expect("read report");
        let mut reports: Vec<DryrunPaperReport> = jsonl
            .lines()
            .map(|line| serde_json::from_str(line).expect("a report line"))
            .collect();
        assert_eq!(reports.len(), 1, "{jsonl}");
        reports.remove(0)
    }

    /// A paper whose two `Section N` lines are chapter markers only to
    /// a heading overlay that adds `section` as a chapter unit.
    const SECTION_MARKED: &str = "A Synthetic Paper\n\n\
        Section 1\n\nThe first section describes the method in plain terms.\n\n\
        Section 2\n\nThe second section reports what the method found.\n";

    /// A paper whose two `Chapter N` lines the shipped heading patterns
    /// mark.
    const CHAPTER_MARKED: &str = "A Synthetic Paper\n\n\
        Chapter 1\n\nThe first chapter describes the method in plain terms.\n\n\
        Chapter 2\n\nThe second chapter reports what the method found.\n";

    #[test]
    fn a_paper_dry_run_marks_headings_by_the_library_heading_overlay() {
        let (_plain, shipped) = library_with_rules(&[]);
        let (_ruled, overlaid) = library_with_rules(&[(
            "headings.toml",
            "schema_version = 1\n\n[latin]\nchapter_units = [\"section\"]\n",
        )]);

        let without = paper_report_of(&shipped, SECTION_MARKED);
        let with = paper_report_of(&overlaid, SECTION_MARKED);

        assert_eq!(without.heading_blocks, Some(0), "{without:?}");
        assert_eq!(with.heading_blocks, Some(2), "{with:?}");
        assert_eq!(with.predicted_heading_leaves, Some(2), "{with:?}");
    }

    #[test]
    fn a_paper_dry_run_extracts_with_the_library_profile_overlay() {
        let (_plain, shipped) = library_with_rules(&[]);
        let (_ruled, overlaid) = library_with_rules(&[(
            "audit_profile.local.toml",
            "schema_version = 1\n\n[extract]\ntxt_toc_enabled = false\n",
        )]);

        let without = paper_report_of(&shipped, CHAPTER_MARKED);
        let with = paper_report_of(&overlaid, CHAPTER_MARKED);

        assert_eq!(without.heading_blocks, Some(2), "{without:?}");
        assert_eq!(with.heading_blocks, Some(0), "{with:?}");
        assert_eq!(with.predicted_heading_leaves, Some(0), "{with:?}");
    }

    /// A constant-vector embedder for the glean the dry run is held to.
    struct Constant;

    impl bookrack_embed::Embedder for Constant {
        fn embed_batch(
            &self,
            texts: &[String],
        ) -> impl std::future::Future<Output = bookrack_embed::Result<Vec<Vec<f32>>>> + Send
        {
            let n = texts.len();
            async move { Ok(vec![vec![0.25f32; 8]; n]) }
        }
    }

    /// What a paper dry run reports a file to be is what a glean of
    /// that file writes: the identifiers, title, year, and abstract
    /// IDENTIFY recovers, and the number of nodes STRUCTURE builds.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_paper_dry_run_reports_the_identity_and_tree_a_glean_writes() {
        let (tmp, cfg) = library_with_rules(&[]);
        let input = tmp.path().join("items");
        fs::create_dir_all(&input).expect("create input dir");
        let file = input.join("arxiv-2304.00001.html");
        fs::write(
            &file,
            "<!doctype html><html><head><title>Synthetic Findings in Test Spaces</title>\
             <meta name=\"author\" content=\"An Author\"></head><body>\
             <h1>Synthetic Findings in Test Spaces</h1>\
             <p>Abstract. This synthetic paper reports what a dry run and a glean \
             recover from one source, in enough words to be an abstract.</p>\
             <h2>Method</h2><p>The method is described in plain terms.</p>\
             <h2>Results</h2><p>The results are reported in plain terms.</p>\
             </body></html>",
        )
        .expect("write paper");
        let report = paper_report_under(&cfg, &input);

        let mut corpus = Corpus::open_in_memory().expect("corpus");
        let mut catalog = Catalog::open_in_memory().expect("catalog");
        let glean = paper::glean_paper(
            &file,
            &mut corpus,
            &mut catalog,
            &tmp.path().join("lancedb_papers"),
            &tmp.path().join("papers"),
            &Constant,
            &paper::GleanParams::default(),
        )
        .await
        .expect("glean");
        let attrs = catalog
            .publication_attrs(glean.intake_id, ItemKind::Paper)
            .expect("read attrs")
            .expect("a glean writes the paper's attrs");

        assert_eq!(report.arxiv_id.as_deref(), Some("2304.00001"), "{report:?}");
        assert_eq!(report.year, Some(2023), "{report:?}");
        assert!(report.title.is_some(), "{report:?}");
        assert!(report.abstract_source.is_some(), "{report:?}");
        assert_eq!(report.doi, glean.doi);
        assert_eq!(report.arxiv_id, glean.arxiv_id);
        assert_eq!(report.venue, glean.venue);
        assert_eq!(report.abstract_source, glean.abstract_source);
        assert_eq!(report.title, attrs.title);
        assert_eq!(report.year.map(|y| y.to_string()), attrs.year);
        assert_eq!(report.issn, attrs.issn);
        assert_eq!(report.predicted_nodes, Some(glean.nodes_written));
    }

    // -----------------------------------------------------------------
    // What a failed file records, and what a run logs.
    // -----------------------------------------------------------------

    /// The report of the file at `path` under `kind`'s simulation.
    fn simulated(kind: ItemKind, path: &Path) -> (String, Option<String>) {
        match kind {
            ItemKind::Book => {
                let r = DryrunBookReport::simulate(path, &DryrunParams::default());
                (r.extract_outcome, r.error)
            }
            _ => {
                let r = DryrunPaperReport::simulate(path, &DryrunPaperParams::default());
                (r.extract_outcome, r.error)
            }
        }
    }

    /// A file that is gone by the time it is read — removed after the
    /// walk listed it — records the reason the read failed, not only
    /// that reading failed.
    #[test]
    fn a_file_that_cannot_be_read_records_the_cause() {
        let dir = tempdir().expect("tempdir");
        let gone = dir.path().join("gone.txt");
        let cause = fs::read(&gone).expect_err("the file does not exist");
        for kind in KINDS {
            let (outcome, error) = simulated(kind, &gone);
            assert_eq!(outcome, "error", "{kind:?}");
            assert_eq!(
                error.as_deref(),
                Some(format!("I/O error: {cause}").as_str()),
                "{kind:?}"
            );
        }
    }

    /// A run logs its walk and each simulated file as events — the walk
    /// at info, with the kind and the file count; each file at debug,
    /// with its stem, format, and outcome — rather than writing them to
    /// the stderr of whatever process serves it.
    #[test]
    fn a_dry_run_logs_its_walk_and_each_file_as_events() {
        for kind in KINDS {
            let tmp = tempdir().expect("tempdir");
            let cfg = Config::new(tmp.path().to_path_buf());
            let items = tmp.path().join("items");
            fs::create_dir_all(&items).expect("create input dir");
            for stem in ["first", "second"] {
                fs::write(
                    items.join(format!("{stem}.txt")),
                    b"A title\n\nA paragraph.\n",
                )
                .expect("write input");
            }

            let target = module_path!()
                .strip_suffix("::tests")
                .expect("the module's tests");
            let events = crate::log_capture::logged(target, || {
                run(&cfg, kind, &items, None, false, None).expect("dry run");
            });

            let walk: Vec<_> = events
                .iter()
                .filter(|e| e["level"] == "INFO")
                .filter(|e| e["fields"]["message"] == "dry run walking files")
                .collect();
            assert_eq!(walk.len(), 1, "{kind:?}: {events:#?}");
            assert_eq!(walk[0]["fields"]["files"], 2, "{kind:?}: {events:#?}");
            assert_eq!(
                walk[0]["fields"]["kind"],
                kind.as_scope_str(),
                "{kind:?}: {events:#?}"
            );
            let files: Vec<_> = events
                .iter()
                .filter(|e| e["level"] == "DEBUG")
                .map(|e| {
                    let field = |key: &str| e["fields"][key].as_str().unwrap_or("").to_owned();
                    (field("stem"), field("format"), field("outcome"))
                })
                .collect();
            let simulated =
                |stem: &str| (stem.to_owned(), "txt".to_owned(), "extracted".to_owned());
            assert_eq!(
                files,
                [simulated("first"), simulated("second")],
                "{kind:?}: {events:#?}"
            );
        }
    }

    /// A walk logs a progress count at info every twentieth of its
    /// files, short of the last: forty files count at every second one,
    /// from 2 to 38.
    #[test]
    fn a_dry_run_logs_its_progress_every_twentieth_of_the_walk() {
        const FILES: usize = 40;
        for kind in KINDS {
            let tmp = tempdir().expect("tempdir");
            let cfg = Config::new(tmp.path().to_path_buf());
            let items = tmp.path().join("items");
            fs::create_dir_all(&items).expect("create input dir");
            for i in 0..FILES {
                fs::write(items.join(format!("item-{i:02}.txt")), b"A paragraph.\n")
                    .expect("write input");
            }

            let target = module_path!()
                .strip_suffix("::tests")
                .expect("the module's tests");
            let events = crate::log_capture::logged(target, || {
                run(&cfg, kind, &items, None, false, None).expect("dry run");
            });

            let progress: Vec<_> = events
                .iter()
                .filter(|e| e["level"] == "INFO")
                .filter(|e| e["fields"]["message"] == "dry run progress")
                .collect();
            let done: Vec<u64> = progress
                .iter()
                .map(|e| e["fields"]["done"].as_u64().expect("a done count"))
                .collect();
            assert_eq!(
                done,
                (1..20).map(|k| 2 * k).collect::<Vec<u64>>(),
                "{kind:?}: {events:#?}"
            );
            assert!(
                progress.iter().all(|e| e["fields"]["files"] == FILES as u64
                    && e["fields"]["kind"] == kind.as_scope_str()),
                "{kind:?}: {progress:#?}"
            );
        }
    }

    /// The broken-down time turns the year at its first second and
    /// keeps the century rule: 2100 has no 29 February, 2000 has one.
    #[test]
    fn the_calendar_turns_each_year_at_its_first_second_and_keeps_the_century_rule() {
        assert_eq!(unix_to_ymdhms(31_535_999), (1970, 12, 31, 23, 59, 59));
        assert_eq!(unix_to_ymdhms(31_536_000), (1971, 1, 1, 0, 0, 0));
        assert_eq!(unix_to_ymdhms(951_782_400), (2000, 2, 29, 0, 0, 0));
        assert_eq!(unix_to_ymdhms(4_107_542_400), (2100, 3, 1, 0, 0, 0));
    }

    /// The summary counts each book's confidence and, per field, each
    /// flag the audit raised.
    #[test]
    fn summarize_counts_confidence_and_flags_per_field() {
        let dir = tempdir().expect("tempdir");
        let path = write_html(dir.path(), "a.html", "A paragraph of prose.");
        let report = DryrunBookReport::simulate(&path, &DryrunParams::default());
        let confidence = report
            .confidence
            .clone()
            .expect("the audit graded the book");
        let (field, flag) = report
            .audit_fields
            .as_deref()
            .unwrap_or_default()
            .iter()
            .find_map(|f| f.flags.first().map(|flag| (f.field.clone(), flag.clone())))
            .expect("the audit flagged a field");

        let summary = DryrunBookReport::summarize(&[report.clone(), report]);

        assert_eq!(summary.confidence.get(&confidence), Some(&2), "{summary:?}");
        assert_eq!(
            summary
                .flag_counts
                .get(&field)
                .and_then(|flags| flags.get(&flag)),
            Some(&2),
            "{field} {flag}: {summary:?}"
        );
    }

    /// Any one field the filename parser read marks the template; none
    /// read marks nothing.
    #[test]
    fn any_one_filename_field_marks_the_template() {
        assert_eq!(filename_template_label(&FilenameBiblio::default()), None);
        let one = |set: fn(&mut FilenameBiblio)| {
            let mut fb = FilenameBiblio::default();
            set(&mut fb);
            filename_template_label(&fb)
        };
        for (field, set) in [
            (
                "title",
                (|fb| fb.title = Some("t".into())) as fn(&mut FilenameBiblio),
            ),
            ("author", |fb| fb.author = Some("a".into())),
            ("year", |fb| fb.year = Some("2020".into())),
            ("publisher", |fb| fb.publisher = Some("p".into())),
            ("isbn", |fb| fb.isbn = Some("9780000000000".into())),
        ] {
            assert_eq!(one(set).as_deref(), Some("calibre"), "{field}");
        }
    }

    /// The one report a book dry run of `input`, a directory holding one
    /// book, writes, as JSON.
    fn book_report_under(
        cfg: &Config,
        input: &Path,
        no_chunk: bool,
        profile: Option<&str>,
    ) -> serde_json::Value {
        let outcome =
            run(cfg, ItemKind::Book, input, None, no_chunk, profile).expect("book dry run");
        let KindDryrunOutcome::Book(outcome) = outcome else {
            panic!("a book dry run answers with a book outcome");
        };
        let jsonl = fs::read_to_string(&outcome.jsonl_path).expect("read report");
        let mut reports: Vec<serde_json::Value> = jsonl
            .lines()
            .map(|line| serde_json::from_str(line).expect("a report line"))
            .collect();
        assert_eq!(reports.len(), 1, "{jsonl}");
        reports.remove(0)
    }

    /// The report's audit row for `title`.
    fn title_row(report: &serde_json::Value) -> serde_json::Value {
        report["audit_fields"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|row| row["field"] == "title")
            .cloned()
            .unwrap_or_default()
    }

    /// A book dry run grades with the library's audit data and the
    /// profile it is named, and skips chunking when asked: each reaches
    /// the report of the book it walks. An overlay that lists the book's
    /// title as a placeholder word drops the extracted title before the
    /// audit, which then finds none.
    #[test]
    fn a_book_dry_run_carries_the_library_data_the_named_profile_and_the_chunk_switch() {
        const TITLED: &str = "<!doctype html><html><head><title>Zymurgy</title></head>\
            <body><h1>Heading</h1><p>A paragraph of a book titled with a rare word.</p>\
            </body></html>";
        let (_plain, shipped) = library_with_rules(&[]);
        let (_ruled, overlaid) = library_with_rules(&[(
            "audit_data.toml",
            "schema_version = 1\n\n[title]\nplaceholder_words = [\"zymurgy\"]\n",
        )]);
        for cfg in [&shipped, &overlaid] {
            let input = cfg.data_dir().join("items");
            fs::create_dir_all(&input).expect("create input dir");
            fs::write(input.join("book.html"), TITLED).expect("write book");
        }
        let items = |cfg: &Config| cfg.data_dir().join("items");

        let plain = book_report_under(&shipped, &items(&shipped), false, None);
        let ruled = book_report_under(&overlaid, &items(&overlaid), false, None);
        let named = book_report_under(&overlaid, &items(&overlaid), true, Some("strict"));

        assert_eq!(plain["base_attrs"]["title"], "Zymurgy", "{plain:#}");
        assert_eq!(title_row(&plain)["grade"], "medium", "{plain:#}");
        assert!(ruled["base_attrs"]["title"].is_null(), "{ruled:#}");
        assert_eq!(
            title_row(&ruled),
            serde_json::json!({ "field": "title", "grade": "missing", "flags": ["empty"] }),
            "{ruled:#}"
        );
        assert_eq!(ruled["audit_profile"], "default", "{ruled:#}");
        assert!(ruled["chunks"].is_object(), "{ruled:#}");
        assert_eq!(named["audit_profile"], "strict", "{named:#}");
        assert!(named["chunks"].is_null(), "{named:#}");
    }

    /// A paper dry run skips chunking when asked: the report predicts no
    /// chunk count at all.
    #[test]
    fn a_paper_dry_run_skips_chunking_when_asked() {
        let (_tmp, cfg) = library_with_rules(&[]);
        let input = cfg.data_dir().join("items");
        fs::create_dir_all(&input).expect("create input dir");
        fs::write(input.join("paper.txt"), CHAPTER_MARKED).expect("write paper");
        let report = |no_chunk: bool| {
            let KindDryrunOutcome::Paper(outcome) =
                run(&cfg, ItemKind::Paper, &input, None, no_chunk, None).expect("paper dry run")
            else {
                panic!("a paper dry run answers with a paper outcome");
            };
            let jsonl = fs::read_to_string(&outcome.jsonl_path).expect("read report");
            serde_json::from_str::<DryrunPaperReport>(jsonl.lines().next().expect("one report"))
                .expect("a report line")
        };

        assert!(report(false).predicted_chunks.is_some());
        assert_eq!(report(true).predicted_chunks, None);
    }

    /// The paper structuring pass runs on PDFs only: in a text paper a
    /// paragraph shaped like a figure caption stays body text. The
    /// report gives the file's size, counts the abstract, and plans it
    /// as one chunk.
    #[test]
    fn a_text_paper_skips_the_structuring_pass_and_counts_its_abstract() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("paper.txt");
        fs::write(
            &path,
            "A Synthetic Paper\n\n\
             Abstract: This synthetic abstract describes a fictional study in \
             enough words to be picked as the abstract of the paper.\n\n\
             Figure 1. A synthetic figure caption.\n\n\
             The body of the paper follows the abstract in one paragraph.\n",
        )
        .expect("write paper");

        let rec = DryrunPaperReport::simulate(&path, &DryrunPaperParams::default());

        assert_eq!(rec.extract_outcome, "extracted", "{:?}", rec.error);
        assert_eq!(rec.bytes, fs::metadata(&path).expect("paper").len());
        assert_eq!(rec.predicted_caption_leaves, Some(0), "{rec:?}");
        assert_eq!(rec.abstract_source.as_deref(), Some("heading"), "{rec:?}");
        assert!(rec.abstract_chars.is_some_and(|n| n > 0), "{rec:?}");
        assert_eq!(rec.predicted_chunks, Some(1), "{rec:?}");
    }

    /// A paper whose only body text is blank picks that blank text as
    /// its abstract: it counts no characters and plans no chunk.
    #[test]
    fn a_blank_abstract_counts_no_characters_and_plans_no_chunk() {
        let extraction = Extraction {
            blocks: vec![body("   ")],
            toc: bookrack_extract::Toc::default(),
            biblio: Biblio::default(),
            provenance: bookrack_extract::Provenance {
                adapter: "txt".into(),
                extractor_version: 1,
                text_layer_quality: bookrack_extract::TextLayerQuality::BornDigital,
                skipped_units: vec![],
                derived_from_sha256: None,
                partial_pages: None,
                source_of_structure: None,
                fallbacks: Vec::new(),
                rule: None,
            },
        };
        let mut record = DryrunPaperReport::default();

        identify_and_structure(
            Path::new("blank.txt"),
            &extraction,
            &DryrunPaperParams::default(),
            &mut record,
        )
        .expect("structure");

        assert_eq!(record.abstract_source.as_deref(), Some("first_long_para"));
        assert_eq!(record.abstract_chars, None, "{record:?}");
        assert_eq!(record.predicted_chunks, Some(0), "{record:?}");
    }
}
