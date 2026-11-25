// SPDX-License-Identifier: Apache-2.0

//! A registry that cannot be read is reported as itself.
//!
//! `BOOKRACK_REGISTRY` points at a file this binary never creates, so
//! every resolution below starts from a registry read failure. Every
//! rung of the ladder reads the registry, so the failure reaches the
//! caller whatever was selected, and it is the read failure that does,
//! not the symptom a rung reported for want of a table.

use bookrack_config::{Config, LibrarySelection};
use bookrack_test_support::{ProcessEnv, Sandbox, process_env};

/// The registry variable names this, and nothing creates it.
const MISSING: &str = "never-written-registry.toml";

fn world() -> &'static Sandbox {
    process_env(ProcessEnv::isolated().registry_absent(MISSING))
}

/// `--library` has no table to look in, so the failure has to reach the
/// caller, naming the file it could not read.
#[test]
fn a_library_selection_still_fails_on_an_unreadable_registry() {
    world();
    let err = Config::resolve(&LibrarySelection {
        library: Some("anything".to_string()),
    })
    .expect_err("a selection that needs the registry must fail");
    let message = err.to_string();
    assert!(
        message.contains(MISSING),
        "the failure must name the registry it could not read: {message}",
    );
}

/// The same guardrail one rung lower: with nothing selected at all, the
/// ladder falls off the end and would report "no library configured".
/// That is the symptom; the read failure is the cause, and the cause is
/// what reaches the caller — otherwise a typo in the registry path
/// looks like a machine that was never set up, and the CLI offers to
/// run the first-run wizard against it.
#[test]
fn an_unconfigured_resolution_reports_the_registry_not_the_missing_root() {
    world();
    let err =
        Config::resolve(&LibrarySelection::default()).expect_err("nothing configures a root here");
    let message = err.to_string();
    assert!(
        message.contains(MISSING),
        "the failure must name the registry, not the missing root: {message}",
    );
    assert!(
        !message.contains("no library configured"),
        "the symptom must not stand in for the cause: {message}",
    );
}
