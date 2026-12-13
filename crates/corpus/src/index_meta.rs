// SPDX-License-Identifier: Apache-2.0

//! The `index_meta` table — index-level scalars.
//!
//! `index_meta` records the parameters an index was built with —
//! embedding model, vector dimension, chunk and normalization versions,
//! the schema version — so a daemon can refuse to serve an index that no
//! longer matches its compiled-in constants.

use std::fmt::Write as _;

use bookrack_dbkit::{ColumnSpec, TableSpec};
use rusqlite::params;
use sha2::{Digest, Sha256};

use crate::db::SCHEMA_VERSION_KEY;
use crate::{Corpus, CorpusError, Result};

/// The single source of truth for the `index_meta` table's schema. Its
/// DDL is rendered from this spec.
pub(crate) const SPEC: TableSpec = TableSpec {
    name: "index_meta",
    comment: Some("Index-level scalars: the parameters an index was built with."),
    columns: &[
        ColumnSpec::text("key").primary_key(),
        ColumnSpec::text("value").not_null(),
    ],
    composite_pk: None,
    uniques: &[],
    table_checks: &[],
    indexes: &[],
};

/// `index_meta` key recording the embedding model an index was built with.
pub const EMBED_MODEL_KEY: &str = "embed_model";
/// `index_meta` key recording the vector width the dense store was fixed at.
pub const VECTOR_DIM_KEY: &str = "vector_dim";
/// `index_meta` key recording the chunking-behaviour version.
pub const CHUNK_VERSION_KEY: &str = "chunk_version";
/// `index_meta` key recording the text-normalization version.
pub const NORMALIZE_VERSION_KEY: &str = "normalize_version";

/// Number of hex characters kept from the SHA-256 digest when composing
/// the corpus fingerprint.
// setting: internal -- a recorded fingerprint's width; changing it invalidates every stored one
const FINGERPRINT_HEX_LEN: usize = 16;

/// The build parameters an index was created with.
///
/// Recorded in `index_meta` when an index is first built and checked
/// against on every later build and serve: a mismatch means the index was
/// produced by a different embedding model or a bumped algorithm version,
/// and — since the store is rebuildable — the resolution is to rebuild it.
///
/// The values come from outside this crate: the model and vector width are
/// runtime values, and the chunk and normalize versions are constants
/// owned by the crates that define those algorithms. A caller assembles an
/// `IndexStamps` from its compiled-in constants and configured model and
/// passes it to [`Corpus::reconcile_index_stamps`] or
/// [`Corpus::verify_index_stamps`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexStamps {
    /// The embedding model the chunks were embedded with.
    pub embed_model: String,
    /// The width of the stored vectors.
    pub vector_dim: u32,
    /// The chunking-behaviour version the chunks were planned with.
    pub chunk_version: u32,
    /// The normalization version the content hashes were derived with.
    pub normalize_version: u32,
}

/// The build parameters of an index that are known before any vector
/// exists: [`IndexStamps`] without the vector width.
///
/// A caller that has not yet asked the embedder for a vector assembles
/// one and passes it to [`Corpus::precheck_index_stamps`], which answers
/// with the width the index recorded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexIdentity {
    /// The embedding model the chunks are embedded with.
    pub embed_model: String,
    /// The chunking-behaviour version the chunks are planned with.
    pub chunk_version: u32,
    /// The normalization version the content hashes are derived with.
    pub normalize_version: u32,
}

/// The values `index_meta` holds for the four build stamps and the
/// schema version, as stored: unparsed, and `None` for a key that is
/// unset or could not be read.
///
/// A reader that reports what a corpus says rather than checking it
/// against an expectation takes this record; a reader that checks
/// takes [`IndexStamps`] through [`Corpus::verify_index_stamps`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RawCorpusStamps {
    /// The `embed_model` value.
    pub embed_model: Option<String>,
    /// The `vector_dim` value.
    pub vector_dim: Option<String>,
    /// The `chunk_version` value.
    pub chunk_version: Option<String>,
    /// The `normalize_version` value.
    pub normalize_version: Option<String>,
    /// The `schema_version` value.
    pub schema_version: Option<String>,
}

