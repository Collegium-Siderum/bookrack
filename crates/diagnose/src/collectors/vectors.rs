// SPDX-License-Identifier: Apache-2.0

//! Snapshot the vectors sidecar (`vectors_meta.json`) verbatim.

use std::path::Path;

use bookrack_config::Config;
use bookrack_dbkit::StoreHealth;

use crate::Result;

/// Write `<bundle>/vectors/vectors_meta.json` from the book vector
/// store's sidecar. See [`collect_into`] for the three sidecar states.
pub fn collect(cfg: &Config, bundle_dir: &Path) -> Result<()> {
    collect_into(&cfg.lancedb_dir(), &bundle_dir.join("vectors"))
}

/// Copy the sidecar under `lancedb_dir` into `<dst>/vectors_meta.json`
/// if it exists. A sidecar that exists but fails to load writes
/// `open-error.json` instead of silently vanishing from the bundle; an
/// absent sidecar is a normal state (fresh or legacy store) and writes
/// nothing. The lancedb-itself live state (row counts, fragment list,
/// …) is not captured here: opening the store would require the same
/// runtime the daemon uses, and the sidecar already carries the
/// settings a maintainer needs to reproduce the build. The book and
/// paper stores share one sidecar format, so both route through here.
pub(crate) fn collect_into(lancedb_dir: &Path, dst: &Path) -> Result<()> {
    std::fs::create_dir_all(dst)?;
    match StoreHealth::probe(lancedb_dir, bookrack_vectors::meta::load) {
        StoreHealth::Healthy(Some(m)) => {
            let mut text = serde_json::to_string_pretty(&m)?;
            text.push('\n');
            std::fs::write(dst.join("vectors_meta.json"), text)?;
        }
        StoreHealth::Absent | StoreHealth::Healthy(None) => {}
        StoreHealth::Unreadable(e) => {
            tracing::warn!(error = %e, "diagnose: could not load vectors_meta.json");
            super::write_open_error(
                dst,
                &lancedb_dir.join("vectors_meta.json"),
                Some(&e.to_string()),
            )?;
        }
    }
    Ok(())
}
