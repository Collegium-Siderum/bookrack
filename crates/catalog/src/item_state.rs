// SPDX-License-Identifier: Apache-2.0

//! The `item_state` table — per-item pipeline state, shared by book ingest and paper glean.
//!
//! One row per ingested book, tracking how far it has progressed through
//! the pipeline. The row is keyed by the book's root node id and is
//! rewritten in place as the book advances.

use bookrack_dbkit::{ColumnSpec, IndexSpec, TableSpec};
use rusqlite::{OptionalExtension, Row, named_params};

use crate::{Catalog, Result, count_as_u64};

/// The single source of truth for the `item_state` table's schema. Its
/// DDL is rendered from this spec.
pub(crate) const SPEC: TableSpec = TableSpec {
    name: "item_state",
    comment: Some("Item-level pipeline state, one row per ingested book or paper."),
    columns: &[
        ColumnSpec::int("book_root_id")
            .primary_key()
            .comment("soft reference to corpus.nodes"),
        ColumnSpec::int("intake_id").not_null().unique(),
        ColumnSpec::text("current_stage").not_null(),
        ColumnSpec::text("embed_model"),
        ColumnSpec::text("parsed_at").comment("STRUCTURE completed"),
        ColumnSpec::text("embedded_at").comment("EMBED completed; non-NULL iff vectors exist"),
        ColumnSpec::text("ocr_marker_finished_at"),
        ColumnSpec::text("last_error"),
    ],
    composite_pk: None,
    uniques: &[],
    table_checks: &[],
    indexes: &[
        IndexSpec::on("idx_item_state_stage", &["current_stage"]),
        IndexSpec::on("idx_item_state_embed", &["embedded_at"]).partial("embedded_at IS NULL"),
    ],
};

/// Insert or replace a book's pipeline state. The row is keyed by
/// `book_root_id`, so re-recording a book overwrites its previous state.
/// `ocr_marker_finished_at` is not written: a new row leaves it `NULL`
/// and an update keeps the value the row holds.
const UPSERT_SQL: &str = "INSERT INTO item_state \
     (book_root_id, intake_id, current_stage, embed_model, parsed_at, \
      embedded_at, last_error) \
     VALUES (:book_root_id, :intake_id, :current_stage, :embed_model, :parsed_at, \
             :embedded_at, :last_error) \
     ON CONFLICT(book_root_id) DO UPDATE SET \
       intake_id = excluded.intake_id, \
       current_stage = excluded.current_stage, \
       embed_model = excluded.embed_model, \
       parsed_at = excluded.parsed_at, \
       embedded_at = excluded.embedded_at, \
       last_error = excluded.last_error";

/// A `SELECT` of every column with `tail` (a `WHERE` clause) appended.
/// The column list is derived from [`SPEC`].
fn select_sql(tail: &str) -> String {
    format!("SELECT {} FROM item_state {tail}", SPEC.select_list())
}

/// One `item_state` row read back from `catalog.db`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemState {
    /// The book's root node id — a soft reference to `corpus.db`.
    pub book_root_id: i64,
    /// The intake this book was ingested from.
    pub intake_id: i64,
    /// The pipeline stage the book currently sits at.
    pub current_stage: String,
    /// The embedding model the book was embedded with, once embedded.
    pub embed_model: Option<String>,
    /// When the STRUCTURE stage completed.
    pub parsed_at: Option<String>,
    /// When the EMBED stage completed; non-`None` iff vectors exist.
    pub embedded_at: Option<String>,
    /// When OCR-marker processing finished, for books that needed it.
    pub ocr_marker_finished_at: Option<String>,
    /// The last error seen while processing this book, if any.
    pub last_error: Option<String>,
}

impl ItemState {
    /// Build a [`ItemState`] from a row that includes every column.
    /// Columns are read by name, so the row's column order is irrelevant.
    fn from_row(row: &Row<'_>) -> rusqlite::Result<ItemState> {
        Ok(ItemState {
            book_root_id: row.get("book_root_id")?,
            intake_id: row.get("intake_id")?,
            current_stage: row.get("current_stage")?,
            embed_model: row.get("embed_model")?,
            parsed_at: row.get("parsed_at")?,
            embedded_at: row.get("embedded_at")?,
            ocr_marker_finished_at: row.get("ocr_marker_finished_at")?,
            last_error: row.get("last_error")?,
        })
    }
}

/// An `item_state` row about to be written. Start from [`NewItemState::new`]
/// and attach the optional timestamps and fields with the builder methods.
#[derive(Debug, Clone)]
pub struct NewItemState {
    book_root_id: i64,
    intake_id: i64,
    current_stage: String,
    embed_model: Option<String>,
    parsed_at: Option<String>,
    embedded_at: Option<String>,
    last_error: Option<String>,
}