impl Corpus {
    /// Read the four build stamps and the schema version as stored. A
    /// key whose read fails reads as unset, so one bad row does not
    /// hide the others.
    pub fn read_raw_stamps(&self) -> RawCorpusStamps {
        let get = |key: &str| self.meta_get(key).ok().flatten();
        RawCorpusStamps {
            embed_model: get(EMBED_MODEL_KEY),
            vector_dim: get(VECTOR_DIM_KEY),
            chunk_version: get(CHUNK_VERSION_KEY),
            normalize_version: get(NORMALIZE_VERSION_KEY),
            schema_version: get(SCHEMA_VERSION_KEY),
        }
    }
    /// Read an `index_meta` scalar, or `None` if the key is unset.
    pub fn meta_get(&self, key: &str) -> Result<Option<String>> {
        Ok(bookrack_dbkit::meta_get(&self.conn, SPEC.name, key)?)
    }

    /// Write an `index_meta` scalar, replacing any previous value.
    pub fn meta_set(&self, key: &str, value: &str) -> Result<()> {
        bookrack_dbkit::meta_set(&self.conn, SPEC.name, key, value)?;
        Ok(())
    }

    /// Clear the four build-parameter stamps, returning the index to an
    /// unstamped state.
    ///
    /// Deletes `embed_model` / `vector_dim` / `chunk_version` /
    /// `normalize_version` from `index_meta` in one statement. Keys absent
    /// from the table are silently ignored; the operation is idempotent.
    ///
    /// After this runs, the next [`Self::reconcile_index_stamps`] call
    /// writes the supplied stamps verbatim instead of validating against
    /// them, so any subsequent embed run can commit a fresh model
    /// / dimension pair. The serve-side [`Self::verify_index_stamps`] gate
    /// rejects the cleared index with [`CorpusError::IndexNotStamped`]
    /// until something embeds again.
    pub fn clear_index_stamps(&self) -> Result<()> {
        self.conn.execute(
            "DELETE FROM index_meta WHERE key IN (?1, ?2, ?3, ?4)",
            params![
                EMBED_MODEL_KEY,
                VECTOR_DIM_KEY,
                CHUNK_VERSION_KEY,
                NORMALIZE_VERSION_KEY,
            ],
        )?;
        Ok(())
    }

    /// Stamp the build parameters on a fresh index, or verify them on an
    /// existing one.
    ///
    /// On an unstamped index, records all of `expected`. On a stamped one,
    /// checks every value and fails with [`CorpusError::IndexStampMismatch`]
    /// on the first that differs. This is the build-side gate: it runs
    /// before the first vector is written, so a book embedded with a
    /// different model or algorithm version is refused rather than mixed
    /// into an index built with another.
    pub fn reconcile_index_stamps(&self, expected: &IndexStamps) -> Result<()> {
        if !self.check_index_stamps(expected)? {
            self.write_index_stamps(expected)?;
        }
        Ok(())
    }

    /// Verify the recorded build parameters match `expected`, refusing an
    /// index that carries none.
    ///
    /// This is the serve-side gate: a daemon opening an existing index
    /// checks it against the daemon's compiled-in constants and configured
    /// model, and refuses to serve a stale one. An index with no stamps
    /// predates version stamping and is rejected with
    /// [`CorpusError::IndexNotStamped`].
    pub fn verify_index_stamps(&self, expected: &IndexStamps) -> Result<()> {
        if !self.check_index_stamps(expected)? {
            return Err(CorpusError::IndexNotStamped);
        }
        Ok(())
    }

