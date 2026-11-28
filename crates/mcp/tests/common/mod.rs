// SPDX-License-Identifier: Apache-2.0

//! What the three tables MCP publishes from declare about their tools,
//! shared by the tests that hold the published surface and its
//! documentation to them.

use std::collections::BTreeSet;

use bookrack_mcp::TRANSLATE_TOOLS;
use bookrack_ops::methods::{AccessKind, LIBRARY_METHODS};
use bookrack_runtime::control::methods::session::SESSION_TOOLS;

/// The names of the tools MCP carries whose storage class is `kind`: a
/// library method's by its `access`, a session or translate tool's by
/// its own.
pub fn declared_tools(kind: AccessKind) -> BTreeSet<String> {
    LIBRARY_METHODS
        .iter()
        .filter(|spec| spec.access.kind() == kind)
        .filter_map(|spec| spec.mcp_name)
        .chain(
            SESSION_TOOLS
                .iter()
                .filter(|tool| tool.access == kind)
                .map(|tool| tool.name),
        )
        .chain(
            TRANSLATE_TOOLS
                .iter()
                .filter(|tool| tool.access == kind)
                .map(|tool| tool.name),
        )
        .map(str::to_owned)
        .collect()
}
