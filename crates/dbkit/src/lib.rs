// SPDX-License-Identifier: Apache-2.0

//! `dbkit` — the SQLite plumbing shared by the database-owning crates.
//!
//! This crate holds the parts of the database access layer that carry no
//! knowledge of any particular table: the [`TableSpec`] descriptor types,
//! the DDL renderer, the schema-conformance check, the key/value
//! meta-table helpers, the one sequence a store is opened through, and
//! the states a probe of a store on disk can find it in. Each
//! database-owning crate declares its own table specs and keeps all of
//! its SQL; `dbkit` only provides the machinery they share.
//!
//! The design it serves: a table's structure is declared once, as a
//! [`TableSpec`]; its `CREATE TABLE` text is rendered from that spec, so
//! the schema and the code reading it cannot drift apart.

mod backup;
mod connection;
mod ddl;
mod health;
mod meta;
mod open;
mod row;
mod spec;
mod store;
mod timing;
mod verify;

pub use backup::{backup_database, now_iso};
pub use connection::{open_production, open_production_strict_read_only};
pub use ddl::render_ddl;
pub use health::StoreHealth;
pub use meta::{apply_schema, meta_get, meta_set};
pub use open::{OpenDecision, READER_VERSION, reader_version_decision};
pub use row::decode;
pub use spec::{ColumnSpec, ForeignKey, IndexSpec, OnDelete, PkRole, SqlType, TableSpec};
pub use store::{
    Access, OpenError, Opened, ReaderStamp, RetiredCheck, RetiredHit, SchemaAxis, StoreSpec,
    open_existing, open_in_memory, open_store,
};
pub use timing::{DEFAULT_SLOW_QUERY_THRESHOLD, TimedConnection};
pub use verify::{SchemaMismatch, VerifyError, verify_all, verify_table};

bookrack_core::fixed_settings! {
    owner = "dbkit";
    "db.backups_kept" = backup::BACKUP_KEEP,
        "pre-migration backups of one database kept under the backup directory before the oldest is pruned",
        acts on "how far back a restore can reach";
    "db.busy_timeout" = connection::BUSY_TIMEOUT,
        "how long a statement waits on a lock another connection holds",
        acts on "every read and write against a database another process is writing";
    "db.slow_query_threshold" = timing::DEFAULT_SLOW_QUERY_THRESHOLD,
        "how long one direct statement may run before it is logged as slow",
        acts on "the WARN lines a slow-query hunt reads";
}
