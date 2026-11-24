// SPDX-License-Identifier: Apache-2.0

//! The write face of the translation store behind the `translate.*`
//! MCP tools: planning a book's units and segments, re-slicing the
//! virgin segments of one unit, the three-stage proposal, the seal,
//! the import of an existing translation, and the glossary proposals.
//!
//! Every write is one call, one SQLite transaction and one audit row.
//! The tools open the store through the writable door, so a plan is
//! the one path that creates `translate.db`; the reads keep probing.
//! The corpus is read-only throughout.

use std::collections::{HashMap, HashSet};

use bookrack_catalog::{ActorKind, Catalog};
use bookrack_core::{NodeId, PartitionIdx, error_chain};
use bookrack_corpus::{Corpus, Node};
use bookrack_embed::Embedder;
use bookrack_ops::Caller;
use bookrack_text::split_at_sentences;
use bookrack_translate::audit::{AuditSubject, NewAudit};
use bookrack_translate::glossary_terms::NewTerm;
use bookrack_translate::glossary_translations::NewTranslation;
use bookrack_translate::meta::TmStamps;
use bookrack_translate::segmentation::{Script, Triage, script_of, triage};
use bookrack_translate::segments::{
    NewSegment, ProposeStage, SOURCE_KIND_IMPORTED, SegmentRow, span_sha256_hex,
};
use bookrack_translate::units::NewUnit;
use bookrack_translate::witnesses::NewWitness;
use bookrack_translate::{Translate, TranslateError};
use bookrack_vectors::{TmRow, TmStore};
use rmcp::schemars;
use rmcp::schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::translate::{
    SpanRef, ToolResult, TranslateToolError, TranslationChoice, WitnessPtr, parse_authority_ref,
    segment_source_text, span_text,
};
use crate::translate_tm::{TM_EMBED_BATCH, TmContext, check_stamps, source_lang_of, tm_row_for};

/// Escape threshold for a leaf in a Latin-script text, in chars.
// setting: translate.plan.max_chars_latin
pub const MAX_CHARS_LATIN: usize = 1200;

/// Escape threshold for a leaf in a CJK-script text, in chars.
// setting: translate.plan.max_chars_cjk
pub const MAX_CHARS_CJK: usize = 600;

/// The escape threshold for a script when the caller does not say.
pub const fn default_max_chars(script: Script) -> usize {
    match script {
        Script::Latin => MAX_CHARS_LATIN,
        Script::Cjk => MAX_CHARS_CJK,
    }
}

/// Who is writing and when: stamped on every audit row a write appends.
#[derive(Debug, Clone, Copy)]
pub struct WriteContext<'a> {
    pub caller: &'a Caller,
    /// RFC 3339 UTC.
    pub now: &'a str,
}

impl WriteContext<'_> {
    fn audit<'b>(
        &'b self,
        subject: AuditSubject,
        action: &'b str,
        reason: Option<&'b str>,
        payload: &'b serde_json::Value,
        cost_tokens: Option<i64>,
    ) -> NewAudit<'b> {
        NewAudit {
            subject,
            action,
            actor_kind: self.caller.actor_kind,
            actor_detail: self.caller.actor_detail.as_deref(),
            session_id: self.caller.session_id.as_deref(),
            reason: reason.or(self.caller.reason.as_deref()),
            payload: Some(payload),
            cost_tokens,
            changed_at: self.now,
        }
    }
}

// ---------------------------------------------------------------------------
// Argument and reply shapes
// ---------------------------------------------------------------------------

/// Arguments for `translate.plan`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct TranslatePlanArgs {
    /// The library to plan in. Required: a write never falls back to
    /// the default library.
    pub library: String,
    pub intake_id: i64,
    pub target_lang: String,
    /// Plan only the subtree under this organizing node; the whole book
    /// when absent.
    pub chapter_node_id: Option<i64>,
    /// Escape threshold in chars for every leaf; the per-script default
    /// when absent.
    pub max_chars: Option<usize>,
    /// Injection profile for the units this call creates; `default`
    /// when absent. Existing units keep theirs.
    pub injection_profile: Option<String>,
    /// Witness texts to anchor on the planned units.
    pub witnesses: Option<Vec<WitnessDecl>>,
    /// Recorded on the audit row.
    pub reason: Option<String>,
}

/// One witness book to anchor, unit by unit.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct WitnessDecl {
    pub intake_id: i64,
    pub lang: String,
    /// `alt_source`, `translation_witness` or `prior_translation`.
    pub role: String,
    pub note: Option<String>,
    /// Explicit `(unit_node_id, witness_node_id)` pairs. When absent,
    /// the witness book's leaf-bearing nodes align to the planned units
    /// in document order.
    pub chapter_map: Option<Vec<(i64, i64)>>,
}

/// Reply of `translate.plan`.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct TranslatePlanResult {
    pub intake_id: i64,
    pub target_lang: String,
    pub units: Vec<UnitStub>,
    pub segments: Vec<SegmentStub>,
    pub skipped: Vec<SkipReason>,
    /// The audit row this plan appended.
    pub plan_id: i64,
    pub created_units: u64,
    pub created_segments: u64,
}

/// One planned unit.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct UnitStub {
    pub unit_id: i64,
    pub node_id: i64,
    pub unit_order: i64,
    pub source_outline: String,
    pub injection_profile: String,
    /// True when the unit was already there before this call.
    pub existed: bool,
    pub witnesses: Vec<WitnessPtr>,
}

/// One planned segment.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct SegmentStub {
    pub segment_id: i64,
    pub unit_id: i64,
    pub span: SpanRef,
    pub char_count: i64,
    /// True when a segment on this span was already there.
    pub existed: bool,
}

/// A leaf the plan did not turn into a segment, and why.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct SkipReason {
    pub node_id: i64,
    pub node_type: String,
    pub reason: String,
    /// Whether a person should look at the leaf anyway.
    pub needs_attention: bool,
}

/// Arguments for `translate.resegment`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct TranslateResegmentArgs {
    /// The library to write. Required.
    pub library: String,
    pub unit_id: i64,
    /// The spans that replace the unit's virgin segments.
    pub new_spans: Vec<SpanRef>,
    /// Recorded on the audit row.
    pub reason: Option<String>,
}

/// Reply of `translate.resegment`.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct TranslateResegmentResult {
    pub unit_id: i64,
    /// The virgin segments removed.
    pub removed: Vec<i64>,
    /// The segments inserted, in span order.
    pub segments: Vec<SegmentStub>,
    pub audit_id: i64,
}

// ---------------------------------------------------------------------------
// Corpus structure
// ---------------------------------------------------------------------------

/// A book's nodes indexed for the walks a plan makes.
struct Tree<'a> {
    by_id: HashMap<i64, &'a Node>,
    /// Children by parent id, in ordinal order.
    children: HashMap<i64, Vec<&'a Node>>,
}