impl NewItemState {
    /// A book at `current_stage`, with every optional field cleared.
    pub fn new(
        book_root_id: i64,
        intake_id: i64,
        current_stage: impl Into<String>,
    ) -> NewItemState {
        NewItemState {
            book_root_id,
            intake_id,
            current_stage: current_stage.into(),
            embed_model: None,
            parsed_at: None,
            embedded_at: None,
            last_error: None,
        }
    }

    /// Record the embedding model the book was embedded with.
    pub fn embed_model(mut self, value: impl Into<String>) -> NewItemState {
        self.embed_model = Some(value.into());
        self
    }

    /// Record when the STRUCTURE stage completed.
    pub fn parsed_at(mut self, value: impl Into<String>) -> NewItemState {
        self.parsed_at = Some(value.into());
        self
    }

    /// Record when the EMBED stage completed.
    pub fn embedded_at(mut self, value: impl Into<String>) -> NewItemState {
        self.embedded_at = Some(value.into());
        self
    }

    /// Record the last processing error.
    pub fn last_error(mut self, value: impl Into<String>) -> NewItemState {
        self.last_error = Some(value.into());
        self
    }
}

impl Catalog {
    /// Insert or replace a book's pipeline state.
    pub fn upsert_book_state(&self, new: &NewItemState) -> Result<()> {
        self.conn.execute(
            UPSERT_SQL,
            named_params! {
                ":book_root_id": new.book_root_id,
                ":intake_id": new.intake_id,
                ":current_stage": new.current_stage,
                ":embed_model": new.embed_model,
                ":parsed_at": new.parsed_at,
                ":embedded_at": new.embedded_at,
                ":last_error": new.last_error,
            },
        )?;
        Ok(())
    }

    /// Record that an item's vectors were rewritten under `embed_model`
    /// at `embedded_at`, leaving every other column as the row holds it.
    /// Returns whether a row was recorded for `book_root_id`; with none,
    /// nothing is written.
    pub fn record_reembedded(
        &self,
        book_root_id: i64,
        embed_model: &str,
        embedded_at: &str,
    ) -> Result<bool> {
        let updated = self.conn.execute(
            "UPDATE item_state SET embed_model = :embed_model, embedded_at = :embedded_at \
             WHERE book_root_id = :book_root_id",
            named_params! {
                ":book_root_id": book_root_id,
                ":embed_model": embed_model,
                ":embedded_at": embedded_at,
            },
        )?;
        Ok(updated > 0)
    }

