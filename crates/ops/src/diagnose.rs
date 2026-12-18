// SPDX-License-Identifier: Apache-2.0

//! The diagnose bundle as a host and a front end reach it: one call
//! that collects a library's crash reports, logs, store snapshots, and
//! the daemon's queue document into a scrubbed archive, the inputs
//! that shape it, and the tokens its report names a redaction gap by.

pub use bookrack_diagnose::{
    CollectReport, DEFAULT_DAYS, DiagnoseError, Options, SCRUB_GAP_HOME_DIR,
    SCRUB_GAP_HOME_DIR_UNVERIFIED, Scope, collect,
};