impl<'a> Tree<'a> {
    fn build(nodes: &'a [Node]) -> Tree<'a> {
        let by_id = nodes.iter().map(|n| (n.node_id.get(), n)).collect();
        let mut children: HashMap<i64, Vec<&Node>> = HashMap::new();
        for node in nodes {
            if let Some(parent) = node.parent_id {
                children.entry(parent.get()).or_default().push(node);
            }
        }
        for siblings in children.values_mut() {
            siblings.sort_by_key(|n| n.ordinal);
        }
        Tree { by_id, children }
    }

    /// The non-organizing children of `node_id`, in ordinal order.
    fn leaves_of(&self, node_id: i64) -> Vec<&'a Node> {
        self.children
            .get(&node_id)
            .map(|c| {
                c.iter()
                    .copied()
                    .filter(|n| !n.node_type.is_organizing())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The heading path from the book root down to `node`, one title
    /// per level, the node type's name standing in for a missing title.
    fn outline(&self, node: &Node) -> String {
        let mut names = Vec::new();
        let mut current = Some(node);
        while let Some(n) = current {
            names.push(
                n.title
                    .clone()
                    .unwrap_or_else(|| n.node_type.as_str().to_owned()),
            );
            current = n.parent_id.and_then(|p| self.by_id.get(&p.get()).copied());
        }
        names.reverse();
        names.join(" > ")
    }

    /// The organizing nodes that directly hold at least one leaf, each
    /// with those leaves, in document order of their first leaf. With
    /// `under`, only the nodes whose span lies inside that node's.
    fn leaf_bearing(
        &self,
        nodes: &'a [Node],
        under: Option<i64>,
    ) -> ToolResult<Vec<(&'a Node, Vec<&'a Node>)>> {
        let scope = match under {
            None => None,
            Some(id) => {
                let node = self.by_id.get(&id).copied().ok_or_else(|| {
                    TranslateToolError::InvalidArgument(format!(
                        "`chapter_node_id` {id} is not a node of this book"
                    ))
                })?;
                if !node.node_type.is_organizing() {
                    return Err(TranslateToolError::InvalidArgument(format!(
                        "`chapter_node_id` {id} is a leaf, not a chapter or section"
                    )));
                }
                Some((node.toc_lo, node.toc_hi))
            }
        };
        let mut units = Vec::new();
        for node in nodes.iter().filter(|n| n.node_type.is_organizing()) {
            if let Some((lo, hi)) = scope {
                let inside = match (node.toc_lo, node.toc_hi, lo, hi) {
                    (Some(nlo), Some(nhi), Some(lo), Some(hi)) => nlo >= lo && nhi <= hi,
                    _ => false,
                };
                if !inside {
                    continue;
                }
            }
            let leaves = self.leaves_of(node.node_id.get());
            if leaves.is_empty() {
                continue;
            }
            units.push((node, leaves));
        }
        units.sort_by_key(|(node, leaves)| {
            (leaves[0].toc_lo.unwrap_or(i64::MAX), node.node_id.get())
        });
        Ok(units)
    }
}

fn book_nodes(corpus: &Corpus, intake_id: i64, what: &str) -> ToolResult<Vec<Node>> {
    let nodes = corpus.book_nodes(PartitionIdx::new(intake_id).root())?;
    if nodes.is_empty() {
        return Err(TranslateToolError::InvalidArgument(format!(
            "{what} {intake_id} has no corpus nodes"
        )));
    }
    Ok(nodes)
}

fn span_ref(start: (i64, i64), end: (i64, i64)) -> SpanRef {
    SpanRef {
        start_node_id: start.0,
        start_char_offset: start.1,
        end_node_id: end.0,
        end_char_offset: end.1,
    }
}

fn witness_ptrs(
    translate: &Translate,
    unit_id: i64,
) -> bookrack_translate::TranslateResult<Vec<WitnessPtr>> {
    Ok(translate
        .witnesses_for_unit(unit_id)?
        .into_iter()
        .map(|w| WitnessPtr {
            witness_intake_id: w.witness_intake_id,
            witness_node_id: w.witness_node_id,
            lang: w.lang,
            role: w.role,
            note: w.note,
        })
        .collect())
}

// ---------------------------------------------------------------------------
// translate.plan
// ---------------------------------------------------------------------------

/// Plan one book's translation into one language: a unit per
/// leaf-bearing organizing node and a segment per leaf, cut at sentence
/// boundaries past the threshold. Idempotent: an existing unit is
/// reported with `existed`, a leaf any segment already starts or ends
/// on comes back as those segments, also `existed`, and nothing is
/// re-sliced.
pub(crate) fn plan_logic(
    translate: &Translate,
    corpus: &Corpus,
    ctx: &WriteContext<'_>,
    args: &TranslatePlanArgs,
) -> ToolResult<TranslatePlanResult> {
    if args.target_lang.trim().is_empty() {
        return Err(TranslateToolError::InvalidArgument(
            "`target_lang` is empty".to_owned(),
        ));
    }
    let profile = args.injection_profile.as_deref().unwrap_or("default");
    bookrack_translate::injection::ensure_known_profile(profile)?;
    let witness_decls = args.witnesses.as_deref().unwrap_or_default();
    for decl in witness_decls {
        if decl.lang.trim().is_empty() {
            return Err(TranslateToolError::InvalidArgument(format!(
                "witness {} has an empty `lang`",
                decl.intake_id
            )));
        }
        if !bookrack_translate::witnesses::ROLES.contains(&decl.role.as_str()) {
            return Err(TranslateError::UnknownValue {
                what: "role",
                value: decl.role.clone(),
                known: bookrack_translate::witnesses::ROLES,
            }
            .into());
        }
    }

    let nodes = book_nodes(corpus, args.intake_id, "intake")?;
    let tree = Tree::build(&nodes);
    let planned = tree.leaf_bearing(&nodes, args.chapter_node_id)?;

    // Witness alignment is resolved against the corpus before the
    // transaction opens, so a bad declaration refuses the whole plan.
    let mut witness_books = Vec::new();
    for decl in witness_decls {
        let wnodes = book_nodes(corpus, decl.intake_id, "witness intake")?;
        let wtree = Tree::build(&wnodes);
        let map: HashMap<i64, i64> = match &decl.chapter_map {
            Some(pairs) => {
                for (_, witness_node) in pairs {
                    if !wtree.by_id.contains_key(witness_node) {
                        return Err(TranslateToolError::InvalidArgument(format!(
                            "witness node {witness_node} is not a node of witness intake {}",
                            decl.intake_id
                        )));
                    }
                }
                pairs.iter().copied().collect()
            }
            None => planned
                .iter()
                .zip(wtree.leaf_bearing(&wnodes, None)?)
                .map(|((unit_node, _), (witness_node, _))| {
                    (unit_node.node_id.get(), witness_node.node_id.get())
                })
                .collect(),
        };
        witness_books.push((decl, map));
    }

    Ok(translate.transaction(|translate| {
        let mut units = Vec::new();
        let mut segments = Vec::new();
        let mut skipped = Vec::new();
        let mut created_units = 0u64;
        let mut created_segments = 0u64;

        for (unit_node, leaves) in &planned {
            let outline = tree.outline(unit_node);
            let unit_order = leaves[0].toc_lo.unwrap_or(unit_node.ordinal);
            let (unit_id, inserted) = translate.ensure_unit(&NewUnit {
                intake_id: args.intake_id,
                target_lang: &args.target_lang,
                node_id: unit_node.node_id.get(),
                unit_order,
                source_outline: Some(&outline),
                injection_profile: profile,
            })?;
            if inserted {
                created_units += 1;
            }
            // A leaf any existing segment starts or ends on is planned
            // already: its segments are reported as existing and it is
            // never re-sliced.
            let existing = translate.segments_in_unit(unit_id)?;
            let touched: HashSet<i64> = existing
                .iter()
                .flat_map(|s| [s.start_node_id, s.end_node_id])
                .collect();

            for leaf in leaves {
                let node_id = leaf.node_id.get();
                let node_type = leaf.node_type.as_str().to_owned();
                let whole = match triage(leaf.node_type) {
                    Triage::Exclude(_) => continue,
                    Triage::Skip {
                        reason,
                        needs_attention,
                    } => {
                        skipped.push(SkipReason {
                            node_id,
                            node_type,
                            reason: reason.to_owned(),
                            needs_attention,
                        });
                        continue;
                    }
                    Triage::Segment => false,
                    Triage::SegmentWhole => true,
                };
                if touched.contains(&node_id) {
                    for row in existing.iter().filter(|s| s.start_node_id == node_id) {
                        segments.push(SegmentStub {
                            segment_id: row.segment_id,
                            unit_id,
                            span: span_ref(
                                (row.start_node_id, row.start_char_offset),
                                (row.end_node_id, row.end_char_offset),
                            ),
                            char_count: row.end_char_offset - row.start_char_offset,
                            existed: true,
                        });
                    }
                    continue;
                }
                let text = leaf.text_content.as_deref().unwrap_or("");
                let chars: Vec<char> = text.chars().collect();
                if chars.is_empty() {
                    skipped.push(SkipReason {
                        node_id,
                        node_type,
                        reason: "empty leaf".to_owned(),
                        needs_attention: false,
                    });
                    continue;
                }
                let ranges = if whole {
                    vec![(0, chars.len())]
                } else {
                    let max_chars = args
                        .max_chars
                        .unwrap_or_else(|| default_max_chars(script_of(text)));
                    split_at_sentences(text, max_chars)
                };
                for (start, end) in ranges {
                    let slice: String = chars[start..end].iter().collect();
                    let (start, end) = (start as i64, end as i64);
                    let (segment_id, inserted) = translate.insert_segment(&NewSegment {
                        unit_id,
                        start_node_id: node_id,
                        start_char_offset: start,
                        end_node_id: node_id,
                        end_char_offset: end,
                        source_text_sha: span_sha256_hex(&slice),
                    })?;
                    if inserted {
                        created_segments += 1;
                    }
                    segments.push(SegmentStub {
                        segment_id,
                        unit_id,
                        span: span_ref((node_id, start), (node_id, end)),
                        char_count: end - start,
                        existed: !inserted,
                    });
                }
            }

            for (decl, map) in &witness_books {
                match map.get(&unit_node.node_id.get()) {
                    Some(witness_node) => {
                        translate.put_witness(
                            unit_id,
                            &NewWitness {
                                witness_intake_id: decl.intake_id,
                                witness_node_id: *witness_node,
                                lang: &decl.lang,
                                role: &decl.role,
                                note: decl.note.as_deref(),
                            },
                        )?;
                    }
                    None => skipped.push(SkipReason {
                        node_id: unit_node.node_id.get(),
                        node_type: unit_node.node_type.as_str().to_owned(),
                        reason: format!(
                            "no node of witness intake {} aligns with this unit",
                            decl.intake_id
                        ),
                        needs_attention: true,
                    }),
                }
            }

            units.push(UnitStub {
                unit_id,
                node_id: unit_node.node_id.get(),
                unit_order,
                source_outline: outline,
                injection_profile: profile.to_owned(),
                existed: !inserted,
                witnesses: witness_ptrs(translate, unit_id)?,
            });
        }

        let payload = serde_json::json!({
            "args": serde_json::to_value(args).unwrap_or(serde_json::Value::Null),
            "created_units": created_units,
            "created_segments": created_segments,
            "skipped": skipped.len(),
        });
        let plan_id = translate.append_audit(&ctx.audit(
            AuditSubject::None,
            "plan",
            args.reason.as_deref(),
            &payload,
            None,
        ))?;
        Ok(TranslatePlanResult {
            intake_id: args.intake_id,
            target_lang: args.target_lang.clone(),
            units,
            segments,
            skipped,
            plan_id,
            created_units,
            created_segments,
        })
    })?)
}

// ---------------------------------------------------------------------------
// translate.resegment
// ---------------------------------------------------------------------------

/// Replace the virgin segments of one unit with `new_spans`. Segments
/// that carry work stay, and no new span may touch their leaves; every
/// endpoint must be a leaf of the unit, every span well-formed, and the
/// spans must not overlap one another.
pub(crate) fn resegment_logic(
    translate: &Translate,
    corpus: &Corpus,
    ctx: &WriteContext<'_>,
    args: &TranslateResegmentArgs,
) -> ToolResult<TranslateResegmentResult> {
    if args.new_spans.is_empty() {
        return Err(TranslateToolError::InvalidArgument(
            "`new_spans` is empty".to_owned(),
        ));
    }
    let unit = translate
        .unit(args.unit_id)?
        .ok_or(TranslateError::UnknownUnit {
            unit_id: args.unit_id,
        })?;
    let out_of_unit = |reason: &'static str| TranslateToolError::SpanOutOfUnit {
        unit_id: args.unit_id,
        reason,
    };

    // The unit's leaves: position and length of each.
    let leaves: HashMap<i64, (i64, i64)> = corpus
        .children(NodeId::new(unit.node_id))?
        .into_iter()
        .filter(|n| !n.node_type.is_organizing())
        .map(|n| {
            let len = n
                .text_content
                .as_deref()
                .map(|t| t.chars().count() as i64)
                .unwrap_or(0);
            (n.node_id.get(), (n.toc_lo.unwrap_or(n.ordinal), len))
        })
        .collect();

    let existing = translate.segments_in_unit(args.unit_id)?;
    let (virgin, kept): (Vec<_>, Vec<_>) = existing.into_iter().partition(Translate::is_virgin);
    let forbidden: HashSet<i64> = kept
        .iter()
        .flat_map(|s| [s.start_node_id, s.end_node_id])
        .collect();

    // Validate every span, then their mutual order.
    let mut ordered = Vec::new();
    for span in &args.new_spans {
        let (start_pos, start_len) = *leaves
            .get(&span.start_node_id)
            .ok_or_else(|| out_of_unit("a span starts outside the unit's leaves"))?;
        let (end_pos, end_len) = *leaves
            .get(&span.end_node_id)
            .ok_or_else(|| out_of_unit("a span ends outside the unit's leaves"))?;
        if forbidden.contains(&span.start_node_id) || forbidden.contains(&span.end_node_id) {
            return Err(TranslateError::NotVirgin {
                segment_id: kept
                    .iter()
                    .find(|s| {
                        s.start_node_id == span.start_node_id
                            || s.end_node_id == span.start_node_id
                            || s.start_node_id == span.end_node_id
                            || s.end_node_id == span.end_node_id
                    })
                    .map(|s| s.segment_id)
                    .unwrap_or(0),
            }
            .into());
        }
        if span.start_char_offset < 0 || span.start_char_offset >= start_len {
            return Err(out_of_unit("a span starts past the end of its leaf"));
        }
        if span.end_char_offset <= 0 || span.end_char_offset > end_len {
            return Err(out_of_unit("a span ends past the end of its leaf"));
        }
        let start_key = (start_pos, span.start_char_offset);
        let end_key = (end_pos, span.end_char_offset);
        if start_key >= end_key {
            return Err(out_of_unit("a span ends before it starts"));
        }
        ordered.push((start_key, end_key, span.clone()));
    }
    ordered.sort_by_key(|(start, end, _)| (*start, *end));
    if ordered.windows(2).any(|w| w[1].0 < w[0].1) {
        return Err(out_of_unit("two spans overlap"));
    }

    // Fingerprints are read before the transaction: the corpus is not
    // part of it, and a drift here is a refusal, not a partial write.
    let mut rows = Vec::new();
    for (_, _, span) in &ordered {
        let leaves_run = corpus.leaves_between(
            NodeId::new(span.start_node_id),
            NodeId::new(span.end_node_id),
            bookrack_ops::dto::MAX_SPAN_LEAVES,
        )?;
        let text = span_text(&leaves_run, span.start_char_offset, span.end_char_offset);
        rows.push((
            NewSegment {
                unit_id: args.unit_id,
                start_node_id: span.start_node_id,
                start_char_offset: span.start_char_offset,
                end_node_id: span.end_node_id,
                end_char_offset: span.end_char_offset,
                source_text_sha: span_sha256_hex(&text),
            },
            text.chars().count() as i64,
        ));
    }

    Ok(translate.transaction(|translate| {
        let removed: Vec<i64> = virgin.iter().map(|s| s.segment_id).collect();
        for id in &removed {
            translate.delete_segment(*id)?;
        }
        let mut segments = Vec::new();
        for (row, char_count) in &rows {
            let (segment_id, _) = translate.insert_segment(row)?;
            segments.push(SegmentStub {
                segment_id,
                unit_id: args.unit_id,
                span: span_ref(
                    (row.start_node_id, row.start_char_offset),
                    (row.end_node_id, row.end_char_offset),
                ),
                char_count: *char_count,
                existed: false,
            });
        }
        let payload = serde_json::json!({
            "args": serde_json::to_value(args).unwrap_or(serde_json::Value::Null),
            "removed": removed,
            "inserted": segments.iter().map(|s| s.segment_id).collect::<Vec<_>>(),
        });
        let audit_id = translate.append_audit(&ctx.audit(
            AuditSubject::None,
            "resegment",
            args.reason.as_deref(),
            &payload,
            None,
        ))?;
        Ok(TranslateResegmentResult {
            unit_id: args.unit_id,
            removed,
            segments,
            audit_id,
        })
    })?)
}

// ---------------------------------------------------------------------------
// translate.propose / translate.seal / translate.import
// ---------------------------------------------------------------------------

/// The stage names `translate.propose` accepts.
pub const STAGES: &[&str] = &["draft", "reflection", "final"];

/// The one actor kind a seal may claim on behalf of someone else.
const ACTOR_OVERRIDES: &[&str] = &["human"];

/// Arguments for `translate.propose`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct TranslateProposeArgs {
    /// The library to write. Required.
    pub library: String,
    pub segment_id: i64,
    /// The `current_version` the caller fetched; the write is refused
    /// when the row has moved on.
    pub expected_version: i64,
    /// `draft`, `reflection` or `final`.
    pub stage: String,
    /// The draft or final text; a revised draft at the reflection stage.
    pub text: Option<String>,
    /// The reflection: free notes or a review-note JSON array.
    pub notes: Option<String>,
    /// Why this text, recorded on the audit row. Required.
    pub rationale: String,
    /// Tokens this stage cost, for the budget sum.
    pub cost_tokens: Option<i64>,
}

/// Arguments for `translate.seal`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct TranslateSealArgs {
    /// The library to write. Required.
    pub library: String,
    pub segment_id: i64,
    pub expected_version: i64,
    /// `human`, `llm-draft`, `llm-reflected`, `edited` or `imported`;
    /// derived from the segment's history when absent.
    pub source_kind: Option<String>,
    /// `human` when a person approved the text; the audit row is then
    /// attributed to them.
    pub actor_kind_override: Option<String>,
    pub rationale: Option<String>,
    pub cost_tokens: Option<i64>,
}

/// Arguments for `translate.import`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct TranslateImportArgs {
    /// The library to write. Required.
    pub library: String,
    pub unit_id: i64,
    pub fills: Vec<ImportFill>,
    /// Always `imported`; stated so the caller says what it is doing.
    pub source_kind: String,
    pub reason: Option<String>,
}

/// One existing translation, aligned by the caller to one segment.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ImportFill {
    pub segment_id: i64,
    pub text: String,
}

/// What a segment write left behind.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct SegmentReceipt {
    pub segment_id: i64,
    pub unit_id: i64,
    pub status: String,
    pub version: i64,
    pub source_kind: Option<String>,
    pub sealed_at: Option<String>,
    /// The audit row the write appended.
    pub audit_id: i64,
    /// After a seal: whether the sealed segment reached the translation
    /// memory. `false` means the seal stands but the memory was not
    /// extended; a rebuild catches it up.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tm_indexed: Option<bool>,
}

impl SegmentReceipt {
    fn from_row(row: &SegmentRow, audit_id: i64) -> SegmentReceipt {
        SegmentReceipt {
            segment_id: row.segment_id,
            unit_id: row.unit_id,
            status: row.status.clone(),
            version: row.version,
            source_kind: row.source_kind.clone(),
            sealed_at: row.sealed_at.clone(),
            audit_id,
            tm_indexed: None,
        }
    }
}

/// Reply of `translate.import`.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct TranslateImportResult {
    pub unit_id: i64,
    pub filled: Vec<SegmentReceipt>,
    pub audit_id: i64,
}

/// Arguments for `translate.tm_rebuild`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct TranslateTmRebuildArgs {
    /// The library whose memory to rebuild. Required.
    pub library: String,
    /// Rebuild one book's rows only. The memory must then already
    /// carry this build's stamps; otherwise rebuild the whole library.
    pub intake_id: Option<i64>,
    pub reason: Option<String>,
}

/// Reply of `translate.tm_rebuild`.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct TranslateTmRebuildResult {
    /// Rows dropped before the rebuild.
    pub removed: usize,
    /// Sealed segments written to the memory.
    pub indexed: usize,
    /// Sealed segments left out because their source text no longer
    /// matches the fingerprint they recorded.
    pub skipped_drift: usize,
    pub embed_model: String,
    pub vector_dim: usize,
    pub audit_id: i64,
}

fn require_text(what: &str, value: &str) -> ToolResult<()> {
    if value.trim().is_empty() {
        return Err(TranslateToolError::InvalidArgument(format!(
            "`{what}` is empty"
        )));
    }
    Ok(())
}

fn args_payload<T: Serialize>(args: &T) -> serde_json::Value {
    serde_json::json!({ "args": serde_json::to_value(args).unwrap_or(serde_json::Value::Null) })
}

