// SPDX-License-Identifier: Apache-2.0

//! A finished dry run on the operator's terminal.
//!
//! The daemon writes the JSONL and returns where it went with the
//! aggregate; this streams the JSONL to stdout when asked and prints
//! the aggregate to stderr. Each kind words its report its own way: a
//! book run counts formats, extraction outcomes, verdicts, and
//! confidence; a paper run counts the identifiers and fields it found
//! against the files it read.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::Write;

use bookrack_ops::pipeline::book::DryrunSummary;
use bookrack_ops::pipeline::dryrun_run::DryrunOutcome;
use bookrack_ops::pipeline::paper::dryrun::DryrunPaperSummary;
use eyre::{Context, Result};

/// A dry run's outcome, as the terminal shows it.
pub trait RenderDryrun {
    /// Stream the JSONL artifact to stdout when
    /// `stream_jsonl_to_stdout` is set, say where the artifacts were
    /// written, and end with the aggregate summary on stderr.
    fn render(&self, stream_jsonl_to_stdout: bool) -> Result<()>;
}

impl RenderDryrun for DryrunOutcome<DryrunSummary> {
    fn render(&self, stream_jsonl_to_stdout: bool) -> Result<()> {
        if stream_jsonl_to_stdout {
            let mut file = File::open(&self.jsonl_path)
                .with_context(|| format!("open {}", self.jsonl_path.display()))?;
            let stdout = std::io::stdout();
            let mut handle = stdout.lock();
            std::io::copy(&mut file, &mut handle).context("stream dryrun JSONL to stdout")?;
            handle.flush().ok();
            eprintln!(
                "(per-book report saved to {} — {} files)",
                self.jsonl_path.display(),
                self.file_count
            );
            eprintln!("(summary saved to {})", self.summary_path.display());
        } else {
            eprintln!(
                "wrote per-book report to {} ({} files)",
                self.jsonl_path.display(),
                self.file_count
            );
            eprintln!("wrote summary to {}", self.summary_path.display());
        }
        let summary = &self.summary;
        eprintln!();
        eprintln!("--- summary ---");
        eprintln!("  total files: {}", summary.n_files);
        eprintln!("  by format:    {}", spaced_counts(&summary.formats));
        eprintln!(
            "  extract:      {}",
            spaced_counts(&summary.extract_outcomes)
        );
        if !summary.verdicts.is_empty() {
            eprintln!("  verdicts:     {}", spaced_counts(&summary.verdicts));
        }
        if !summary.confidence.is_empty() {
            eprintln!("  confidence:   {}", spaced_counts(&summary.confidence));
        }
        Ok(())
    }
}

impl RenderDryrun for DryrunOutcome<DryrunPaperSummary> {
    fn render(&self, stream_jsonl_to_stdout: bool) -> Result<()> {
        if stream_jsonl_to_stdout {
            let file = File::open(&self.jsonl_path)
                .with_context(|| format!("re-open {}", self.jsonl_path.display()))?;
            let mut reader = std::io::BufReader::new(file);
            std::io::copy(&mut reader, &mut std::io::stdout())?;
        }
        eprintln!(
            "wrote {} reports to {}",
            self.file_count,
            self.jsonl_path.display()
        );
        eprintln!("wrote summary to {}", self.summary_path.display());
        let summary = &self.summary;
        eprintln!("summary:");
        eprintln!("  n_files:            {}", summary.n_files);
        eprintln!(
            "  extract_outcomes:   {}",
            listed_counts(&summary.extract_outcomes)
        );
        eprintln!("  formats:            {}", listed_counts(&summary.formats));
        eprintln!(
            "  doi_hits:           {}/{}",
            summary.doi_hits, summary.n_files
        );
        eprintln!(
            "  arxiv_hits:         {}/{}",
            summary.arxiv_hits, summary.n_files
        );
        eprintln!(
            "  venue_hits:         {}/{}",
            summary.venue_hits, summary.n_files
        );
        eprintln!(
            "  issn_hits:          {}/{}",
            summary.issn_hits, summary.n_files
        );
        eprintln!(
            "  abstract_hits:      {}/{}",
            summary.abstract_hits, summary.n_files
        );
        eprintln!(
            "  abstract_sources:   {}",
            listed_counts(&summary.abstract_sources)
        );
        eprintln!(
            "  title_hits:         {}/{}",
            summary.title_hits, summary.n_files
        );
        eprintln!(
            "  year_hits:          {}/{}",
            summary.year_hits, summary.n_files
        );
        Ok(())
    }
}

/// `k=v` pairs separated by two spaces; nothing for an empty map.
fn spaced_counts(counts: &BTreeMap<String, usize>) -> String {
    counts
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("  ")
}

/// `k=v` pairs separated by `, `; `{}` for an empty map.
fn listed_counts(map: &BTreeMap<String, usize>) -> String {
    if map.is_empty() {
        return "{}".to_string();
    }
    let pairs: Vec<String> = map.iter().map(|(k, v)| format!("{k}={v}")).collect();
    pairs.join(", ")
}
