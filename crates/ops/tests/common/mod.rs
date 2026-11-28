// SPDX-License-Identifier: Apache-2.0

//! Seeding shared by the integration tests that open a warm library:
//! the index stamps a corpus carries for the model a library serves,
//! and the chunk table its vector store reads.

use std::path::Path;

use bookrack_corpus::Corpus;
use bookrack_ops::pipeline::common::stamps::current_index_stamps;
use bookrack_vectors::ChunkStore;

/// Stamp `corpus` for `model` at width `dim`, then open the chunk table
/// under `lancedb_dir` at the same width, creating it empty when none
/// exists. The returned store takes the rows a test appends.
pub async fn stamp_and_open_chunks(
    corpus: &Corpus,
    lancedb_dir: &Path,
    model: &str,
    dim: usize,
) -> ChunkStore {
    corpus
        .reconcile_index_stamps(&current_index_stamps(model, dim as u32))
        .expect("stamp");
    ChunkStore::open_for_write(lancedb_dir, dim)
        .await
        .expect("store")
}
