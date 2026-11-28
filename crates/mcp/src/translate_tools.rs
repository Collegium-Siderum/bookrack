// SPDX-License-Identifier: Apache-2.0

//! The `translate.*` tools as a table, and the one function that runs a
//! row.
//!
//! [`TRANSLATE_TOOLS`] lists each tool with its description and the
//! schema of its params; the server registers one route per row. A
//! tool answers with its result as JSON text and publishes no output
//! schema. [`run`] resolves the library through the registry, opens the
//! stores the tool needs, and calls the tool's logic in
//! [`crate::translate`] or [`crate::translate_write`].

use std::sync::Arc;

use bookrack_catalog::Catalog;
use bookrack_corpus::Corpus;
use bookrack_ops::error_class;
use bookrack_ops::methods::dispatch::{DispatchError, check_library_named};
use bookrack_ops::methods::params::ParamsError;
use bookrack_ops::methods::{AccessKind, SchemaFn, input_schema};
use bookrack_ops::reads::reference;
use bookrack_ops::registry::LibraryHandle;
use bookrack_ops::write_session::{ChangeSet, Region, SessionRunError};
use bookrack_ops::{Caller, OpsError};
use bookrack_runtime::control::methods::DaemonRegistry;
use bookrack_translate::Translate;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::translate::{self, TranslateToolError};
use crate::{translate_tm, translate_write};

/// One `translate.*` tool as MCP publishes it.
pub struct TranslateTool {
    /// The tool's name.
    pub name: &'static str,
    /// What the tool does to the library, on the storage axis the
    /// library methods declare theirs on: a write runs inside a write
    /// session on its library, a read opens none.
    pub access: AccessKind,
    /// What the tool does, as an MCP client reads it in the tool list.
    pub summary: &'static str,
    /// The schema of its params.
    pub input_schema: SchemaFn,
}

