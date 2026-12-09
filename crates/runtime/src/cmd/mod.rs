// SPDX-License-Identifier: Apache-2.0

//! Per-command implementations. Each submodule owns one CLI command
//! and exposes a `run` entry point that the `main.rs` dispatch router
//! calls into. The shared loader (`embed_helpers`) and small utilities
//! (`util`) live one level up so commands depend on them through
//! `crate::*`, not on each other.

pub mod audit_profile;
pub mod corpus;
pub mod diagnose;
pub mod dryrun;
pub mod index_profile;
pub mod ingest;
pub mod libraries;
pub mod papers_corpus;
pub mod papers_dryrun;
pub mod papers_stamps;
pub mod papers_vectors;
pub mod remove;
pub mod remove_paper;
pub mod stamps;
#[cfg(test)]
pub(crate) mod test_fixtures;
pub mod vectors;

/// Context a vector reset attaches to a failure of the reset itself, as
/// opposed to the setup ahead of it — opening the stores, resolving the
/// embedding configuration — naming the stage it stopped in. The
/// control plane reads it to decide which rerun to offer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResetInterrupted {
    /// Stopped while clearing the side, before any item waited at
    /// `Extracted`: only the whole reset again finishes it.
    WhileClearing,
    /// Stopped while re-embedding: a resumed reset continues it.
    WhileRebuilding,
}

impl From<bookrack_ops::pipeline::common::reset::ResetStage> for ResetInterrupted {
    fn from(stage: bookrack_ops::pipeline::common::reset::ResetStage) -> Self {
        use bookrack_ops::pipeline::common::reset::ResetStage;
        match stage {
            ResetStage::Clearing => ResetInterrupted::WhileClearing,
            ResetStage::Rebuilding => ResetInterrupted::WhileRebuilding,
        }
    }
}

impl std::fmt::Display for ResetInterrupted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            ResetInterrupted::WhileClearing => "reset stopped while clearing the library",
            ResetInterrupted::WhileRebuilding => "reset did not finish",
        })
    }
}

#[cfg(test)]
mod tests {
    use bookrack_cli_grammar::help_gate;
    use clap::CommandFactory;

    /// Test-only shell that mounts this module's two subcommand enums
    /// under the names the binary gives them, so the gate walks the
    /// paths the debt list records. Both enums hang here rather than in
    /// their own files: one shell, one entry point, one place to add
    /// the third enum if this module ever grows one.
    #[derive(clap::Parser, Debug)]
    #[command(name = "", no_binary_name = true)]
    struct GateCli {
        #[command(subcommand)]
        command: GateCommand,
    }

    #[derive(clap::Subcommand, Debug)]
    enum GateCommand {
        AuditProfile {
            #[command(subcommand)]
            action: super::audit_profile::AuditProfileAction,
        },
        IndexProfile {
            #[command(subcommand)]
            action: super::index_profile::IndexProfileAction,
        },
    }

    /// The gate runs here as well as in `crates/cli` because the daily
    /// gate narrows to the crate a commit touches: a new action on
    /// either enum does not run the binary's tests, and this crate owns
    /// nine of the tree's leaves.
    #[test]
    fn the_runtime_command_surface_obeys_the_help_gate() {
        let violations =
            help_gate::audit_tree(&GateCli::command(), help_gate::Scope::MirroredEnums);
        assert!(
            violations.is_empty(),
            "the help gate rejected this crate's commands:{}",
            help_gate::report(&violations)
        );
        let defects = help_gate::policy_defects();
        assert!(
            defects.is_empty(),
            "the help gate's own constants are malformed: {defects:?}"
        );
    }
}
