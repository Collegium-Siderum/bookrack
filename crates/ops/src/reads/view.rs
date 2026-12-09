// SPDX-License-Identifier: Apache-2.0

//! Where each kind keeps its stores, and the read-only doors onto them.
//!
//! [`KindStores`] is the one map from an [`ItemKind`] to the paths of
//! that kind's catalog, corpus, vector store, and intake files.
//! [`ReadView`] borrows one kind's stores from an [`Ops`] and opens
//! them read-only, so a read written once serves either kind.

use std::path::PathBuf;

use bookrack_catalog::Catalog;
use bookrack_config::Config;
use bookrack_core::ItemKind;
use bookrack_corpus::Corpus;
use bookrack_embed::Embedder;

use crate::{Ops, OpsError, Result};

/// The paths one kind's stores live at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KindStores {
    /// The kind's catalog database.
    pub catalog_db: PathBuf,
    /// The kind's corpus database.
    pub corpus_db: PathBuf,
    /// The kind's LanceDB directory.
    pub lancedb_dir: PathBuf,
    /// The kind's opaque intake store, one directory per intake.
    pub intake_dir: PathBuf,
}

impl KindStores {
    /// The stores `cfg`'s data root holds for `kind`.
    ///
    /// `None` for [`ItemKind::Reference`]: its entries live in the
    /// reference store, not in a catalog, corpus, and vector store of
    /// their own.
    pub fn from_config(cfg: &Config, kind: ItemKind) -> Option<KindStores> {
        match kind {
            ItemKind::Book => Some(KindStores {
                catalog_db: cfg.catalog_db(),
                corpus_db: cfg.corpus_db(),
                lancedb_dir: cfg.lancedb_dir(),
                intake_dir: cfg.books_dir(),
            }),
            ItemKind::Paper => Some(KindStores {
                catalog_db: cfg.papers_catalog_db(),
                corpus_db: cfg.papers_corpus_db(),
                lancedb_dir: cfg.papers_lancedb_dir(),
                intake_dir: cfg.papers_dir(),
            }),
            ItemKind::Reference => None,
        }
    }
}

/// Read-only doors onto one kind's stores. Opening never creates a
/// file.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ReadView<'a> {
    stores: &'a KindStores,
}

impl ReadView<'_> {
    /// Open the catalog, if there is one to open.
    ///
    /// `Ok(None)` when the catalog file has not been created yet: the
    /// kind's first ingest or glean materialises it, so a library that
    /// never took an item of this kind has none. Each read decides what
    /// "no catalog yet" means for its own shape: an empty page, zero
    /// counts, or an unknown intake.
    pub(crate) fn open_catalog(&self) -> Result<Option<Catalog>> {
        Ok(Catalog::open(&self.stores.catalog_db)?)
    }

    /// Open the corpus, requiring the file.
    pub(crate) fn open_corpus(&self) -> Result<Corpus> {
        Ok(Corpus::open_read_only(&self.stores.corpus_db)?)
    }
}

impl<E: Embedder> Ops<E> {
    /// The read-only view of `kind`'s stores on this handle.
    ///
    /// Returns [`OpsError::PapersBackendNotConfigured`] for the paper
    /// kind when no papers backend is attached, and
    /// [`OpsError::NoPassagesForKind`] for the reference kind, which
    /// has no catalog or corpus of its own.
    pub(crate) fn read_view(&self, kind: ItemKind) -> Result<ReadView<'_>> {
        let stores = match kind {
            ItemKind::Book => &self.books,
            ItemKind::Paper => self
                .papers
                .as_ref()
                .ok_or(OpsError::PapersBackendNotConfigured)?,
            ItemKind::Reference => return Err(OpsError::NoPassagesForKind { kind }),
        };
        Ok(ReadView { stores })
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    fn paths(stores: &KindStores) -> [&Path; 4] {
        [
            &stores.catalog_db,
            &stores.corpus_db,
            &stores.lancedb_dir,
            &stores.intake_dir,
        ]
    }

    /// Each kind with stores gets four distinct paths under the data
    /// root, and no path is shared between kinds: a kind mapped onto
    /// another's stores would read and write the other kind's items.
    #[test]
    fn each_kind_owns_distinct_stores_under_the_data_root() {
        let root = Path::new("/data");
        let cfg = Config::new(root.to_path_buf());
        let book = KindStores::from_config(&cfg, ItemKind::Book).expect("book stores");
        let paper = KindStores::from_config(&cfg, ItemKind::Paper).expect("paper stores");
        let mut seen = std::collections::BTreeSet::new();
        for path in paths(&book).into_iter().chain(paths(&paper)) {
            assert_eq!(
                path.parent(),
                Some(root),
                "{} is not in the root",
                path.display()
            );
            assert!(seen.insert(path), "{} is shared", path.display());
        }
    }

    #[test]
    fn the_reference_kind_has_no_stores_of_its_own() {
        let cfg = Config::new(PathBuf::from("/data"));
        assert_eq!(KindStores::from_config(&cfg, ItemKind::Reference), None);
    }

    /// A handle built without a papers backend has a view of the book
    /// stores only: the paper kind is refused as a missing backend, and
    /// the reference kind as a kind with no corpus.
    #[test]
    fn read_view_refuses_an_unattached_paper_backend_and_the_reference_kind() {
        let root = Path::new("/data");
        let ops = Ops::<bookrack_embed::OllamaEmbedClient>::catalog_only(
            root.join("corpus.db"),
            root.join("catalog.db"),
            &root.join("lancedb"),
            root.join("books"),
            root.join("backup"),
        );
        let view = ops.read_view(ItemKind::Book).expect("book view");
        assert_eq!(view.stores.corpus_db, root.join("corpus.db"));
        assert!(
            matches!(
                ops.read_view(ItemKind::Paper),
                Err(OpsError::PapersBackendNotConfigured)
            ),
            "the paper kind needs an attached backend"
        );
        assert!(
            matches!(
                ops.read_view(ItemKind::Reference),
                Err(OpsError::NoPassagesForKind {
                    kind: ItemKind::Reference
                })
            ),
            "the reference kind has no corpus"
        );
    }
}
