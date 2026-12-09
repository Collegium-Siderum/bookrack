// SPDX-License-Identifier: Apache-2.0

//! The failure both pipelines' vector resets report: the error, and the
//! stage of the reset it stopped in.

use std::fmt;

/// The stage of a vector reset a failure stopped it in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResetStage {
    /// Clearing the side: its index stamps, its chunks table and the
    /// table's sidecar, and the items put back from `Embedded` to
    /// `Extracted`. A stop here can leave the side cleared in part with
    /// no item waiting at `Extracted`, so only the whole reset again
    /// finishes it.
    Clearing,
    /// Re-chunking and re-embedding the items at `Extracted`. Each item
    /// finished is back at `Embedded` and the rest still wait, so a
    /// resumed reset continues where this one stopped.
    Rebuilding,
}

impl ResetStage {
    /// The failure `error` is when it stops a reset at this stage.
    pub fn failed<E: std::error::Error + 'static>(self, error: E) -> ResetFailed<E> {
        ResetFailed { stage: self, error }
    }
}

impl fmt::Display for ResetStage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            ResetStage::Clearing => "clearing",
            ResetStage::Rebuilding => "rebuilding",
        })
    }
}

/// A vector reset that failed, with the stage it stopped in.
#[derive(Debug, thiserror::Error)]
#[error("vector reset stopped while {stage}")]
pub struct ResetFailed<E: std::error::Error + 'static> {
    /// The stage the reset stopped in.
    pub stage: ResetStage,
    /// What stopped it.
    #[source]
    pub error: E,
}