    /// Compare the recorded model and algorithm versions to `expected`
    /// and report the recorded vector width, writing nothing.
    ///
    /// `Ok(None)` on an index that is not stamped at all. `Ok(Some(dim))`
    /// on a stamped one whose model, chunk version, and normalize version
    /// all match, where `dim` is the width the index recorded. The first
    /// of those three that differs fails with
    /// [`CorpusError::IndexStampMismatch`], and so does a recorded width
    /// that is missing or not a positive integer.
    ///
    /// The presence of [`EMBED_MODEL_KEY`] is the sentinel for "stamped",
    /// since the four keys are written as a set.
    pub fn precheck_index_stamps(&self, expected: &IndexIdentity) -> Result<Option<u32>> {
        let Some(model) = self.meta_get(EMBED_MODEL_KEY)? else {
            return Ok(None);
        };
        expect_stamp(EMBED_MODEL_KEY, model, &expected.embed_model)?;
        expect_stamp(
            CHUNK_VERSION_KEY,
            self.meta_get(CHUNK_VERSION_KEY)?.unwrap_or_default(),
            &expected.chunk_version.to_string(),
        )?;
        expect_stamp(
            NORMALIZE_VERSION_KEY,
            self.meta_get(NORMALIZE_VERSION_KEY)?.unwrap_or_default(),
            &expected.normalize_version.to_string(),
        )?;
        let recorded = self.meta_get(VECTOR_DIM_KEY)?.unwrap_or_default();
        match recorded.parse::<u32>() {
            Ok(dim) if dim > 0 => Ok(Some(dim)),
            _ => Err(CorpusError::IndexStampMismatch {
                key: VECTOR_DIM_KEY,
                found: recorded,
                expected: "a positive integer".to_string(),
            }),
        }
    }

    /// Compare the recorded stamps to `expected`. `Ok(true)` when the index
    /// is fully stamped and every value matches, `Ok(false)` when it is not
    /// stamped at all, and [`CorpusError::IndexStampMismatch`] when it is
    /// stamped but a value differs. The model and the two algorithm
    /// versions are compared by [`Self::precheck_index_stamps`], and the
    /// vector width after them.
    fn check_index_stamps(&self, expected: &IndexStamps) -> Result<bool> {
        let identity = IndexIdentity {
            embed_model: expected.embed_model.clone(),
            chunk_version: expected.chunk_version,
            normalize_version: expected.normalize_version,
        };
        let Some(recorded_dim) = self.precheck_index_stamps(&identity)? else {
            return Ok(false);
        };
        expect_stamp(
            VECTOR_DIM_KEY,
            recorded_dim.to_string(),
            &expected.vector_dim.to_string(),
        )?;
        Ok(true)
    }

    /// Compose the corpus fingerprint: SHA-256 over the five build
    /// stamps, keeping the first 16 hex characters.
    ///
    /// The digest input is the fixed-order join
    /// `embed_model|vector_dim|chunk_version|normalize_version|kind`,
    /// where the first four values come from `index_meta` and
    /// `ann_kind` is the vector store's ANN algorithm kind, passed in
    /// by the caller because it lives in the vector store's own
    /// metadata. Any stamp change yields a new fingerprint, so rows
    /// keyed by it name the exact corpus state that produced them.
    /// An index missing any of the four stamps is rejected with
    /// [`CorpusError::IndexNotStamped`].
    pub fn compose_corpus_fingerprint(&self, ann_kind: &str) -> Result<String> {
        let embed_model = self.require_stamp(EMBED_MODEL_KEY)?;
        let vector_dim = self.require_stamp(VECTOR_DIM_KEY)?;
        let chunk_version = self.require_stamp(CHUNK_VERSION_KEY)?;
        let normalize_version = self.require_stamp(NORMALIZE_VERSION_KEY)?;
        let joined =
            format!("{embed_model}|{vector_dim}|{chunk_version}|{normalize_version}|{ann_kind}");
        let digest = Sha256::digest(joined.as_bytes());
        let mut hex = String::with_capacity(FINGERPRINT_HEX_LEN);
        for byte in digest.iter().take(FINGERPRINT_HEX_LEN / 2) {
            write!(hex, "{byte:02x}").expect("writing to a String cannot fail");
        }
        Ok(hex)
    }

    /// Read a required stamp, rejecting an unset key with
    /// [`CorpusError::IndexNotStamped`].
    fn require_stamp(&self, key: &str) -> Result<String> {
        self.meta_get(key)?.ok_or(CorpusError::IndexNotStamped)
    }

