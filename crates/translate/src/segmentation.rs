// SPDX-License-Identifier: Apache-2.0

//! Slicing a unit's leaves into segments: which leaf types become
//! segments, and which script family decides how long a segment may
//! grow before it is cut at a sentence boundary.
//!
//! Everything here is a pure function over text and node types; the
//! plan write that uses it, and the per-script defaults for the length
//! limit, live behind the MCP tool, and the cut itself is
//! `bookrack_text::split_at_sentences`. The limit is an escape
//! threshold, not a slicing step: a leaf within it stays one segment,
//! a leaf beyond it is cut at sentence boundaries, and a single
//! sentence longer than the limit is kept whole rather than cut
//! mid-sentence.

use bookrack_core::NodeType;

/// What a plan does with a leaf of a given type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Triage {
    /// Becomes one or more segments, cut at sentence boundaries past
    /// the threshold.
    Segment,
    /// Becomes exactly one segment covering the whole leaf, never cut:
    /// the line structure of a quotation or poem is part of its text.
    SegmentWhole,
    /// Stays in the book untranslated; reported, not planned.
    Skip {
        /// Why the leaf is left as it is.
        reason: &'static str,
        /// Whether a person should look at the leaf anyway.
        needs_attention: bool,
    },
    /// Not part of the text at all; neither planned nor reported as
    /// skipped work.
    Exclude(&'static str),
}

/// The plan's verdict for each node type. Exhaustive on purpose: a
/// node type added to the corpus fails to compile here rather than
/// falling into a default arm.
pub const fn triage(node_type: NodeType) -> Triage {
    match node_type {
        NodeType::Paragraph | NodeType::Heading | NodeType::Footnote | NodeType::FigureCaption => {
            Triage::Segment
        }
        NodeType::Quote | NodeType::Poem => Triage::SegmentWhole,
        NodeType::Formula | NodeType::Code => Triage::Skip {
            reason: "not translatable",
            needs_attention: false,
        },
        NodeType::Table => Triage::Skip {
            reason: "table cells are beyond the segment model",
            needs_attention: true,
        },
        NodeType::Figure => Triage::Exclude("a figure carries no text"),
        NodeType::RunningHeader => Triage::Exclude("page furniture"),
        NodeType::ImageGarbage => Triage::Exclude("extraction noise"),
        NodeType::Collection
        | NodeType::Volume
        | NodeType::Work
        | NodeType::Chapter
        | NodeType::Section
        | NodeType::Subsection => Triage::Exclude("organizing node"),
    }
}

/// The script family a text is written in, as far as the caller's
/// choice of escape threshold cares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Script {
    Latin,
    Cjk,
}

/// Decide the script of `text` by its alphanumeric chars: CJK when
/// more than half of them sit at or above U+2E80, Latin otherwise and
/// for a text with no alphanumeric chars at all.
pub fn script_of(text: &str) -> Script {
    let (mut alnum, mut cjk) = (0usize, 0usize);
    for c in text.chars().filter(|c| c.is_alphanumeric()) {
        alnum += 1;
        if (c as u32) >= 0x2E80 {
            cjk += 1;
        }
    }
    if cjk * 2 > alnum {
        Script::Cjk
    } else {
        Script::Latin
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_node_type_has_a_verdict_and_the_groups_have_the_expected_sizes() {
        let mut segment = 0;
        let mut whole = 0;
        let mut skip = 0;
        let mut attention = 0;
        let mut exclude = 0;
        for t in NodeType::ALL {
            match triage(t) {
                Triage::Segment => segment += 1,
                Triage::SegmentWhole => whole += 1,
                Triage::Skip {
                    needs_attention, ..
                } => {
                    skip += 1;
                    if needs_attention {
                        attention += 1;
                    }
                }
                Triage::Exclude(_) => exclude += 1,
            }
            if t.is_organizing() {
                assert!(matches!(triage(t), Triage::Exclude(_)), "{t:?}");
            }
        }
        assert_eq!((segment, whole, skip, attention, exclude), (4, 2, 3, 1, 9));
        assert_eq!(triage(NodeType::Poem), Triage::SegmentWhole);
        assert!(matches!(
            triage(NodeType::Table),
            Triage::Skip {
                needs_attention: true,
                ..
            }
        ));
    }

    #[test]
    fn script_is_decided_by_the_majority_of_alphanumeric_chars() {
        assert_eq!(
            script_of("Als Gregor Samsa eines Morgens erwachte"),
            Script::Latin
        );
        assert_eq!(
            script_of(
                "\u{4e00}\u{5929}\u{65e9}\u{6668}\u{ff0c}\u{683c}\u{91cc}\u{9ad8}\u{5c14}\u{9192}\u{4e86} Gregor"
            ),
            Script::Cjk
        );
        assert_eq!(script_of("Gregor \u{9192}"), Script::Latin);
        assert_eq!(
            script_of("\u{4e00}\u{5929}\u{65e9}\u{6668} Gregor \u{9192}\u{4e86}"),
            Script::Latin,
            "an even split is not a CJK majority"
        );
        assert_eq!(script_of("... !!! 123"), Script::Latin);
    }
}
