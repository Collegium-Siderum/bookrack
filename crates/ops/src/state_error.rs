// SPDX-License-Identifier: Apache-2.0

//! A store state a write command will not act on.
//!
//! [`CmdInputError`](crate::input_error::CmdInputError) covers a
//! refusal the caller resolves by changing what it passed. The refusals
//! here are resolved by the operator bringing the library into a state
//! the command can work on: resending the call with other parameters
//! cannot help, so [`crate::error_class`] judges them
//! [`ErrorKind::StateUnusable`] rather than invalid params.
//!
//! [`ErrorKind::StateUnusable`]: crate::error_class::ErrorKind::StateUnusable

use bookrack_core::{Explain, Problem};

/// A library state a write command refuses. Every variant names the
/// command that brings the library out of it.
#[derive(Debug, thiserror::Error)]
pub enum CmdStateError {
    /// The corpus is stamped with a vector dimension and the chunks
    /// table those vectors live in is not on disk.
    #[error("vector table is missing from the library")]
    VectorTableMissing {
        /// The dimension the corpus stamp records.
        dim: usize,
        /// The command that re-embeds the library and writes the table.
        reset_command: &'static str,
    },
    /// Neither the library's manifest nor its registry entry names an
    /// index profile, and its vectors were built under another model
    /// or width than a library with none embeds at. A rebuild would
    /// throw the vectors away; naming the profile back serves them.
    #[error(
        "cannot serve library \"{library}\": its vectors were built under an index profile \
         nothing names"
    )]
    ProfileReferenceLost {
        /// The library's registry name.
        library: String,
        /// Each side holding vectors that a library with no profile
        /// cannot serve, as `(side, embed_model, vector_dim)` stamped.
        built: Vec<(&'static str, String, String)>,
        /// The model and width a library with no profile embeds at.
        expected: (String, u32),
        /// The profiles whose model and width match every side's
        /// vectors, sorted.
        candidates: Vec<String>,
    },
}

impl Explain for CmdStateError {
    fn explain(&self) -> Problem {
        match self {
            CmdStateError::VectorTableMissing { dim, reset_command } => {
                Problem::new("vector table is missing from the library")
                    .detail(format!(
                        "The corpus records vectors of dimension {dim}, and the vector store \
                         holds no chunks table."
                    ))
                    .hint(format!(
                        "Run `{reset_command}` to re-embed the library and write the table again."
                    ))
            }
            CmdStateError::ProfileReferenceLost {
                library,
                built,
                expected: (model, dim),
                candidates,
            } => {
                let sides: Vec<String> = built
                    .iter()
                    .map(|(side, model, dim)| {
                        format!("its {side} vectors are stamped {model} at width {dim}")
                    })
                    .collect();
                let hint = match candidates.as_slice() {
                    [only] => format!(
                        "Name it back with `bookrack libraries reissue {library} --index-profile \
                         {only}`."
                    ),
                    [] => format!(
                        "Name the profile they were built under with `bookrack libraries reissue \
                         {library} --index-profile <name>`; no profile defined on this host \
                         matches them."
                    ),
                    several => format!(
                        "Name the profile they were built under with `bookrack libraries reissue \
                         {library} --index-profile <name>`; {} match them.",
                        several.join(", ")
                    ),
                };
                Problem::new(self.to_string())
                    .detail(format!(
                        "Neither its manifest nor its registry entry names an index profile, and \
                         {}; a library with no profile embeds with {model} at width {dim}.",
                        sides.join(", and ")
                    ))
                    .hint(hint)
            }
        }
    }
}

/// One of each variant, so a test that walks the set cannot go stale
/// by omission: adding a variant without extending this makes the
/// `match` below fail to compile.
#[cfg(test)]
pub(crate) fn one_of_each() -> Vec<CmdStateError> {
    let sample = CmdStateError::VectorTableMissing {
        dim: 0,
        reset_command: "",
    };
    match sample {
        CmdStateError::VectorTableMissing { .. } | CmdStateError::ProfileReferenceLost { .. } => {}
    }
    vec![
        CmdStateError::VectorTableMissing {
            dim: 1024,
            reset_command: "bookrack vectors reset --library <name>",
        },
        CmdStateError::ProfileReferenceLost {
            library: "alpha".into(),
            built: vec![("book", "model-a".into(), "1024".into())],
            expected: ("model-b".into(), 768),
            candidates: vec!["wide".into()],
        },
    ]
}