/// The translate tools, in the order MCP registers them.
pub const TRANSLATE_TOOLS: &[TranslateTool] = &[
    TranslateTool {
        name: "translate.fetch_segment",
        access: AccessKind::Read,
        summary: "Fetch everything a translation prompt for one segment needs: the \
                  source text, the unit outline, neighbouring segments, the texts \
                  already recorded, witness pointers, the sealed history of the \
                  unit, glossary hits under the effective injection profile with \
                  the reference entries they cite, and whether to use the glossary \
                  or the clean prompt. Address the segment by `segment_id` from \
                  translate.list_pending, or by the `node_id` of a corpus leaf from \
                  library.search, library.context_window or library.show_toc \
                  together with the `target_lang` it was planned into: the package \
                  is then the first segment covering that leaf in document order \
                  and `matching_segments` lists every segment covering it, so a \
                  leaf cut into several segments is fetched one by one. A leaf whose \
                  section is not planned is refused with the translate.plan call \
                  that would cover it; fetch_segment never plans. \
                  `injection_profile` overrides the unit's profile for this call \
                  only; `neighbors` (0..=5, default 1) is the number of adjacent \
                  segments on each side. `tm_hits` carries \
                  the nearest sealed segments of the same language pair, this one \
                  excluded, and `tm_status` says whether the translation memory was \
                  consulted (`ok`), is `absent`, or was `unavailable`. By \
                  segment_id, returns null when no such segment exists or the \
                  library has no translation data.",
        input_schema: input_schema::<translate::TranslateFetchSegmentArgs>,
    },
    TranslateTool {
        name: "translate.tm_search",
        access: AccessKind::Read,
        summary: "Search the translation memory for sealed segments whose source \
                  resembles `text` in the same language pair (`source_lang` to \
                  `target_lang`). `score` is cosine similarity weighted by \
                  `source_kind`, so a person's rendering ranks above a machine's; \
                  `intake_id_scope` confines hits to one book; `limit` is clamped to \
                  1..=50 (default 10). A library nobody has sealed into answers an \
                  empty list; a memory built with another embedding model is refused \
                  until translate.tm_rebuild runs.",
        input_schema: input_schema::<translate::TranslateTmSearchArgs>,
    },
    TranslateTool {
        name: "translate.list_pending",
        access: AccessKind::Read,
        summary: "List the units of one book (`intake_id`) and target language that \
                  still carry draft or proposed segments, in unit order, each with \
                  its pending segment ids and counts, plus totals over the whole \
                  book. An empty list means the translation is complete; a library \
                  with no translation data answers an empty list with zero totals.",
        input_schema: input_schema::<translate::TranslateListPendingArgs>,
    },
    TranslateTool {
        name: "translate.plan",
        access: AccessKind::Write,
        summary: "Plan the translation of one book (`intake_id`) into `target_lang`: one \
                  unit per chapter or section that directly holds text, one segment per \
                  paragraph, heading, footnote or caption; quotations and poems stay \
                  whole; formulas, code and tables are skipped and listed with the reason. \
                  A paragraph longer than the threshold (`max_chars`; by default 1200 \
                  chars for Latin and 600 for CJK text) is cut at sentence boundaries. \
                  `chapter_node_id` narrows the plan to one subtree; `witnesses` anchors \
                  other books on the planned units. Idempotent: existing units and \
                  segments come back marked `existed` and are never re-sliced. Creates the \
                  translation store when the library has none. Records one audit row \
                  carrying `reason`.",
        input_schema: input_schema::<translate_write::TranslatePlanArgs>,
    },
    TranslateTool {
        name: "translate.resegment",
        access: AccessKind::Write,
        summary: "Replace the virgin segments of one unit (`unit_id`), those never \
                  proposed, imported or re-sliced, with `new_spans`: each a start leaf \
                  and char offset and an end leaf and char offset over the unit's own \
                  leaves, start inclusive and end exclusive. Merge adjacent short \
                  paragraphs into one span, or split one differently. Segments that carry \
                  work stay and no new span may touch their leaves. Records one audit \
                  row carrying `reason`.",
        input_schema: input_schema::<translate_write::TranslateResegmentArgs>,
    },
    TranslateTool {
        name: "translate.propose",
        access: AccessKind::Write,
        summary: "Record one stage of a translation on a segment: `draft` with `text`, \
                  `reflection` with `notes` (free text or a review-note JSON array, plus \
                  an optional revised `text`), or `final` with `text`, which moves the \
                  segment to proposed. Pass the `current_version` from \
                  translate.fetch_segment as `expected_version`; a segment that has moved \
                  on refuses the write. `rationale` is required and lands on the audit \
                  row with `cost_tokens`.",
        input_schema: input_schema::<translate_write::TranslateProposeArgs>,
    },
    TranslateTool {
        name: "translate.seal",
        access: AccessKind::Write,
        summary: "Lock the final text of a proposed segment. `source_kind` names where the \
                  text came from (`human`, `llm-draft`, `llm-reflected`, `edited`, \
                  `imported`) and is derived from the segment's history when absent; \
                  `actor_kind_override: \"human\"` records that a person approved it. \
                  Pass the `current_version` as `expected_version`. Records one audit row \
                  carrying `rationale` and `cost_tokens`. Embeds the source text and \
                  indexes the sealed segment in the translation memory, so the embed \
                  backend must be reachable; `tm_indexed` in the receipt says whether \
                  the memory took the row.",
        input_schema: input_schema::<translate_write::TranslateSealArgs>,
    },
    TranslateTool {
        name: "translate.import",
        access: AccessKind::Write,
        summary: "Fill the empty draft segments of one unit (`unit_id`) with an existing \
                  translation, one `fills` entry per segment, aligned by the caller. \
                  Each filled segment becomes proposed with `source_kind: imported` and \
                  reads as review work. All or nothing: a segment that already carries \
                  text refuses the whole batch. Records one audit row carrying `reason`.",
        input_schema: input_schema::<translate_write::TranslateImportArgs>,
    },
    TranslateTool {
        name: "translate.tm_rebuild",
        access: AccessKind::Write,
        summary: "Rebuild the translation memory from every sealed segment of the \
                  library, or of one book with `intake_id`: drop the existing rows, \
                  embed each sealed segment's source text with the library's embedding \
                  model, and stamp the memory. Run it after switching the embedding \
                  model, or once to index segments sealed before the memory existed. \
                  A rebuild of one book requires a memory already stamped by this \
                  build; a rebuild cut short leaves an unstamped memory that every \
                  read refuses until a whole rebuild runs. Records one audit row \
                  carrying `reason`.",
        input_schema: input_schema::<translate_write::TranslateTmRebuildArgs>,
    },
    TranslateTool {
        name: "translate.glossary_propose",
        access: AccessKind::Write,
        summary: "Propose to the glossary. `mode: create_term` records a new source term \
                  (`scope`, `scope_ref`, `source_lang`, `source_term`, `term_kind`) with \
                  its first rendering into `target_lang` (`target_term`, absent for a \
                  do-not-translate verdict; `faction`, `translator`, `citation`, \
                  `authority_ref`), made active and primary; a term already on that key is \
                  named as `existing_term_id` instead. `mode: add_translation` adds a \
                  candidate rendering to `term_id`; an identical one already recorded is \
                  named as `existing_translation_id`. `mode: set_primary` makes \
                  `translation_id` the primary rendering of `term_id`. The reply lists \
                  the term's renderings afterwards. `rationale` is required and lands on \
                  the audit row.",
        input_schema: input_schema::<translate_write::TranslateGlossaryProposeArgs>,
    },
];

