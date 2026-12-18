// SPDX-License-Identifier: Apache-2.0

//! Maintenance jobs: the writes to one side's derived layers that the
//! queue worker runs through
//! [`crate::registry::LibraryHandle::run_maintenance`], one job at a
//! time beside the ingests and gleans it also runs.
//!
//! A job is a [`bookrack_core::queue::JobOp`] other than an ingest. What
//! it needs from its host is an embedder for the operations that write
//! vectors ([`MaintenanceEmbedders`]); what it gives back is the report
//! of the pipeline entry it ran ([`MaintenanceReport`]).

use std::future::Future;

use bookrack_config::EmbedConfig;
use bookrack_embed::Embedder;

use crate::pipeline::reembed::ReembedReport;
use crate::pipeline::reset::VectorsResetReport;
use crate::pipeline::vectors::{AnnDropReport, AnnRebuildReport};

/// Where a maintenance job gets the embedder it writes vectors with.
///
/// Resolved when the job runs, from the library's configuration as it
/// reads then: a job queued behind a change of model runs with the
/// model the library declares when its turn comes, not the one it was
/// mounted with.
pub trait MaintenanceEmbedders {
    /// The client the embedder resolves to.
    type Client: Embedder;

    /// The embedding configuration and a client for it: what a
    /// re-embed writes with.
    fn resolve(&self) -> eyre::Result<(EmbedConfig, Self::Client)>;

    /// The embedding configuration and a client for it, once the
    /// backend's output dimension has been checked against the one the
    /// library declares: what a reset rebuilds the store with.
    fn resolve_checked(&self) -> impl Future<Output = eyre::Result<(EmbedConfig, Self::Client)>>;
}

/// What a maintenance job reported: the report of the pipeline entry
/// its operation ran.
#[derive(Debug, Clone)]
pub enum MaintenanceReport {
    /// [`crate::pipeline::vectors::rebuild_ann`].
    VectorsRebuild(AnnRebuildReport),
    /// [`crate::pipeline::vectors::drop_ann`].
    VectorsDrop(AnnDropReport),
    /// [`crate::pipeline::reembed::execute_reembed_from_plan`].
    VectorsReembed(ReembedReport),
    /// [`crate::pipeline::reset::execute_reset`].
    VectorsReset(VectorsResetReport),
}