    /// Write all four build stamps in one transaction, replacing any
    /// previous values. A crash mid-write leaves the prior stamps
    /// intact instead of a partial set, so the next open sees either
    /// the old complete state or the new complete state, never a
    /// mismatch with a trailing empty key.
    fn write_index_stamps(&self, stamps: &IndexStamps) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        bookrack_dbkit::meta_set(&tx, SPEC.name, EMBED_MODEL_KEY, &stamps.embed_model)?;
        bookrack_dbkit::meta_set(
            &tx,
            SPEC.name,
            VECTOR_DIM_KEY,
            &stamps.vector_dim.to_string(),
        )?;
        bookrack_dbkit::meta_set(
            &tx,
            SPEC.name,
            CHUNK_VERSION_KEY,
            &stamps.chunk_version.to_string(),
        )?;
        bookrack_dbkit::meta_set(
            &tx,
            SPEC.name,
            NORMALIZE_VERSION_KEY,
            &stamps.normalize_version.to_string(),
        )?;
        tx.commit()?;
        Ok(())
    }
}

/// Reject a single drifted stamp, naming the key that differs.
fn expect_stamp(key: &'static str, found: String, expected: &str) -> Result<()> {
    if found == expected {
        Ok(())
    } else {
        Err(CorpusError::IndexStampMismatch {
            key,
            found,
            expected: expected.to_string(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stamps() -> IndexStamps {
        IndexStamps {
            embed_model: "qwen3-embedding:0.6b".to_string(),
            vector_dim: 1024,
            chunk_version: 1,
            normalize_version: 1,
        }
    }

    #[test]
    fn reconcile_stamps_a_fresh_index() {
        let corpus = Corpus::open_in_memory().expect("open");
        corpus.reconcile_index_stamps(&stamps()).expect("stamp");
        assert_eq!(
            corpus.meta_get(EMBED_MODEL_KEY).expect("get"),
            Some("qwen3-embedding:0.6b".to_string())
        );
        assert_eq!(
            corpus.meta_get(VECTOR_DIM_KEY).expect("get"),
            Some("1024".to_string())
        );
        assert_eq!(
            corpus.meta_get(CHUNK_VERSION_KEY).expect("get"),
            Some("1".to_string())
        );
        assert_eq!(
            corpus.meta_get(NORMALIZE_VERSION_KEY).expect("get"),
            Some("1".to_string())
        );
    }

    #[test]
    fn raw_stamps_read_each_key_as_stored() {
        let corpus = Corpus::open_in_memory().expect("open");
        let fresh = corpus.read_raw_stamps();
        assert_eq!(
            fresh,
            RawCorpusStamps {
                schema_version: Some(crate::SCHEMA_VERSION.to_string()),
                ..RawCorpusStamps::default()
            },
            "a fresh corpus carries its schema version and no build stamp"
        );

        // Distinct values per key, so a key read into the wrong field
        // shows.
        corpus
            .reconcile_index_stamps(&IndexStamps {
                embed_model: "model-a".to_string(),
                vector_dim: 768,
                chunk_version: 3,
                normalize_version: 5,
            })
            .expect("stamp");
        assert_eq!(
            corpus.read_raw_stamps(),
            RawCorpusStamps {
                embed_model: Some("model-a".to_string()),
                vector_dim: Some("768".to_string()),
                chunk_version: Some("3".to_string()),
                normalize_version: Some("5".to_string()),
                schema_version: Some(crate::SCHEMA_VERSION.to_string()),
            }
        );
    }

    #[test]
    fn reconcile_is_idempotent_for_matching_stamps() {
        let corpus = Corpus::open_in_memory().expect("open");
        corpus.reconcile_index_stamps(&stamps()).expect("first");
        corpus.reconcile_index_stamps(&stamps()).expect("second");
        corpus.verify_index_stamps(&stamps()).expect("verify");
    }

    #[test]
    fn a_changed_model_is_rejected() {
        let corpus = Corpus::open_in_memory().expect("open");
        corpus.reconcile_index_stamps(&stamps()).expect("stamp");
        let other = IndexStamps {
            embed_model: "different-model".to_string(),
            ..stamps()
        };
        let err = corpus
            .reconcile_index_stamps(&other)
            .expect_err("must reject");
        assert!(matches!(
            err,
            CorpusError::IndexStampMismatch { key, .. } if key == EMBED_MODEL_KEY
        ));
    }

    #[test]
    fn a_changed_dimension_is_rejected() {
        let corpus = Corpus::open_in_memory().expect("open");
        corpus.reconcile_index_stamps(&stamps()).expect("stamp");
        let other = IndexStamps {
            vector_dim: 768,
            ..stamps()
        };
        let err = corpus.verify_index_stamps(&other).expect_err("must reject");
        assert!(matches!(
            err,
            CorpusError::IndexStampMismatch { key, .. } if key == VECTOR_DIM_KEY
        ));
    }

    #[test]
    fn a_changed_chunk_version_is_rejected() {
        let corpus = Corpus::open_in_memory().expect("open");
        corpus.reconcile_index_stamps(&stamps()).expect("stamp");
        let other = IndexStamps {
            chunk_version: 2,
            ..stamps()
        };
        let err = corpus.verify_index_stamps(&other).expect_err("must reject");
        assert!(matches!(
            err,
            CorpusError::IndexStampMismatch { key, .. } if key == CHUNK_VERSION_KEY
        ));
    }

    #[test]
    fn a_changed_normalize_version_is_rejected() {
        let corpus = Corpus::open_in_memory().expect("open");
        corpus.reconcile_index_stamps(&stamps()).expect("stamp");
        let other = IndexStamps {
            normalize_version: 2,
            ..stamps()
        };
        let err = corpus.verify_index_stamps(&other).expect_err("must reject");
        assert!(matches!(
            err,
            CorpusError::IndexStampMismatch { key, .. } if key == NORMALIZE_VERSION_KEY
        ));
    }

    fn identity() -> IndexIdentity {
        IndexIdentity {
            embed_model: "qwen3-embedding:0.6b".to_string(),
            chunk_version: 1,
            normalize_version: 1,
        }
    }

    /// Every `index_meta` row, in key order.
    fn meta_rows(corpus: &Corpus) -> Vec<(String, String)> {
        let mut stmt = corpus
            .conn
            .prepare("SELECT key, value FROM index_meta ORDER BY key")
            .expect("prepare");
        stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .expect("query")
            .collect::<std::result::Result<_, _>>()
            .expect("rows")
    }

    #[test]
    fn precheck_on_an_unstamped_index_reports_no_dimension() {
        let corpus = Corpus::open_in_memory().expect("open");
        assert_eq!(corpus.precheck_index_stamps(&identity()).expect("ok"), None);
    }

    #[test]
    fn precheck_reports_the_recorded_dimension_when_the_identity_matches() {
        let corpus = Corpus::open_in_memory().expect("open");
        let recorded = IndexStamps {
            vector_dim: 768,
            ..stamps()
        };
        corpus.reconcile_index_stamps(&recorded).expect("stamp");
        assert_eq!(
            corpus.precheck_index_stamps(&identity()).expect("ok"),
            Some(768)
        );
    }

    #[test]
    fn precheck_rejects_a_changed_model() {
        let corpus = Corpus::open_in_memory().expect("open");
        corpus.reconcile_index_stamps(&stamps()).expect("stamp");
        let other = IndexIdentity {
            embed_model: "different-model".to_string(),
            ..identity()
        };
        let err = corpus
            .precheck_index_stamps(&other)
            .expect_err("must reject");
        assert!(matches!(
            err,
            CorpusError::IndexStampMismatch { key, .. } if key == EMBED_MODEL_KEY
        ));
    }

    #[test]
    fn precheck_rejects_a_changed_chunk_version() {
        let corpus = Corpus::open_in_memory().expect("open");
        corpus.reconcile_index_stamps(&stamps()).expect("stamp");
        let other = IndexIdentity {
            chunk_version: 2,
            ..identity()
        };
        let err = corpus
            .precheck_index_stamps(&other)
            .expect_err("must reject");
        assert!(matches!(
            err,
            CorpusError::IndexStampMismatch { key, .. } if key == CHUNK_VERSION_KEY
        ));
    }

    #[test]
    fn precheck_rejects_a_changed_normalize_version() {
        let corpus = Corpus::open_in_memory().expect("open");
        corpus.reconcile_index_stamps(&stamps()).expect("stamp");
        let other = IndexIdentity {
            normalize_version: 2,
            ..identity()
        };
        let err = corpus
            .precheck_index_stamps(&other)
            .expect_err("must reject");
        assert!(matches!(
            err,
            CorpusError::IndexStampMismatch { key, .. } if key == NORMALIZE_VERSION_KEY
        ));
    }

    /// The error a precheck gives once the recorded width is `value`,
    /// or once the key is gone when `value` is `None`.
    fn precheck_error_with_recorded_dim(value: Option<&str>) -> CorpusError {
        let corpus = Corpus::open_in_memory().expect("open");
        corpus.reconcile_index_stamps(&stamps()).expect("stamp");
        match value {
            Some(value) => corpus.meta_set(VECTOR_DIM_KEY, value).expect("set"),
            None => {
                corpus
                    .conn
                    .execute("DELETE FROM index_meta WHERE key = ?1", [VECTOR_DIM_KEY])
                    .expect("delete");
            }
        }
        corpus
            .precheck_index_stamps(&identity())
            .expect_err("an unreadable width must be rejected")
    }

    #[test]
    fn precheck_rejects_a_recorded_dimension_of_zero() {
        let err = precheck_error_with_recorded_dim(Some("0"));
        assert!(matches!(
            err,
            CorpusError::IndexStampMismatch { key, ref found, .. }
                if key == VECTOR_DIM_KEY && found == "0"
        ));
    }

    #[test]
    fn precheck_rejects_a_recorded_dimension_that_is_not_a_number() {
        let err = precheck_error_with_recorded_dim(Some("wide"));
        assert!(matches!(
            err,
            CorpusError::IndexStampMismatch { key, ref found, .. }
                if key == VECTOR_DIM_KEY && found == "wide"
        ));
    }

    #[test]
    fn precheck_rejects_a_missing_recorded_dimension() {
        let err = precheck_error_with_recorded_dim(None);
        assert!(matches!(
            err,
            CorpusError::IndexStampMismatch { key, .. } if key == VECTOR_DIM_KEY
        ));
    }

    #[test]
    fn precheck_writes_nothing_on_a_stamped_index() {
        let corpus = Corpus::open_in_memory().expect("open");
        corpus.reconcile_index_stamps(&stamps()).expect("stamp");
        let before = meta_rows(&corpus);
        assert_eq!(
            corpus.precheck_index_stamps(&identity()).expect("ok"),
            Some(1024)
        );
        assert_eq!(meta_rows(&corpus), before);
    }

    #[test]
    fn a_changed_chunk_version_is_named_ahead_of_a_changed_dimension() {
        let corpus = Corpus::open_in_memory().expect("open");
        corpus.reconcile_index_stamps(&stamps()).expect("stamp");
        let both = IndexStamps {
            vector_dim: 768,
            chunk_version: 2,
            ..stamps()
        };
        let err = corpus
            .reconcile_index_stamps(&both)
            .expect_err("must reject");
        assert!(
            matches!(
                err,
                CorpusError::IndexStampMismatch { key, .. } if key == CHUNK_VERSION_KEY
            ),
            "{err:?}"
        );
        let err = corpus
            .precheck_index_stamps(&IndexIdentity {
                chunk_version: 2,
                ..identity()
            })
            .expect_err("must reject");
        assert!(
            matches!(
                err,
                CorpusError::IndexStampMismatch { key, .. } if key == CHUNK_VERSION_KEY
            ),
            "{err:?}"
        );
    }

    #[test]
    fn verify_rejects_an_unstamped_index() {
        let corpus = Corpus::open_in_memory().expect("open");
        let err = corpus
            .verify_index_stamps(&stamps())
            .expect_err("must reject");
        assert!(matches!(err, CorpusError::IndexNotStamped));
    }

    #[test]
    fn clear_on_an_unstamped_index_is_a_noop() {
        let corpus = Corpus::open_in_memory().expect("open");
        corpus.clear_index_stamps().expect("clear");
        let err = corpus
            .verify_index_stamps(&stamps())
            .expect_err("still unstamped");
        assert!(matches!(err, CorpusError::IndexNotStamped));
    }

    #[test]
    fn clear_lets_a_new_model_take_the_stamps() {
        let corpus = Corpus::open_in_memory().expect("open");
        corpus.reconcile_index_stamps(&stamps()).expect("stamp");
        corpus.clear_index_stamps().expect("clear");

        let new = IndexStamps {
            embed_model: "qwen3-embedding:4b".to_string(),
            vector_dim: 2560,
            ..stamps()
        };
        corpus
            .reconcile_index_stamps(&new)
            .expect("fresh stamps accepted");
        corpus
            .verify_index_stamps(&new)
            .expect("new stamps survive verify");
    }

    #[test]
    fn clear_removes_every_stamp_key() {
        let corpus = Corpus::open_in_memory().expect("open");
        corpus.reconcile_index_stamps(&stamps()).expect("stamp");
        corpus.clear_index_stamps().expect("clear");
        for key in [
            EMBED_MODEL_KEY,
            VECTOR_DIM_KEY,
            CHUNK_VERSION_KEY,
            NORMALIZE_VERSION_KEY,
        ] {
            assert_eq!(corpus.meta_get(key).expect("get"), None, "{key} cleared");
        }
    }

    fn fingerprint_with(stamps: &IndexStamps, ann_kind: &str) -> String {
        let corpus = Corpus::open_in_memory().expect("open");
        corpus.reconcile_index_stamps(stamps).expect("stamp");
        corpus
            .compose_corpus_fingerprint(ann_kind)
            .expect("fingerprint")
    }

    #[test]
    fn compose_corpus_fingerprint_is_deterministic() {
        let corpus = Corpus::open_in_memory().expect("open");
        corpus.reconcile_index_stamps(&stamps()).expect("stamp");
        let first = corpus
            .compose_corpus_fingerprint("flat")
            .expect("fingerprint");
        let second = corpus
            .compose_corpus_fingerprint("flat")
            .expect("fingerprint");
        assert_eq!(first, second);
        assert_eq!(first.len(), 16);
        assert!(first.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn compose_corpus_fingerprint_matches_the_frozen_golden() {
        // SHA-256("qwen3-embedding:0.6b|1024|1|1|flat") truncated to 16
        // hex characters, with the expected value computed outside this
        // crate. Rows in other stores are keyed by the fingerprint, so
        // any change to the digest's fields, their order, or the
        // separator silently orphans those rows; this pin only moves
        // together with a deliberate re-derivation of everything keyed
        // by the fingerprint.
        assert_eq!(fingerprint_with(&stamps(), "flat"), "dbd56c88f67cf50a");
    }

    #[test]
    fn compose_corpus_fingerprint_changes_with_each_stamp() {
        let base = fingerprint_with(&stamps(), "flat");
        let changed_model = IndexStamps {
            embed_model: "different-model".to_string(),
            ..stamps()
        };
        let changed_dim = IndexStamps {
            vector_dim: 512,
            ..stamps()
        };
        let changed_chunk = IndexStamps {
            chunk_version: 2,
            ..stamps()
        };
        let changed_normalize = IndexStamps {
            normalize_version: 2,
            ..stamps()
        };
        let variants = [
            fingerprint_with(&changed_model, "flat"),
            fingerprint_with(&changed_dim, "flat"),
            fingerprint_with(&changed_chunk, "flat"),
            fingerprint_with(&changed_normalize, "flat"),
            fingerprint_with(&stamps(), "ivf-pq"),
        ];
        let mut unique: std::collections::HashSet<&str> =
            variants.iter().map(String::as_str).collect();
        unique.insert(base.as_str());
        assert_eq!(unique.len(), 6);
    }

    #[test]
    fn compose_on_an_unstamped_index_is_rejected() {
        let corpus = Corpus::open_in_memory().expect("open");
        let err = corpus
            .compose_corpus_fingerprint("flat")
            .expect_err("unstamped index must not fingerprint");
        assert!(matches!(err, CorpusError::IndexNotStamped));
    }
}
