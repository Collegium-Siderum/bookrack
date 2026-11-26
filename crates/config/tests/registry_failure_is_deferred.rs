// SPDX-License-Identifier: Apache-2.0

//! A registry that cannot be read is reported as itself.
//!
//! `BOOKRACK_REGISTRY` points at a file this binary never creates, so
//! every resolution below starts from a registry read failure. A
//! library is looked up in the registry, so the failure reaches the
//! caller, and it is the read failure that does, not the symptom the
//! lookup reported for want of a table.

use bookrack_config::{Config, DaemonConfig, DaemonFlags, EnvSnapshot};
use bookrack_test_support::{ProcessEnv, Sandbox, process_env};

/// The registry variable names this, and nothing creates it.
const MISSING: &str = "never-written-registry.toml";

fn world() -> &'static Sandbox {
    process_env(ProcessEnv::isolated().registry_absent(MISSING))
}

/// A named library has no table to look in, so the failure has to
/// reach the caller, naming the file it could not read — otherwise a
/// typo in the registry path looks like a machine that was never set
/// up.
#[test]
fn a_named_library_still_fails_on_an_unreadable_registry() {
    world();
    let daemon = DaemonConfig::resolve(&EnvSnapshot::capture(), &DaemonFlags::default());
    let err = Config::resolve("anything", &daemon)
        .expect_err("a lookup that needs the registry must fail");
    let message = err.to_string();
    assert!(
        message.contains(MISSING),
        "the failure must name the registry it could not read: {message}",
    );
    assert!(
        !message.contains("needs a registry"),
        "the symptom must not stand in for the cause: {message}",
    );
}
