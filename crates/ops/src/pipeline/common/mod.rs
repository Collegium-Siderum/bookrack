// SPDX-License-Identifier: Apache-2.0

//! Stages both pipelines run through one implementation, and the rules
//! and records they share.

pub mod embed;
pub(crate) mod on_file;
pub(crate) mod overrides;
pub mod reset;
pub mod stamps;
pub(crate) mod trail;
