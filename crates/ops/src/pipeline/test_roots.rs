// SPDX-License-Identifier: Apache-2.0

//! Data roots for the tests of the maintenance passes, and what those
//! tests read back from one.

use std::path::Path;

use bookrack_catalog::Catalog;
use bookrack_config::Config;
use bookrack_core::ItemKind;

use crate::reads::view::KindStores;

/// A data root with nothing under it.
pub(crate) fn empty_root() -> (tempfile::TempDir, Config) {
    let dir = tempfile::tempdir().expect("tempdir");
    let cfg = Config::new(dir.path().to_path_buf());
    (dir, cfg)
}

/// The stores sitting directly under `root`, sorted: every `*.db` file
/// and every `lancedb*` directory. SQLite's `-shm` / `-wal` sidecars are
/// left out, since a read-only connection to a WAL database creates
/// them.
pub(crate) fn store_files(root: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".db") || name.starts_with("lancedb"))
        .collect();
    names.sort();
    names
}

/// The command and status of every run `kind`'s catalog registers.
pub(crate) fn runs(cfg: &Config, kind: ItemKind) -> Vec<(String, Option<String>)> {
    let stores = KindStores::from_config(cfg, kind).expect("a kind with stores");
    let catalog = Catalog::open_read_only(&stores.catalog_db).expect("open read-only");
    catalog
        .list_pipeline_runs(None, None)
        .expect("list pipeline_runs")
        .into_iter()
        .map(|run| (run.command, run.status))
        .collect()
}
