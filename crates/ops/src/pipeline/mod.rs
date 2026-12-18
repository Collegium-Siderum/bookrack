// SPDX-License-Identifier: Apache-2.0

//! The pipelines that turn a source file into a stored item.

pub mod book;
pub mod common;
pub mod dryrun;
pub mod maintenance;
pub mod paper;
pub mod reaudit;
pub mod rebuild;
pub mod reembed;
pub mod remove;
pub mod reset;
#[cfg(test)]
pub(crate) mod test_roots;
pub mod vectors;

/// The failure of a call naming the reference kind, whose entries have
/// no chunks and no vector store.
pub(crate) fn no_vector_store() -> eyre::Report {
    eyre::eyre!("the reference kind has no vector store")
}

/// The failure of a call naming the reference kind, whose entries have
/// no corpus tree of their own.
pub(crate) fn no_corpus() -> eyre::Report {
    eyre::eyre!("the reference kind has no corpus")
}