/// Why a translate tool call failed: before it reached the tool's
/// logic, as the method dispatcher judges such a failure, or inside it.
#[derive(Debug)]
pub(crate) enum TranslateCallError {
    /// Malformed params, a library the registry does not serve, or a
    /// reply that did not serialize.
    Dispatch(DispatchError),
    /// The tool's own failure.
    Tool(TranslateToolError),
}

impl<E: Into<TranslateToolError>> From<E> for TranslateCallError {
    fn from(e: E) -> Self {
        TranslateCallError::Tool(e.into())
    }
}

type CallResult<T> = Result<T, TranslateCallError>;

/// The library handle type the daemon's registry serves.
type Handle = Arc<LibraryHandle<bookrack_embed::OllamaEmbedClient>>;

fn judged(classified: error_class::ClassifiedError) -> TranslateCallError {
    TranslateCallError::Dispatch(DispatchError::Judged(classified))
}

fn parse<T: DeserializeOwned>(name: &'static str, params: Value) -> CallResult<T> {
    serde_json::from_value(params).map_err(|e| {
        TranslateCallError::Dispatch(DispatchError::Judged(error_class::from_params(
            &ParamsError::Malformed {
                method: name,
                message: format!("{e}"),
            },
        )))
    })
}

fn resolve(registry: &DaemonRegistry, library: &str) -> CallResult<Handle> {
    registry.get(library).map_err(|e| {
        TranslateCallError::Dispatch(DispatchError::Judged(error_class::from_registry(&e)))
    })
}

fn text<T: Serialize>(value: &T) -> CallResult<String> {
    serde_json::to_string(value).map_err(|e| {
        TranslateCallError::Dispatch(DispatchError::Judged(error_class::from_server_fault(&e)))
    })
}

