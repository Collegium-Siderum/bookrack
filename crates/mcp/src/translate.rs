// SPDX-License-Identifier: Apache-2.0

//! Translation read surface.
//!
//! Backs the `translate.fetch_segment`, `translate.tm_search` and
//! `translate.list_pending` tools: the read face of the translation
//! store. The `pub(crate)` logic helpers take opened handles; the
//! [`crate::BookrackServer`] tool methods are thin shims that probe and
//! open the stores read-only, dispatch here, and serialize. The
//! translation memory the two first tools consult is
//! [`crate::translate_tm`].
//!
//! No store is ever created by this surface. A library that has never
//! been translated into has no `translate.db`, and one without a
//! reference store has no `reference.db`; both read as "no data".

use std::collections::{BTreeSet, HashMap};
use std::path::Path;

use bookrack_catalog::{Catalog, CatalogError};
use bookrack_core::{Explain, Problem};
use bookrack_corpus::{Corpus, CorpusError, Node, NodeId};
use bookrack_distill::Catalogs;
use bookrack_embed::{EmbedError, Embedder};
use bookrack_ops::dto::MAX_SPAN_LEAVES;
use bookrack_refs::{Refs, RefsError, ResolvedEntry};
use bookrack_translate::glossary_translations::TranslationRow;
use bookrack_translate::injection::GlossaryHitRow;
use bookrack_translate::meta::TmStamps;
use bookrack_translate::pending::{PendingTotals, PendingUnit};
use bookrack_translate::segmentation::{Triage, triage};
use bookrack_translate::segments::{SegmentRow, span_sha256_hex};
use bookrack_translate::{Translate, TranslateError};
use rmcp::schemars;
use rmcp::schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[cfg(test)]
use crate::translate_tm::complete_package_tm;
use crate::translate_tm::{TM_ABSENT, TmContext, TmQuery, search_memory, source_lang_of};
use bookrack_ops::reads::reference::{self as reference, ReferenceError, ReferenceLookup};
use bookrack_vectors::VectorsError;

/// Neighbouring segments on each side of the fetched one when the
/// caller does not say.
// setting: translate.neighbors_default
pub const DEFAULT_NEIGHBORS: u32 = 1;

/// Most neighbouring segments a caller may ask for on each side.
// setting: translate.neighbors_max
pub const MAX_NEIGHBORS: u32 = 5;

/// Translation-memory hits returned when the caller does not say.
// setting: translate.tm_limit_default
pub const DEFAULT_TM_LIMIT: u32 = 10;

/// Most translation-memory hits a caller may ask for.
// setting: translate.tm_limit_max
pub const MAX_TM_LIMIT: u32 = 50;

/// Separator between the texts of consecutive leaves and segments.
const TEXT_JOIN: &str = "\n\n";

/// The severity floor applied to reference hits; `info` noise stays
/// out, a flagged entry travels with its flag.
const REFS_MIN_SEVERITY: &str = "warn";

// ---------------------------------------------------------------------------
// Argument and reply shapes
// ---------------------------------------------------------------------------

/// Arguments for `translate.fetch_segment`. A segment is addressed
/// either by `segment_id`, or by a corpus leaf's `node_id` together
/// with the `target_lang` it was planned into; exactly one of the two
/// addresses is given.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct TranslateFetchSegmentArgs {
    /// The library to read. Required.
    pub library: String,
    /// The segment to fetch.
    pub segment_id: Option<i64>,
    /// A corpus leaf to fetch the segment covering; the first of
    /// several in document order, the rest listed in
    /// `matching_segments`.
    pub node_id: Option<i64>,
    /// The target language the leaf's unit was planned into; required
    /// with `node_id`.
    pub target_lang: Option<String>,
    /// Injection profile for this call only; the unit's own profile
    /// is not changed.
    pub injection_profile: Option<String>,
    /// Neighbouring segments to return on each side, clamped to
    /// `0..=5`; default 1.
    pub neighbors: Option<u32>,
}

/// Texts already recorded on the segment.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct CurrentTexts {
    pub draft_text: Option<String>,
    pub reflection_notes: Option<String>,
    pub final_text: Option<String>,
}

/// A pointer to a witness text; the text itself is read through the
/// library read tools.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct WitnessPtr {
    pub witness_intake_id: i64,
    pub witness_node_id: i64,
    pub lang: String,
    pub role: String,
    pub note: Option<String>,
}

/// A sealed sibling segment: its source and its final text.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct SegmentPair {
    pub segment_id: i64,
    pub source_text: String,
    pub final_text: String,
}

/// One rendering of a glossary term, with the line a prompt quotes.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct TranslationChoice {
    pub translation_id: i64,
    pub target_term: Option<String>,
    pub faction: Option<String>,
    pub translator: Option<String>,
    pub citation: Option<String>,
    pub rationale: Option<String>,
    pub authority_ref: Option<String>,
    pub status: String,
    pub inject_hint: String,
}

impl From<TranslationRow> for TranslationChoice {
    fn from(row: TranslationRow) -> Self {
        let inject_hint = row.inject_hint();
        TranslationChoice {
            translation_id: row.translation_id,
            target_term: row.target_term,
            faction: row.faction,
            translator: row.translator,
            citation: row.citation,
            rationale: row.rationale,
            authority_ref: row.authority_ref,
            status: row.status,
            inject_hint,
        }
    }
}

/// One glossary term found in the segment's source text.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct GlossaryHit {
    pub term_id: i64,
    pub source_term: String,
    pub term_kind: String,
    pub scope: String,
    pub injection_mode: String,
    /// Half-open char range of the first occurrence in `source_text`.
    pub span_in_source: (usize, usize),
    pub primary: Option<TranslationChoice>,
    pub alternatives: Vec<TranslationChoice>,
}

impl From<GlossaryHitRow> for GlossaryHit {
    fn from(hit: GlossaryHitRow) -> Self {
        GlossaryHit {
            term_id: hit.term.term_id,
            source_term: hit.term.source_term,
            term_kind: hit.term.term_kind,
            scope: hit.term.scope,
            injection_mode: hit.mode.as_str().to_owned(),
            span_in_source: hit.span_in_source,
            primary: hit.primary.map(TranslationChoice::from),
            alternatives: hit
                .alternatives
                .into_iter()
                .map(TranslationChoice::from)
                .collect(),
        }
    }
}

/// A four-part span into the corpus: start leaf and char offset, end
/// leaf and char offset, start inclusive and end exclusive.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct SpanRef {
    pub start_node_id: i64,
    pub start_char_offset: i64,
    pub end_node_id: i64,
    pub end_char_offset: i64,
}

/// One translation-memory hit.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct TmHit {
    pub segment_id: i64,
    pub intake_id: i64,
    pub span: SpanRef,
    pub src_text: String,
    pub dst_text: String,
    pub source_kind: String,
    pub score: f64,
}

/// One segment covering the leaf a node-addressed fetch named.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct SegmentMatch {
    pub segment_id: i64,
    pub span: SpanRef,
    pub status: String,
}

impl From<&SegmentRow> for SegmentMatch {
    fn from(row: &SegmentRow) -> Self {
        SegmentMatch {
            segment_id: row.segment_id,
            span: SpanRef {
                start_node_id: row.start_node_id,
                start_char_offset: row.start_char_offset,
                end_node_id: row.end_node_id,
                end_char_offset: row.end_char_offset,
            },
            status: row.status.clone(),
        }
    }
}

/// Reply of `translate.fetch_segment`: everything a translation prompt
/// for one segment needs, in one package.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct TranslateFetchSegmentResult {
    pub segment_id: i64,
    /// Every segment covering the addressed leaf, in document order,
    /// the fetched one included, when the fetch is by `node_id`; empty
    /// when it is by `segment_id`. A leaf cut into several segments, or
    /// one inside a segment spanning several leaves, shows here.
    pub matching_segments: Vec<SegmentMatch>,
    pub unit_id: i64,
    pub intake_id: i64,
    pub target_lang: String,
    /// The book's language as the catalog records it, `und` when it
    /// records none; the memory is queried under this pair.
    pub source_lang: String,
    pub source_text: String,
    pub unit_outline: String,
    pub neighbors_before: String,
    pub neighbors_after: String,
    pub current_texts: Option<CurrentTexts>,
    pub witnesses: Vec<WitnessPtr>,
    /// `"draft"` or `"review"`.
    pub task_mode: String,
    pub history_in_unit: Vec<SegmentPair>,
    pub glossary_hits: Vec<GlossaryHit>,
    pub refs_hits: Vec<ResolvedEntry>,
    pub tm_hits: Vec<TmHit>,
    /// `ok` when the translation memory was consulted, `absent` when
    /// the library has none, `unavailable` when it could not be
    /// consulted — then `tm_hits` is empty and the log says why.
    pub tm_status: String,
    pub effective_profile: String,
    /// `"with_glossary"` or `"clean"`.
    pub recommended_prompt_kind: String,
    pub current_status: String,
    pub current_version: i64,
}

/// Arguments for `translate.tm_search`.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct TranslateTmSearchArgs {
    /// The library whose memory to search. Required.
    pub library: String,
    pub text: String,
    pub source_lang: String,
    pub target_lang: String,
    /// Confine hits to one book's segments.
    pub intake_id_scope: Option<i64>,
    /// Most hits to return, clamped to `1..=50`; default 10.
    pub limit: Option<u32>,
}

/// Reply of `translate.tm_search`.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct TranslateTmSearchResult {
    pub hits: Vec<TmHit>,
}

/// Arguments for `translate.list_pending`.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct TranslateListPendingArgs {
    /// The library to read. Required.
    pub library: String,
    pub intake_id: i64,
    pub target_lang: String,
}

/// One unit that still has unsealed segments.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct PendingUnitOut {
    pub unit_id: i64,
    pub node_id: i64,
    pub unit_order: i64,
    pub source_outline: Option<String>,
    pub injection_profile: String,
    pub draft: i64,
    pub proposed: i64,
    pub sealed: i64,
    pub pending_segment_ids: Vec<i64>,
}

impl From<PendingUnit> for PendingUnitOut {
    fn from(unit: PendingUnit) -> Self {
        PendingUnitOut {
            unit_id: unit.unit_id,
            node_id: unit.node_id,
            unit_order: unit.unit_order,
            source_outline: unit.source_outline,
            injection_profile: unit.injection_profile,
            draft: unit.draft,
            proposed: unit.proposed,
            sealed: unit.sealed,
            pending_segment_ids: unit.pending_segment_ids,
        }
    }
}

/// Counts over the whole `(intake, target_lang)` scope.
#[derive(Debug, Clone, Serialize, PartialEq, Eq, Default)]
pub struct PendingTotalsOut {
    pub units: i64,
    pub segments: i64,
    pub draft: i64,
    pub proposed: i64,
    pub sealed: i64,
}

impl From<PendingTotals> for PendingTotalsOut {
    fn from(totals: PendingTotals) -> Self {
        PendingTotalsOut {
            units: totals.units,
            segments: totals.segments,
            draft: totals.draft,
            proposed: totals.proposed,
            sealed: totals.sealed,
        }
    }
}