/// Record one stage of a proposal on a segment.
pub(crate) fn propose_logic(
    translate: &Translate,
    ctx: &WriteContext<'_>,
    args: &TranslateProposeArgs,
) -> ToolResult<SegmentReceipt> {
    require_text("rationale", &args.rationale)?;
    let stage = match args.stage.as_str() {
        "draft" => ProposeStage::Draft,
        "reflection" => ProposeStage::Reflection,
        "final" => ProposeStage::Final,
        other => {
            return Err(TranslateError::UnknownValue {
                what: "stage",
                value: other.to_owned(),
                known: STAGES,
            }
            .into());
        }
    };
    if stage == ProposeStage::Reflection
        && let Some(notes) = args.notes.as_deref()
        && serde_json::from_str::<serde_json::Value>(notes).is_err()
    {
        return Err(TranslateToolError::InvalidArgument(
            "`notes` is not valid JSON".to_owned(),
        ));
    }
    let payload = args_payload(args);
    Ok(translate.transaction(|translate| {
        let row = translate.apply_propose(
            args.segment_id,
            args.expected_version,
            stage,
            args.text.as_deref(),
            args.notes.as_deref(),
        )?;
        let audit_id = translate.append_audit(&ctx.audit(
            AuditSubject::Segment(row.segment_id),
            stage.action(),
            Some(&args.rationale),
            &payload,
            args.cost_tokens,
        ))?;
        Ok(SegmentReceipt::from_row(&row, audit_id))
    })?)
}

/// What a seal has settled before the memory is consulted: the row as
/// read and checked against the write, the kinds derived, the source
/// text with its fingerprint verified, the book's source language, and
/// the stamps the store carries.
pub(crate) struct SealPlan {
    actor_kind: ActorKind,
    source_kind: String,
    src_text: String,
    source_lang: String,
    intake_id: i64,
    target_lang: String,
    stored_stamps: Option<TmStamps>,
    payload: serde_json::Value,
}

/// Read and check everything a seal needs from the stores. Refuses
/// what the write itself would refuse — a segment that is not
/// proposed, has moved on, or carries no final text — before the
/// embedder is paid for, and a segment whose source text no longer
/// matches its fingerprint, so a changed source is never paired with
/// an old rendering in the memory.
pub(crate) fn seal_prepare(
    translate: &Translate,
    corpus: &Corpus,
    catalog: Option<&Catalog>,
    ctx: &WriteContext<'_>,
    args: &TranslateSealArgs,
) -> ToolResult<SealPlan> {
    let actor_kind = match args.actor_kind_override.as_deref() {
        None => ctx.caller.actor_kind,
        Some("human") => ActorKind::Human,
        Some(other) => {
            return Err(TranslateError::UnknownValue {
                what: "actor_kind_override",
                value: other.to_owned(),
                known: ACTOR_OVERRIDES,
            }
            .into());
        }
    };
    let row = translate
        .segment(args.segment_id)?
        .ok_or(TranslateError::UnknownSegment {
            segment_id: args.segment_id,
        })?;
    if row.status != "proposed" {
        return Err(TranslateError::WrongStatus {
            segment_id: row.segment_id,
            status: row.status,
            wanted: "proposed",
        }
        .into());
    }
    if row.version != args.expected_version {
        return Err(TranslateError::VersionConflict {
            segment_id: row.segment_id,
            expected: args.expected_version,
            current: row.version,
        }
        .into());
    }
    if row.final_text.is_none() {
        return Err(TranslateError::MissingField {
            stage: "seal",
            field: "final_text",
        }
        .into());
    }
    let unit = translate
        .unit(row.unit_id)?
        .ok_or(TranslateToolError::BrokenUnitLink {
            segment_id: row.segment_id,
            unit_id: row.unit_id,
        })?;
    let src_text = segment_source_text(corpus, &row)?;
    if span_sha256_hex(&src_text) != row.source_text_sha {
        return Err(TranslateToolError::SourceDrift {
            segment_id: row.segment_id,
        });
    }
    let source_lang = source_lang_of(catalog, unit.intake_id)?;
    let stored_stamps = translate.tm_stamps()?;
    // Derivation, when the caller does not say: a person's approval is
    // `human`; a reviewed import is `edited`; a drafted text is
    // `llm-reflected` when a reflection was recorded, `llm-draft`
    // otherwise.
    let source_kind = match args.source_kind.as_deref() {
        Some(kind) => kind,
        None if actor_kind == ActorKind::Human => "human",
        None if row.task_mode() == "review" => "edited",
        None if row.reflection_notes.is_some() => "llm-reflected",
        None => "llm-draft",
    };
    Ok(SealPlan {
        actor_kind,
        source_kind: source_kind.to_owned(),
        src_text,
        source_lang,
        intake_id: unit.intake_id,
        target_lang: unit.target_lang,
        stored_stamps,
        payload: args_payload(args),
    })
}

/// Lock a proposed segment's final text and index it in the
/// translation memory.
///
/// In order: a memory that already holds rows must carry this build's
/// stamps; the source text is embedded, so an unreachable backend
/// refuses the seal with nothing written; then one transaction stamps
/// the memory if it was never stamped, seals the row and appends the
/// audit row; and last the memory row is written. A failure at that
/// last step leaves the seal standing and the receipt saying
/// `tm_indexed: false`.
pub(crate) async fn seal_logic<E: Embedder>(
    translate: Translate,
    plan: SealPlan,
    tm: &TmContext<'_, E>,
    ctx: &WriteContext<'_>,
    args: &TranslateSealArgs,
) -> ToolResult<SegmentReceipt> {
    let expected = tm.expected_stamps();
    let existing = tm.try_open().await?;
    if existing.is_some() {
        check_stamps(plan.stored_stamps.as_ref(), &expected)?;
    }
    let vector = tm.embed_one(&plan.src_text).await?;
    let (sealed, audit_id) = translate.transaction(|translate| {
        translate.reconcile_tm_stamps(&expected)?;
        let sealed = translate.seal_segment(
            args.segment_id,
            args.expected_version,
            &plan.source_kind,
            ctx.now,
        )?;
        let mut audit = ctx.audit(
            AuditSubject::Segment(sealed.segment_id),
            "seal",
            args.rationale.as_deref(),
            &plan.payload,
            args.cost_tokens,
        );
        audit.actor_kind = plan.actor_kind;
        let audit_id = translate.append_audit(&audit)?;
        Ok((sealed, audit_id))
    })?;
    let row = tm_row_for(
        &sealed,
        plan.intake_id,
        &plan.target_lang,
        &plan.source_lang,
        plan.src_text,
        vector,
    );
    let mut receipt = SegmentReceipt::from_row(&sealed, audit_id);
    receipt.tm_indexed = Some(index_sealed(tm, existing, sealed.segment_id, row).await);
    Ok(receipt)
}

/// Write one sealed segment's row to the memory, creating the table on
/// the first seal. Reports rather than fails: the seal is already
/// committed.
async fn index_sealed<E: Embedder>(
    tm: &TmContext<'_, E>,
    existing: Option<TmStore>,
    segment_id: i64,
    row: ToolResult<TmRow>,
) -> bool {
    let outcome: ToolResult<()> = async {
        let row = row?;
        let store = match existing {
            Some(store) => store,
            None => TmStore::open(&tm.lancedb_dir, tm.dim).await?,
        };
        store.append(std::slice::from_ref(&row)).await?;
        Ok(())
    }
    .await;
    match outcome {
        Ok(()) => true,
        Err(err) => {
            tracing::warn!(
                segment_id,
                reason = %error_chain(&err),
                "sealed segment not indexed in the translation memory"
            );
            false
        }
    }
}

/// A sealed segment ready to embed: everything its memory row needs
/// but the vector.
struct PendingRow {
    segment: SegmentRow,
    intake_id: i64,
    target_lang: String,
    source_lang: String,
    src_text: String,
}

/// What a rebuild has read from the stores before the memory is
/// touched: the sealed segments with their source texts checked, the
/// drifted ones counted, and the stamps the store carries.
pub(crate) struct TmRebuildPlan {
    rows: Vec<PendingRow>,
    skipped_drift: usize,
    stored_stamps: Option<TmStamps>,
}

/// Read every sealed segment the rebuild covers. A segment whose
/// source text no longer hashes to its fingerprint, or whose leaves
/// the corpus no longer has, is counted and left out: re-anchoring is
/// the reaudit's job, and the memory must never pair a changed source
/// with an old rendering.
pub(crate) fn tm_rebuild_prepare(
    translate: &Translate,
    corpus: &Corpus,
    catalog: Option<&Catalog>,
    args: &TranslateTmRebuildArgs,
) -> ToolResult<TmRebuildPlan> {
    if let Some(intake_id) = args.intake_id
        && intake_id <= 0
    {
        return Err(TranslateToolError::InvalidArgument(format!(
            "`intake_id` {intake_id} is not a book id; intake ids are positive"
        )));
    }
    let mut langs: HashMap<i64, String> = HashMap::new();
    let mut rows = Vec::new();
    let mut skipped_drift = 0;
    for sealed in translate.sealed_segments(args.intake_id)? {
        let src_text = match segment_source_text(corpus, &sealed.segment) {
            Ok(text) if span_sha256_hex(&text) == sealed.segment.source_text_sha => text,
            Ok(_) | Err(TranslateToolError::Corpus(_)) => {
                skipped_drift += 1;
                continue;
            }
            Err(other) => return Err(other),
        };
        let source_lang = match langs.get(&sealed.intake_id) {
            Some(lang) => lang.clone(),
            None => {
                let lang = source_lang_of(catalog, sealed.intake_id)?;
                langs.insert(sealed.intake_id, lang.clone());
                lang
            }
        };
        rows.push(PendingRow {
            segment: sealed.segment,
            intake_id: sealed.intake_id,
            target_lang: sealed.target_lang,
            source_lang,
            src_text,
        });
    }
    Ok(TmRebuildPlan {
        rows,
        skipped_drift,
        stored_stamps: translate.tm_stamps()?,
    })
}

/// Rebuild the memory from the sealed segments, whole or for one book.
///
/// A whole rebuild drops the table and the stamps, writes every row,
/// and stamps the memory last, so the stamps certify a complete
/// memory and nothing else: a rebuild cut short by the embedder leaves
/// rows without stamps, which every reader refuses until a whole
/// rebuild runs again from the start. A rebuild of one book requires
/// the memory it extends to carry this build's stamps already, checked
/// before any row is deleted, so vectors of two models never share a
/// table.
pub(crate) async fn tm_rebuild_logic<E: Embedder>(
    translate: Translate,
    plan: TmRebuildPlan,
    tm: &TmContext<'_, E>,
    ctx: &WriteContext<'_>,
    args: &TranslateTmRebuildArgs,
) -> ToolResult<TranslateTmRebuildResult> {
    let expected = tm.expected_stamps();
    let existing = tm.try_open().await?;
    let removed;
    let store = match (args.intake_id, existing) {
        (Some(intake_id), Some(store)) => {
            check_stamps(plan.stored_stamps.as_ref(), &expected)?;
            let before = store.count_rows().await?;
            store.delete_intake(intake_id).await?;
            removed = before.saturating_sub(store.count_rows().await?);
            store
        }
        (Some(_), None) => {
            if let Some(stored) = &plan.stored_stamps {
                stored.check_against(&expected)?;
            }
            removed = 0;
            TmStore::open(&tm.lancedb_dir, tm.dim).await?
        }
        (None, existing) => {
            removed = match &existing {
                Some(store) => store.count_rows().await?,
                None => 0,
            };
            drop(existing);
            TmStore::drop_table(&tm.lancedb_dir).await?;
            translate.clear_tm_stamps()?;
            TmStore::open(&tm.lancedb_dir, tm.dim).await?
        }
    };
    let mut indexed = 0;
    for batch in plan.rows.chunks(TM_EMBED_BATCH) {
        let texts: Vec<String> = batch.iter().map(|row| row.src_text.clone()).collect();
        let vectors = tm.embed_many(&texts).await?;
        let rows = batch
            .iter()
            .zip(vectors)
            .map(|(row, vector)| {
                tm_row_for(
                    &row.segment,
                    row.intake_id,
                    &row.target_lang,
                    &row.source_lang,
                    row.src_text.clone(),
                    vector,
                )
            })
            .collect::<ToolResult<Vec<TmRow>>>()?;
        indexed += store.append(&rows).await?;
    }
    let payload = serde_json::json!({
        "args": serde_json::to_value(args).unwrap_or(serde_json::Value::Null),
        "removed": removed,
        "indexed": indexed,
        "skipped_drift": plan.skipped_drift,
    });
    let audit_id = translate.transaction(|translate| {
        translate.reconcile_tm_stamps(&expected)?;
        translate.append_audit(&ctx.audit(
            AuditSubject::None,
            "tm_rebuild",
            args.reason.as_deref(),
            &payload,
            None,
        ))
    })?;
    Ok(TranslateTmRebuildResult {
        removed,
        indexed,
        skipped_drift: plan.skipped_drift,
        embed_model: expected.embed_model,
        vector_dim: tm.dim,
        audit_id,
    })
}

/// Fill the empty draft segments of one unit with an existing
/// translation, all or nothing.
pub(crate) fn import_logic(
    translate: &Translate,
    ctx: &WriteContext<'_>,
    args: &TranslateImportArgs,
) -> ToolResult<TranslateImportResult> {
    if args.source_kind != SOURCE_KIND_IMPORTED {
        return Err(TranslateError::UnknownValue {
            what: "source_kind",
            value: args.source_kind.clone(),
            known: &[SOURCE_KIND_IMPORTED],
        }
        .into());
    }
    if args.fills.is_empty() {
        return Err(TranslateToolError::InvalidArgument(
            "`fills` is empty".to_owned(),
        ));
    }
    if translate.unit(args.unit_id)?.is_none() {
        return Err(TranslateError::UnknownUnit {
            unit_id: args.unit_id,
        }
        .into());
    }
    for fill in &args.fills {
        if fill.text.trim().is_empty() {
            return Err(TranslateToolError::InvalidArgument(format!(
                "the fill for segment {} has empty text",
                fill.segment_id
            )));
        }
        let row = translate
            .segment(fill.segment_id)?
            .ok_or(TranslateError::UnknownSegment {
                segment_id: fill.segment_id,
            })?;
        if row.unit_id != args.unit_id {
            return Err(TranslateToolError::InvalidArgument(format!(
                "segment {} belongs to unit {}, not unit {}",
                fill.segment_id, row.unit_id, args.unit_id
            )));
        }
    }
    let payload = serde_json::json!({
        "args": serde_json::to_value(args).unwrap_or(serde_json::Value::Null),
        "segments": args.fills.iter().map(|f| f.segment_id).collect::<Vec<_>>(),
    });
    Ok(translate.transaction(|translate| {
        let mut rows = Vec::new();
        for fill in &args.fills {
            rows.push(translate.import_fill(fill.segment_id, &fill.text)?);
        }
        let audit_id = translate.append_audit(&ctx.audit(
            AuditSubject::None,
            "import",
            args.reason.as_deref(),
            &payload,
            None,
        ))?;
        Ok(TranslateImportResult {
            unit_id: args.unit_id,
            filled: rows
                .iter()
                .map(|row| SegmentReceipt::from_row(row, audit_id))
                .collect(),
            audit_id,
        })
    })?)
}