/// Run `write` inside a write session on `handle`, attributed to
/// [`Caller::mcp`]. While another session holds the write mutex the
/// call is refused as busy and `write` does not run. A translate write
/// changes nothing a `library.changed` subscriber reads, so the session
/// announces no library.
async fn in_session<F>(registry: &DaemonRegistry, handle: &Handle, write: F) -> CallResult<String>
where
    F: AsyncFnOnce(&Handle, &translate_write::WriteContext<'_>) -> CallResult<String>
        + Send
        + 'static,
{
    let session = registry
        .begin_write(handle, Region::Library, Caller::mcp())
        .map_err(|busy| judged(error_class::from_ops(&OpsError::WriteBusy(busy))))?;
    session
        .run_blocking(async move |s| {
            let now = chrono::Utc::now().to_rfc3339();
            let ctx = translate_write::WriteContext {
                caller: s.caller(),
                now: &now,
            };
            let answer = write(s.handle(), &ctx).await?;
            Ok((answer, ChangeSet::unchanged()))
        })
        .await
        .map_err(|e| match e {
            SessionRunError::Op(e) => e,
            SessionRunError::RefreshStore(e) => judged(error_class::from_server_fault(&e)),
            SessionRunError::Join(e) => judged(error_class::from_server_fault(&e)),
        })
}

fn open_translate(handle: &Handle) -> CallResult<Translate> {
    Ok(Translate::open(&handle.ops().translate_db_path())?)
}

fn open_corpus(handle: &Handle) -> CallResult<Corpus> {
    Ok(Corpus::open_read_only(handle.ops().corpus_db())?)
}

/// Run `tool` for a call carrying `params` and return its answer as
/// JSON text. A call naming no library is refused before anything else
/// is read off its params, in the method dispatcher's words. A read is
/// attributed to nobody; a write runs in a write session attributed to
/// [`Caller::mcp`].
pub(crate) async fn run(
    registry: &DaemonRegistry,
    tool: &'static TranslateTool,
    params: Value,
) -> CallResult<String> {
    check_library_named(registry, tool.name, "library", Some(&params))
        .map_err(TranslateCallError::Dispatch)?;
    match tool.name {
        "translate.fetch_segment" => {
            let args: translate::TranslateFetchSegmentArgs = parse(tool.name, params)?;
            let handle = resolve(registry, &args.library)?;
            let ops = handle.ops();
            // The stores are released before the memory is consulted:
            // that lookup awaits the embedder, and the handles are not
            // `Sync`.
            let (mut package, stored_stamps) = {
                let translate_store = translate::probe_translate(&ops.translate_db_path())?;
                let corpus = Corpus::open_read_only(ops.corpus_db())?;
                let refs = translate::probe_refs(&ops.reference_db_path())?;
                let catalogs = reference::catalogs()?;
                let catalog = Catalog::open_read_only(ops.catalog_db())?;
                let package = translate::fetch_segment_logic(
                    translate_store.as_ref(),
                    &corpus,
                    refs.as_ref(),
                    catalogs,
                    Some(&catalog),
                    &args,
                )?;
                let stored_stamps = match &translate_store {
                    Some(store) => store.tm_stamps()?,
                    None => None,
                };
                (package, stored_stamps)
            };
            if let Some(package) = package.as_mut() {
                let tm = translate_tm::tm_context(ops).ok();
                translate_tm::complete_package_tm(tm.as_ref(), stored_stamps.as_ref(), package)
                    .await;
            }
            text(&package)
        }
        "translate.tm_search" => {
            let args: translate::TranslateTmSearchArgs = parse(tool.name, params)?;
            let handle = resolve(registry, &args.library)?;
            let ops = handle.ops();
            let stored_stamps = {
                let translate_store = translate::probe_translate(&ops.translate_db_path())?;
                match &translate_store {
                    Some(store) => store.tm_stamps()?,
                    None => None,
                }
            };
            let tm = translate_tm::tm_context(ops).ok();
            text(&translate::tm_search_logic(tm.as_ref(), stored_stamps.as_ref(), &args).await?)
        }
        "translate.list_pending" => {
            let args: translate::TranslateListPendingArgs = parse(tool.name, params)?;
            let handle = resolve(registry, &args.library)?;
            let translate_store = translate::probe_translate(&handle.ops().translate_db_path())?;
            text(&translate::list_pending_logic(
                translate_store.as_ref(),
                &args,
            )?)
        }
        "translate.plan" => {
            let args: translate_write::TranslatePlanArgs = parse(tool.name, params)?;
            let handle = resolve(registry, &args.library)?;
            in_session(registry, &handle, async move |handle, ctx| {
                let translate = open_translate(handle)?;
                let corpus = open_corpus(handle)?;
                text(&translate_write::plan_logic(
                    &translate, &corpus, ctx, &args,
                )?)
            })
            .await
        }
        "translate.resegment" => {
            let args: translate_write::TranslateResegmentArgs = parse(tool.name, params)?;
            let handle = resolve(registry, &args.library)?;
            in_session(registry, &handle, async move |handle, ctx| {
                let translate = open_translate(handle)?;
                let corpus = open_corpus(handle)?;
                text(&translate_write::resegment_logic(
                    &translate, &corpus, ctx, &args,
                )?)
            })
            .await
        }
        "translate.propose" => {
            let args: translate_write::TranslateProposeArgs = parse(tool.name, params)?;
            let handle = resolve(registry, &args.library)?;
            in_session(registry, &handle, async move |handle, ctx| {
                let translate = open_translate(handle)?;
                text(&translate_write::propose_logic(&translate, ctx, &args)?)
            })
            .await
        }
        "translate.seal" => {
            let args: translate_write::TranslateSealArgs = parse(tool.name, params)?;
            let handle = resolve(registry, &args.library)?;
            in_session(registry, &handle, async move |handle, ctx| {
                let translate = open_translate(handle)?;
                let ops = handle.ops();
                let tm = translate_tm::tm_context(ops)?;
                // The corpus and catalog are released before the
                // embedder is awaited; the translation store travels
                // into the seal.
                let plan = {
                    let corpus = open_corpus(handle)?;
                    let catalog = Catalog::open_read_only(ops.catalog_db())?;
                    translate_write::seal_prepare(&translate, &corpus, Some(&catalog), ctx, &args)?
                };
                text(&translate_write::seal_logic(translate, plan, &tm, ctx, &args).await?)
            })
            .await
        }
        "translate.import" => {
            let args: translate_write::TranslateImportArgs = parse(tool.name, params)?;
            let handle = resolve(registry, &args.library)?;
            in_session(registry, &handle, async move |handle, ctx| {
                let translate = open_translate(handle)?;
                text(&translate_write::import_logic(&translate, ctx, &args)?)
            })
            .await
        }
        "translate.tm_rebuild" => {
            let args: translate_write::TranslateTmRebuildArgs = parse(tool.name, params)?;
            let handle = resolve(registry, &args.library)?;
            in_session(registry, &handle, async move |handle, ctx| {
                let translate = open_translate(handle)?;
                let ops = handle.ops();
                let tm = translate_tm::tm_context(ops)?;
                let plan = {
                    let corpus = open_corpus(handle)?;
                    let catalog = Catalog::open_read_only(ops.catalog_db())?;
                    translate_write::tm_rebuild_prepare(&translate, &corpus, Some(&catalog), &args)?
                };
                text(&translate_write::tm_rebuild_logic(translate, plan, &tm, ctx, &args).await?)
            })
            .await
        }
        "translate.glossary_propose" => {
            let args: translate_write::TranslateGlossaryProposeArgs = parse(tool.name, params)?;
            let handle = resolve(registry, &args.library)?;
            in_session(registry, &handle, async move |handle, ctx| {
                let translate = open_translate(handle)?;
                text(&translate_write::glossary_propose_logic(
                    &translate, ctx, &args,
                )?)
            })
            .await
        }
        other => Err(TranslateToolError::InvalidArgument(format!(
            "`{other}` is listed as a translate tool and has no body"
        ))
        .into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_table_lists_ten_distinct_translate_tools() {
        let mut names: Vec<&str> = TRANSLATE_TOOLS.iter().map(|tool| tool.name).collect();
        assert_eq!(names.len(), 10);
        assert!(names.iter().all(|name| name.starts_with("translate.")));
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), 10, "a tool name is listed twice");
    }
}
