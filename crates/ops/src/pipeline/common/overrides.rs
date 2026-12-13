// SPDX-License-Identifier: Apache-2.0

//! What one curator override row does to its field. The audit's
//! scoring input and the metadata report's origin labels both classify
//! a row here, so the two cannot read the same row differently.

use bookrack_catalog::NodeOverride;

/// What one override row does to its field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OverrideOrigin {
    /// A value replaces the extracted one; the curator has not
    /// confirmed it against the source.
    Override,
    /// A value replaces the extracted one, confirmed against the source.
    OverrideConfirmed,
    /// The extracted value is suppressed and nothing replaces it. A
    /// row with no value is voided whether or not it is confirmed.
    Voided,
}

impl OverrideOrigin {
    /// Classify `row`.
    pub(crate) fn of(row: &NodeOverride) -> OverrideOrigin {
        match (&row.value, row.confirmed) {
            (None, _) => OverrideOrigin::Voided,
            (Some(_), true) => OverrideOrigin::OverrideConfirmed,
            (Some(_), false) => OverrideOrigin::Override,
        }
    }

    /// The origin label a metadata report gives the field.
    pub(crate) fn label(self) -> &'static str {
        match self {
            OverrideOrigin::Override => "override",
            OverrideOrigin::OverrideConfirmed => "override_confirmed",
            OverrideOrigin::Voided => "voided",
        }
    }
}
