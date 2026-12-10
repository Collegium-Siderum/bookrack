// SPDX-License-Identifier: Apache-2.0

//! The dry-run command body, for books and papers.
//!
//! Walks a path, runs one pipeline's pre-vector simulation on every
//! file the walk accepts, and writes a JSONL of per-file reports plus a
//! `.summary.json` sidecar of the aggregate. By default the artifacts
//! live under `<data_root>/dryruns/`, a directory both kinds write
//! into; after a run that writes there, that kind's own artifacts are
//! pruned to the newest [`DRYRUN_KEEP`] (books) or
//! [`PAPERS_DRYRUN_KEEP`] (papers).
//!
//! The walk, the simulate-write-prune sequence, and the `pipeline_runs`
//! row around it are shared. What each kind does its own way — the
//! catalog that row goes to, the artifact names its sweep matches, the
//! wording of its progress and errors — is held in [`Side`].

use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use bookrack_catalog::Catalog;
use bookrack_config::Config;
use bookrack_core::ItemKind;
use eyre::{Context, Result, eyre};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::audit_overlay;
use crate::input_error::CmdInputError;
use crate::pipeline::book::{self, DryrunBookReport, DryrunParams, DryrunSummary};
use crate::pipeline::paper::dryrun::{
    self as paper_dryrun, DryrunPaperParams, DryrunPaperReport, DryrunPaperSummary,
    PAPER_EXTENSIONS,
};
use crate::pipeline_runs::{RunHandle, close_run, open_run};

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
/// The run is recorded as a `pipeline_runs` row on the kind's own
/// catalog when that catalog can take one without being created or
/// migrated ([`open_dryrun_run`]). The reference kind has no dry run:
/// asking for one fails before anything is opened.
pub fn run(
    cfg: &Config,
    kind: ItemKind,
    path: &Path,
    out: Option<&Path>,
    no_chunk: bool,
    profile_name: Option<&str>,
) -> Result<KindDryrunOutcome> {
    let side = Side::of(kind)?;
    let run = open_dryrun_run(cfg, side);
    let result = run_inner(cfg, side, path, out, no_chunk, profile_name);
    close_dryrun_run(cfg, side, run, result.is_ok());
    result
}

fn run_inner(
    cfg: &Config,
    side: Side,
    path: &Path,
    out: Option<&Path>,
    no_chunk: bool,
    profile_name: Option<&str>,
) -> Result<KindDryrunOutcome> {
    match side {
        Side::Book => {
            let audit_data = audit_overlay::load_audit_data(cfg);
            let files = book::collect_files(path, &audit_data.book_extensions);
            announce(side, path, &files, &audit_data.book_extensions)?;
            let params = DryrunParams {
                skip_chunks: no_chunk,
                audit_data,
                audit_profile: audit_overlay::load_audit_profile(cfg, profile_name),
                heading_patterns: audit_overlay::load_heading_patterns(cfg),
                ..Default::default()
            };
            simulate(cfg, path, out, &files, |file| {
                book::dryrun_book(file, &params)
            })
            .map(KindDryrunOutcome::Book)
        }
        Side::Paper => {
            let files = paper_dryrun::collect_files(path);
            announce(side, path, &files, PAPER_EXTENSIONS)?;
            let params = DryrunPaperParams {
                skip_chunks: no_chunk,
                ..Default::default()
            };
            simulate(cfg, path, out, &files, |file| {
                paper_dryrun::dryrun_paper(file, &params)
            })
            .map(KindDryrunOutcome::Paper)
        }
    }
}

/// Refuse a walk that found nothing to simulate, naming the extensions
/// it accepts; otherwise say on stderr how many files it found.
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
    eprintln!(
        "{}: {} files under {}",
        side.command_line(),
        files.len(),
        path.display()
    );
    Ok(())
}

