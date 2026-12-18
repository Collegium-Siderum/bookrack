// SPDX-License-Identifier: Apache-2.0

//! Maintenance jobs: the writes to one side's derived layers, and the
//! removal of one item from all of them, that the queue worker runs
//! through [`crate::registry::LibraryRegistry::run_maintenance`], one
//! job at a time beside the ingests and gleans it also runs.
//!
//! A job is a [`bookrack_core::queue::JobOp`] other than an ingest. What
//! it needs from its host is the library's embedding configuration and
//! an embedder for the operations that stamp or write vectors
//! ([`MaintenanceEmbedders`]); what it gives back is the report of the
//! pipeline entry it ran ([`MaintenanceReport`]).

use std::future::Future;

use bookrack_config::EmbedConfig;
use bookrack_embed::Embedder;

use crate::pipeline::common::stamps::StampsReconcileReport;
use crate::pipeline::rebuild::ExecuteRebuildOutcome;
use crate::pipeline::reembed::ReembedReport;
use crate::pipeline::remove::RemoveOutcome;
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

    /// The embedding configuration the library declares: what a corpus
    /// rebuild stamps the corpus with.
    fn config(&self) -> eyre::Result<EmbedConfig>;

    /// A client for `config`.
    fn client(&self, config: &EmbedConfig) -> eyre::Result<Self::Client>;

    /// The embedding configuration and a client for it: what a
    /// re-embed writes with, and what a stamps reconcile probes.
    fn resolve(&self) -> eyre::Result<(EmbedConfig, Self::Client)> {
        let config = self.config()?;
        let client = self.client(&config)?;
        Ok((config, client))
    }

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
    /// [`crate::pipeline::rebuild::execute_rebuild_from_plan`].
    CorpusRebuild(ExecuteRebuildOutcome),
    /// [`crate::pipeline::common::stamps::reconcile_stamps`].
    StampsReconcile(StampsReconcileReport),
    /// [`crate::pipeline::remove::execute_remove_from_plan`].
    Remove(RemoveOutcome),
}
