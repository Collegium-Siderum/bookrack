// SPDX-License-Identifier: Apache-2.0

//! Audit-rule loaders: a library's audit profile, audit data, and
//! heading patterns, each read from the overlays under its data root.
//! Every command that builds pipeline parameters, and every read that
//! grades a record the way a write would, loads through here. Each
//! loader falls back to the shipped default on a missing or malformed
//! overlay so a partial install does not refuse to start.

use std::path::Path;

use bookrack_audit_profile::HeadingPatterns;
use bookrack_config::Config;
use bookrack_metadata::{AuditData, AuditProfile};

use crate::{OpsError, PaperAuditData, PaperAuditProfile};

/// Refuse an audit-profile name that matches no built-in in `names`.
///
/// `None` keeps its meaning — the overlay-resolved default — so this
/// checks what the caller wrote rather than requiring them to write
/// anything.
///
/// The built-in set is a parameter, not a constant this function
/// picks. The book side is `bookrack_audit_profile::ALL_BUILT_IN_NAMES`
/// and the paper side [`crate::PAPER_AUDIT_BUILT_IN_NAMES`];
/// the two hold the same three names today but are separate constants,
/// and a function that chose one of them would start rejecting legal
/// names on the other side the day it grows a profile — silently, with
/// the tests still green.
///
/// A refusal is [`OpsError::UnknownAuditProfile`], carrying the name
/// sent and the set it was measured against.
pub fn require_known_profile(name: Option<&str>, names: &[&str]) -> crate::Result<()> {
    match name {
        None => Ok(()),
        Some(n) if names.contains(&n) => Ok(()),
        Some(n) => Err(OpsError::UnknownAuditProfile {
            value: n.to_string(),
            expected: names.iter().map(|name| name.to_string()).collect(),
        }),
    }
}

/// A table the audit reads from a library's `audit-rules/` directory:
/// the shipped table with the library's local overlay merged on top.
///
/// Implemented for each kind's audit profile and audit data set, and
/// for the heading patterns, so one loader serves every table.
pub trait AuditTable: Sized {
    /// What the fallback warning calls the table.
    const NAME: &'static str;
    /// Why an overlay could not be read or merged.
    type LoadError: std::fmt::Display;
    /// The shipped table, with no overlay applied.
    fn shipped() -> Self;
    /// The shipped table with the overlay under `dir` merged on top. A
    /// missing directory or overlay file yields the shipped table.
    fn overlaid(dir: &Path) -> Result<Self, Self::LoadError>;
}

/// An audit profile: an [`AuditTable`] that also answers to the names
/// of its built-in variants.
pub trait AuditProfileTable: AuditTable {
    /// The built-in profile called `name`, or `None` for any other
    /// string.
    fn built_in(name: &str) -> Option<Self>;
}

impl AuditTable for AuditProfile {
    const NAME: &'static str = "audit profile";
    type LoadError = bookrack_audit_profile::LoadError;
    fn shipped() -> Self {
        AuditProfile::default_profile()
    }
    fn overlaid(dir: &Path) -> Result<Self, Self::LoadError> {
        AuditProfile::load_from(dir)
    }
}

impl AuditProfileTable for AuditProfile {
    fn built_in(name: &str) -> Option<Self> {
        AuditProfile::from_named(name)
    }
}

impl AuditTable for PaperAuditProfile {
    const NAME: &'static str = "paper audit profile";
    type LoadError = bookrack_metadata::paper::ProfileLoadError;
    fn shipped() -> Self {
        PaperAuditProfile::default_profile()
    }
    fn overlaid(dir: &Path) -> Result<Self, Self::LoadError> {
        PaperAuditProfile::load_from(dir)
    }
}

impl AuditProfileTable for PaperAuditProfile {
    fn built_in(name: &str) -> Option<Self> {
        PaperAuditProfile::from_named(name)
    }
}

impl AuditTable for AuditData {
    const NAME: &'static str = "audit data";
    type LoadError = bookrack_audit_profile::DataLoadError;
    fn shipped() -> Self {
        AuditData::default_data()
    }
    fn overlaid(dir: &Path) -> Result<Self, Self::LoadError> {
        AuditData::load_from(dir)
    }
}

impl AuditTable for PaperAuditData {
    const NAME: &'static str = "paper audit data";
    type LoadError = bookrack_metadata::paper::DataLoadError;
    fn shipped() -> Self {
        PaperAuditData::default_data()
    }
    fn overlaid(dir: &Path) -> Result<Self, Self::LoadError> {
        PaperAuditData::load_from(dir)
    }
}