/// Simulate every file, write the artifacts, and prune the kind's own
/// when they went to the default directory.
fn simulate<R: Simulated>(
    cfg: &Config,
    path: &Path,
    out: Option<&Path>,
    files: &[PathBuf],
    simulate_one: impl Fn(&Path) -> R,
) -> Result<DryrunOutcome<R::Summary>> {
    let side = R::SIDE;
    let mut reports = Vec::with_capacity(files.len());
    let report_step = (files.len() / 20).max(1);
    for (i, file) in files.iter().enumerate() {
        let rec = simulate_one(file);
        eprintln!("{}", rec.progress_line());
        reports.push(rec);
        if (i + 1).is_multiple_of(report_step) && i + 1 < files.len() {
            eprintln!("  {}/{}", i + 1, files.len());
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

/// A per-file report, as the shared driver handles it.
trait Simulated: Serialize + Sized {
    /// The aggregate the summary sidecar holds.
    type Summary: Serialize;
    /// The kind whose names and wording a run of these reports takes.
    const SIDE: Side;
    /// One progress line for stderr, kept tight so even a
    /// thousand-file walk does not flood the terminal: the format and
    /// the kind's own key facts first, then the stem and the time.
    fn progress_line(&self) -> String;
    /// Fold the reports into the sidecar's aggregate.
    fn summarize(reports: &[Self]) -> Self::Summary;
}

impl Simulated for DryrunBookReport {
    type Summary = DryrunSummary;
    const SIDE: Side = Side::Book;

    fn progress_line(&self) -> String {
        let verdict = self.verdict.as_deref().unwrap_or("-");
        let confidence = self.confidence.as_deref().unwrap_or("-");
        format!(
            "  [{:6}] {:10} {:10} {} ({} ms)",
            self.format,
            verdict,
            confidence,
            short_stem(&self.stem),
            self.elapsed_ms
        )
    }

    fn summarize(reports: &[Self]) -> DryrunSummary {
        book::summarize(reports)
    }
}

impl Simulated for DryrunPaperReport {
    type Summary = DryrunPaperSummary;
    const SIDE: Side = Side::Paper;

    fn progress_line(&self) -> String {
        let abstract_src = self.abstract_source.as_deref().unwrap_or("-");
        let doi = if self.doi.is_some() { "doi" } else { "-" };
        let arxiv = if self.arxiv_id.is_some() {
            "arxiv"
        } else {
            "-"
        };
        format!(
            "  [{:6}] {:10} {:5} {:5} {} ({} ms)",
            self.format,
            abstract_src,
            doi,
            arxiv,
            short_stem(&self.stem),
            self.elapsed_ms
        )
    }

    fn summarize(reports: &[Self]) -> DryrunPaperSummary {
        paper_dryrun::summarize(reports)
    }
}

/// `stem` cut to 57 characters and an ellipsis when it runs past 60.
fn short_stem(stem: &str) -> String {
    if stem.chars().count() > 60 {
        let mut s: String = stem.chars().take(57).collect();
        s.push('…');
        s
    } else {
        stem.to_string()
    }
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

    /// The `pipeline_runs` command the run is recorded under.
    fn command(self) -> &'static str {
        match self {
            Self::Book => "dryrun",
            Self::Paper => "papers_dryrun",
        }
    }

    /// The catalog the run's row goes to: the one holding the kind's
    /// audit rows, which a rollup would aggregate. The
    /// `pipeline_run_summary` foreign key does not cross databases.
    fn catalog_db(self, cfg: &Config) -> PathBuf {
        match self {
            Self::Book => cfg.catalog_db(),
            Self::Paper => cfg.papers_catalog_db(),
        }
    }

    /// The file name [`Self::catalog_db`] is logged under.
    fn catalog_name(self) -> &'static str {
        match self {
            Self::Book => "catalog.db",
            Self::Paper => "papers_catalog.db",
        }
    }

    /// The command as an operator types it, leading the walk's line.
    fn command_line(self) -> &'static str {
        match self {
            Self::Book => "bookrack dryrun",
            Self::Paper => "bookrack papers dryrun",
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

/// Open the run's `pipeline_runs` row on the kind's own catalog
/// ([`Side::catalog_db`]). A catalog this preview may not write — one
/// that is missing, or one behind a revision an open would migrate —
/// skips tracking entirely: a preview must not materialise a database,
/// nor advance one through a forward-only migration, for a single
/// lifecycle row. An open failure logs and demotes to a NULL run id;
/// the dry run itself proceeds unchanged either way.
fn open_dryrun_run(cfg: &Config, side: Side) -> Option<RunHandle> {
    let catalog_db = side.catalog_db(cfg);
    let catalog = match Catalog::open_for_bookkeeping(&catalog_db) {
        Ok(Some(c)) => c,
        Ok(None) => return None,
        Err(err) => {
            tracing::warn!(
                error = %err,
                path = %catalog_db.display(),
                "{}: failed to open {} for pipeline_run lifecycle",
                side.command(),
                side.catalog_name(),
            );
            return None;
        }
    };
    open_run(
        &catalog,
        &catalog_db,
        side.command(),
        cfg.data_dir().to_str(),
    )
}

/// Close the run's row. No summary is computed: a dry run writes no
/// audit rows, so the rollup would be empty.
///
/// The close opens the catalog a second time, which is a failure point
/// the open already survived. When it fails the run is abandoned rather
/// than silently forgotten, so the row it leaves at `running` is one a
/// repair can still find. The same holds for a catalog that stopped
/// being writable between the two opens: the close does not migrate
/// its way back in.
fn close_dryrun_run(cfg: &Config, side: Side, run: Option<RunHandle>, ok: bool) {
    let Some(run) = run else {
        return;
    };
    let catalog = match Catalog::open_for_bookkeeping(&side.catalog_db(cfg)) {
        Ok(Some(c)) => c,
        Ok(None) => {
            run.abandon();
            return;
        }
        Err(err) => {
            tracing::warn!(
                error = %err,
                pipeline_run_id = run.id(),
                "{}: close path catalog open failed",
                side.command(),
            );
            run.abandon();
            return;
        }
    };
    close_run(&catalog, Some(run), ok);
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

    /// The catalog a kind's run row belongs on, written out rather than
    /// taken from [`Side::catalog_db`].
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

    /// A kind's catalog that would need migrating before the preview
    /// could record anything is left without a schema. The fixture is
    /// an empty file, which reads as schema revision 0 and so takes the
    /// same verdict an outdated database takes — without pinning a
    /// historical schema into the test. The witness is that a read-only
    /// open still finds no tables: a migrated file opens cleanly here.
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
            // fails — but the lifecycle legs around it have already run.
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

    /// The run row belongs to the catalog that holds the kind's audit
    /// rows: registering it on the other catalog would leave a future
    /// rollup on the far side of the cross-database foreign key. Both
    /// catalogs exist here, so the assertion discriminates between the
    /// two rather than between "registered" and "not".
    #[test]
    fn run_registers_its_pipeline_run_on_its_kinds_catalog() {
        for (kind, command) in [
            (ItemKind::Book, "dryrun"),
            (ItemKind::Paper, "papers_dryrun"),
        ] {
            let tmp = tempdir().expect("tempdir");
            let cfg = Config::new(tmp.path().to_path_buf());
            drop(Catalog::open_for_write_unbacked(&cfg.catalog_db()).expect("seed book catalog"));
            drop(
                Catalog::open_for_write_unbacked(&cfg.papers_catalog_db())
                    .expect("seed paper catalog"),
            );

            let empty = tmp.path().join("no-items");
            fs::create_dir_all(&empty).expect("create input dir");
            // No supported files under the input path: the run fails,
            // and the run row still closes with a terminal status.
            let _ = run(&cfg, kind, &empty, None, false, None);

            assert_eq!(
                run_commands(&own_catalog(&cfg, kind)),
                vec![command.to_string()],
                "{kind:?}: its own catalog carries the run row",
            );
            assert!(
                run_commands(&own_catalog(&cfg, other(kind))).is_empty(),
                "{kind:?}: the other kind's catalog carries no run row",
            );
        }
    }

    /// A data root whose catalog does not exist yet keeps the preview
    /// side-effect-free: no database is materialised for one lifecycle
    /// row.
    #[test]
    fn a_missing_catalog_skips_tracking_without_creating_one() {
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
    /// call fails before it opens a catalog or creates the artifact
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
}
