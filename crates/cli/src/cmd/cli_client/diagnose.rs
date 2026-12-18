//! `bookrack diagnose` — control-plane wrapper.

use std::path::PathBuf;

use eyre::Result;
use serde_json::{Value, json};

use bookrack_cli::library_param::prepare;

use super::helpers;

pub async fn run(
    out: Option<PathBuf>,
    days: u32,
    no_scrub: bool,
    runtime_dir: Option<PathBuf>,
) -> Result<()> {
    let call = prepare(
        "diagnose.run",
        json!({
            "out": out,
            "days": days,
            "no_scrub": no_scrub,
        }),
    )?;
    let client = helpers::connect(runtime_dir.as_deref()).await?;
    let reply = helpers::dispatch(&client, call).await?;
    helpers::print_value(&reply);
    if let Some(warning) = scrub_gap_warning(&scrub_gaps(&reply)) {
        eprint!("{warning}");
    }
    Ok(())
}

/// The `scrub_gaps` tokens of a `diagnose.run` reply; an absent or
/// malformed list reads as no gaps.
fn scrub_gaps(reply: &Value) -> Vec<&str> {
    reply["scrub_gaps"]
        .as_array()
        .map(|gaps| gaps.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default()
}

/// Render the operator warning for a partially redacted bundle, or
/// `None` when every redaction had its input.
///
/// The bundle is the file an operator attaches to a bug report, so a
/// gap has to be visible before it is sent, not discoverable inside
/// the tarball afterwards.
fn scrub_gap_warning(gaps: &[&str]) -> Option<String> {
    let mut warning = String::new();
    if gaps.contains(&bookrack_ops::diagnose::SCRUB_GAP_HOME_DIR) {
        warning.push_str(
            "warning: cannot determine the home directory; home paths are not redacted\n  \
             Set HOME and run again, or review the bundle before sending it.\n",
        );
    }
    if gaps.contains(&bookrack_ops::diagnose::SCRUB_GAP_HOME_DIR_UNVERIFIED) {
        warning.push_str(
            "warning: HOME names a directory that does not exist; home paths outside \
             the generic user roots are not redacted\n  \
             The redaction folded the path HOME gave, which nothing on this machine \
             lives under. Correct HOME and run again, or review the bundle before \
             sending it.\n",
        );
    }
    (!warning.is_empty()).then_some(warning)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_home_dir_gap_produces_a_warning_naming_the_unredacted_paths() {
        let warning = scrub_gap_warning(&[bookrack_ops::diagnose::SCRUB_GAP_HOME_DIR])
            .expect("home_dir gap warns");
        assert!(warning.starts_with("warning: cannot determine the home directory"));
        assert!(warning.contains("home paths are not redacted"));
        // The remedy belongs to the hint line, not the summary line.
        let summary = warning.lines().next().unwrap();
        assert!(!summary.contains("Set HOME"));
        assert!(warning.contains("Set HOME and run again"));
    }

    /// The redaction ran here, against a prefix the host does not
    /// have, so the warning must not repeat the "cannot determine"
    /// wording: the operator's next step is different, and a bundle
    /// that claims full coverage while carrying home paths is worse
    /// than one that admits it found no home at all.
    #[test]
    fn an_unverified_home_warns_in_its_own_words() {
        let warning = scrub_gap_warning(&[bookrack_ops::diagnose::SCRUB_GAP_HOME_DIR_UNVERIFIED])
            .expect("an unverified home warns");
        let summary = warning.lines().next().expect("a summary line");
        assert!(
            summary.contains("HOME") && summary.contains("does not exist"),
            "the summary must state which input is doubted: {summary:?}"
        );
        assert!(
            !summary.contains("cannot determine the home directory"),
            "a home that resolved is not a home that could not be found: {summary:?}"
        );
        assert!(
            warning.contains("home paths"),
            "the consequence for the bundle is the point: {warning:?}"
        );
    }

    /// Both shortfalls cannot occur together — a home is either
    /// unresolved or resolved from somewhere — but the renderer takes
    /// a list, and a list it silently drops half of is the failure
    /// mode worth pinning.
    #[test]
    fn every_gap_in_the_list_reaches_the_operator() {
        let warning = scrub_gap_warning(&[
            bookrack_ops::diagnose::SCRUB_GAP_HOME_DIR,
            bookrack_ops::diagnose::SCRUB_GAP_HOME_DIR_UNVERIFIED,
        ])
        .expect("two gaps warn");
        assert!(warning.contains("cannot determine the home directory"));
        assert!(warning.contains("does not exist"));
    }

    #[test]
    fn full_coverage_and_unrelated_gaps_stay_silent() {
        assert!(scrub_gap_warning(&[]).is_none());
        assert!(scrub_gap_warning(&["some_other_gap"]).is_none());
    }

    /// A reply from a daemon that predates the list, or one that sent
    /// something other than strings, warns about nothing rather than
    /// failing a command whose bundle was already written.
    #[test]
    fn the_reply_list_is_read_leniently() {
        assert_eq!(
            scrub_gaps(&json!({ "scrub_gaps": ["home_dir", 3, "home_dir_unverified"] })),
            ["home_dir", "home_dir_unverified"]
        );
        assert!(scrub_gaps(&json!({ "scrubbed": true })).is_empty());
        assert!(scrub_gaps(&json!({ "scrub_gaps": "home_dir" })).is_empty());
    }
}