// ---------------------------------------------------------------------------
// translate.glossary_propose
// ---------------------------------------------------------------------------

/// The modes `translate.glossary_propose` accepts.
pub const GLOSSARY_MODES: &[&str] = &["create_term", "add_translation", "set_primary"];

/// Arguments for `translate.glossary_propose`. Which fields apply
/// depends on `mode`; the unused ones are ignored.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct TranslateGlossaryProposeArgs {
    /// The library to write. Required.
    pub library: String,
    /// `create_term`, `add_translation` or `set_primary`.
    pub mode: String,
    /// create_term: `authority`, `library` or `book`.
    pub scope: Option<String>,
    /// create_term: the intake id for a book-scoped term, the reference
    /// book slug for an authority-scoped one, absent for the library.
    pub scope_ref: Option<String>,
    /// create_term.
    pub source_lang: Option<String>,
    /// create_term.
    pub source_term: Option<String>,
    /// create_term: `term`, `proper_noun`, `do_not_translate` or
    /// `common_knowledge`.
    pub term_kind: Option<String>,
    /// add_translation, set_primary.
    pub term_id: Option<i64>,
    /// create_term, add_translation.
    pub target_lang: Option<String>,
    /// create_term, add_translation: the rendering; absent records a
    /// do-not-translate verdict.
    pub target_term: Option<String>,
    /// set_primary.
    pub translation_id: Option<i64>,
    pub faction: Option<String>,
    pub translator: Option<String>,
    pub citation: Option<String>,
    /// `refs://<book_slug>#<entry_key>`; stored, never resolved here.
    pub authority_ref: Option<String>,
    /// Why, recorded on the audit row and the rendering. Required.
    pub rationale: String,
}

/// Reply of `translate.glossary_propose`.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct TranslateGlossaryProposeResult {
    pub mode: String,
    pub term_id: i64,
    /// The rendering this call inserted or made primary.
    pub translation_id: Option<i64>,
    /// create_term on a key that already exists: the term that holds it.
    pub existing_term_id: Option<i64>,
    /// add_translation of a rendering already recorded: that row.
    pub existing_translation_id: Option<i64>,
    /// The active and candidate renderings of the term into the target
    /// language after this call.
    pub renderings: Vec<TranslationChoice>,
    pub audit_id: i64,
}

fn required<'a>(
    args: &'a TranslateGlossaryProposeArgs,
    field: &str,
    value: Option<&'a str>,
) -> ToolResult<&'a str> {
    match value {
        Some(v) if !v.trim().is_empty() => Ok(v),
        _ => Err(TranslateToolError::InvalidArgument(format!(
            "`{field}` is required for mode `{}`",
            args.mode
        ))),
    }
}

fn required_id(
    args: &TranslateGlossaryProposeArgs,
    field: &str,
    value: Option<i64>,
) -> ToolResult<i64> {
    value.ok_or_else(|| {
        TranslateToolError::InvalidArgument(format!(
            "`{field}` is required for mode `{}`",
            args.mode
        ))
    })
}

/// The rendering a glossary proposal records, borrowing its fields
/// from the arguments.
fn new_rendering<'a>(
    args: &'a TranslateGlossaryProposeArgs,
    now: &'a str,
    term_id: i64,
    target_lang: &'a str,
    status: &'a str,
) -> NewTranslation<'a> {
    NewTranslation {
        term_id,
        target_lang,
        target_term: args.target_term.as_deref(),
        faction: args.faction.as_deref(),
        translator: args.translator.as_deref(),
        citation: args.citation.as_deref(),
        rationale: Some(&args.rationale),
        status,
        authority_ref: args.authority_ref.as_deref(),
        proposed_at: now,
    }
}

/// The validated shape of one glossary proposal.
enum GlossaryMode<'a> {
    Create {
        scope: &'a str,
        source_lang: &'a str,
        source_term: &'a str,
        term_kind: &'a str,
        target_lang: &'a str,
    },
    Add {
        term_id: i64,
        target_lang: &'a str,
    },
    SetPrimary {
        term_id: i64,
        translation_id: i64,
    },
}

impl<'a> GlossaryMode<'a> {
    fn parse(args: &'a TranslateGlossaryProposeArgs) -> ToolResult<GlossaryMode<'a>> {
        Ok(match args.mode.as_str() {
            "create_term" => GlossaryMode::Create {
                scope: required(args, "scope", args.scope.as_deref())?,
                source_lang: required(args, "source_lang", args.source_lang.as_deref())?,
                source_term: required(args, "source_term", args.source_term.as_deref())?,
                term_kind: required(args, "term_kind", args.term_kind.as_deref())?,
                target_lang: required(args, "target_lang", args.target_lang.as_deref())?,
            },
            "add_translation" => GlossaryMode::Add {
                term_id: required_id(args, "term_id", args.term_id)?,
                target_lang: required(args, "target_lang", args.target_lang.as_deref())?,
            },
            "set_primary" => GlossaryMode::SetPrimary {
                term_id: required_id(args, "term_id", args.term_id)?,
                translation_id: required_id(args, "translation_id", args.translation_id)?,
            },
            other => {
                return Err(TranslateError::UnknownValue {
                    what: "mode",
                    value: other.to_owned(),
                    known: GLOSSARY_MODES,
                }
                .into());
            }
        })
    }
}

/// Propose to the glossary: a new term with its first rendering, a
/// further rendering of a known term, or a change of primary rendering.
/// Collisions are answers, not errors: an existing term on the same key
/// or an existing identical rendering is named in the reply.
pub(crate) fn glossary_propose_logic(
    translate: &Translate,
    ctx: &WriteContext<'_>,
    args: &TranslateGlossaryProposeArgs,
) -> ToolResult<TranslateGlossaryProposeResult> {
    require_text("rationale", &args.rationale)?;
    let mode = GlossaryMode::parse(args)?;
    if let Some(uri) = args.authority_ref.as_deref()
        && parse_authority_ref(uri).is_none()
    {
        return Err(TranslateToolError::InvalidArgument(format!(
            "`authority_ref` {uri:?} is not of the form refs://<book_slug>#<entry_key>"
        )));
    }
    let payload = args_payload(args);

    Ok(translate.transaction(|translate| {
        let mut existing_term_id = None;
        let mut existing_translation_id = None;
        let (term_id, translation_id, target_lang, action, subject) = match mode {
            GlossaryMode::Create {
                scope,
                source_lang,
                source_term,
                term_kind,
                target_lang,
            } => match translate.insert_term(&NewTerm {
                scope,
                scope_ref: args.scope_ref.as_deref(),
                source_lang,
                source_term,
                term_kind,
            })? {
                Ok(term_id) => {
                    let translation_id = translate.insert_translation(&new_rendering(
                        args,
                        ctx.now,
                        term_id,
                        target_lang,
                        "active",
                    ))?;
                    translate.set_primary(term_id, translation_id)?;
                    (
                        term_id,
                        Some(translation_id),
                        target_lang.to_owned(),
                        "term_create",
                        AuditSubject::Term(term_id),
                    )
                }
                Err(existing) => {
                    existing_term_id = Some(existing);
                    (
                        existing,
                        None,
                        target_lang.to_owned(),
                        "term_create",
                        AuditSubject::Term(existing),
                    )
                }
            },
            GlossaryMode::Add {
                term_id,
                target_lang,
            } => match translate.find_translation(
                term_id,
                target_lang,
                args.target_term.as_deref(),
            )? {
                Some(existing) => {
                    existing_translation_id = Some(existing.translation_id);
                    (
                        term_id,
                        None,
                        target_lang.to_owned(),
                        "translation_add",
                        AuditSubject::Translation(existing.translation_id),
                    )
                }
                None => {
                    if translate.term(term_id)?.is_none() {
                        return Err(TranslateError::UnknownTerm { term_id });
                    }
                    let translation_id = translate.insert_translation(&new_rendering(
                        args,
                        ctx.now,
                        term_id,
                        target_lang,
                        "candidate",
                    ))?;
                    (
                        term_id,
                        Some(translation_id),
                        target_lang.to_owned(),
                        "translation_add",
                        AuditSubject::Translation(translation_id),
                    )
                }
            },
            GlossaryMode::SetPrimary {
                term_id,
                translation_id,
            } => {
                translate.set_primary(term_id, translation_id)?;
                let row = translate.translation(translation_id)?.ok_or(
                    TranslateError::UnknownTranslation {
                        term_id,
                        translation_id,
                    },
                )?;
                (
                    term_id,
                    Some(translation_id),
                    args.target_lang.clone().unwrap_or(row.target_lang),
                    "set_primary",
                    AuditSubject::Translation(translation_id),
                )
            }
        };
        let audit_id = translate.append_audit(&ctx.audit(
            subject,
            action,
            Some(&args.rationale),
            &payload,
            None,
        ))?;
        let renderings = translate
            .renderings_for_term(term_id, &target_lang)?
            .into_iter()
            .map(TranslationChoice::from)
            .collect();
        Ok(TranslateGlossaryProposeResult {
            mode: args.mode.clone(),
            term_id,
            translation_id,
            existing_term_id,
            existing_translation_id,
            renderings,
            audit_id,
        })
    })?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::translate_tm::test_embed::{Down, Fake, Flaky};
    use bookrack_corpus::{NewNode, NodeType};

    const LONG: &str = "Erster Satz. Zweiter Satz. Dritter Satz.";
    const POEM: &str = "Zeile eins. Zeile zwei.";

    /// Book 1: a chapter with two direct leaves and a figure, a section
    /// with a long paragraph, a table and a poem, and a section with two
    /// short paragraphs. Returns `[chapter, section_a, section_b]` and
    /// the leaf ids in document order.
    fn seed_book(corpus: &mut Corpus) -> (Vec<NodeId>, Vec<NodeId>) {
        let partition = corpus.allocate_partition(1).expect("partition");
        let root = partition.book_root_id;
        corpus
            .insert_node(
                &NewNode::root(root, NodeType::Work)
                    .title("A Book")
                    .toc_span(0, 7),
            )
            .expect("root");
        let ids = corpus.allocate_node_ids(partition.idx, 11).expect("ids");
        let (chapter, section_a, section_b) = (ids[0], ids[1], ids[2]);
        let leaf = |i: usize| ids[3 + i];
        let insert = |node: NewNode| corpus.insert_node(&node).expect("node");
        insert(
            NewNode::child(chapter, root, root, 0, 1, NodeType::Chapter)
                .title("I")
                .toc_span(0, 7),
        );
        insert(
            NewNode::child(leaf(0), chapter, root, 0, 2, NodeType::Paragraph)
                .text("Gregor Samsa erwachte.")
                .toc_span(0, 0),
        );
        insert(
            NewNode::child(leaf(1), chapter, root, 1, 2, NodeType::Code)
                .text("x = 1")
                .toc_span(1, 1),
        );
        insert(
            NewNode::child(section_a, chapter, root, 2, 2, NodeType::Section)
                .title("I.1")
                .toc_span(2, 4),
        );
        insert(
            NewNode::child(leaf(2), section_a, root, 0, 3, NodeType::Paragraph)
                .text(LONG)
                .toc_span(2, 2),
        );
        insert(
            NewNode::child(leaf(3), section_a, root, 1, 3, NodeType::Table)
                .text("a | b")
                .toc_span(3, 3),
        );
        insert(
            NewNode::child(leaf(4), section_a, root, 2, 3, NodeType::Poem)
                .text(POEM)
                .toc_span(4, 4),
        );
        insert(
            NewNode::child(section_b, chapter, root, 3, 2, NodeType::Section)
                .title("I.2")
                .toc_span(5, 6),
        );
        insert(
            NewNode::child(leaf(5), section_b, root, 0, 3, NodeType::Paragraph)
                .text("Fuenf.")
                .toc_span(5, 5),
        );
        insert(
            NewNode::child(leaf(6), section_b, root, 1, 3, NodeType::Paragraph)
                .text("Sechs.")
                .toc_span(6, 6),
        );
        insert(NewNode::child(leaf(7), chapter, root, 4, 2, NodeType::Figure).toc_span(7, 7));
        (
            vec![chapter, section_a, section_b],
            (0..8).map(leaf).collect(),
        )
    }

    /// Book 2: a chapter holding `sections` sections of one paragraph
    /// each. Returns the section ids.
    fn seed_witness(corpus: &mut Corpus, sections: usize) -> Vec<NodeId> {
        let partition = corpus.allocate_partition(2).expect("partition");
        let root = partition.book_root_id;
        corpus
            .insert_node(
                &NewNode::root(root, NodeType::Work)
                    .title("Witness")
                    .toc_span(0, 10),
            )
            .expect("root");
        let ids = corpus
            .allocate_node_ids(
                partition.idx,
                u32::try_from(1 + 2 * sections).expect("small"),
            )
            .expect("ids");
        let chapter = ids[0];
        corpus
            .insert_node(
                &NewNode::child(chapter, root, root, 0, 1, NodeType::Chapter)
                    .title("One")
                    .toc_span(0, 10),
            )
            .expect("chapter");
        let mut out = Vec::new();
        for i in 0..sections {
            let (section, para) = (ids[1 + 2 * i], ids[2 + 2 * i]);
            let pos = i64::try_from(i).expect("small");
            corpus
                .insert_node(
                    &NewNode::child(section, chapter, root, pos, 2, NodeType::Section)
                        .title(format!("W{i}"))
                        .toc_span(pos, pos),
                )
                .expect("section");
            corpus
                .insert_node(
                    &NewNode::child(para, section, root, 0, 3, NodeType::Paragraph)
                        .text("Witness text.")
                        .toc_span(pos, pos),
                )
                .expect("para");
            out.push(section);
        }
        out
    }

    struct Fixture {
        _dir: tempfile::TempDir,
        translate_db: std::path::PathBuf,
        lancedb: std::path::PathBuf,
        corpus: Corpus,
        units: Vec<NodeId>,
        leaves: Vec<NodeId>,
        caller: Caller,
        embedder: Fake,
    }

    impl Fixture {
        fn new() -> Fixture {
            let dir = tempfile::tempdir().expect("tempdir");
            let mut corpus = Corpus::open_in_memory().expect("corpus");
            let (units, leaves) = seed_book(&mut corpus);
            Fixture {
                translate_db: dir.path().join("translate.db"),
                lancedb: dir.path().join("lancedb_translate"),
                _dir: dir,
                corpus,
                units,
                leaves,
                caller: Caller::mcp(),
                embedder: Fake::constant([1.0, 0.0, 0.0, 0.0]),
            }
        }

        fn tm(&self) -> TmContext<'_, Fake> {
            TmContext {
                lancedb_dir: self.lancedb.clone(),
                embedder: &self.embedder,
                embed_model: "fake-model",
                dim: 4,
            }
        }

        /// Seal through both halves, as the tool method does: prepare
        /// against the stores, then run with the memory.
        async fn seal(&self, args: &TranslateSealArgs) -> ToolResult<SegmentReceipt> {
            self.seal_with(&self.tm(), None, args).await
        }

        async fn seal_with<E: Embedder>(
            &self,
            tm: &TmContext<'_, E>,
            catalog: Option<&Catalog>,
            args: &TranslateSealArgs,
        ) -> ToolResult<SegmentReceipt> {
            let translate = self.store();
            let plan = seal_prepare(&translate, &self.corpus, catalog, &self.ctx(), args)?;
            seal_logic(translate, plan, tm, &self.ctx(), args).await
        }

        fn ctx(&self) -> WriteContext<'_> {
            WriteContext {
                caller: &self.caller,
                now: "2026-01-01T00:00:00Z",
            }
        }

        fn store(&self) -> Translate {
            Translate::open(&self.translate_db).expect("open")
        }

        fn plan_args(&self) -> TranslatePlanArgs {
            TranslatePlanArgs {
                library: "lab".into(),
                intake_id: 1,
                target_lang: "zh".into(),
                chapter_node_id: None,
                max_chars: None,
                injection_profile: None,
                witnesses: None,
                reason: Some("first plan".into()),
            }
        }

        fn plan(&self, args: &TranslatePlanArgs) -> ToolResult<TranslatePlanResult> {
            let translate = self.store();
            plan_logic(&translate, &self.corpus, &self.ctx(), args)
        }
    }