impl AuditTable for HeadingPatterns {
    const NAME: &'static str = "heading patterns";
    type LoadError = bookrack_audit_profile::HeadingsLoadError;
    fn shipped() -> Self {
        HeadingPatterns::default_patterns()
    }
    fn overlaid(dir: &Path) -> Result<Self, Self::LoadError> {
        HeadingPatterns::load_from(dir)
    }
}

/// Load one audit table from `cfg.audit_rules_dir()`. A malformed
/// overlay is logged and the shipped table is returned, so the audit
/// still runs against the in-repo defaults; only the operator-curated
/// parts fall back. A profile that may be named goes through
/// [`load_audit_profile`] instead.
pub fn load_table<T: AuditTable>(cfg: &Config) -> T {
    match T::overlaid(&cfg.audit_rules_dir()) {
        Ok(table) => table,
        Err(e) => {
            tracing::warn!(
                error = %e,
                "failed to load {} overlay; using shipped default",
                T::NAME,
            );
            T::shipped()
        }
    }
}

/// Resolve the active audit profile of either kind.
///
/// When `name` is `Some`, the named built-in (`default` /
/// `trust-source` / `strict`) is returned; an unknown name falls
/// through to the overlay path. When `name` is `None`, the shipped
/// default is loaded and merged with the kind's overlay under
/// `<data_root>/audit-rules/` (`audit_profile.local.toml` or
/// `paper_audit_profile.local.toml`). A malformed overlay is logged and
/// the in-repo default is used as-is.
///
/// The unknown-name fallback is reachable only in-process: every
/// control-plane entry point runs [`require_known_profile`] against the
/// kind's built-in set before calling this, so a name that came off
/// the wire is either a built-in or already refused.
pub fn load_audit_profile<P: AuditProfileTable>(cfg: &Config, name: Option<&str>) -> P {
    match name.and_then(P::built_in) {
        Some(named) => named,
        None => load_table(cfg),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The accepted set is written out rather than read from
    /// `ALL_BUILT_IN_NAMES`: a test that consults the same constant the
    /// function does asserts nothing about the function. That the
    /// constant holds these three names is pinned in the crate that
    /// owns it.
    const NAMES: &[&str] = &["default", "trust-source", "strict"];

    #[test]
    fn a_built_in_name_passes() {
        assert!(require_known_profile(Some("strict"), NAMES).is_ok());
    }

    /// `None` is the overlay-resolved default, not a missing value the
    /// caller must supply.
    #[test]
    fn an_absent_name_passes() {
        assert!(require_known_profile(None, NAMES).is_ok());
    }

    #[test]
    fn a_near_miss_is_refused_and_names_both_sides() {
        let err = require_known_profile(Some("strictt"), NAMES)
            .expect_err("a name outside the set must be refused");
        let OpsError::UnknownAuditProfile { value, expected } = &err else {
            panic!("the refusal is the unknown-profile variant: {err:?}");
        };
        assert_eq!(value, "strictt");
        assert_eq!(expected, NAMES, "the set it was measured against");
        let problem = bookrack_core::Explain::explain(&err);
        assert!(
            problem.summary.contains("\"strictt\""),
            "the refusal must quote what was sent: {}",
            problem.summary
        );
        let detail = problem
            .data
            .detail
            .expect("the accepted set is what makes the refusal actionable");
        for name in NAMES {
            assert!(detail.contains(name), "{detail} omits {name}");
        }
    }

    /// The set is a parameter, so a name legal on one side and unknown
    /// on the other is refused on the side that does not have it. This
    /// is what a shared hard-coded list would silently get wrong once
    /// the two sides diverge.
    #[test]
    fn the_accepted_set_is_the_one_that_was_passed_in() {
        assert!(require_known_profile(Some("paper-only"), NAMES).is_err());
        assert!(require_known_profile(Some("paper-only"), &["paper-only"]).is_ok());
    }

    /// A configuration whose audit-rules directory holds `files`.
    fn library_with_rules(files: &[(&str, &str)]) -> (tempfile::TempDir, Config) {
        let tmp = tempfile::tempdir().expect("tempdir");
        let cfg = Config::new(tmp.path().to_path_buf());
        std::fs::create_dir_all(cfg.audit_rules_dir()).expect("audit-rules dir");
        for (name, body) in files {
            std::fs::write(cfg.audit_rules_dir().join(name), body).expect("write overlay");
        }
        (tmp, cfg)
    }

    #[test]
    fn a_library_profile_overlay_is_what_the_unnamed_profile_loads() {
        let (_tmp, cfg) = library_with_rules(&[(
            "audit_profile.local.toml",
            "schema_version = 1\n\n[year]\nmin = 1100\nmax = 2200\n",
        )]);
        let loaded: AuditProfile = load_audit_profile(&cfg, None);
        assert_eq!((loaded.year.min, loaded.year.max), (1100, 2200));
        assert_ne!(
            loaded,
            bookrack_metadata::AuditProfile::default_profile(),
            "the overlay must take effect"
        );
    }

    #[test]
    fn a_malformed_profile_overlay_falls_back_to_the_shipped_default() {
        let (_tmp, cfg) =
            library_with_rules(&[("audit_profile.local.toml", "schema_version = [not toml")]);
        assert_eq!(
            load_audit_profile::<AuditProfile>(&cfg, None),
            bookrack_metadata::AuditProfile::default_profile()
        );
    }

    /// A named built-in wins over the library's overlay.
    #[test]
    fn a_named_built_in_ignores_the_library_overlay() {
        let (_tmp, cfg) = library_with_rules(&[(
            "audit_profile.local.toml",
            "schema_version = 1\n\n[year]\nmin = 1100\nmax = 2200\n",
        )]);
        assert_eq!(
            load_audit_profile::<AuditProfile>(&cfg, Some("strict")),
            bookrack_metadata::AuditProfile::from_named("strict").expect("built-in")
        );
    }

    #[test]
    fn a_library_data_overlay_is_what_the_data_loader_returns() {
        let (_tmp, cfg) = library_with_rules(&[(
            "audit_data.toml",
            "schema_version = 1\n[publishers]\nwhitelist = [\"Acme University Press\"]\n",
        )]);
        assert_eq!(
            load_table::<AuditData>(&cfg).publisher_whitelist,
            ["Acme University Press"]
        );
    }

    #[test]
    fn a_malformed_data_overlay_falls_back_to_the_shipped_default() {
        let (_tmp, cfg) = library_with_rules(&[("audit_data.toml", "[[[ not toml")]);
        assert_eq!(load_table::<AuditData>(&cfg), AuditData::default_data());
    }

    /// Every table reads its own overlay file: a paper data overlay
    /// moves the paper data set and leaves the book's alone.
    #[test]
    fn a_paper_data_overlay_is_what_the_paper_table_loads() {
        let (_tmp, cfg) = library_with_rules(&[(
            "paper_audit_data.local.toml",
            "schema_version = 1\nvenue_whitelist = [\"Acme Proceedings\"]\n",
        )]);
        assert_eq!(
            load_table::<PaperAuditData>(&cfg).venue_whitelist,
            ["Acme Proceedings"]
        );
        assert_eq!(load_table::<AuditData>(&cfg), AuditData::default_data());
    }

    /// A malformed overlay under every table's file name leaves each
    /// table at its own shipped default.
    #[test]
    fn every_table_falls_back_to_its_own_default_on_a_malformed_overlay() {
        let broken = "[[[ not toml";
        let (_tmp, cfg) = library_with_rules(&[
            ("audit_profile.local.toml", broken),
            ("paper_audit_profile.local.toml", broken),
            ("audit_data.toml", broken),
            ("paper_audit_data.local.toml", broken),
            ("headings.toml", broken),
        ]);
        assert_eq!(
            load_audit_profile::<AuditProfile>(&cfg, None),
            AuditProfile::default_profile()
        );
        assert_eq!(
            load_audit_profile::<PaperAuditProfile>(&cfg, None),
            PaperAuditProfile::default_profile()
        );
        assert_eq!(load_table::<AuditData>(&cfg), AuditData::default_data());
        assert_eq!(
            load_table::<PaperAuditData>(&cfg),
            PaperAuditData::default_data()
        );
        assert_eq!(
            load_table::<HeadingPatterns>(&cfg),
            HeadingPatterns::default_patterns()
        );
    }

    /// A named paper built-in wins over the library's overlay: each of
    /// the two names answers with its own profile while an overlay that
    /// differs from both sits on disk.
    #[test]
    fn a_named_paper_built_in_ignores_the_library_overlay() {
        let (_tmp, cfg) = library_with_rules(&[(
            "paper_audit_profile.local.toml",
            "schema_version = 1\n\n[title]\nplaceholder_check = false\n",
        )]);
        let overlaid: PaperAuditProfile = load_audit_profile(&cfg, None);
        assert!(
            !overlaid.title.placeholder_check,
            "the overlay must take effect on the unnamed profile"
        );
        assert_eq!(
            load_audit_profile::<PaperAuditProfile>(&cfg, Some("default")),
            PaperAuditProfile::default_profile()
        );
        assert_ne!(PaperAuditProfile::default_profile(), overlaid);
        assert_eq!(
            load_audit_profile::<PaperAuditProfile>(&cfg, Some("trust-source")),
            PaperAuditProfile::trust_source()
        );
        assert_ne!(PaperAuditProfile::trust_source(), overlaid);
    }
}
