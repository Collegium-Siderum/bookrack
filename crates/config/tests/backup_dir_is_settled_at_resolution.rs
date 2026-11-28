// SPDX-License-Identifier: Apache-2.0

//! The backup directory a resolved library snapshots its databases into
//! is settled when the library is resolved, from the environment the
//! daemon configuration was resolved from.
//!
//! This goes through the impure [`bookrack_config::Config::resolve`],
//! because the claim is about which environment is read: the one the
//! configuration holds, not the process's own at the moment of a call.
//! The isolated process environment sets no backup directory, so a
//! value that reaches the resolved library came from the snapshot.

use std::sync::OnceLock;

use bookrack_config::{BACKUP_DIR_ENV, Config, DaemonConfig, DaemonFlags, EnvSnapshot};
use bookrack_test_support::{ProcessEnv, Sandbox, process_env};

/// A sandbox whose registry carries one library, `alpha`.
fn world() -> &'static Sandbox {
    static SEEDED: OnceLock<()> = OnceLock::new();
    let sandbox = process_env(ProcessEnv::isolated());
    SEEDED.get_or_init(|| {
        let root = sandbox.data_root("alpha");
        sandbox.write_registry_entries(&[("alpha", root.as_path())]);
    });
    sandbox
}

#[test]
fn the_backup_directory_is_the_one_the_daemon_configuration_carries() {
    let sandbox = world();
    assert!(
        std::env::var_os(BACKUP_DIR_ENV).is_none(),
        "the isolated process environment sets no backup directory"
    );
    let elsewhere = sandbox.path().join("elsewhere");
    let held = EnvSnapshot::capture().with_var(BACKUP_DIR_ENV, elsewhere.display().to_string());
    let daemon = DaemonConfig::resolve(&held, &DaemonFlags::default());
    let cfg = Config::resolve("alpha", &daemon).expect("alpha resolves");
    assert_eq!(
        cfg.backup_dir(),
        elsewhere,
        "the backup directory comes from the environment the daemon configuration holds"
    );
    assert_eq!(
        cfg.backup_dir_origin().value.as_deref(),
        Some(elsewhere.display().to_string().as_str()),
        "the row a report shows is the same reading"
    );

    let plain = DaemonConfig::resolve(&EnvSnapshot::capture(), &DaemonFlags::default());
    let cfg = Config::resolve("alpha", &plain).expect("alpha resolves");
    assert_eq!(cfg.backup_dir(), cfg.data_dir().join("backup"));
}