    fn ids(stubs: &[SegmentStub]) -> Vec<i64> {
        stubs.iter().map(|s| s.segment_id).collect()
    }

    #[test]
    fn a_whole_book_plan_makes_one_unit_per_leaf_bearing_node_in_document_order() {
        let fx = Fixture::new();
        assert!(!fx.translate_db.exists());
        let result = fx.plan(&fx.plan_args()).expect("plan");
        assert!(
            fx.translate_db.exists(),
            "the plan is the write that creates the store"
        );

        let nodes: Vec<i64> = result.units.iter().map(|u| u.node_id).collect();
        assert_eq!(nodes, fx.units.iter().map(|n| n.get()).collect::<Vec<_>>());
        let orders: Vec<i64> = result.units.iter().map(|u| u.unit_order).collect();
        assert_eq!(orders, vec![0, 2, 5]);
        assert_eq!(result.units[1].source_outline, "A Book > I > I.1");
        assert!(
            result
                .units
                .iter()
                .all(|u| !u.existed && u.injection_profile == "default")
        );
        assert_eq!((result.created_units, result.created_segments), (3, 5));

        // One segment per translatable leaf, whole leaves at the default
        // threshold; the long paragraph stays one segment.
        let leaf_of: Vec<i64> = result
            .segments
            .iter()
            .map(|s| s.span.start_node_id)
            .collect();
        assert_eq!(
            leaf_of,
            [0usize, 2, 4, 5, 6]
                .iter()
                .map(|&i| fx.leaves[i].get())
                .collect::<Vec<_>>()
        );
        assert!(result.segments.iter().all(|s| !s.existed));
        let long = &result.segments[1];
        assert_eq!(
            (
                long.span.start_char_offset,
                long.span.end_char_offset,
                long.char_count
            ),
            (0, 40, 40)
        );

        // Code and the table are skipped and say why; the figure is not
        // reported at all.
        let skipped: Vec<(i64, &str, bool)> = result
            .skipped
            .iter()
            .map(|s| (s.node_id, s.node_type.as_str(), s.needs_attention))
            .collect();
        assert_eq!(
            skipped,
            vec![
                (fx.leaves[1].get(), "code", false),
                (fx.leaves[3].get(), "table", true)
            ]
        );

        // The fingerprints match what the read side will compute.
        let translate = fx.store();
        for stub in &result.segments {
            let row = translate
                .segment(stub.segment_id)
                .expect("read")
                .expect("row");
            let leaf = fx
                .corpus
                .get_node(NodeId::new(stub.span.start_node_id))
                .expect("node")
                .expect("leaf");
            let text: String = leaf
                .text_content
                .unwrap_or_default()
                .chars()
                .skip(stub.span.start_char_offset as usize)
                .take(stub.char_count as usize)
                .collect();
            assert_eq!(row.source_text_sha, span_sha256_hex(&text));
        }

        // One audit row, attributed to the MCP caller.
        let conn = rusqlite::Connection::open(&fx.translate_db).expect("plain connection");
        let plan_row: (String, String, Option<String>, Option<String>) = conn
            .query_row(
                "SELECT action, actor_kind, actor_detail, reason FROM translate_audit WHERE audit_id = ?1",
                [result.plan_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .expect("audit");
        assert_eq!(
            plan_row,
            (
                "plan".into(),
                "llm".into(),
                Some("mcp".into()),
                Some("first plan".into())
            )
        );
    }

    #[test]
    fn replanning_creates_nothing_and_reports_everything_as_existing() {
        let fx = Fixture::new();
        let first = fx.plan(&fx.plan_args()).expect("plan");
        let again = fx.plan(&fx.plan_args()).expect("replan");
        assert_eq!((again.created_units, again.created_segments), (0, 0));
        assert!(again.units.iter().all(|u| u.existed));
        assert_eq!(ids(&again.segments), ids(&first.segments));
        assert!(again.segments.iter().all(|s| s.existed));
        assert_eq!(
            again.skipped, first.skipped,
            "a replan does not report planned leaves as skipped"
        );
        assert_ne!(
            again.plan_id, first.plan_id,
            "every plan call leaves its own audit row"
        );
    }

    #[test]
    fn a_threshold_cuts_a_long_paragraph_at_sentences_but_never_a_poem() {
        let fx = Fixture::new();
        let args = TranslatePlanArgs {
            max_chars: Some(15),
            chapter_node_id: Some(fx.units[1].get()),
            ..fx.plan_args()
        };
        let result = fx.plan(&args).expect("plan");
        assert_eq!(
            result.units.len(),
            1,
            "the chapter scope narrows to one section"
        );
        let long_leaf = fx.leaves[2].get();
        let cuts: Vec<(i64, i64)> = result
            .segments
            .iter()
            .filter(|s| s.span.start_node_id == long_leaf)
            .map(|s| (s.span.start_char_offset, s.span.end_char_offset))
            .collect();
        assert_eq!(cuts, vec![(0, 13), (13, 27), (27, 40)]);
        let poem: Vec<(i64, i64)> = result
            .segments
            .iter()
            .filter(|s| s.span.start_node_id == fx.leaves[4].get())
            .map(|s| (s.span.start_char_offset, s.span.end_char_offset))
            .collect();
        assert_eq!(poem, vec![(0, POEM.chars().count() as i64)]);

        // Re-planning the same leaf at the default threshold does not
        // re-slice it: the three cuts come back as existing.
        let whole = fx
            .plan(&TranslatePlanArgs {
                max_chars: None,
                ..args
            })
            .expect("replan");
        assert_eq!(whole.created_segments, 0);
        let again: Vec<(i64, i64, bool)> = whole
            .segments
            .iter()
            .filter(|s| s.span.start_node_id == long_leaf)
            .map(|s| (s.span.start_char_offset, s.span.end_char_offset, s.existed))
            .collect();
        assert_eq!(again, vec![(0, 13, true), (13, 27, true), (27, 40, true)]);
    }

    #[test]
    fn a_chapter_scope_outside_the_book_or_on_a_leaf_is_refused() {
        let fx = Fixture::new();
        let err = fx
            .plan(&TranslatePlanArgs {
                chapter_node_id: Some(fx.leaves[0].get()),
                ..fx.plan_args()
            })
            .expect_err("leaf");
        assert!(
            matches!(err, TranslateToolError::InvalidArgument(ref m) if m.contains("is a leaf")),
            "{err:?}"
        );
        let err = fx
            .plan(&TranslatePlanArgs {
                chapter_node_id: Some(999_999),
                ..fx.plan_args()
            })
            .expect_err("foreign");
        assert!(
            matches!(err, TranslateToolError::InvalidArgument(_)),
            "{err:?}"
        );
        let err = fx
            .plan(&TranslatePlanArgs {
                intake_id: 9,
                ..fx.plan_args()
            })
            .expect_err("no nodes");
        assert!(
            matches!(err, TranslateToolError::InvalidArgument(ref m) if m.contains("no corpus nodes")),
            "{err:?}"
        );
        let err = fx
            .plan(&TranslatePlanArgs {
                injection_profile: Some("verbose".into()),
                ..fx.plan_args()
            })
            .expect_err("profile");
        assert!(
            matches!(
                err,
                TranslateToolError::Translate(TranslateError::UnknownProfile { .. })
            ),
            "{err:?}"
        );
        let translate = fx.store();
        assert!(
            translate.units_for(1, "zh").expect("read").is_empty(),
            "a refused plan writes nothing"
        );
    }

    #[test]
    fn witnesses_align_by_document_order_and_an_unaligned_unit_is_reported() {
        let mut fx = Fixture::new();
        let sections = seed_witness(&mut fx.corpus, 2);
        let args = TranslatePlanArgs {
            witnesses: Some(vec![WitnessDecl {
                intake_id: 2,
                lang: "en".into(),
                role: "translation_witness".into(),
                note: Some("1999".into()),
                chapter_map: None,
            }]),
            ..fx.plan_args()
        };
        let result = fx.plan(&args).expect("plan");
        let anchored: Vec<Vec<i64>> = result
            .units
            .iter()
            .map(|u| u.witnesses.iter().map(|w| w.witness_node_id).collect())
            .collect();
        assert_eq!(
            anchored,
            vec![vec![sections[0].get()], vec![sections[1].get()], vec![]]
        );
        assert_eq!(result.units[0].witnesses[0].note.as_deref(), Some("1999"));
        let unaligned: Vec<i64> = result
            .skipped
            .iter()
            .filter(|s| s.reason.contains("aligns"))
            .map(|s| s.node_id)
            .collect();
        assert_eq!(unaligned, vec![fx.units[2].get()]);

        // An explicit map overrides the order and replaces the row.
        let mapped = TranslatePlanArgs {
            witnesses: Some(vec![WitnessDecl {
                chapter_map: Some(vec![(fx.units[2].get(), sections[0].get())]),
                ..args.witnesses.clone().unwrap().remove(0)
            }]),
            ..args.clone()
        };
        let result = fx.plan(&mapped).expect("replan");
        assert_eq!(
            result.units[2].witnesses[0].witness_node_id,
            sections[0].get()
        );
        assert_eq!(
            result.units[0].witnesses[0].witness_node_id,
            sections[0].get(),
            "earlier rows stay"
        );

        let err = fx
            .plan(&TranslatePlanArgs {
                witnesses: Some(vec![WitnessDecl {
                    role: "bystander".into(),
                    ..args.witnesses.clone().unwrap().remove(0)
                }]),
                ..args.clone()
            })
            .expect_err("role");
        assert!(
            matches!(
                err,
                TranslateToolError::Translate(TranslateError::UnknownValue { what: "role", .. })
            ),
            "{err:?}"
        );
    }

    #[test]
    fn resegment_merges_virgin_leaves_and_leaves_worked_segments_alone() {
        let fx = Fixture::new();
        let planned = fx.plan(&fx.plan_args()).expect("plan");
        let unit_b = planned.units[2].unit_id;
        let (fuenf, sechs) = (fx.leaves[5].get(), fx.leaves[6].get());
        let translate = fx.store();

        let result = resegment_logic(
            &translate,
            &fx.corpus,
            &fx.ctx(),
            &TranslateResegmentArgs {
                library: "lab".into(),
                unit_id: unit_b,
                new_spans: vec![span_ref((fuenf, 0), (sechs, 6))],
                reason: None,
            },
        )
        .expect("merge");
        let before: Vec<i64> = planned
            .segments
            .iter()
            .filter(|s| s.unit_id == unit_b)
            .map(|s| s.segment_id)
            .collect();
        assert_eq!(result.removed, before);
        assert_eq!(result.segments.len(), 1);
        let merged = translate
            .segment(result.segments[0].segment_id)
            .expect("read")
            .expect("row");
        assert_eq!(
            (
                merged.start_node_id,
                merged.end_node_id,
                merged.end_char_offset
            ),
            (fuenf, sechs, 6)
        );
        assert_eq!(merged.source_text_sha, span_sha256_hex("Fuenf.\n\nSechs."));
        assert_eq!(result.segments[0].char_count, 14);
        assert_eq!(translate.segments_in_unit(unit_b).expect("read").len(), 1);

        // Work on the merged segment makes it untouchable.
        translate
            .apply_propose(merged.segment_id, 1, ProposeStage::Draft, Some("x"), None)
            .expect("draft");
        let err = resegment_logic(
            &translate,
            &fx.corpus,
            &fx.ctx(),
            &TranslateResegmentArgs {
                library: "lab".into(),
                unit_id: unit_b,
                new_spans: vec![span_ref((fuenf, 0), (fuenf, 6))],
                reason: None,
            },
        )
        .expect_err("not virgin");
        assert!(
            matches!(err, TranslateToolError::Translate(TranslateError::NotVirgin { segment_id }) if segment_id == merged.segment_id),
            "{err:?}"
        );
    }

    #[test]
    fn resegment_refuses_spans_outside_the_unit_overlaps_and_unknown_units() {
        let fx = Fixture::new();
        let planned = fx.plan(&fx.plan_args()).expect("plan");
        let unit_b = planned.units[2].unit_id;
        let (fuenf, sechs, foreign) = (fx.leaves[5].get(), fx.leaves[6].get(), fx.leaves[0].get());
        let translate = fx.store();
        let attempt = |spans: Vec<SpanRef>| {
            resegment_logic(
                &translate,
                &fx.corpus,
                &fx.ctx(),
                &TranslateResegmentArgs {
                    library: "lab".into(),
                    unit_id: unit_b,
                    new_spans: spans,
                    reason: None,
                },
            )
        };
        let cases: Vec<(Vec<SpanRef>, &str)> = vec![
            (vec![span_ref((foreign, 0), (fuenf, 6))], "outside"),
            (vec![span_ref((fuenf, 0), (fuenf, 9))], "past the end"),
            (
                vec![span_ref((sechs, 0), (fuenf, 6))],
                "ends before it starts",
            ),
            (
                vec![
                    span_ref((fuenf, 0), (fuenf, 4)),
                    span_ref((fuenf, 3), (sechs, 6)),
                ],
                "overlap",
            ),
        ];
        for (spans, what) in cases {
            let err = attempt(spans).expect_err(what);
            assert!(
                matches!(err, TranslateToolError::SpanOutOfUnit { .. }),
                "{what}: {err:?}"
            );
        }
        assert_eq!(
            translate.segments_in_unit(unit_b).expect("read").len(),
            2,
            "a refusal changes nothing"
        );
        let err = attempt(vec![]).expect_err("empty");
        assert!(
            matches!(err, TranslateToolError::InvalidArgument(_)),
            "{err:?}"
        );
        let err = resegment_logic(
            &translate,
            &fx.corpus,
            &fx.ctx(),
            &TranslateResegmentArgs {
                library: "lab".into(),
                unit_id: 404,
                new_spans: vec![span_ref((fuenf, 0), (fuenf, 6))],
                reason: None,
            },
        )
        .expect_err("unit");
        assert!(
            matches!(
                err,
                TranslateToolError::Translate(TranslateError::UnknownUnit { unit_id: 404 })
            ),
            "{err:?}"
        );
    }

    fn propose_args(segment_id: i64, version: i64, stage: &str) -> TranslateProposeArgs {
        TranslateProposeArgs {
            library: "lab".into(),
            segment_id,
            expected_version: version,
            stage: stage.into(),
            text: Some(format!("{stage} text")),
            notes: None,
            rationale: "because".into(),
            cost_tokens: Some(10),
        }
    }

    fn seal_args(segment_id: i64, version: i64) -> TranslateSealArgs {
        TranslateSealArgs {
            library: "lab".into(),
            segment_id,
            expected_version: version,
            source_kind: None,
            actor_kind_override: None,
            rationale: None,
            cost_tokens: Some(3),
        }
    }

    fn audit_rows(translate: &Translate, segment_id: i64) -> Vec<(String, String, Option<i64>)> {
        translate
            .audit_for_segment(segment_id)
            .expect("audit")
            .into_iter()
            .map(|r| (r.action, r.actor_kind, r.cost_tokens))
            .collect()
    }

    #[test]
    fn a_proposal_walks_three_stages_and_each_leaves_an_audit_row() {
        let fx = Fixture::new();
        let planned = fx.plan(&fx.plan_args()).expect("plan");
        let id = planned.segments[0].segment_id;
        let translate = fx.store();

        let r = propose_logic(&translate, &fx.ctx(), &propose_args(id, 1, "draft")).expect("draft");
        assert_eq!((r.status.as_str(), r.version), ("draft", 2));
        let mut reflection = propose_args(id, 2, "reflection");
        reflection.text = None;
        reflection.notes = Some("[{\"verdict\":\"pass\"}]".into());
        let r = propose_logic(&translate, &fx.ctx(), &reflection).expect("reflection");
        assert_eq!((r.status.as_str(), r.version), ("draft", 3));
        let r = propose_logic(&translate, &fx.ctx(), &propose_args(id, 3, "final")).expect("final");
        assert_eq!(
            (r.status.as_str(), r.version, r.source_kind),
            ("proposed", 4, None)
        );

        let row = translate.segment(id).expect("read").expect("row");
        assert_eq!(
            (
                row.draft_text.as_deref(),
                row.reflection_notes.as_deref(),
                row.final_text.as_deref()
            ),
            (
                Some("draft text"),
                Some("[{\"verdict\":\"pass\"}]"),
                Some("final text")
            )
        );
        assert_eq!(
            audit_rows(&translate, id),
            vec![
                ("propose_draft".into(), "llm".into(), Some(10)),
                ("propose_reflection".into(), "llm".into(), Some(10)),
                ("propose_final".into(), "llm".into(), Some(10)),
            ]
        );
        let last = translate
            .audit_for_segment(id)
            .expect("audit")
            .pop()
            .expect("row");
        assert_eq!(
            (last.actor_detail.as_deref(), last.reason.as_deref()),
            (Some("mcp"), Some("because"))
        );
        assert!(
            last.payload_json
                .as_deref()
                .is_some_and(|p| p.contains("final text"))
        );
        assert_eq!(translate.sum_cost_tokens(1, "zh").expect("sum"), 30);
    }

    #[test]
    fn a_proposal_is_refused_for_a_stale_version_an_unknown_stage_or_bad_arguments() {
        let fx = Fixture::new();
        let planned = fx.plan(&fx.plan_args()).expect("plan");
        let id = planned.segments[0].segment_id;
        let translate = fx.store();
        propose_logic(&translate, &fx.ctx(), &propose_args(id, 1, "draft")).expect("draft");

        let err =
            propose_logic(&translate, &fx.ctx(), &propose_args(id, 1, "draft")).expect_err("stale");
        assert!(
            matches!(
                err,
                TranslateToolError::Translate(TranslateError::VersionConflict {
                    expected: 1,
                    current: 2,
                    ..
                })
            ),
            "{err:?}"
        );
        let err = propose_logic(&translate, &fx.ctx(), &propose_args(id, 2, "polish"))
            .expect_err("stage");
        assert!(
            matches!(
                err,
                TranslateToolError::Translate(TranslateError::UnknownValue { what: "stage", .. })
            ),
            "{err:?}"
        );
        let mut empty = propose_args(id, 2, "draft");
        empty.rationale = "  ".into();
        let err = propose_logic(&translate, &fx.ctx(), &empty).expect_err("rationale");
        assert!(
            matches!(err, TranslateToolError::InvalidArgument(ref m) if m.contains("rationale")),
            "{err:?}"
        );
        let mut bad_notes = propose_args(id, 2, "reflection");
        bad_notes.notes = Some("not json".into());
        let err = propose_logic(&translate, &fx.ctx(), &bad_notes).expect_err("notes");
        assert!(
            matches!(err, TranslateToolError::InvalidArgument(ref m) if m.contains("JSON")),
            "{err:?}"
        );
        let err = propose_logic(&translate, &fx.ctx(), &propose_args(404, 1, "draft"))
            .expect_err("unknown");
        assert!(
            matches!(
                err,
                TranslateToolError::Translate(TranslateError::UnknownSegment { segment_id: 404 })
            ),
            "{err:?}"
        );

        assert_eq!(
            audit_rows(&translate, id).len(),
            1,
            "a refused write leaves no audit row"
        );
        assert_eq!(
            translate.segment(id).expect("read").expect("row").version,
            2
        );
    }

    #[tokio::test]
    async fn a_seal_derives_the_source_kind_and_takes_a_human_override() {
        let fx = Fixture::new();
        let planned = fx.plan(&fx.plan_args()).expect("plan");
        let translate = fx.store();
        let [a, b, c, d, _] = planned
            .segments
            .iter()
            .map(|s| s.segment_id)
            .collect::<Vec<_>>()[..]
        else {
            panic!("five segments")
        };

        // Not yet proposed: refused, nothing recorded.
        let err = fx.seal(&seal_args(a, 1)).await.expect_err("draft");
        assert!(
            matches!(
                err,
                TranslateToolError::Translate(TranslateError::WrongStatus { .. })
            ),
            "{err:?}"
        );

        // Draft then final, no reflection: llm-draft.
        propose_logic(&translate, &fx.ctx(), &propose_args(a, 1, "draft")).expect("draft");
        propose_logic(&translate, &fx.ctx(), &propose_args(a, 2, "final")).expect("final");
        let r = fx.seal(&seal_args(a, 3)).await.expect("seal");
        assert_eq!(
            (
                r.status.as_str(),
                r.source_kind.as_deref(),
                r.sealed_at.as_deref(),
                r.version
            ),
            ("sealed", Some("llm-draft"), Some("2026-01-01T00:00:00Z"), 4)
        );
        assert_eq!(
            audit_rows(&translate, a).last().cloned(),
            Some(("seal".into(), "llm".into(), Some(3)))
        );

        // With a reflection: llm-reflected.
        propose_logic(&translate, &fx.ctx(), &propose_args(b, 1, "draft")).expect("draft");
        let mut reflection = propose_args(b, 2, "reflection");
        reflection.notes = Some("\"thought\"".into());
        propose_logic(&translate, &fx.ctx(), &reflection).expect("reflection");
        propose_logic(&translate, &fx.ctx(), &propose_args(b, 3, "final")).expect("final");
        let r = fx.seal(&seal_args(b, 4)).await.expect("seal");
        assert_eq!(r.source_kind.as_deref(), Some("llm-reflected"));

        // A person approving: human, and the audit row says so.
        propose_logic(&translate, &fx.ctx(), &propose_args(c, 1, "final")).expect("final");
        let mut human = seal_args(c, 2);
        human.actor_kind_override = Some("human".into());
        human.rationale = Some("approved on review".into());
        let r = fx.seal(&human).await.expect("seal");
        assert_eq!(r.source_kind.as_deref(), Some("human"));
        let last = translate
            .audit_for_segment(c)
            .expect("audit")
            .pop()
            .expect("row");
        assert_eq!(
            (
                last.actor_kind.as_str(),
                last.actor_detail.as_deref(),
                last.reason.as_deref()
            ),
            ("human", Some("mcp"), Some("approved on review"))
        );

        // An explicit kind wins; an unknown one or override is refused.
        propose_logic(&translate, &fx.ctx(), &propose_args(d, 1, "final")).expect("final");
        let mut explicit = seal_args(d, 2);
        explicit.source_kind = Some("robot".into());
        let err = fx.seal(&explicit).await.expect_err("kind");
        assert!(
            matches!(
                err,
                TranslateToolError::Translate(TranslateError::UnknownValue {
                    what: "source_kind",
                    ..
                })
            ),
            "{err:?}"
        );
        let mut bad_override = seal_args(d, 2);
        bad_override.actor_kind_override = Some("import".into());
        let err = fx.seal(&bad_override).await.expect_err("override");
        assert!(
            matches!(
                err,
                TranslateToolError::Translate(TranslateError::UnknownValue {
                    what: "actor_kind_override",
                    ..
                })
            ),
            "{err:?}"
        );
        explicit.source_kind = Some("edited".into());
        let r = fx.seal(&explicit).await.expect("seal");
        assert_eq!(r.source_kind.as_deref(), Some("edited"));

        // The read side sees the sealed segment in the unit's history.
        let catalogs = bookrack_ops::reads::reference::catalogs().expect("catalogs");
        let package = crate::translate::fetch_segment_logic(
            Some(&translate),
            &fx.corpus,
            None,
            catalogs,
            None,
            &crate::translate::TranslateFetchSegmentArgs {
                library: None,
                segment_id: Some(planned.segments[4].segment_id),
                node_id: None,
                target_lang: None,
                injection_profile: None,
                neighbors: None,
            },
        )
        .expect("fetch")
        .expect("package");
        assert_eq!(package.current_status, "draft");
        let sealed_ids: Vec<i64> = package
            .history_in_unit
            .iter()
            .map(|p| p.segment_id)
            .collect();
        assert_eq!(
            sealed_ids,
            vec![d],
            "the other sealed segments sit in other units"
        );
    }

    #[tokio::test]
    async fn an_import_fills_a_unit_all_or_nothing_and_reads_as_review_work() {
        let fx = Fixture::new();
        let planned = fx.plan(&fx.plan_args()).expect("plan");
        let unit_b = planned.units[2].unit_id;
        let in_b: Vec<i64> = planned
            .segments
            .iter()
            .filter(|s| s.unit_id == unit_b)
            .map(|s| s.segment_id)
            .collect();
        let translate = fx.store();
        let fills = |texts: &[(i64, &str)]| {
            texts
                .iter()
                .map(|(segment_id, text)| ImportFill {
                    segment_id: *segment_id,
                    text: (*text).to_owned(),
                })
                .collect::<Vec<_>>()
        };
        let args = |fills: Vec<ImportFill>, kind: &str| TranslateImportArgs {
            library: "lab".into(),
            unit_id: unit_b,
            fills,
            source_kind: kind.into(),
            reason: Some("from the 1999 edition".into()),
        };

        let err = import_logic(
            &translate,
            &fx.ctx(),
            &args(fills(&[(in_b[0], "x")]), "human"),
        )
        .expect_err("kind");
        assert!(
            matches!(
                err,
                TranslateToolError::Translate(TranslateError::UnknownValue {
                    what: "source_kind",
                    ..
                })
            ),
            "{err:?}"
        );
        let foreign = planned.segments[0].segment_id;
        let err = import_logic(
            &translate,
            &fx.ctx(),
            &args(fills(&[(foreign, "x")]), "imported"),
        )
        .expect_err("unit");
        assert!(
            matches!(err, TranslateToolError::InvalidArgument(ref m) if m.contains("belongs to unit")),
            "{err:?}"
        );

        // One segment already drafted: the whole batch is refused.
        propose_logic(&translate, &fx.ctx(), &propose_args(in_b[1], 1, "draft")).expect("draft");
        let err = import_logic(
            &translate,
            &fx.ctx(),
            &args(fills(&[(in_b[0], "five"), (in_b[1], "six")]), "imported"),
        )
        .expect_err("batch");
        assert!(
            matches!(err, TranslateToolError::Translate(TranslateError::NotEmpty { segment_id }) if segment_id == in_b[1]),
            "{err:?}"
        );
        let untouched = translate.segment(in_b[0]).expect("read").expect("row");
        assert_eq!(
            (untouched.status.as_str(), untouched.final_text),
            ("draft", None)
        );

        let result = import_logic(
            &translate,
            &fx.ctx(),
            &args(fills(&[(in_b[0], "five")]), "imported"),
        )
        .expect("import");
        assert_eq!(result.filled.len(), 1);
        let r = &result.filled[0];
        assert_eq!(
            (
                r.status.as_str(),
                r.source_kind.as_deref(),
                r.version,
                r.audit_id
            ),
            ("proposed", Some("imported"), 2, result.audit_id)
        );
        let row = translate.segment(in_b[0]).expect("read").expect("row");
        assert_eq!(
            (row.task_mode(), row.final_text.as_deref()),
            ("review", Some("five"))
        );
        let reviewed = fx.seal(&seal_args(in_b[0], 2)).await.expect("seal");
        assert_eq!(
            reviewed.source_kind.as_deref(),
            Some("edited"),
            "a reviewed import seals as edited"
        );
    }

    fn glossary_args(mode: &str) -> TranslateGlossaryProposeArgs {
        TranslateGlossaryProposeArgs {
            library: "lab".into(),
            mode: mode.into(),
            scope: Some("book".into()),
            scope_ref: Some("1".into()),
            source_lang: Some("de".into()),
            source_term: Some("Ungeziefer".into()),
            term_kind: Some("term".into()),
            term_id: None,
            target_lang: Some("zh".into()),
            target_term: Some("UNGEZIEFER-A".into()),
            translation_id: None,
            faction: Some("faction-a".into()),
            translator: None,
            citation: None,
            authority_ref: Some("refs://dict#ungeziefer".into()),
            rationale: "first rendering".into(),
        }
    }

    #[test]
    fn glossary_propose_creates_adds_and_switches_primary_and_the_read_side_sees_it() {
        let fx = Fixture::new();
        let translate = fx.store();
        let ctx = fx.ctx();

        let created = glossary_propose_logic(&translate, &ctx, &glossary_args("create_term"))
            .expect("create");
        let first = created.translation_id.expect("rendering");
        assert_eq!(
            (created.existing_term_id, created.renderings.len()),
            (None, 1)
        );
        assert_eq!(
            (
                created.renderings[0].status.as_str(),
                created.renderings[0].translation_id
            ),
            ("active", first)
        );
        let term = translate.term(created.term_id).expect("read").expect("row");
        assert_eq!(
            (term.source_norm.as_str(), term.primary_choice_id),
            ("ungeziefer", Some(first))
        );
        let row = translate.translation(first).expect("read").expect("row");
        assert_eq!(
            (
                row.rationale.as_deref(),
                row.authority_ref.as_deref(),
                row.proposed_at.as_str()
            ),
            (
                Some("first rendering"),
                Some("refs://dict#ungeziefer"),
                "2026-01-01T00:00:00Z"
            )
        );

        // The same key again: the existing term is named, nothing is added.
        let mut again = glossary_args("create_term");
        again.source_term = Some("UNGEZIEFER ".into());
        again.target_term = Some("UNGEZIEFER-B".into());
        let collided = glossary_propose_logic(&translate, &ctx, &again).expect("collision");
        assert_eq!(
            (
                collided.term_id,
                collided.existing_term_id,
                collided.translation_id
            ),
            (created.term_id, Some(created.term_id), None)
        );
        assert_eq!(
            collided.renderings.len(),
            1,
            "a collision adds no rendering"
        );

        // Add a candidate; adding it twice names the first.
        let mut add = glossary_args("add_translation");
        add.term_id = Some(created.term_id);
        add.target_term = Some("UNGEZIEFER-B".into());
        add.rationale = "a rival rendering".into();
        let added = glossary_propose_logic(&translate, &ctx, &add).expect("add");
        let second = added.translation_id.expect("rendering");
        assert_eq!(
            added
                .renderings
                .iter()
                .map(|r| r.status.as_str())
                .collect::<Vec<_>>(),
            vec!["active", "candidate"]
        );
        let dup = glossary_propose_logic(&translate, &ctx, &add).expect("dup");
        assert_eq!(
            (dup.translation_id, dup.existing_translation_id),
            (None, Some(second))
        );
        assert_eq!(dup.renderings.len(), 2);

        // Switch primary: the candidate becomes active and primary.
        let mut switch = glossary_args("set_primary");
        switch.term_id = Some(created.term_id);
        switch.translation_id = Some(second);
        switch.target_lang = None;
        let switched = glossary_propose_logic(&translate, &ctx, &switch).expect("switch");
        assert_eq!(switched.translation_id, Some(second));
        assert_eq!(
            translate
                .term(created.term_id)
                .expect("read")
                .expect("row")
                .primary_choice_id,
            Some(second)
        );
        assert!(switched.renderings.iter().all(|r| r.status == "active"));

        // Three writes, three audit rows on their own subjects.
        let conn = rusqlite::Connection::open(&fx.translate_db).expect("plain connection");
        let mut stmt = conn
            .prepare("SELECT action, term_id, translation_id, reason FROM translate_audit ORDER BY audit_id")
            .expect("prepare");
        type AuditLine = (String, Option<i64>, Option<i64>, Option<String>);
        let rows: Vec<AuditLine> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .expect("query")
            .collect::<Result<_, _>>()
            .expect("rows");
        assert_eq!(
            rows,
            vec![
                (
                    "term_create".into(),
                    Some(created.term_id),
                    None,
                    Some("first rendering".into())
                ),
                (
                    "term_create".into(),
                    Some(created.term_id),
                    None,
                    Some("first rendering".into())
                ),
                (
                    "translation_add".into(),
                    None,
                    Some(second),
                    Some("a rival rendering".into())
                ),
                (
                    "translation_add".into(),
                    None,
                    Some(second),
                    Some("a rival rendering".into())
                ),
                (
                    "set_primary".into(),
                    None,
                    Some(second),
                    Some("first rendering".into())
                ),
            ]
        );

        // The read side matches the term in a text of the book.
        let hits = translate
            .match_terms(1, "Ein Ungeziefer im Zimmer.")
            .expect("match");
        assert_eq!(
            hits.iter().map(|h| h.term.term_id).collect::<Vec<_>>(),
            vec![created.term_id]
        );
    }

    #[test]
    fn glossary_propose_refuses_bad_modes_missing_fields_and_malformed_references() {
        let fx = Fixture::new();
        let translate = fx.store();
        let ctx = fx.ctx();

        let err =
            glossary_propose_logic(&translate, &ctx, &glossary_args("rename")).expect_err("mode");
        assert!(
            matches!(
                err,
                TranslateToolError::Translate(TranslateError::UnknownValue { what: "mode", .. })
            ),
            "{err:?}"
        );
        let mut no_term = glossary_args("create_term");
        no_term.source_term = None;
        let err = glossary_propose_logic(&translate, &ctx, &no_term).expect_err("field");
        assert!(
            matches!(err, TranslateToolError::InvalidArgument(ref m) if m.contains("source_term")),
            "{err:?}"
        );
        let mut bad_ref = glossary_args("create_term");
        bad_ref.authority_ref = Some("dict/ungeziefer".into());
        let err = glossary_propose_logic(&translate, &ctx, &bad_ref).expect_err("ref");
        assert!(
            matches!(err, TranslateToolError::InvalidArgument(ref m) if m.contains("authority_ref")),
            "{err:?}"
        );
        let mut no_reason = glossary_args("create_term");
        no_reason.rationale = String::new();
        let err = glossary_propose_logic(&translate, &ctx, &no_reason).expect_err("rationale");
        assert!(
            matches!(err, TranslateToolError::InvalidArgument(_)),
            "{err:?}"
        );
        let mut bad_kind = glossary_args("create_term");
        bad_kind.term_kind = Some("verb".into());
        let err = glossary_propose_logic(&translate, &ctx, &bad_kind).expect_err("kind");
        assert!(
            matches!(
                err,
                TranslateToolError::Translate(TranslateError::UnknownValue {
                    what: "term_kind",
                    ..
                })
            ),
            "{err:?}"
        );

        let mut orphan = glossary_args("add_translation");
        orphan.term_id = Some(404);
        let err = glossary_propose_logic(&translate, &ctx, &orphan).expect_err("term");
        assert!(
            matches!(
                err,
                TranslateToolError::Translate(TranslateError::UnknownTerm { term_id: 404 })
            ),
            "{err:?}"
        );
        let mut no_id = glossary_args("set_primary");
        no_id.term_id = Some(1);
        let err = glossary_propose_logic(&translate, &ctx, &no_id).expect_err("translation_id");
        assert!(
            matches!(err, TranslateToolError::InvalidArgument(ref m) if m.contains("translation_id")),
            "{err:?}"
        );

        assert_eq!(
            translate.term(1).expect("read"),
            None,
            "refusals write nothing"
        );
        let conn = rusqlite::Connection::open(&fx.translate_db).expect("plain connection");
        let audits: i64 = conn
            .query_row("SELECT COUNT(*) FROM translate_audit", [], |r| r.get(0))
            .expect("count");
        assert_eq!(audits, 0);
    }

    fn propose_final(fx: &Fixture, id: i64) {
        let translate = fx.store();
        propose_logic(&translate, &fx.ctx(), &propose_args(id, 1, "final")).expect("final");
    }

    fn first_proposed(fx: &Fixture) -> i64 {
        let planned = fx.plan(&fx.plan_args()).expect("plan");
        let id = planned.segments[0].segment_id;
        propose_final(fx, id);
        id
    }

    fn catalog_with_language(language: &str) -> Catalog {
        let catalog = Catalog::open_in_memory().expect("catalog");
        let mut attrs =
            bookrack_catalog::NewPublicationAttrs::new(1, bookrack_core::ItemKind::Book);
        attrs.language = Some(language.into());
        catalog.upsert_publication_attrs(&attrs).expect("attrs");
        catalog
    }

    fn memory_row(segment_id: i64) -> TmRow {
        TmRow {
            vector: vec![1.0, 0.0, 0.0, 0.0],
            segment_id,
            unit_id: 1,
            intake_id: 1,
            target_lang: "zh".into(),
            source_lang: "und".into(),
            start_node_id: 1,
            start_char_offset: 0,
            end_node_id: 1,
            end_char_offset: 1,
            src_text: "x".into(),
            dst_text: "y".into(),
            source_kind: "human".into(),
            sealed_at: "2026-01-01T00:00:00Z".into(),
        }
    }

    fn still_proposed(fx: &Fixture, id: i64) {
        let row = fx.store().segment(id).expect("read").expect("row");
        assert_eq!((row.status.as_str(), row.version), ("proposed", 2));
    }

    #[tokio::test]
    async fn sealing_appends_one_tm_row_with_the_source_lang_of_the_book_and_stamps_the_memory() {
        let fx = Fixture::new();
        let id = first_proposed(&fx);
        let catalog = catalog_with_language("DE");
        let receipt = fx
            .seal_with(&fx.tm(), Some(&catalog), &seal_args(id, 2))
            .await
            .expect("seal");
        assert_eq!(
            (receipt.status.as_str(), receipt.tm_indexed),
            ("sealed", Some(true))
        );

        let store = TmStore::try_open(&fx.lancedb)
            .await
            .expect("probe")
            .expect("memory exists");
        assert_eq!(store.count_rows().await.expect("count"), 1);
        let hits = store
            .search(
                &[1.0, 0.0, 0.0, 0.0],
                &bookrack_vectors::TmFilter {
                    target_lang: "zh",
                    source_lang: "de",
                    intake_id: Some(1),
                },
                5,
            )
            .await
            .expect("search");
        assert_eq!(hits.len(), 1);
        let sealed = fx.store().segment(id).expect("read").expect("row");
        assert_eq!(hits[0].row.segment_id, id);
        assert_eq!(hits[0].row.src_text, "Gregor Samsa erwachte.");
        assert_eq!(
            Some(hits[0].row.dst_text.as_str()),
            sealed.final_text.as_deref()
        );
        assert_eq!(hits[0].row.source_kind, "llm-draft");
        assert_eq!(
            Some(hits[0].row.sealed_at.as_str()),
            sealed.sealed_at.as_deref()
        );
        // The first seal stamped the memory with this build's parameters.
        assert_eq!(
            fx.store().tm_stamps().expect("read"),
            Some(fx.tm().expected_stamps())
        );
        // Under another language pair the row is invisible.
        let other = store
            .search(
                &[1.0, 0.0, 0.0, 0.0],
                &bookrack_vectors::TmFilter {
                    target_lang: "zh",
                    source_lang: "und",
                    intake_id: None,
                },
                5,
            )
            .await
            .expect("search");
        assert!(other.is_empty());
    }

    #[tokio::test]
    async fn sealing_with_an_unreachable_embedder_seals_nothing_and_is_an_embed_error() {
        let fx = Fixture::new();
        let id = first_proposed(&fx);
        let down = Down;
        let tm = TmContext {
            lancedb_dir: fx.lancedb.clone(),
            embedder: &down,
            embed_model: "fake-model",
            dim: 4,
        };
        let before = audit_rows(&fx.store(), id);
        let err = fx
            .seal_with(&tm, None, &seal_args(id, 2))
            .await
            .expect_err("down");
        assert!(matches!(err, TranslateToolError::Embed(_)), "{err:?}");
        still_proposed(&fx, id);
        assert_eq!(audit_rows(&fx.store(), id), before);
        assert!(!fx.lancedb.exists());
        assert_eq!(fx.store().tm_stamps().expect("read"), None);
    }

    #[tokio::test]
    async fn sealing_refuses_when_the_memory_was_built_with_another_model() {
        let fx = Fixture::new();
        let id = first_proposed(&fx);
        TmStore::open(&fx.lancedb, 4)
            .await
            .expect("open")
            .append(&[memory_row(99)])
            .await
            .expect("append");
        fx.store()
            .reconcile_tm_stamps(&TmStamps {
                embed_model: "other-model".into(),
                ..fx.tm().expected_stamps()
            })
            .expect("stamp");
        let err = fx.seal(&seal_args(id, 2)).await.expect_err("mismatch");
        assert!(
            matches!(
                err,
                TranslateToolError::Translate(TranslateError::TmStampMismatch { .. })
            ),
            "{err:?}"
        );
        still_proposed(&fx, id);
    }

    #[tokio::test]
    async fn sealing_refuses_when_rows_exist_but_the_memory_is_unstamped() {
        let fx = Fixture::new();
        let id = first_proposed(&fx);
        TmStore::open(&fx.lancedb, 4)
            .await
            .expect("open")
            .append(&[memory_row(99)])
            .await
            .expect("append");
        let err = fx.seal(&seal_args(id, 2)).await.expect_err("unstamped");
        assert!(
            matches!(
                err,
                TranslateToolError::Translate(TranslateError::TmUnstamped)
            ),
            "{err:?}"
        );
        still_proposed(&fx, id);
        assert_eq!(
            fx.store().tm_stamps().expect("read"),
            None,
            "a seal never stamps a partial memory"
        );
    }

    #[tokio::test]
    async fn sealing_refuses_a_segment_whose_source_text_drifted() {
        let fx = Fixture::new();
        let id = first_proposed(&fx);
        rusqlite::Connection::open(&fx.translate_db)
            .expect("connection")
            .execute(
                "UPDATE translate_segments SET source_text_sha = 'drifted' WHERE segment_id = ?1",
                [id],
            )
            .expect("tamper");
        let err = fx.seal(&seal_args(id, 2)).await.expect_err("drift");
        assert!(
            matches!(err, TranslateToolError::SourceDrift { segment_id } if segment_id == id),
            "{err:?}"
        );
        still_proposed(&fx, id);
        assert!(!fx.lancedb.exists());
    }

    #[tokio::test]
    async fn a_failed_memory_write_after_the_seal_reports_tm_indexed_false() {
        let mut fx = Fixture::new();
        let id = first_proposed(&fx);
        // A memory directory that cannot be created: its parent is a file.
        let blocker = fx.translate_db.with_file_name("blocker");
        std::fs::write(&blocker, b"not a directory").expect("blocker");
        fx.lancedb = blocker.join("lancedb_translate");
        let receipt = fx.seal(&seal_args(id, 2)).await.expect("the seal stands");
        assert_eq!(
            (receipt.status.as_str(), receipt.tm_indexed),
            ("sealed", Some(false))
        );
        let row = fx.store().segment(id).expect("read").expect("row");
        assert_eq!(row.status, "sealed");
        assert_eq!(
            audit_rows(&fx.store(), id).last().map(|r| r.0.as_str()),
            Some("seal")
        );
    }

    fn rebuild_args(intake_id: Option<i64>) -> TranslateTmRebuildArgs {
        TranslateTmRebuildArgs {
            library: "lab".into(),
            intake_id,
            reason: Some("model swap".into()),
        }
    }

    impl Fixture {
        async fn rebuild_with<E: Embedder>(
            &self,
            tm: &TmContext<'_, E>,
            args: &TranslateTmRebuildArgs,
        ) -> ToolResult<TranslateTmRebuildResult> {
            let translate = self.store();
            let plan = tm_rebuild_prepare(&translate, &self.corpus, None, args)?;
            tm_rebuild_logic(translate, plan, tm, &self.ctx(), args).await
        }

        async fn rebuild(
            &self,
            args: &TranslateTmRebuildArgs,
        ) -> ToolResult<TranslateTmRebuildResult> {
            self.rebuild_with(&self.tm(), args).await
        }

        async fn memory_rows(&self) -> usize {
            match TmStore::try_open(&self.lancedb).await.expect("probe") {
                Some(store) => store.count_rows().await.expect("count"),
                None => 0,
            }
        }

        /// Seal the first two planned segments the ordinary way.
        async fn two_sealed(&self) -> (i64, i64) {
            let planned = self.plan(&self.plan_args()).expect("plan");
            let (a, b) = (
                planned.segments[0].segment_id,
                planned.segments[1].segment_id,
            );
            for id in [a, b] {
                propose_final(self, id);
                self.seal(&seal_args(id, 2)).await.expect("seal");
            }
            (a, b)
        }
    }

    /// Write `n` sealed segments over prefixes of four paragraphs of
    /// the planned book, straight into the store.
    fn seed_sealed_rows(fx: &Fixture, n: usize) -> Vec<i64> {
        let planned = fx.plan(&fx.plan_args()).expect("plan");
        let conn = rusqlite::Connection::open(&fx.translate_db).expect("connection");
        let leaf = |i: usize| fx.leaves[i].get();
        let unit_of = |leaf: i64| {
            planned
                .segments
                .iter()
                .find(|s| s.span.start_node_id == leaf)
                .map(|s| s.unit_id)
                .expect("planned leaf")
        };
        let mut spans = Vec::new();
        for (leaf, text) in [
            (leaf(0), "Gregor Samsa erwachte."),
            (leaf(2), LONG),
            (leaf(5), "Fuenf."),
            (leaf(6), "Sechs."),
        ] {
            for end in 1..text.chars().count() {
                let prefix: String = text.chars().take(end).collect();
                spans.push((unit_of(leaf), leaf, end, prefix));
            }
        }
        assert!(spans.len() >= n, "not enough spans for {n} rows");
        let mut ids = Vec::new();
        for (unit_id, leaf, end, prefix) in spans.into_iter().take(n) {
            let id: i64 = conn
                .query_row(
                    "INSERT INTO translate_segments (unit_id, start_node_id, start_char_offset, \
                     end_node_id, end_char_offset, source_text_sha, status, final_text, \
                     source_kind, sealed_at, version) VALUES (?1, ?2, 0, ?2, ?3, ?4, 'sealed', \
                     'rendering', 'human', '2026-01-01T00:00:00Z', 2) RETURNING segment_id",
                    rusqlite::params![
                        unit_id,
                        leaf,
                        i64::try_from(end).expect("small"),
                        span_sha256_hex(&prefix)
                    ],
                    |row| row.get(0),
                )
                .expect("insert sealed");
            ids.push(id);
        }
        ids
    }

    #[tokio::test]
    async fn a_full_rebuild_drops_everything_restamps_and_indexes_every_sealed_segment() {
        let fx = Fixture::new();
        let (a, b) = fx.two_sealed().await;
        // A stray row and another model's stamps, as a swap leaves them.
        TmStore::open(&fx.lancedb, 4)
            .await
            .expect("open")
            .append(&[memory_row(99)])
            .await
            .expect("append");
        let store = fx.store();
        store.clear_tm_stamps().expect("clear");
        store
            .reconcile_tm_stamps(&TmStamps {
                embed_model: "other-model".into(),
                ..fx.tm().expected_stamps()
            })
            .expect("stamp");
        assert_eq!(fx.memory_rows().await, 3);

        let result = fx.rebuild(&rebuild_args(None)).await.expect("rebuild");
        assert_eq!(
            (result.removed, result.indexed, result.skipped_drift),
            (3, 2, 0)
        );
        assert_eq!(
            (result.embed_model.as_str(), result.vector_dim),
            ("fake-model", 4)
        );
        assert_eq!(fx.memory_rows().await, 2);
        assert_eq!(
            fx.store().tm_stamps().expect("read"),
            Some(fx.tm().expected_stamps())
        );
        let memory = TmStore::try_open(&fx.lancedb)
            .await
            .expect("probe")
            .expect("memory");
        let hits = memory
            .search(
                &[1.0, 0.0, 0.0, 0.0],
                &bookrack_vectors::TmFilter {
                    target_lang: "zh",
                    source_lang: "und",
                    intake_id: None,
                },
                10,
            )
            .await
            .expect("search");
        let mut ids: Vec<i64> = hits.iter().map(|h| h.row.segment_id).collect();
        ids.sort_unstable();
        assert_eq!(ids, vec![a, b], "the stray row is gone");
        // One audit row, with the counts.
        let conn = rusqlite::Connection::open(&fx.translate_db).expect("connection");
        let (count, payload): (i64, String) = conn
            .query_row(
                "SELECT COUNT(*), MAX(payload_json) FROM translate_audit WHERE action = 'tm_rebuild'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("audit");
        assert_eq!(count, 1);
        let payload: serde_json::Value = serde_json::from_str(&payload).expect("json");
        assert_eq!(payload["removed"], 3);
        assert_eq!(payload["indexed"], 2);
        assert_eq!(payload["args"]["reason"], "model swap");
    }

    #[tokio::test]
    async fn a_scoped_rebuild_touches_only_that_books_rows() {
        let fx = Fixture::new();
        let (a, _) = fx.two_sealed().await;
        let mut elsewhere = memory_row(99);
        elsewhere.intake_id = 2;
        TmStore::try_open(&fx.lancedb)
            .await
            .expect("probe")
            .expect("memory")
            .append(&[elsewhere])
            .await
            .expect("append");
        assert_eq!(fx.memory_rows().await, 3);

        let result = fx.rebuild(&rebuild_args(Some(1))).await.expect("rebuild");
        assert_eq!(
            (result.removed, result.indexed, result.skipped_drift),
            (2, 2, 0)
        );
        assert_eq!(fx.memory_rows().await, 3, "the other book's row survives");
        let memory = TmStore::try_open(&fx.lancedb)
            .await
            .expect("probe")
            .expect("memory");
        let hits = memory
            .search(
                &[1.0, 0.0, 0.0, 0.0],
                &bookrack_vectors::TmFilter {
                    target_lang: "zh",
                    source_lang: "und",
                    intake_id: Some(2),
                },
                10,
            )
            .await
            .expect("search");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].row.segment_id, 99);
        let _ = a;

        let err = fx
            .rebuild(&rebuild_args(Some(0)))
            .await
            .expect_err("not a book id");
        assert!(
            matches!(err, TranslateToolError::InvalidArgument(_)),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn a_scoped_rebuild_refuses_an_unstamped_or_mismatched_memory_before_deleting_anything() {
        let fx = Fixture::new();
        fx.two_sealed().await;
        assert_eq!(fx.memory_rows().await, 2);

        fx.store().clear_tm_stamps().expect("clear");
        let err = fx
            .rebuild(&rebuild_args(Some(1)))
            .await
            .expect_err("unstamped");
        assert!(
            matches!(
                err,
                TranslateToolError::Translate(TranslateError::TmUnstamped)
            ),
            "{err:?}"
        );
        assert_eq!(fx.memory_rows().await, 2, "nothing was deleted");

        fx.store()
            .reconcile_tm_stamps(&TmStamps {
                embed_model: "other-model".into(),
                ..fx.tm().expected_stamps()
            })
            .expect("stamp");
        let err = fx
            .rebuild(&rebuild_args(Some(1)))
            .await
            .expect_err("mismatch");
        assert!(
            matches!(
                err,
                TranslateToolError::Translate(TranslateError::TmStampMismatch { .. })
            ),
            "{err:?}"
        );
        assert_eq!(fx.memory_rows().await, 2, "nothing was deleted");
        assert_eq!(
            fx.store().tm_stamps().expect("read").map(|s| s.embed_model),
            Some("other-model".into()),
            "the stamps were not touched either"
        );
    }

    #[tokio::test]
    async fn a_drifted_segment_is_counted_and_skipped() {
        let fx = Fixture::new();
        let (a, b) = fx.two_sealed().await;
        rusqlite::Connection::open(&fx.translate_db)
            .expect("connection")
            .execute(
                "UPDATE translate_segments SET source_text_sha = 'drifted' WHERE segment_id = ?1",
                [a],
            )
            .expect("tamper");
        let result = fx.rebuild(&rebuild_args(None)).await.expect("rebuild");
        assert_eq!(
            (result.removed, result.indexed, result.skipped_drift),
            (2, 1, 1)
        );
        let memory = TmStore::try_open(&fx.lancedb)
            .await
            .expect("probe")
            .expect("memory");
        let hits = memory
            .search(
                &[1.0, 0.0, 0.0, 0.0],
                &bookrack_vectors::TmFilter {
                    target_lang: "zh",
                    source_lang: "und",
                    intake_id: None,
                },
                10,
            )
            .await
            .expect("search");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].row.segment_id, b);
    }

    #[tokio::test]
    async fn an_embedder_failure_midway_leaves_rows_but_no_stamps_and_every_read_refuses_until_a_full_rebuild()
     {
        let fx = Fixture::new();
        let ids = seed_sealed_rows(&fx, TM_EMBED_BATCH + 2);
        let flaky = Flaky::after(1);
        let tm_flaky = TmContext {
            lancedb_dir: fx.lancedb.clone(),
            embedder: &flaky,
            embed_model: "fake-model",
            dim: 4,
        };
        let err = fx
            .rebuild_with(&tm_flaky, &rebuild_args(None))
            .await
            .expect_err("cut short");
        assert!(matches!(err, TranslateToolError::Embed(_)), "{err:?}");
        assert_eq!(
            fx.memory_rows().await,
            TM_EMBED_BATCH,
            "the first batch stays on disk"
        );
        assert_eq!(
            fx.store().tm_stamps().expect("read"),
            None,
            "nothing certified it"
        );

        // Every read refuses or degrades until a whole rebuild.
        let stored = fx.store().tm_stamps().expect("read");
        let tm = fx.tm();
        let err = crate::translate::tm_search_logic(
            Some(&tm),
            stored.as_ref(),
            &crate::translate::TranslateTmSearchArgs {
                library: None,
                text: "Gregor".into(),
                source_lang: "und".into(),
                target_lang: "zh".into(),
                intake_id_scope: None,
                limit: None,
            },
        )
        .await
        .expect_err("unstamped");
        assert!(
            matches!(
                err,
                TranslateToolError::Translate(TranslateError::TmUnstamped)
            ),
            "{err:?}"
        );
        let catalogs = bookrack_ops::reads::reference::catalogs().expect("catalogs");
        let mut package = crate::translate::fetch_segment_logic(
            Some(&fx.store()),
            &fx.corpus,
            None,
            catalogs,
            None,
            &crate::translate::TranslateFetchSegmentArgs {
                library: None,
                segment_id: Some(ids[0]),
                node_id: None,
                target_lang: None,
                injection_profile: None,
                neighbors: None,
            },
        )
        .expect("fetch")
        .expect("package");
        crate::translate_tm::complete_package_tm(Some(&tm), stored.as_ref(), &mut package).await;
        assert_eq!(package.tm_status, "unavailable");
        let err = fx
            .rebuild(&rebuild_args(Some(1)))
            .await
            .expect_err("a scoped rebuild does not repair it");
        assert!(
            matches!(
                err,
                TranslateToolError::Translate(TranslateError::TmUnstamped)
            ),
            "{err:?}"
        );

        let result = fx
            .rebuild(&rebuild_args(None))
            .await
            .expect("whole rebuild");
        assert_eq!(
            (result.removed, result.indexed, result.skipped_drift),
            (TM_EMBED_BATCH, ids.len(), 0)
        );
        assert_eq!(fx.memory_rows().await, ids.len());
        assert_eq!(
            fx.store().tm_stamps().expect("read"),
            Some(fx.tm().expected_stamps())
        );
    }
}