/// Reply of `translate.list_pending`.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct TranslateListPendingResult {
    pub intake_id: i64,
    pub target_lang: String,
    pub units: Vec<PendingUnitOut>,
    pub totals: PendingTotalsOut,
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Errors raised by the translate read helpers. The code is decided in
/// `error_map.rs`; the wording comes from [`Explain`].
#[derive(Debug, thiserror::Error)]
pub enum TranslateToolError {
    /// The caller's arguments do not describe a query.
    #[error("invalid argument: {0}")]
    InvalidArgument(String),

    /// The translation store refused or failed.
    #[error("translation store error")]
    Translate(#[from] TranslateError),

    /// The corpus refused or failed.
    #[error("corpus error")]
    Corpus(#[from] CorpusError),

    /// The reference store refused or failed.
    #[error("reference store error")]
    Refs(#[from] RefsError),

    /// The reference lookup helper refused or failed.
    #[error("reference lookup error")]
    Reference(#[from] ReferenceError),

    /// The source text under a segment's span no longer hashes to the
    /// fingerprint the segment recorded.
    #[error("source text under segment {segment_id} has drifted")]
    SourceDrift {
        /// The segment whose span no longer matches.
        segment_id: i64,
    },

    /// A node-addressed fetch named a node the corpus does not have.
    #[error("node {node_id} does not exist")]
    UnknownNode {
        /// The id that matched nothing.
        node_id: i64,
    },

    /// A node-addressed fetch named an organizing node.
    #[error("node {node_id} is a {node_type}, not a leaf")]
    NodeNotALeaf {
        /// The organizing node.
        node_id: i64,
        /// Its type, as the corpus names it.
        node_type: String,
    },

    /// A node-addressed fetch named a leaf that is not part of the text.
    #[error("node {node_id} carries no text: {reason}")]
    NodeCarriesNoText {
        /// The leaf.
        node_id: i64,
        /// Its type, as the corpus names it.
        node_type: String,
        /// Why a plan excludes it.
        reason: &'static str,
    },

    /// A node-addressed fetch named a leaf a plan leaves untranslated.
    #[error("leaf {node_id} is left untranslated: {reason}")]
    LeafSkipped {
        /// The leaf.
        node_id: i64,
        /// Its type, as the corpus names it.
        node_type: String,
        /// The plan's verdict.
        reason: String,
    },

    /// No unit of the target language covers the leaf's section.
    #[error("no unit covers node {node_id} for {target_lang}")]
    UnitNotPlanned {
        /// The leaf.
        node_id: i64,
        /// The book it belongs to.
        intake_id: i64,
        /// The language asked for.
        target_lang: String,
        /// The organizing node a plan would have to cover.
        chapter_node_id: i64,
    },

    /// The leaf's unit is planned, but no segment covers the leaf.
    #[error("no segment covers leaf {node_id} in unit {unit_id}")]
    LeafUnplanned {
        /// The leaf.
        node_id: i64,
        /// The unit covering its section.
        unit_id: i64,
        /// The book it belongs to.
        intake_id: i64,
        /// The language asked for.
        target_lang: String,
        /// The organizing node the unit is planned on.
        chapter_node_id: i64,
    },

    /// A segment names a unit that does not exist.
    #[error("segment {segment_id} names missing unit {unit_id}")]
    BrokenUnitLink {
        /// The segment carrying the dangling reference.
        segment_id: i64,
        /// The unit id it names.
        unit_id: i64,
    },

    /// A re-slice named a span the unit's leaves do not admit.
    #[error("span does not fit unit {unit_id}: {reason}")]
    SpanOutOfUnit {
        /// The unit being re-sliced.
        unit_id: i64,
        /// What is wrong with the span.
        reason: &'static str,
    },

    /// The server was built without an embedder, so nothing can reach
    /// the translation memory.
    #[error("no embedder to reach the translation memory with")]
    NoEmbedder,

    /// The embedding backend refused or failed.
    #[error("embedding error")]
    Embed(#[from] EmbedError),

    /// The embedder answered with a shape the memory cannot take.
    #[error("embedding shape error: {0}")]
    EmbeddingShape(String),

    /// The translation-memory store refused or failed.
    #[error("translation memory error")]
    Vectors(#[from] VectorsError),

    /// The catalog refused or failed.
    #[error("catalog error")]
    Catalog(#[from] CatalogError),
}

impl Explain for TranslateToolError {
    fn explain(&self) -> Problem {
        match self {
            TranslateToolError::InvalidArgument(what) => {
                Problem::new(format!("cannot run the translation query: {what}"))
            }
            TranslateToolError::Translate(source) => source.explain(),
            TranslateToolError::Corpus(source) => Problem::from_error_chain(source),
            TranslateToolError::Refs(source) => Problem::from_error_chain(source),
            TranslateToolError::Reference(source) => Problem::from_error_chain(source),
            TranslateToolError::SourceDrift { segment_id } => Problem::new(format!(
                "cannot use segment {segment_id}: its source text has drifted"
            ))
            .detail(
                "The text under the segment's span no longer hashes to the fingerprint \
                 recorded when the segment was planned; the book was re-ingested or \
                 re-extracted since.",
            )
            .hint("Re-anchoring the segments of a re-ingested book arrives with the reaudit tool."),
            TranslateToolError::UnknownNode { node_id } => {
                Problem::new(format!("cannot locate a segment for node {node_id}: no such node"))
                    .hint(
                        "Pass a leaf's node_id as library.search, library.context_window or \
                         library.show_toc report it.",
                    )
            }
            TranslateToolError::NodeNotALeaf { node_id, node_type } => Problem::new(format!(
                "cannot locate a segment for node {node_id}: a {node_type} is a section, not a leaf"
            ))
            .hint(
                "Pass the node_id of a paragraph or other leaf; to plan this section itself, \
                 call translate.plan with it as chapter_node_id.",
            ),
            TranslateToolError::NodeCarriesNoText {
                node_id,
                node_type,
                reason,
            } => Problem::new(format!(
                "cannot locate a segment for node {node_id}: a {node_type} is not part of the text"
            ))
            .detail(format!("A plan excludes the leaf: {reason}."))
            .hint("Only leaves that carry prose are planned into segments; nothing here needs translating."),
            TranslateToolError::LeafSkipped {
                node_id,
                node_type,
                reason,
            } => Problem::new(format!(
                "cannot fetch a segment for node {node_id}: a plan leaves this {node_type} untranslated"
            ))
            .detail(format!("The plan's verdict for the leaf is: {reason}."))
            .hint("Planning again leaves the leaf as it is; render it by hand if it needs a translation."),
            TranslateToolError::UnitNotPlanned {
                node_id,
                intake_id,
                target_lang,
                chapter_node_id,
            } => Problem::new(format!(
                "no translation unit covers node {node_id} for {target_lang}"
            ))
            .detail(format!(
                "The leaf's section, node {chapter_node_id}, has not been planned into \
                 {target_lang}; fetch_segment never plans."
            ))
            .hint(format!(
                "Run translate.plan with intake_id {intake_id}, target_lang \"{target_lang}\" and \
                 chapter_node_id {chapter_node_id}, then fetch this node again."
            )),
            TranslateToolError::LeafUnplanned {
                node_id,
                unit_id,
                intake_id,
                target_lang,
                chapter_node_id,
            } => Problem::new(format!("no segment covers node {node_id} in its unit"))
                .detail(format!(
                    "Unit {unit_id} covers the leaf's section, node {chapter_node_id}, but none \
                     of its segments touches this leaf; the leaf entered the book after the \
                     unit was planned."
                ))
                .hint(format!(
                    "Run translate.plan with intake_id {intake_id}, target_lang \"{target_lang}\" \
                     and chapter_node_id {chapter_node_id} again: a plan only slices leaves no \
                     segment touches, so the rest of the unit is left as it is."
                )),
            TranslateToolError::BrokenUnitLink {
                segment_id,
                unit_id,
            } => Problem::new(format!(
                "cannot fetch segment {segment_id}: its unit {unit_id} does not exist"
            ))
            .detail(format!(
                "The segment row references unit {unit_id}, but no such row exists; the \
                 store's foreign keys should make that impossible."
            ))
            .hint("Report this with the library name; the translation store needs repair."),
            TranslateToolError::SpanOutOfUnit { unit_id, reason } => {
                Problem::new(format!("cannot re-slice unit {unit_id}: {reason}"))
                    .detail(
                        "Every span must start and end on a leaf of the unit, in chars, start \
                         inclusive and end exclusive, run forwards, stay clear of segments that \
                         carry work, and not overlap another span.",
                    )
                    .hint("Take the unit's leaves and offsets from translate.fetch_segment or library.show_toc.")
            }
            TranslateToolError::NoEmbedder => {
                Problem::new("cannot reach the translation memory: this server has no embedder")
                    .detail(
                        "The memory is embedded with the library's own model, and this server \
                         was started without one.",
                    )
                    .hint("Start the daemon with its embedding backend configured and reachable.")
            }
            TranslateToolError::Embed(source) => source.explain(),
            TranslateToolError::EmbeddingShape(what) => {
                Problem::new(format!("cannot index with the embedder's answer: {what}"))
                    .detail("The vectors the embedder returned do not fit the translation memory.")
                    .hint("Check the embedding model the daemon runs against the one the library was built with.")
            }
            TranslateToolError::Vectors(VectorsError::BadFilter(field)) => Problem::new(format!(
                "cannot run the translation-memory query: `{field}` is not a language tag"
            ))
            .detail("A language tag is one to sixteen ASCII letters, digits or hyphens.")
            .hint("Pass the language codes the catalog and the plan use, such as `de` or `zh-Hant`."),
            TranslateToolError::Vectors(source) => Problem::from_error_chain(source),
            TranslateToolError::Catalog(source) => Problem::from_error_chain(source),
        }
    }
}

pub(crate) type ToolResult<T> = Result<T, TranslateToolError>;

// ---------------------------------------------------------------------------
// Store probing
// ---------------------------------------------------------------------------

/// Open the translation store read-only if there is one at `path`.
/// Never creates it.
pub(crate) fn probe_translate(path: &Path) -> ToolResult<Option<Translate>> {
    Ok(Translate::try_open_read_only(path)?)
}

/// Open the reference store read-only if there is one at `path`.
/// Never creates it; a file that exists but cannot be read is an
/// error rather than "no data".
pub(crate) fn probe_refs(path: &Path) -> ToolResult<Option<Refs>> {
    if !path.is_file() {
        return Ok(None);
    }
    Ok(Some(Refs::open_read_only(path)?))
}

// ---------------------------------------------------------------------------
// translate.fetch_segment
// ---------------------------------------------------------------------------

/// Slice the text a segment spans out of its run of leaves, chars
/// counted per leaf, start inclusive and end exclusive, leaves joined
/// by a blank line.
pub(crate) fn span_text(leaves: &[Node], start_char_offset: i64, end_char_offset: i64) -> String {
    let start = usize::try_from(start_char_offset).unwrap_or(0);
    let end = usize::try_from(end_char_offset).unwrap_or(0);
    let last = leaves.len().saturating_sub(1);
    leaves
        .iter()
        .enumerate()
        .map(|(i, leaf)| {
            let chars = leaf.text_content.as_deref().unwrap_or("").chars();
            match (i == 0, i == last) {
                (true, true) => chars.skip(start).take(end.saturating_sub(start)).collect(),
                (true, false) => chars.skip(start).collect(),
                (false, true) => chars.take(end).collect(),
                (false, false) => chars.collect::<String>(),
            }
        })
        .collect::<Vec<String>>()
        .join(TEXT_JOIN)
}

/// Read the source text one segment spans.
pub(crate) fn segment_source_text(corpus: &Corpus, segment: &SegmentRow) -> ToolResult<String> {
    let leaves = corpus.leaves_between(
        NodeId::new(segment.start_node_id),
        NodeId::new(segment.end_node_id),
        MAX_SPAN_LEAVES,
    )?;
    Ok(span_text(
        &leaves,
        segment.start_char_offset,
        segment.end_char_offset,
    ))
}

/// Document-order position of a leaf, looked up once per node. A node
/// the corpus no longer has sorts last.
fn leaf_position(
    corpus: &Corpus,
    positions: &mut HashMap<i64, Option<i64>>,
    node_id: i64,
) -> ToolResult<Option<i64>> {
    if let Some(pos) = positions.get(&node_id) {
        return Ok(*pos);
    }
    let pos = corpus
        .get_node(NodeId::new(node_id))?
        .and_then(|n| n.toc_lo);
    positions.insert(node_id, pos);
    Ok(pos)
}

/// How a fetch names its segment.
enum Address {
    Segment(i64),
    Node { node_id: i64, target_lang: String },
}

/// Read the one address the arguments carry.
fn address_of(args: &TranslateFetchSegmentArgs) -> ToolResult<Address> {
    match (args.segment_id, args.node_id, args.target_lang.as_deref()) {
        (Some(_), Some(_), _) => Err(TranslateToolError::InvalidArgument(
            "`segment_id` and `node_id` are two addresses for one segment; pass one".to_owned(),
        )),
        (None, None, _) => Err(TranslateToolError::InvalidArgument(
            "one of `segment_id` and `node_id` is required".to_owned(),
        )),
        (Some(segment_id), None, _) => Ok(Address::Segment(segment_id)),
        (None, Some(node_id), Some(lang)) if !lang.trim().is_empty() => Ok(Address::Node {
            node_id,
            target_lang: lang.to_owned(),
        }),
        (None, Some(_), _) => Err(TranslateToolError::InvalidArgument(
            "`target_lang` is required with `node_id`".to_owned(),
        )),
    }
}

/// A leaf a node-addressed fetch resolved: the node, the book it
/// belongs to, and the organizing node whose unit covers it.
struct TranslatableLeaf {
    node: Node,
    intake_id: i64,
    chapter_node_id: i64,
}

impl TranslatableLeaf {
    fn not_planned(&self, target_lang: &str) -> TranslateToolError {
        TranslateToolError::UnitNotPlanned {
            node_id: self.node.node_id.get(),
            intake_id: self.intake_id,
            target_lang: target_lang.to_owned(),
            chapter_node_id: self.chapter_node_id,
        }
    }
}

/// Resolve `node_id` to a leaf a plan turns into segments. An unknown
/// node, an organizing node, a leaf a plan excludes or skips, and an
/// empty leaf are each refused with their own reason; the verdict is
/// the plan's own `triage`, so the answer matches what a plan would
/// do with the leaf.
fn translatable_leaf(corpus: &Corpus, node_id: i64) -> ToolResult<TranslatableLeaf> {
    let Some(node) = corpus.get_node(NodeId::new(node_id))? else {
        return Err(TranslateToolError::UnknownNode { node_id });
    };
    let node_type = node.node_type.as_str().to_owned();
    if node.node_type.is_organizing() {
        return Err(TranslateToolError::NodeNotALeaf { node_id, node_type });
    }
    match triage(node.node_type) {
        Triage::Exclude(reason) => {
            return Err(TranslateToolError::NodeCarriesNoText {
                node_id,
                node_type,
                reason,
            });
        }
        Triage::Skip { reason, .. } => {
            return Err(TranslateToolError::LeafSkipped {
                node_id,
                node_type,
                reason: reason.to_owned(),
            });
        }
        Triage::Segment | Triage::SegmentWhole => {}
    }
    if node.text_content.as_deref().unwrap_or("").is_empty() {
        return Err(TranslateToolError::LeafSkipped {
            node_id,
            node_type,
            reason: "empty leaf".to_owned(),
        });
    }
    // A unit's leaves are the direct children of its node, so the
    // leaf's parent is the node a unit covering it is planned on; the
    // book is the leaf's id partition.
    let intake_id = node.node_id.partition().get();
    let chapter_node_id = node.parent_id.map(NodeId::get).unwrap_or(node_id);
    Ok(TranslatableLeaf {
        node,
        intake_id,
        chapter_node_id,
    })
}

/// The segments of `target_lang` covering `leaf`, in document order,
/// as the fetched segment plus the whole list. Coverage is decided by
/// document position: a segment covers the leaf when the leaf's
/// position lies between those of the segment's first and last leaf.
/// Node ids are not ordering keys, so an id range would get a span
/// whose ids run against the text wrong.
fn segments_covering_leaf(
    translate: &Translate,
    corpus: &Corpus,
    leaf: &TranslatableLeaf,
    target_lang: &str,
) -> ToolResult<(SegmentRow, Vec<SegmentMatch>)> {
    let node_id = leaf.node.node_id.get();
    let Some(unit) = translate.unit_by_key(leaf.intake_id, target_lang, leaf.chapter_node_id)?
    else {
        return Err(leaf.not_planned(target_lang));
    };
    let mut positions = HashMap::new();
    let mut covering = Vec::new();
    for segment in translate.segments_in_unit(unit.unit_id)? {
        let start = leaf_position(corpus, &mut positions, segment.start_node_id)?;
        let end = leaf_position(corpus, &mut positions, segment.end_node_id)?;
        let covers = match (leaf.node.toc_lo, start, end) {
            (Some(pos), Some(lo), Some(hi)) => lo <= pos && pos <= hi,
            _ => segment.start_node_id == node_id || segment.end_node_id == node_id,
        };
        if covers {
            covering.push((
                start.unwrap_or(i64::MAX),
                segment.start_char_offset,
                segment,
            ));
        }
    }
    covering.sort_by_key(|(pos, offset, s)| (*pos, *offset, s.segment_id));
    let matching = covering
        .iter()
        .map(|(_, _, s)| SegmentMatch::from(s))
        .collect();
    let Some((_, _, first)) = covering.into_iter().next() else {
        return Err(TranslateToolError::LeafUnplanned {
            node_id,
            unit_id: unit.unit_id,
            intake_id: leaf.intake_id,
            target_lang: target_lang.to_owned(),
            chapter_node_id: leaf.chapter_node_id,
        });
    };
    Ok((first, matching))
}

/// Split `refs://<slug>#<key>` at the first `#`. Anything else is not
/// a reference and yields `None`.
pub(crate) fn parse_authority_ref(uri: &str) -> Option<(String, String)> {
    let rest = uri.strip_prefix("refs://")?;
    let (slug, key) = rest.split_once('#')?;
    if slug.is_empty() || key.is_empty() {
        return None;
    }
    Some((slug.to_owned(), key.to_owned()))
}

/// Resolve the reference entries the hit renderings cite: every
/// well-formed `authority_ref`, looked up once, flagged entries at
/// `warn` or above kept with their flags, `info` noise dropped.
fn assemble_refs_hits(
    refs: Option<&Refs>,
    catalogs: &Catalogs,
    hits: &[GlossaryHitRow],
) -> ToolResult<Vec<ResolvedEntry>> {
    let Some(refs) = refs else {
        return Ok(Vec::new());
    };
    let cited: BTreeSet<(String, String)> = hits
        .iter()
        .flat_map(|hit| hit.primary.iter().chain(hit.alternatives.iter()))
        .filter_map(|r| r.authority_ref.as_deref())
        .filter_map(parse_authority_ref)
        .collect();
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for (slug, key) in cited {
        let args = ReferenceLookup {
            book: slug,
            entry_key: key,
            fields: None,
            min_severity: Some(REFS_MIN_SEVERITY.to_owned()),
            exclude_books: None,
        };
        for entry in reference::lookup(refs, catalogs, &args)?.hits {
            if seen.insert((entry.book_slug.clone(), entry.entry_key.clone())) {
                out.push(entry);
            }
        }
    }
    Ok(out)
}

/// Build the `translate.fetch_segment` package.
///
/// By `segment_id`, `None` when there is no translation store or no
/// such segment. By `node_id`, the leaf is resolved first and every
/// way it can fail to name a segment is an error with its own next
/// step, a missing store included: nothing is planned then, and the
/// plan hint is the answer. The segment's source text is read from
/// the corpus and checked against the recorded fingerprint before
/// anything else is assembled.
///
/// The translation memory is not consulted here: the package comes
/// back with `tm_status = absent` and no hits, and
/// [`crate::translate_tm::complete_package_tm`] fills both in once
/// the stores are released, since the memory lookup awaits the
/// embedder.
pub(crate) fn fetch_segment_logic(
    translate: Option<&Translate>,
    corpus: &Corpus,
    refs: Option<&Refs>,
    catalogs: &Catalogs,
    catalog: Option<&Catalog>,
    args: &TranslateFetchSegmentArgs,
) -> ToolResult<Option<TranslateFetchSegmentResult>> {
    let (segment, matching_segments) = match address_of(args)? {
        Address::Segment(segment_id) => match translate.map(|t| t.segment(segment_id)) {
            Some(Ok(Some(segment))) => (segment, Vec::new()),
            Some(Ok(None)) | None => return Ok(None),
            Some(Err(e)) => return Err(e.into()),
        },
        Address::Node {
            node_id,
            target_lang,
        } => {
            let leaf = translatable_leaf(corpus, node_id)?;
            let Some(translate) = translate else {
                return Err(leaf.not_planned(&target_lang));
            };
            segments_covering_leaf(translate, corpus, &leaf, &target_lang)?
        }
    };
    // Both arms have returned by now when there is no store.
    let Some(translate) = translate else {
        return Ok(None);
    };
    let Some(unit) = translate.unit(segment.unit_id)? else {
        return Err(TranslateToolError::BrokenUnitLink {
            segment_id: segment.segment_id,
            unit_id: segment.unit_id,
        });
    };

    let source_text = segment_source_text(corpus, &segment)?;
    if span_sha256_hex(&source_text) != segment.source_text_sha {
        return Err(TranslateToolError::SourceDrift {
            segment_id: segment.segment_id,
        });
    }
    let source_lang = source_lang_of(catalog, unit.intake_id)?;

    // Siblings in document order: by the first leaf's position, then
    // by offset within it.
    let mut positions = HashMap::new();
    let mut siblings = Vec::new();
    for sibling in translate.segments_in_unit(unit.unit_id)? {
        let pos = leaf_position(corpus, &mut positions, sibling.start_node_id)?;
        siblings.push((pos.unwrap_or(i64::MAX), sibling.start_char_offset, sibling));
    }
    siblings.sort_by_key(|(pos, offset, s)| (*pos, *offset, s.segment_id));
    let siblings: Vec<SegmentRow> = siblings.into_iter().map(|(_, _, s)| s).collect();
    let at = siblings
        .iter()
        .position(|s| s.segment_id == segment.segment_id)
        .unwrap_or(0);

    let n = usize::try_from(
        args.neighbors
            .unwrap_or(DEFAULT_NEIGHBORS)
            .min(MAX_NEIGHBORS),
    )
    .unwrap_or(0);
    let mut before = Vec::new();
    for sibling in &siblings[at.saturating_sub(n)..at] {
        before.push(segment_source_text(corpus, sibling)?);
    }
    let mut after = Vec::new();
    for sibling in siblings.iter().skip(at + 1).take(n) {
        after.push(segment_source_text(corpus, sibling)?);
    }

    let mut history_in_unit = Vec::new();
    for sibling in siblings.iter().filter(|s| s.status == "sealed") {
        let Some(final_text) = sibling.final_text.clone() else {
            continue;
        };
        history_in_unit.push(SegmentPair {
            segment_id: sibling.segment_id,
            source_text: segment_source_text(corpus, sibling)?,
            final_text,
        });
    }

    let effective_profile = args
        .injection_profile
        .clone()
        .unwrap_or_else(|| unit.injection_profile.clone());
    let hits = translate.glossary_hits(
        unit.intake_id,
        &unit.target_lang,
        &effective_profile,
        &source_text,
    )?;
    let recommended_prompt_kind = if hits.iter().any(|h| h.mode.injects_per_segment()) {
        "with_glossary"
    } else {
        "clean"
    };
    let refs_hits = assemble_refs_hits(refs, catalogs, &hits)?;

    let witnesses = translate
        .witnesses_for_unit(unit.unit_id)?
        .into_iter()
        .map(|w| WitnessPtr {
            witness_intake_id: w.witness_intake_id,
            witness_node_id: w.witness_node_id,
            lang: w.lang,
            role: w.role,
            note: w.note,
        })
        .collect();

    let current_texts = (segment.draft_text.is_some()
        || segment.reflection_notes.is_some()
        || segment.final_text.is_some())
    .then(|| CurrentTexts {
        draft_text: segment.draft_text.clone(),
        reflection_notes: segment.reflection_notes.clone(),
        final_text: segment.final_text.clone(),
    });

    Ok(Some(TranslateFetchSegmentResult {
        segment_id: segment.segment_id,
        matching_segments,
        unit_id: unit.unit_id,
        intake_id: unit.intake_id,
        target_lang: unit.target_lang.clone(),
        source_lang,
        source_text,
        unit_outline: unit.source_outline.clone().unwrap_or_default(),
        neighbors_before: before.join(TEXT_JOIN),
        neighbors_after: after.join(TEXT_JOIN),
        current_texts,
        witnesses,
        task_mode: segment.task_mode().to_owned(),
        history_in_unit,
        glossary_hits: hits.into_iter().map(GlossaryHit::from).collect(),
        refs_hits,
        tm_hits: Vec::new(),
        tm_status: TM_ABSENT.to_owned(),
        effective_profile,
        recommended_prompt_kind: recommended_prompt_kind.to_owned(),
        current_status: segment.status.clone(),
        current_version: segment.version,
    }))
}

// ---------------------------------------------------------------------------
// translate.tm_search
// ---------------------------------------------------------------------------

/// Validate a translation-memory query and answer it from the memory.
///
/// The arguments are checked in full, the language tags included,
/// before anything is consulted. A library nobody has sealed into
/// answers no hits; a memory holding rows is consulted only when
/// `stored` carries this build's stamps.
pub(crate) async fn tm_search_logic<E: Embedder>(
    tm: Option<&TmContext<'_, E>>,
    stored: Option<&TmStamps>,
    args: &TranslateTmSearchArgs,
) -> ToolResult<TranslateTmSearchResult> {
    if args.text.trim().is_empty() {
        return Err(TranslateToolError::InvalidArgument(
            "`text` is empty".to_owned(),
        ));
    }
    for (name, value) in [
        ("source_lang", &args.source_lang),
        ("target_lang", &args.target_lang),
    ] {
        if value.trim().is_empty() {
            return Err(TranslateToolError::InvalidArgument(format!(
                "`{name}` is empty"
            )));
        }
    }
    if let Some(intake_id) = args.intake_id_scope
        && intake_id <= 0
    {
        return Err(TranslateToolError::InvalidArgument(format!(
            "`intake_id_scope` {intake_id} is not a book id; intake ids are positive"
        )));
    }
    let limit = usize::try_from(
        args.limit
            .unwrap_or(DEFAULT_TM_LIMIT)
            .clamp(1, MAX_TM_LIMIT),
    )
    .unwrap_or(usize::MAX);
    let query = TmQuery {
        text: args.text.trim().to_owned(),
        target_lang: args.target_lang.trim().to_owned(),
        source_lang: args.source_lang.trim().to_owned(),
        intake_id: args.intake_id_scope,
        exclude: None,
    };
    query.filter()?;
    let Some(tm) = tm else {
        return Err(TranslateToolError::NoEmbedder);
    };
    let hits = search_memory(tm, stored, &query, limit)
        .await?
        .unwrap_or_default();
    Ok(TranslateTmSearchResult { hits })
}

// ---------------------------------------------------------------------------
// translate.list_pending
// ---------------------------------------------------------------------------

/// Units of one book and target language that still carry unsealed
/// segments. Without a translation store there is nothing pending and
/// the totals are zero.
pub(crate) fn list_pending_logic(
    translate: Option<&Translate>,
    args: &TranslateListPendingArgs,
) -> ToolResult<TranslateListPendingResult> {
    if args.target_lang.trim().is_empty() {
        return Err(TranslateToolError::InvalidArgument(
            "`target_lang` is empty".to_owned(),
        ));
    }
    let (units, totals) = match translate {
        Some(translate) => translate.list_pending(args.intake_id, &args.target_lang)?,
        None => (Vec::new(), PendingTotals::default()),
    };
    Ok(TranslateListPendingResult {
        intake_id: args.intake_id,
        target_lang: args.target_lang.clone(),
        units: units.into_iter().map(PendingUnitOut::from).collect(),
        totals: totals.into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::translate_tm::test_embed::{Down, Fake};
    use bookrack_corpus::{NewNode, NodeType};
    use bookrack_refs::{NewBook, NewEntry};
    use serde_json::json;

    /// Three leaves under one chapter at positions 0..=2. Returns the
    /// leaf ids in document order.
    fn seed_corpus(corpus: &mut Corpus, intake_id: i64, texts: [&str; 3]) -> Vec<NodeId> {
        let partition = corpus.allocate_partition(intake_id).expect("partition");
        let root = partition.book_root_id;
        corpus
            .insert_node(&NewNode::root(root, NodeType::Work).title("A Book"))
            .expect("root");
        let ids = corpus.allocate_node_ids(partition.idx, 4).expect("ids");
        corpus
            .insert_node(
                &NewNode::child(ids[0], root, root, 0, 1, NodeType::Chapter)
                    .title("Chapter One")
                    .toc_span(0, 2),
            )
            .expect("chapter");
        for (i, text) in texts.iter().enumerate() {
            let pos = i64::try_from(i).expect("small");
            corpus
                .insert_node(
                    &NewNode::child(ids[i + 1], ids[0], root, pos, 2, NodeType::Paragraph)
                        .text(*text)
                        .text_stats(i64::try_from(text.chars().count()).expect("small"), 1)
                        .toc_span(pos, pos),
                )
                .expect("leaf");
        }
        ids[1..].to_vec()
    }

    /// Like [`seed_corpus`], but the leaf ids run against document
    /// order: the first leaf in the book carries the highest id.
    /// Returns the leaves in document order.
    fn seed_corpus_ids_reversed(
        corpus: &mut Corpus,
        intake_id: i64,
        texts: [&str; 3],
    ) -> Vec<NodeId> {
        let partition = corpus.allocate_partition(intake_id).expect("partition");
        let root = partition.book_root_id;
        corpus
            .insert_node(&NewNode::root(root, NodeType::Work).title("A Book"))
            .expect("root");
        let ids = corpus.allocate_node_ids(partition.idx, 4).expect("ids");
        corpus
            .insert_node(
                &NewNode::child(ids[0], root, root, 0, 1, NodeType::Chapter)
                    .title("Chapter One")
                    .toc_span(0, 2),
            )
            .expect("chapter");
        let mut leaves = Vec::new();
        for (i, text) in texts.iter().enumerate() {
            let pos = i64::try_from(i).expect("small");
            let id = ids[texts.len() - i];
            corpus
                .insert_node(
                    &NewNode::child(id, ids[0], root, pos, 2, NodeType::Paragraph)
                        .text(*text)
                        .text_stats(i64::try_from(text.chars().count()).expect("small"), 1)
                        .toc_span(pos, pos),
                )
                .expect("leaf");
            leaves.push(id);
        }
        leaves
    }

    /// Seed one row through plain SQL and return the id it reports.
    fn sql(conn: &rusqlite::Connection, statement: &str, params: &[&dyn rusqlite::ToSql]) -> i64 {
        conn.query_row(statement, params, |row| row.get(0))
            .expect("seed row")
    }

    fn unit(conn: &rusqlite::Connection, intake_id: i64, node_id: i64, profile: &str) -> i64 {
        unit_in(conn, intake_id, "zh", node_id, profile)
    }

    fn unit_in(
        conn: &rusqlite::Connection,
        intake_id: i64,
        target_lang: &str,
        node_id: i64,
        profile: &str,
    ) -> i64 {
        sql(
            conn,
            "INSERT INTO translate_units (intake_id, target_lang, node_id, unit_order, \
             source_outline, injection_profile) VALUES (?1, ?2, ?3, 0, 'I > 1', ?4) \
             RETURNING unit_id",
            &[&intake_id, &target_lang, &node_id, &profile],
        )
    }

    fn segment(
        conn: &rusqlite::Connection,
        unit_id: i64,
        from: (NodeId, i64),
        to: (NodeId, i64),
        sha: &str,
        status: &str,
    ) -> i64 {
        sql(
            conn,
            "INSERT INTO translate_segments (unit_id, start_node_id, start_char_offset, \
             end_node_id, end_char_offset, source_text_sha, status) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) RETURNING segment_id",
            &[
                &unit_id,
                &from.0.get(),
                &from.1,
                &to.0.get(),
                &to.1,
                &sha,
                &status,
            ],
        )
    }

    fn term(conn: &rusqlite::Connection, source_term: &str, kind: &str) -> i64 {
        sql(
            conn,
            "INSERT INTO glossary_terms (scope, scope_ref, source_lang, source_term, \
             source_norm, term_kind) VALUES ('library', NULL, 'de', ?1, lower(?1), ?2) \
             RETURNING term_id",
            &[&source_term, &kind],
        )
    }

    fn rendering(
        conn: &rusqlite::Connection,
        term_id: i64,
        target_term: &str,
        authority_ref: Option<&str>,
    ) -> i64 {
        sql(
            conn,
            "INSERT INTO glossary_translations (term_id, target_lang, target_term, status, \
             authority_ref, proposed_at) VALUES (?1, 'zh', ?2, 'active', ?3, \
             '2026-01-01T00:00:00Z') RETURNING translation_id",
            &[&term_id, &target_term, &authority_ref],
        )
    }

    fn seed_refs() -> Refs {
        let refs = Refs::open_in_memory().expect("refs");
        refs.upsert_book(&NewBook {
            book_slug: "lexicon".into(),
            schema_name: "name_translation".into(),
            schema_version: 1,
            parser_version: "0.1.0".into(),
            title_zh: "lexicon".into(),
            title_en: None,
            edition: None,
            publisher: None,
            year: None,
            isbn: None,
            authority_rank: 10,
            built_at: "2026-06-25T00:00:00Z".into(),
            intake_id: None,
        })
        .expect("book");
        let entry = |key: &str, payload: serde_json::Value, flags: Vec<&str>| NewEntry {
            book_slug: "lexicon".into(),
            entry_key: key.into(),
            headword: key.into(),
            aliases: vec![],
            payload,
            fts_text: key.into(),
            source: json!({
                "book_slug": "lexicon",
                "page": 1,
                "sheet": 1,
                "distill_run_id": "2026-06-25T00:00:00Z",
            }),
            quality_flags: flags.into_iter().map(String::from).collect(),
        };
        refs.upsert_entry(&entry("dasein", json!({"gloss": "being-there"}), vec![]))
            .expect("entry");
        refs.upsert_entry(&entry("loop_a", json!({"redirect_to": "loop_b"}), vec![]))
            .expect("entry");
        refs.upsert_entry(&entry("loop_b", json!({"redirect_to": "loop_a"}), vec![]))
            .expect("entry");
        refs
    }

    fn catalogs() -> Catalogs {
        Catalogs::load_all().expect("catalogs")
    }

    fn fetch(segment_id: i64) -> TranslateFetchSegmentArgs {
        TranslateFetchSegmentArgs {
            library: "fixture".into(),
            segment_id: Some(segment_id),
            node_id: None,
            target_lang: None,
            injection_profile: None,
            neighbors: None,
        }
    }

    fn by_node(node_id: NodeId, target_lang: &str) -> TranslateFetchSegmentArgs {
        TranslateFetchSegmentArgs {
            library: "fixture".into(),
            segment_id: None,
            node_id: Some(node_id.get()),
            target_lang: Some(target_lang.to_owned()),
            injection_profile: None,
            neighbors: None,
        }
    }

    /// The organizing node a leaf hangs from.
    fn parent_of(corpus: &Corpus, leaf: NodeId) -> NodeId {
        corpus
            .get_node(leaf)
            .expect("read")
            .expect("leaf")
            .parent_id
            .expect("a leaf has a parent")
    }

    /// Add one more leaf of `node_type` under `parent` at document
    /// position `pos`.
    fn add_leaf(
        corpus: &mut Corpus,
        parent: NodeId,
        pos: i64,
        node_type: NodeType,
        text: Option<&str>,
    ) -> NodeId {
        let root = parent.partition().root();
        let id = corpus
            .allocate_node_ids(parent.partition(), 1)
            .expect("ids")[0];
        let mut node = NewNode::child(id, parent, root, pos, 2, node_type).toc_span(pos, pos);
        if let Some(text) = text {
            node = node
                .text(text)
                .text_stats(i64::try_from(text.chars().count()).expect("small"), 1);
        }
        corpus.insert_node(&node).expect("leaf");
        id
    }

    /// One book of three leaves under one chapter, one unit on that
    /// chapter, three segments: a sealed one on leaf 0, the fetched
    /// one on leaf 1, a draft one on leaf 2. The translation store is
    /// a real file, written through the writable open once and then
    /// seeded over a plain connection, so every read in a test goes
    /// through the read-only door.
    struct Fixture {
        _dir: tempfile::TempDir,
        translate_db: std::path::PathBuf,
        conn: rusqlite::Connection,
        corpus: Corpus,
        chapter: NodeId,
        leaves: Vec<NodeId>,
        unit_id: i64,
        sealed: i64,
        current: i64,
        later: i64,
    }

    impl Fixture {
        fn translate(&self) -> Translate {
            Translate::open_read_only(&self.translate_db).expect("read-only open")
        }
    }

    fn fixture(profile: &str) -> Fixture {
        let dir = tempfile::tempdir().expect("tempdir");
        let translate_db = dir.path().join("translate.db");
        drop(Translate::open(&translate_db).expect("create"));
        let conn = rusqlite::Connection::open(&translate_db).expect("seed connection");
        conn.pragma_update(None, "foreign_keys", "ON")
            .expect("pragma");

        let mut corpus = Corpus::open_in_memory().expect("corpus");
        let leaves = seed_corpus(
            &mut corpus,
            1,
            ["Erster Absatz.", "Das Dasein ist Sorge.", "Dritter Absatz."],
        );
        let chapter = parent_of(&corpus, leaves[0]);
        let unit_id = unit(&conn, 1, chapter.get(), profile);
        let whole = |text: &str| (0, i64::try_from(text.chars().count()).expect("small"));
        let (lo, hi) = whole("Erster Absatz.");
        let sealed = segment(
            &conn,
            unit_id,
            (leaves[0], lo),
            (leaves[0], hi),
            &span_sha256_hex("Erster Absatz."),
            "sealed",
        );
        conn.execute(
            "UPDATE translate_segments SET final_text = 'first paragraph' WHERE segment_id = ?1",
            [sealed],
        )
        .expect("seal");
        let (lo, hi) = whole("Das Dasein ist Sorge.");
        let current = segment(
            &conn,
            unit_id,
            (leaves[1], lo),
            (leaves[1], hi),
            &span_sha256_hex("Das Dasein ist Sorge."),
            "draft",
        );
        let (lo, hi) = whole("Dritter Absatz.");
        let later = segment(
            &conn,
            unit_id,
            (leaves[2], lo),
            (leaves[2], hi),
            &span_sha256_hex("Dritter Absatz."),
            "draft",
        );
        Fixture {
            _dir: dir,
            translate_db,
            conn,
            corpus,
            chapter,
            leaves,
            unit_id,
            sealed,
            current,
            later,
        }
    }

    impl Fixture {
        fn fetch_by_node(
            &self,
            node: NodeId,
            lang: &str,
        ) -> ToolResult<Option<TranslateFetchSegmentResult>> {
            fetch_segment_logic(
                Some(&self.translate()),
                &self.corpus,
                None,
                &catalogs(),
                None,
                &by_node(node, lang),
            )
        }

        fn fetch_by_id(&self, segment_id: i64) -> TranslateFetchSegmentResult {
            fetch_segment_logic(
                Some(&self.translate()),
                &self.corpus,
                None,
                &catalogs(),
                None,
                &fetch(segment_id),
            )
            .expect("fetch")
            .expect("package")
        }
    }

    #[test]
    fn a_whole_leaf_segment_fetches_every_part_of_the_package() {
        let f = fixture("academic");
        let dasein = term(&f.conn, "Dasein", "term");
        let primary = rendering(&f.conn, dasein, "ci zai", Some("refs://lexicon#dasein"));
        f.conn
            .execute(
                "UPDATE glossary_terms SET primary_choice_id = ?1 WHERE term_id = ?2",
                [primary, dasein],
            )
            .expect("primary");
        f.conn
            .execute(
                "INSERT INTO translate_unit_witnesses (unit_id, witness_intake_id, \
                 witness_node_id, lang, role) VALUES (?1, 9, 90, 'en', 'prior_translation')",
                [f.unit_id],
            )
            .expect("witness");
        let refs = seed_refs();

        let translate = f.translate();
        let got = fetch_segment_logic(
            Some(&translate),
            &f.corpus,
            Some(&refs),
            &catalogs(),
            None,
            &fetch(f.current),
        )
        .expect("fetch")
        .expect("package");

        assert_eq!(got.segment_id, f.current);
        assert_eq!(got.unit_id, f.unit_id);
        assert_eq!(got.intake_id, 1);
        assert_eq!(got.target_lang, "zh");
        assert_eq!(got.source_text, "Das Dasein ist Sorge.");
        assert_eq!(got.unit_outline, "I > 1");
        assert_eq!(got.neighbors_before, "Erster Absatz.");
        assert_eq!(got.neighbors_after, "Dritter Absatz.");
        assert_eq!(got.current_texts, None);
        assert_eq!(got.witnesses.len(), 1);
        assert_eq!(got.witnesses[0].witness_node_id, 90);
        assert_eq!(got.task_mode, "draft");
        assert_eq!(
            got.history_in_unit,
            vec![SegmentPair {
                segment_id: f.sealed,
                source_text: "Erster Absatz.".into(),
                final_text: "first paragraph".into(),
            }]
        );
        assert_eq!(got.glossary_hits.len(), 1);
        let hit = &got.glossary_hits[0];
        assert_eq!(hit.term_id, dasein);
        assert_eq!(hit.injection_mode, "primary_plus_alts");
        assert_eq!(hit.span_in_source, (4, 10));
        assert_eq!(
            hit.primary.as_ref().map(|p| p.inject_hint.as_str()),
            Some("ci zai")
        );
        assert_eq!(got.refs_hits.len(), 1);
        assert_eq!(got.refs_hits[0].entry_key, "dasein");
        assert!(got.tm_hits.is_empty());
        assert_eq!(got.tm_status, "absent");
        assert_eq!(got.source_lang, "und");
        assert_eq!(got.effective_profile, "academic");
        assert_eq!(got.recommended_prompt_kind, "with_glossary");
        assert_eq!(got.current_status, "draft");
        assert_eq!(got.current_version, 1);
    }

    #[test]
    fn a_segment_spanning_three_leaves_is_sliced_at_both_ends_and_joined() {
        let mut corpus = Corpus::open_in_memory().expect("corpus");
        let leaves = seed_corpus(&mut corpus, 1, ["abc\u{e9}def", "middle", "ghi jkl"]);
        let dir = tempfile::tempdir().expect("tempdir");
        let translate_db = dir.path().join("translate.db");
        drop(Translate::open(&translate_db).expect("create"));
        let conn = rusqlite::Connection::open(&translate_db).expect("seed connection");
        let unit_id = unit(&conn, 1, leaves[0].get(), "default");
        let expected = "\u{e9}def\n\nmiddle\n\nghi";
        let id = segment(
            &conn,
            unit_id,
            (leaves[0], 3),
            (leaves[2], 3),
            &span_sha256_hex(expected),
            "draft",
        );

        let translate = Translate::open_read_only(&translate_db).expect("read-only open");
        let got = fetch_segment_logic(
            Some(&translate),
            &corpus,
            None,
            &catalogs(),
            None,
            &fetch(id),
        )
        .expect("fetch")
        .expect("package");
        assert_eq!(got.source_text, expected);
        assert_eq!(got.neighbors_before, "");
        assert_eq!(got.neighbors_after, "");
    }

    #[test]
    fn a_drifted_source_text_is_refused_before_anything_else_is_assembled() {
        let f = fixture("default");
        f.conn
            .execute(
                "UPDATE translate_segments SET source_text_sha = 'stale' WHERE segment_id = ?1",
                [f.current],
            )
            .expect("stale");
        let translate = f.translate();
        let err = fetch_segment_logic(
            Some(&translate),
            &f.corpus,
            None,
            &catalogs(),
            None,
            &fetch(f.current),
        )
        .expect_err("drift");
        assert!(
            matches!(err, TranslateToolError::SourceDrift { segment_id } if segment_id == f.current),
            "{err:?}"
        );
        let problem = err.explain();
        assert!(problem.summary.contains("drifted"), "{}", problem.summary);
        assert!(problem.data.hint.is_some());
    }

    #[test]
    fn an_unknown_segment_is_none() {
        let f = fixture("default");
        let translate = f.translate();
        let got = fetch_segment_logic(
            Some(&translate),
            &f.corpus,
            None,
            &catalogs(),
            None,
            &fetch(404),
        )
        .expect("fetch");
        assert_eq!(got, None);
    }

    fn whole_span(leaf: NodeId, text: &str) -> SpanRef {
        SpanRef {
            start_node_id: leaf.get(),
            start_char_offset: 0,
            end_node_id: leaf.get(),
            end_char_offset: i64::try_from(text.chars().count()).expect("small"),
        }
    }

    #[test]
    fn a_leaf_addressed_by_node_fetches_the_same_package_as_its_segment() {
        let f = fixture("default");
        let by_id = f.fetch_by_id(f.current);
        assert!(by_id.matching_segments.is_empty());

        let by_node = f
            .fetch_by_node(f.leaves[1], "zh")
            .expect("fetch")
            .expect("package");
        assert_eq!(by_node.segment_id, f.current);
        assert_eq!(
            by_node.matching_segments,
            vec![SegmentMatch {
                segment_id: f.current,
                span: whole_span(f.leaves[1], "Das Dasein ist Sorge."),
                status: "draft".into(),
            }]
        );
        assert_eq!(
            TranslateFetchSegmentResult {
                matching_segments: Vec::new(),
                ..by_node
            },
            by_id
        );
    }

    #[test]
    fn a_leaf_cut_into_several_segments_lists_them_all_in_document_order() {
        let f = fixture("default");
        f.conn
            .execute(
                "DELETE FROM translate_segments WHERE segment_id = ?1",
                [f.current],
            )
            .expect("drop the whole-leaf segment");
        // The later half is inserted first, so segment ids run against
        // the text's order.
        let second = segment(
            &f.conn,
            f.unit_id,
            (f.leaves[1], 11),
            (f.leaves[1], 21),
            &span_sha256_hex("ist Sorge."),
            "sealed",
        );
        let first = segment(
            &f.conn,
            f.unit_id,
            (f.leaves[1], 0),
            (f.leaves[1], 11),
            &span_sha256_hex("Das Dasein "),
            "draft",
        );
        assert!(second < first);

        let got = f
            .fetch_by_node(f.leaves[1], "zh")
            .expect("fetch")
            .expect("package");
        assert_eq!(got.segment_id, first);
        assert_eq!(got.source_text, "Das Dasein ");
        assert_eq!(got.neighbors_after, "ist Sorge.");
        assert_eq!(
            got.matching_segments
                .iter()
                .map(|m| (m.segment_id, m.span.start_char_offset, m.status.as_str()))
                .collect::<Vec<_>>(),
            vec![(first, 0, "draft"), (second, 11, "sealed")]
        );
    }

    #[test]
    fn a_segment_spanning_three_leaves_is_found_from_its_middle_leaf() {
        let mut corpus = Corpus::open_in_memory().expect("corpus");
        let leaves = seed_corpus(&mut corpus, 1, ["abc\u{e9}def", "middle", "ghi jkl"]);
        let chapter = parent_of(&corpus, leaves[0]);
        let dir = tempfile::tempdir().expect("tempdir");
        let translate_db = dir.path().join("translate.db");
        drop(Translate::open(&translate_db).expect("create"));
        let conn = rusqlite::Connection::open(&translate_db).expect("seed connection");
        let unit_id = unit(&conn, 1, chapter.get(), "default");
        let expected = "\u{e9}def\n\nmiddle\n\nghi";
        let id = segment(
            &conn,
            unit_id,
            (leaves[0], 3),
            (leaves[2], 3),
            &span_sha256_hex(expected),
            "draft",
        );

        let translate = Translate::open_read_only(&translate_db).expect("read-only open");
        let got = fetch_segment_logic(
            Some(&translate),
            &corpus,
            None,
            &catalogs(),
            None,
            &by_node(leaves[1], "zh"),
        )
        .expect("fetch")
        .expect("package");
        assert_eq!(got.segment_id, id);
        assert_eq!(got.source_text, expected);
        assert_eq!(got.matching_segments.len(), 1);
        assert_eq!(
            got.matching_segments[0].span,
            SpanRef {
                start_node_id: leaves[0].get(),
                start_char_offset: 3,
                end_node_id: leaves[2].get(),
                end_char_offset: 3,
            }
        );
    }

    #[test]
    fn document_order_decides_coverage_when_node_ids_run_against_it() {
        let mut corpus = Corpus::open_in_memory().expect("corpus");
        let leaves = seed_corpus_ids_reversed(&mut corpus, 1, ["one", "two", "three"]);
        assert!(leaves[0] > leaves[1] && leaves[1] > leaves[2]);
        let chapter = parent_of(&corpus, leaves[0]);
        let dir = tempfile::tempdir().expect("tempdir");
        let translate_db = dir.path().join("translate.db");
        drop(Translate::open(&translate_db).expect("create"));
        let conn = rusqlite::Connection::open(&translate_db).expect("seed connection");
        let unit_id = unit(&conn, 1, chapter.get(), "default");
        let expected = "one\n\ntwo\n\nthree";
        let id = segment(
            &conn,
            unit_id,
            (leaves[0], 0),
            (leaves[2], 5),
            &span_sha256_hex(expected),
            "draft",
        );

        let translate = Translate::open_read_only(&translate_db).expect("read-only open");
        for leaf in &leaves {
            let got = fetch_segment_logic(
                Some(&translate),
                &corpus,
                None,
                &catalogs(),
                None,
                &by_node(*leaf, "zh"),
            )
            .expect("fetch")
            .expect("package");
            assert_eq!(got.segment_id, id, "leaf {leaf}");
        }
        // The span's ids are inverted relative to its text, which is
        // what an id-range test would get wrong.
        let span = &fetch_segment_logic(
            Some(&translate),
            &corpus,
            None,
            &catalogs(),
            None,
            &by_node(leaves[1], "zh"),
        )
        .expect("fetch")
        .expect("package")
        .matching_segments[0]
            .span;
        assert!(span.start_node_id > span.end_node_id);
    }

    #[test]
    fn target_languages_are_located_apart() {
        let f = fixture("default");
        let en_unit = unit_in(&f.conn, 1, "en", f.chapter.get(), "default");
        let en = segment(
            &f.conn,
            en_unit,
            (f.leaves[1], 0),
            (f.leaves[1], 21),
            &span_sha256_hex("Das Dasein ist Sorge."),
            "draft",
        );
        assert_ne!(en, f.current);

        let got = f
            .fetch_by_node(f.leaves[1], "en")
            .expect("fetch")
            .expect("package");
        assert_eq!((got.segment_id, got.target_lang.as_str()), (en, "en"));
        let got = f
            .fetch_by_node(f.leaves[1], "zh")
            .expect("fetch")
            .expect("package");
        assert_eq!(
            (got.segment_id, got.target_lang.as_str()),
            (f.current, "zh")
        );
        let err = f
            .fetch_by_node(f.leaves[1], "fr")
            .expect_err("fr was never planned");
        assert!(
            matches!(
                &err,
                TranslateToolError::UnitNotPlanned { target_lang, .. } if target_lang == "fr"
            ),
            "{err:?}"
        );
    }

    #[test]
    fn an_unplanned_leaf_names_the_plan_call_that_would_cover_it() {
        let mut f = fixture("default");
        let other = seed_corpus(&mut f.corpus, 2, ["Un.", "Deux.", "Trois."]);
        let chapter = parent_of(&f.corpus, other[1]);

        let err = f
            .fetch_by_node(other[1], "zh")
            .expect_err("book 2 is not planned");
        assert!(
            matches!(
                &err,
                TranslateToolError::UnitNotPlanned { node_id, intake_id, target_lang, chapter_node_id }
                    if *node_id == other[1].get() && *intake_id == 2 && target_lang == "zh"
                        && *chapter_node_id == chapter.get()
            ),
            "{err:?}"
        );
        let hint = err.explain().data.hint.expect("hint");
        assert!(hint.contains("translate.plan"), "{hint}");
        assert!(hint.contains(&chapter.get().to_string()), "{hint}");

        // No translation store at all is the same answer: nothing is planned.
        let err = fetch_segment_logic(
            None,
            &f.corpus,
            None,
            &catalogs(),
            None,
            &by_node(f.leaves[1], "zh"),
        )
        .expect_err("no store");
        assert!(
            matches!(err, TranslateToolError::UnitNotPlanned { .. }),
            "{err:?}"
        );
    }

    #[test]
    fn nodes_that_are_not_translatable_leaves_are_argument_errors() {
        let mut f = fixture("default");
        let figure = add_leaf(&mut f.corpus, f.chapter, 3, NodeType::Figure, None);

        let err = f
            .fetch_by_node(NodeId::new(999_999_999), "zh")
            .expect_err("no such node");
        assert!(
            matches!(
                err,
                TranslateToolError::UnknownNode {
                    node_id: 999_999_999
                }
            ),
            "{err:?}"
        );
        assert!(err.explain().data.hint.is_some());

        let err = f
            .fetch_by_node(f.chapter, "zh")
            .expect_err("a chapter is not a leaf");
        assert!(
            matches!(&err, TranslateToolError::NodeNotALeaf { node_type, .. } if node_type == "chapter"),
            "{err:?}"
        );
        assert!(
            err.explain()
                .data
                .hint
                .expect("hint")
                .contains("translate.plan")
        );

        let err = f
            .fetch_by_node(figure, "zh")
            .expect_err("a figure carries no text");
        assert!(
            matches!(&err, TranslateToolError::NodeCarriesNoText { node_type, .. } if node_type == "figure"),
            "{err:?}"
        );
    }

    #[test]
    fn skipped_leaves_say_why_and_do_not_suggest_planning_again() {
        let mut f = fixture("default");
        let code = add_leaf(
            &mut f.corpus,
            f.chapter,
            3,
            NodeType::Code,
            Some("let x = 1;"),
        );
        let empty = add_leaf(&mut f.corpus, f.chapter, 4, NodeType::Paragraph, Some(""));

        let err = f.fetch_by_node(code, "zh").expect_err("code is skipped");
        assert!(
            matches!(&err, TranslateToolError::LeafSkipped { reason, .. } if reason == "not translatable"),
            "{err:?}"
        );
        let hint = err.explain().data.hint.expect("hint");
        assert!(!hint.contains("translate.plan"), "{hint}");

        let err = f
            .fetch_by_node(empty, "zh")
            .expect_err("an empty leaf is skipped");
        assert!(
            matches!(&err, TranslateToolError::LeafSkipped { reason, .. } if reason == "empty leaf"),
            "{err:?}"
        );
    }

    #[test]
    fn a_leaf_added_after_the_plan_points_at_planning_again() {
        let mut f = fixture("default");
        let fresh = add_leaf(
            &mut f.corpus,
            f.chapter,
            3,
            NodeType::Paragraph,
            Some("Vierter Absatz."),
        );

        let err = f
            .fetch_by_node(fresh, "zh")
            .expect_err("no segment covers the new leaf");
        assert!(
            matches!(
                &err,
                TranslateToolError::LeafUnplanned { node_id, unit_id, chapter_node_id, .. }
                    if *node_id == fresh.get() && *unit_id == f.unit_id
                        && *chapter_node_id == f.chapter.get()
            ),
            "{err:?}"
        );
        let hint = err.explain().data.hint.expect("hint");
        assert!(hint.contains("translate.plan"), "{hint}");
        assert!(hint.contains(&f.chapter.get().to_string()), "{hint}");
    }

    #[test]
    fn exactly_one_address_is_required() {
        let f = fixture("default");
        let translate = f.translate();
        let attempt = |args: TranslateFetchSegmentArgs| {
            fetch_segment_logic(Some(&translate), &f.corpus, None, &catalogs(), None, &args)
                .expect_err("refused")
        };
        let both = attempt(TranslateFetchSegmentArgs {
            node_id: Some(f.leaves[1].get()),
            target_lang: Some("zh".into()),
            ..fetch(f.current)
        });
        assert!(
            matches!(both, TranslateToolError::InvalidArgument(_)),
            "{both:?}"
        );
        let neither = attempt(TranslateFetchSegmentArgs {
            segment_id: None,
            ..fetch(f.current)
        });
        assert!(
            matches!(neither, TranslateToolError::InvalidArgument(_)),
            "{neither:?}"
        );
        let no_lang = attempt(TranslateFetchSegmentArgs {
            target_lang: None,
            ..by_node(f.leaves[1], "zh")
        });
        assert!(
            matches!(&no_lang, TranslateToolError::InvalidArgument(what) if what.contains("target_lang")),
            "{no_lang:?}"
        );
    }

    #[test]
    fn neighbors_are_clamped_to_the_allowed_range() {
        let f = fixture("default");
        let translate = f.translate();
        let with = |neighbors: Option<u32>| {
            fetch_segment_logic(
                Some(&translate),
                &f.corpus,
                None,
                &catalogs(),
                None,
                &TranslateFetchSegmentArgs {
                    neighbors,
                    ..fetch(f.current)
                },
            )
            .expect("fetch")
            .expect("package")
        };
        let none = with(Some(0));
        assert_eq!(none.neighbors_before, "");
        assert_eq!(none.neighbors_after, "");
        let many = with(Some(99));
        assert_eq!(many.neighbors_before, "Erster Absatz.");
        assert_eq!(many.neighbors_after, "Dritter Absatz.");
    }

    #[test]
    fn a_per_call_profile_applies_without_being_written_back() {
        let f = fixture("prose");
        term(&f.conn, "Dasein", "term");
        let translate = f.translate();
        let args = TranslateFetchSegmentArgs {
            injection_profile: Some("academic".into()),
            ..fetch(f.current)
        };
        let got = fetch_segment_logic(Some(&translate), &f.corpus, None, &catalogs(), None, &args)
            .expect("fetch")
            .expect("package");
        assert_eq!(got.effective_profile, "academic");
        assert_eq!(got.glossary_hits.len(), 1);
        assert_eq!(
            translate
                .unit(f.unit_id)
                .expect("read")
                .expect("row")
                .injection_profile,
            "prose"
        );

        let err = fetch_segment_logic(
            Some(&translate),
            &f.corpus,
            None,
            &catalogs(),
            None,
            &TranslateFetchSegmentArgs {
                injection_profile: Some("verbose".into()),
                ..fetch(f.current)
            },
        )
        .expect_err("unknown profile");
        assert!(
            matches!(
                err,
                TranslateToolError::Translate(TranslateError::UnknownProfile { .. })
            ),
            "{err:?}"
        );
    }

    #[test]
    fn chapter_head_only_hits_recommend_the_clean_prompt() {
        let f = fixture("academic");
        term(&f.conn, "Sorge", "proper_noun");
        let translate = f.translate();
        let got = fetch_segment_logic(
            Some(&translate),
            &f.corpus,
            None,
            &catalogs(),
            None,
            &fetch(f.current),
        )
        .expect("fetch")
        .expect("package");
        assert_eq!(got.glossary_hits.len(), 1);
        assert_eq!(got.glossary_hits[0].injection_mode, "chapter_head");
        assert_eq!(got.recommended_prompt_kind, "clean");
    }

    #[test]
    fn malformed_authority_refs_are_skipped_and_a_redirect_loop_flag_reaches_the_package() {
        let f = fixture("academic");
        let dasein = term(&f.conn, "Dasein", "term");
        rendering(&f.conn, dasein, "ci zai", Some("not a ref"));
        rendering(&f.conn, dasein, "yuan zai", Some("refs://#dasein"));
        rendering(&f.conn, dasein, "qin zai", Some("refs://lexicon#loop_a"));
        let refs = seed_refs();

        let translate = f.translate();
        let got = fetch_segment_logic(
            Some(&translate),
            &f.corpus,
            Some(&refs),
            &catalogs(),
            None,
            &fetch(f.current),
        )
        .expect("fetch")
        .expect("package");
        assert_eq!(got.refs_hits.len(), 1, "{:?}", got.refs_hits);
        assert_eq!(got.refs_hits[0].entry_key, "loop_a");
        assert!(
            got.refs_hits[0]
                .quality_flags
                .iter()
                .any(|f| f == bookrack_refs::REDIRECT_LOOP_FLAG),
            "{:?}",
            got.refs_hits[0].quality_flags
        );
    }

    #[test]
    fn imported_text_not_yet_sealed_is_reviewed_and_its_texts_travel() {
        let f = fixture("default");
        f.conn
            .execute(
                "UPDATE translate_segments SET draft_text = 'imported', source_kind = 'imported', \
                 status = 'proposed' WHERE segment_id = ?1",
                [f.current],
            )
            .expect("import");
        let translate = f.translate();
        let got = fetch_segment_logic(
            Some(&translate),
            &f.corpus,
            None,
            &catalogs(),
            None,
            &fetch(f.current),
        )
        .expect("fetch")
        .expect("package");
        assert_eq!(got.task_mode, "review");
        assert_eq!(
            got.current_texts,
            Some(CurrentTexts {
                draft_text: Some("imported".into()),
                reflection_notes: None,
                final_text: None,
            })
        );
        assert_eq!(got.current_status, "proposed");
    }

    #[test]
    fn list_pending_reports_units_and_totals_in_the_wire_shape() {
        let f = fixture("default");
        let translate = f.translate();
        let got = list_pending_logic(
            Some(&translate),
            &TranslateListPendingArgs {
                library: "fixture".into(),
                intake_id: 1,
                target_lang: "zh".into(),
            },
        )
        .expect("list");
        assert_eq!(got.intake_id, 1);
        assert_eq!(got.units.len(), 1);
        assert_eq!(got.units[0].unit_id, f.unit_id);
        assert_eq!(got.units[0].pending_segment_ids, vec![f.current, f.later]);
        assert_eq!(
            got.totals,
            PendingTotalsOut {
                units: 1,
                segments: 3,
                draft: 2,
                proposed: 0,
                sealed: 1,
            }
        );

        let err = list_pending_logic(
            Some(&translate),
            &TranslateListPendingArgs {
                library: "fixture".into(),
                intake_id: 1,
                target_lang: " ".into(),
            },
        )
        .expect_err("empty lang");
        assert!(
            matches!(err, TranslateToolError::InvalidArgument(_)),
            "{err:?}"
        );
    }

    fn tm_args(
        text: &str,
        source_lang: &str,
        target_lang: &str,
        limit: Option<u32>,
    ) -> TranslateTmSearchArgs {
        TranslateTmSearchArgs {
            library: "fixture".into(),
            text: text.into(),
            source_lang: source_lang.into(),
            target_lang: target_lang.into(),
            intake_id_scope: None,
            limit,
        }
    }

    fn tm_ctx<'a, E: Embedder>(dir: &std::path::Path, embedder: &'a E) -> TmContext<'a, E> {
        TmContext {
            lancedb_dir: dir.join("lancedb_translate"),
            embedder,
            embed_model: "fake-model",
            dim: 4,
        }
    }

    /// The fetched package of the fixture's current segment, with the
    /// stores released afterwards.
    fn fetched(f: &Fixture) -> TranslateFetchSegmentResult {
        let translate = f.translate();
        fetch_segment_logic(
            Some(&translate),
            &f.corpus,
            None,
            &catalogs(),
            None,
            &fetch(f.current),
        )
        .expect("fetch")
        .expect("package")
    }

    /// A memory holding the fixture's sealed segment and one row of
    /// another book, both near the current segment's text.
    async fn seeded_memory(f: &Fixture, lancedb: &std::path::Path) {
        let store = bookrack_vectors::TmStore::open(lancedb, 4)
            .await
            .expect("open");
        let row = |segment_id: i64, intake_id: i64, kind: &str, vector: [f32; 4]| {
            bookrack_vectors::TmRow {
                vector: vector.to_vec(),
                segment_id,
                unit_id: f.unit_id,
                intake_id,
                target_lang: "zh".into(),
                source_lang: "und".into(),
                start_node_id: 100,
                start_char_offset: 0,
                end_node_id: 100,
                end_char_offset: 14,
                src_text: "Erster Absatz.".into(),
                dst_text: format!("rendering {segment_id}"),
                source_kind: kind.into(),
                sealed_at: "2026-01-01T00:00:00Z".into(),
            }
        };
        store
            .append(&[
                row(f.sealed, 1, "human", [0.9, 0.1, 0.0, 0.0]),
                row(f.current, 1, "human", [1.0, 0.0, 0.0, 0.0]),
                row(77, 2, "llm-draft", [0.95, 0.05, 0.0, 0.0]),
            ])
            .await
            .expect("append");
    }

    #[tokio::test]
    async fn the_package_carries_tm_hits_without_the_segment_itself_and_says_ok() {
        let f = fixture("default");
        let lancedb = f._dir.path().join("lancedb_translate");
        seeded_memory(&f, &lancedb).await;
        let fake = Fake::table(&[("Das Dasein ist Sorge.", [1.0, 0.0, 0.0, 0.0])]);
        let tm = tm_ctx(f._dir.path(), &fake);
        let stamps = tm.expected_stamps();

        let mut package = fetched(&f);
        complete_package_tm(Some(&tm), Some(&stamps), &mut package).await;
        assert_eq!(package.tm_status, "ok");
        let ids: Vec<i64> = package.tm_hits.iter().map(|h| h.segment_id).collect();
        assert_eq!(
            ids,
            vec![f.sealed, 77],
            "the segment itself is left out; books are not"
        );
        assert!(package.tm_hits[0].score > package.tm_hits[1].score);
        assert_eq!(
            package.tm_hits[0].dst_text,
            format!("rendering {}", f.sealed)
        );

        // Without a memory the package says so and carries nothing.
        let empty = tempfile::tempdir().expect("tempdir");
        let tm = tm_ctx(empty.path(), &fake);
        let mut package = fetched(&f);
        complete_package_tm(Some(&tm), None, &mut package).await;
        assert_eq!(
            (package.tm_status.as_str(), package.tm_hits.len()),
            ("absent", 0)
        );
    }

    #[tokio::test]
    async fn the_package_says_unavailable_and_still_returns_when_the_memory_cannot_be_consulted() {
        let f = fixture("default");
        let lancedb = f._dir.path().join("lancedb_translate");
        seeded_memory(&f, &lancedb).await;
        let fake = Fake::table(&[("Das Dasein ist Sorge.", [1.0, 0.0, 0.0, 0.0])]);
        let tm = tm_ctx(f._dir.path(), &fake);

        // Stamps of another model.
        let other = TmStamps {
            embed_model: "other-model".into(),
            ..tm.expected_stamps()
        };
        let mut package = fetched(&f);
        complete_package_tm(Some(&tm), Some(&other), &mut package).await;
        assert_eq!(
            (package.tm_status.as_str(), package.tm_hits.len()),
            ("unavailable", 0)
        );
        assert_eq!(
            package.source_text, "Das Dasein ist Sorge.",
            "the rest of the package stands"
        );

        // No stamps at all.
        let mut package = fetched(&f);
        complete_package_tm(Some(&tm), None, &mut package).await;
        assert_eq!(package.tm_status, "unavailable");

        // The embedder is down.
        let down = Down;
        let tm_down = tm_ctx(f._dir.path(), &down);
        let stamps = tm.expected_stamps();
        let mut package = fetched(&f);
        complete_package_tm(Some(&tm_down), Some(&stamps), &mut package).await;
        assert_eq!(
            (package.tm_status.as_str(), package.tm_hits.len()),
            ("unavailable", 0)
        );

        // No embedder at all.
        let mut package = fetched(&f);
        complete_package_tm::<Fake>(None, Some(&stamps), &mut package).await;
        assert_eq!(package.tm_status, "unavailable");
    }

    #[tokio::test]
    async fn tm_search_validates_its_arguments_before_any_memory_is_consulted() {
        let dir = tempfile::tempdir().expect("tempdir");
        let fake = Fake::constant([1.0, 0.0, 0.0, 0.0]);
        let tm = tm_ctx(dir.path(), &fake);
        let scoped = TranslateTmSearchArgs {
            intake_id_scope: Some(0),
            ..tm_args("Dasein", "de", "zh", None)
        };
        let err = tm_search_logic(Some(&tm), None, &scoped)
            .await
            .expect_err("non-positive scope");
        assert!(
            matches!(err, TranslateToolError::InvalidArgument(_)),
            "{err:?}"
        );
        for bad in [
            tm_args(" ", "de", "zh", None),
            tm_args("Dasein", "", "zh", None),
            tm_args("Dasein", "de", "", None),
        ] {
            let err = tm_search_logic(Some(&tm), None, &bad)
                .await
                .expect_err("invalid");
            assert!(
                matches!(err, TranslateToolError::InvalidArgument(_)),
                "{err:?}"
            );
        }
        // A bad tag is refused with no memory to search, before the
        // embedder or the store is touched.
        let err = tm_search_logic(Some(&tm), None, &tm_args("Dasein", "de", "zh'; x", None))
            .await
            .expect_err("bad tag");
        assert!(
            matches!(
                err,
                TranslateToolError::Vectors(VectorsError::BadFilter("target_lang"))
            ),
            "{err:?}"
        );
        // Without an embedder nothing can be consulted.
        let err = tm_search_logic::<Fake>(None, None, &tm_args("Dasein", "de", "zh", None))
            .await
            .expect_err("no embedder");
        assert!(matches!(err, TranslateToolError::NoEmbedder), "{err:?}");
        // A library nobody has sealed into answers no hits, scoped or
        // not, clamped or not, and gets no memory created for it.
        for args in [
            tm_args("Dasein", "de", "zh", None),
            tm_args("Dasein", "de", "zh", Some(0)),
            TranslateTmSearchArgs {
                intake_id_scope: Some(3),
                ..tm_args("Dasein", "de", "zh", None)
            },
        ] {
            let got = tm_search_logic(Some(&tm), None, &args)
                .await
                .expect("search");
            assert!(got.hits.is_empty());
        }
        assert!(!tm.lancedb_dir.exists());
    }

    #[tokio::test]
    async fn tm_search_refuses_an_unstamped_or_mismatched_memory_and_serves_a_stamped_one() {
        let dir = tempfile::tempdir().expect("tempdir");
        let fake = Fake::table(&[("Dasein", [1.0, 0.0, 0.0, 0.0])]);
        let tm = tm_ctx(dir.path(), &fake);
        let store = bookrack_vectors::TmStore::open(&tm.lancedb_dir, 4)
            .await
            .expect("open");
        let row = |segment_id: i64, kind: &str, vector: [f32; 4]| bookrack_vectors::TmRow {
            vector: vector.to_vec(),
            segment_id,
            unit_id: 1,
            intake_id: 1,
            target_lang: "zh".into(),
            source_lang: "de".into(),
            start_node_id: 100,
            start_char_offset: 0,
            end_node_id: 100,
            end_char_offset: 6,
            src_text: "Dasein".into(),
            dst_text: format!("rendering {segment_id}"),
            source_kind: kind.into(),
            sealed_at: "2026-01-01T00:00:00Z".into(),
        };
        store
            .append(&[
                row(1, "llm-draft", [1.0, 0.0, 0.0, 0.0]),
                row(2, "human", [0.95, 0.05, 0.0, 0.0]),
            ])
            .await
            .expect("append");
        drop(store);

        let err = tm_search_logic(Some(&tm), None, &tm_args("Dasein", "de", "zh", None))
            .await
            .expect_err("unstamped");
        assert!(
            matches!(
                err,
                TranslateToolError::Translate(bookrack_translate::TranslateError::TmUnstamped)
            ),
            "{err:?}"
        );
        let other = TmStamps {
            embed_model: "other-model".into(),
            ..tm.expected_stamps()
        };
        let err = tm_search_logic(
            Some(&tm),
            Some(&other),
            &tm_args("Dasein", "de", "zh", None),
        )
        .await
        .expect_err("mismatch");
        assert!(
            matches!(
                err,
                TranslateToolError::Translate(
                    bookrack_translate::TranslateError::TmStampMismatch { .. }
                )
            ),
            "{err:?}"
        );

        let stamps = tm.expected_stamps();
        let got = tm_search_logic(
            Some(&tm),
            Some(&stamps),
            &tm_args("Dasein", "de", "zh", None),
        )
        .await
        .expect("search");
        let ids: Vec<i64> = got.hits.iter().map(|h| h.segment_id).collect();
        assert_eq!(
            ids,
            vec![2, 1],
            "the person's rendering outranks the nearer draft"
        );
        assert_eq!(got.hits[0].dst_text, "rendering 2");
        assert_eq!(got.hits[0].span.end_char_offset, 6);
        let got = tm_search_logic(
            Some(&tm),
            Some(&stamps),
            &tm_args("Dasein", "de", "zh", Some(1)),
        )
        .await
        .expect("search");
        assert_eq!(got.hits.len(), 1);
        let got = tm_search_logic(
            Some(&tm),
            Some(&stamps),
            &tm_args("Dasein", "en", "zh", None),
        )
        .await
        .expect("search");
        assert!(got.hits.is_empty(), "another language pair");
    }

    #[test]
    fn missing_stores_read_as_no_data_and_are_not_created() {
        let dir = tempfile::tempdir().expect("tempdir");
        let translate_db = dir.path().join("translate.db");
        let reference_db = dir.path().join("reference.db");
        let mut corpus = Corpus::open_in_memory().expect("corpus");
        seed_corpus(&mut corpus, 1, ["a", "b", "c"]);

        let translate = probe_translate(&translate_db).expect("probe");
        assert!(translate.is_none());
        let refs = probe_refs(&reference_db).expect("probe");
        assert!(refs.is_none());

        let got = fetch_segment_logic(
            translate.as_ref(),
            &corpus,
            refs.as_ref(),
            &catalogs(),
            None,
            &fetch(1),
        )
        .expect("fetch");
        assert_eq!(got, None);
        let got = list_pending_logic(
            translate.as_ref(),
            &TranslateListPendingArgs {
                library: "fixture".into(),
                intake_id: 1,
                target_lang: "zh".into(),
            },
        )
        .expect("list");
        assert!(got.units.is_empty());
        assert_eq!(got.totals, PendingTotalsOut::default());

        assert!(
            !translate_db.exists(),
            "a read must not create translate.db"
        );
        assert!(
            !reference_db.exists(),
            "a read must not create reference.db"
        );

        // A translation store with renderings that cite a reference
        // store that does not exist: the citations resolve to nothing.
        let f = fixture("academic");
        let dasein = term(&f.conn, "Dasein", "term");
        rendering(&f.conn, dasein, "ci zai", Some("refs://lexicon#dasein"));
        let translate = f.translate();
        let got = fetch_segment_logic(
            Some(&translate),
            &f.corpus,
            refs.as_ref(),
            &catalogs(),
            None,
            &fetch(f.current),
        )
        .expect("fetch")
        .expect("package");
        assert_eq!(got.glossary_hits.len(), 1);
        assert!(got.refs_hits.is_empty());
        assert!(!reference_db.exists());
    }

    #[test]
    fn a_reference_store_that_exists_but_cannot_be_read_is_an_error_not_no_data() {
        let dir = tempfile::tempdir().expect("tempdir");
        let reference_db = dir.path().join("reference.db");
        std::fs::write(&reference_db, b"").expect("empty file");
        let Err(err) = probe_refs(&reference_db) else {
            panic!("an unreadable reference store must not read as no data");
        };
        assert!(matches!(err, TranslateToolError::Refs(_)), "{err:?}");
    }

    #[test]
    fn the_translate_store_path_agrees_with_the_config_layout() {
        let data_root = Path::new("root");
        assert_eq!(
            bookrack_config::translate_db_in(data_root),
            bookrack_config::Config::new(data_root.to_path_buf()).translate_db()
        );
    }
}