    /// Number of book-state rows currently at `stage`. Uses
    /// `idx_item_state_stage`.
    pub fn count_book_states_by_stage(&self, stage: &str) -> Result<u64> {
        let n: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM item_state WHERE current_stage = :stage",
            named_params! { ":stage": stage },
            |row| row.get(0),
        )?;
        count_as_u64(n)
    }

    /// The intake id of every pipeline-state row that no intake row
    /// carries, ascending. Removing an item deletes its state row before
    /// its intake row, so a state row with no intake was written after
    /// its item's removal had already deleted it.
    pub fn item_states_without_intake(&self) -> Result<Vec<i64>> {
        let mut stmt = self.conn.prepare(
            "SELECT s.intake_id FROM item_state s \
             WHERE NOT EXISTS (SELECT 1 FROM intake i WHERE i.intake_id = s.intake_id) \
             ORDER BY s.intake_id",
        )?;
        let ids = stmt
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<i64>>>()?;
        Ok(ids)
    }

    /// Fetch a book's pipeline state, or `None` if none is recorded.
    pub fn book_state(&self, book_root_id: i64) -> Result<Option<ItemState>> {
        let state = self
            .conn
            .query_row(
                &select_sql("WHERE book_root_id = :book_root_id"),
                named_params! { ":book_root_id": book_root_id },
                ItemState::from_row,
            )
            .optional()?;
        Ok(state)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn book_state_round_trips_every_field() {
        let catalog = Catalog::open_in_memory().expect("open");
        // Every optional field is given a distinct value, so an unbound
        // parameter or dropped column fails an assertion.
        let written = NewItemState::new(100_000_001, 1, "embed")
            .embed_model("qwen3")
            .parsed_at("2026-01-01T00:00:00Z")
            .embedded_at("2026-01-02T00:00:00Z")
            .last_error("none");
        catalog.upsert_book_state(&written).expect("write");

        let read = catalog
            .book_state(100_000_001)
            .expect("read")
            .expect("present");
        assert_eq!(read.book_root_id, 100_000_001);
        assert_eq!(read.intake_id, 1);
        assert_eq!(read.current_stage, "embed");
        assert_eq!(read.embed_model.as_deref(), Some("qwen3"));
        assert_eq!(read.parsed_at.as_deref(), Some("2026-01-01T00:00:00Z"));
        assert_eq!(read.embedded_at.as_deref(), Some("2026-01-02T00:00:00Z"));
        assert_eq!(read.ocr_marker_finished_at, None);
        assert_eq!(read.last_error.as_deref(), Some("none"));
    }

    /// The re-embed record moves the model and the embed time and keeps
    /// every other column, `ocr_marker_finished_at` among them.
    #[test]
    fn record_reembedded_moves_the_model_and_keeps_the_rest_of_the_row() {
        let catalog = Catalog::open_in_memory().expect("open");
        catalog
            .upsert_book_state(
                &NewItemState::new(100_000_001, 1, "embed")
                    .embed_model("old-model")
                    .parsed_at("2026-01-01T00:00:00Z")
                    .embedded_at("2026-01-02T00:00:00Z")
                    .last_error("none"),
            )
            .expect("write");
        catalog
            .conn
            .execute(
                "UPDATE item_state SET ocr_marker_finished_at = '2026-01-03T00:00:00Z'",
                [],
            )
            .expect("mark ocr");
        let before = catalog
            .book_state(100_000_001)
            .expect("read")
            .expect("present");

        let recorded = catalog
            .record_reembedded(100_000_001, "new-model", "2026-02-01T00:00:00Z")
            .expect("record");

        assert!(recorded);
        let after = catalog
            .book_state(100_000_001)
            .expect("read")
            .expect("present");
        assert_eq!(
            after,
            ItemState {
                embed_model: Some("new-model".to_string()),
                embedded_at: Some("2026-02-01T00:00:00Z".to_string()),
                ..before
            }
        );
    }

    /// With no row for the item, the record writes nothing and says so.
    #[test]
    fn record_reembedded_without_a_row_writes_nothing() {
        let catalog = Catalog::open_in_memory().expect("open");
        let recorded = catalog
            .record_reembedded(404, "new-model", "2026-02-01T00:00:00Z")
            .expect("record");
        assert!(!recorded);
        assert!(catalog.book_state(404).expect("read").is_none());
    }

    /// Only state rows whose intake row is gone are listed, whatever
    /// kind the surviving intakes are.
    #[test]
    fn state_rows_without_an_intake_row_are_listed_and_the_rest_are_not() {
        use bookrack_core::ItemKind;

        let mut catalog = Catalog::open_in_memory().expect("open");
        let mut register = |kind, sha| {
            catalog
                .register_intake(kind, &crate::NewIntake::new(sha))
                .expect("register")
                .into_intake()
                .intake_id
        };
        let kept = register(ItemKind::Book, "kept");
        let removed = register(ItemKind::Book, "removed");
        let paper = register(ItemKind::Paper, "paper");
        assert!(
            catalog
                .item_states_without_intake()
                .expect("list")
                .is_empty(),
            "no state rows, nothing listed"
        );
        let never_registered = paper + 10;
        for (root, intake_id) in [
            (100_000_001, kept),
            (100_000_002, removed),
            (100_000_003, paper),
            (100_000_004, never_registered),
        ] {
            catalog
                .upsert_book_state(&NewItemState::new(root, intake_id, "embed"))
                .expect("write a state row");
        }
        assert!(catalog.delete_intake(removed).expect("delete"));

        assert_eq!(
            catalog.item_states_without_intake().expect("list"),
            [removed, never_registered]
        );
    }

    #[test]
    fn a_missing_book_state_reads_as_none() {
        let catalog = Catalog::open_in_memory().expect("open");
        assert!(catalog.book_state(404).expect("read").is_none());
    }

    #[test]
    fn count_book_states_by_stage_groups_by_current_stage() {
        let catalog = Catalog::open_in_memory().expect("open");
        catalog
            .upsert_book_state(&NewItemState::new(100_000_001, 1, "extract"))
            .expect("write");
        catalog
            .upsert_book_state(&NewItemState::new(100_000_002, 2, "extract"))
            .expect("write");
        catalog
            .upsert_book_state(&NewItemState::new(100_000_003, 3, "embed"))
            .expect("write");

        assert_eq!(
            catalog
                .count_book_states_by_stage("extract")
                .expect("count extract"),
            2
        );
        assert_eq!(
            catalog
                .count_book_states_by_stage("embed")
                .expect("count embed"),
            1
        );
        assert_eq!(
            catalog
                .count_book_states_by_stage("unknown")
                .expect("count unknown"),
            0
        );
    }

    #[test]
    fn upsert_overwrites_a_books_previous_state() {
        let catalog = Catalog::open_in_memory().expect("open");
        catalog
            .upsert_book_state(&NewItemState::new(100_000_001, 1, "extract"))
            .expect("first write");
        catalog
            .upsert_book_state(&NewItemState::new(100_000_001, 1, "embed").embed_model("qwen3"))
            .expect("second write");

        let read = catalog
            .book_state(100_000_001)
            .expect("read")
            .expect("present");
        assert_eq!(read.current_stage, "embed");
        assert_eq!(read.embed_model.as_deref(), Some("qwen3"));
    }
}
