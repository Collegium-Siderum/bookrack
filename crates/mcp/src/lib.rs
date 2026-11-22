// SPDX-License-Identifier: Apache-2.0

//! bookrack MCP server: exposes the shared ops layer to agent clients
//! over streamable HTTP.
//!
//! The server is a thin shell. It holds the warm [`LibraryRegistry`]
//! behind an `Arc` and routes every tool call through it — the
//! tool's `library` selector picks the target handle; absent, the
//! registry routes the call as it does one naming no library — the
//! default when it is mounted, else the only mounted library, else a
//! refusal. The library read and write tools reach the stores through
//! `bookrack-ops`; the reference and translation tools open their own
//! stores per call.

use std::sync::{Arc, Mutex};
use std::time::Instant;

use axum::response::sse::{Event, KeepAlive, Sse};
use bookrack_core::queue::{JobState, QueueState};
use bookrack_core::{DaemonIdentity, ItemKind, KindedNodeId, NodeId, Problem};
use bookrack_embed::OllamaEmbedClient;
use bookrack_obs::{LogEvent, LogStreamHandle};
use bookrack_ops::dto::{
    BookFilter, MetadataFilter, PaperFilter, UnknownFilterValue, parse_statuses,
};
use bookrack_ops::reads::info::LibraryInfoContext;
use bookrack_ops::registry::{LibraryHandle, LibraryRegistry};
use bookrack_ops::{Caller, OpsError, SearchOptions, reads, with_caller_override, writes};
use bookrack_runtime::control::events::EventStreamHandle;
use bookrack_translate::Translate;
use eyre::WrapErr;
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::*;
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
};
use rmcp::{ErrorData, ServerHandler, schemars, tool, tool_handler, tool_router};

mod error_map;
mod reference;
mod translate;
mod translate_tm;
mod translate_write;
use error_map::{
    internal_message, invalid_params_err, invalid_params_message, ops_error_to_mcp,
    reference_error_to_mcp, reference_lookup_error_to_mcp, registry_err, report_to_mcp,
    respond_with, translate_error_to_mcp, unknown_filter_value_to_mcp,
};
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;
use tokio_stream::wrappers::BroadcastStream;
use tokio_stream::{Stream, StreamExt};

/// Arguments for the `library.search` tool.
// Parallel implementation: frontend-param-mirror.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SearchArgs {
    /// The natural-language query to search the library for.
    pub query: String,
    /// Maximum number of passages to return. Defaults to the server's
    /// configured top-k when omitted.
    pub top_k: Option<usize>,
    /// Force a brute-force scan, ignoring any ANN index. Useful for
    /// ground-truth checks.
    #[serde(default)]
    pub bypass_index: bool,
    /// Override the IVF probe count for this query only. Higher values
    /// trade latency for recall; the persisted meta default applies when
    /// omitted.
    #[serde(default)]
    pub nprobes: Option<usize>,
    /// Override the IVF-PQ refinement multiplier for this query only.
    /// The persisted meta default applies when omitted.
    #[serde(default)]
    pub refine_factor: Option<u32>,
    /// Library short name from the registry. Omit to let the daemon
    /// route the call: the registry default when it is mounted, else
    /// the only mounted library; otherwise the call is refused.
    #[serde(default)]
    pub library: Option<String>,
    /// Which side of the library to search: `"book"` (the default —
    /// existing behaviour), `"paper"` (only the paper-side store),
    /// or `"all"` (both stores, merged by ascending distance).
    #[serde(default)]
    pub kind: Option<String>,
    /// Catalog intake ids of books whose passages must not be returned.
    /// Omit or pass an empty list to filter nothing. Applies to `kind`
    /// `"book"` and `"all"`; passing it with `kind="paper"` is an
    /// error, since the two id name spaces are unrelated. Ids that name
    /// no book simply exclude nothing. `library.search_in_book` takes
    /// no exclusions — recall is already confined to one book there.
    #[serde(default)]
    pub exclude_book_intake_ids: Vec<i64>,
    /// Catalog intake ids of papers whose passages must not be
    /// returned. The paper-side mirror of `exclude_book_intake_ids`:
    /// applies to `kind` `"paper"` and `"all"`, and passing it with
    /// `kind="book"` is an error.
    #[serde(default)]
    pub exclude_paper_intake_ids: Vec<i64>,
}

/// Arguments for the `library.search_in_book` tool.
// Parallel implementation: frontend-param-mirror.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SearchInBookArgs {
    /// Catalog intake id of the book to confine recall to.
    pub intake_id: i64,
    /// The natural-language query.
    pub query: String,
    /// Maximum number of passages to return.
    pub top_k: Option<usize>,
    /// Force a brute-force scan, ignoring any ANN index.
    #[serde(default)]
    pub bypass_index: bool,
    /// Override the IVF probe count for this query only.
    #[serde(default)]
    pub nprobes: Option<usize>,
    /// Override the IVF-PQ refinement multiplier for this query only.
    #[serde(default)]
    pub refine_factor: Option<u32>,
    /// Library short name from the registry. Omit to let the daemon
    /// route the call: the registry default when it is mounted, else
    /// the only mounted library; otherwise the call is refused.
    #[serde(default)]
    pub library: Option<String>,
}

impl SearchArgs {
    /// The side of the library to dispatch to, with the exclusion lists
    /// checked against it: naming the other side's ids is refused as
    /// invalid params rather than silently ignored. An unrecognized
    /// kind passes through here and is rejected by the dispatch itself.
    fn checked_kind(&self) -> Result<&str, ErrorData> {
        let kind = self.kind.as_deref().unwrap_or("book");
        reads::search::validate_exclusions(
            kind,
            &self.exclude_book_intake_ids,
            &self.exclude_paper_intake_ids,
        )
        .map_err(|e| invalid_params_err(&e))?;
        Ok(kind)
    }

    /// Project the override fields onto the underlying [`SearchOptions`]
    /// struct the ops layer consumes, excluding the books named by
    /// `exclude` — the ids of whichever side this call dispatches to.
    fn overrides_excluding(&self, exclude: &[i64]) -> SearchOptions {
        SearchOptions {
            bypass_index: self.bypass_index,
            nprobes: self.nprobes,
            refine_factor: self.refine_factor,
            exclude_partitions: reads::search::exclusions_to_partitions(exclude),
        }
    }
}

impl SearchInBookArgs {
    /// Project the override fields onto the underlying [`SearchOptions`]
    /// struct the ops layer consumes.
    fn overrides(&self) -> SearchOptions {
        SearchOptions {
            bypass_index: self.bypass_index,
            nprobes: self.nprobes,
            refine_factor: self.refine_factor,
            // A search already confined to one book has nothing to
            // exclude, so this tool carries no exclusion fields.
            exclude_partitions: Vec::new(),
        }
    }
}

/// Arguments for the `library.list_books` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ListBooksArgs {
    /// Maximum number of books in this page. Server-side cap applies.
    #[serde(default)]
    pub limit: Option<u32>,
    /// Number of leading rows to skip.
    #[serde(default)]
    pub offset: Option<u32>,
    /// Library short name from the registry. Omit to let the daemon
    /// route the call: the registry default when it is mounted, else
    /// the only mounted library; otherwise the call is refused.
    #[serde(default)]
    pub library: Option<String>,
}

/// Arguments for the `library.find_books` tool.
// Parallel implementation: frontend-param-mirror.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct FindBooksArgs {
    /// Substring match against the book title as reported, i.e. with
    /// the curator's corrections applied.
    #[serde(default)]
    pub title_substring: Option<String>,
    /// Exact-equality match against a contributor name.
    #[serde(default)]
    pub contributor_name: Option<String>,
    /// Restrict the contributor filter to one role (`author` /
    /// `translator` / `editor` / `other`). Only takes effect with
    /// `contributor_name`.
    #[serde(default)]
    pub contributor_role: Option<String>,
    /// Exact-equality match against the file format (`epub`, `pdf`,
    /// `rule-text`, ...).
    #[serde(default)]
    pub format: Option<String>,
    /// Match books whose lifecycle status is one of these, named as
    /// they are reported in a row's `status`: `pending`, `extracted`,
    /// `dedup_hold`, `embedded`, `aborted`, `needs_ocr`. Only an
    /// `embedded` book has vectors, so only an `embedded` book can be
    /// recalled by the search tools. An unrecognised name is refused
    /// rather than dropped.
    #[serde(default)]
    pub statuses: Option<Vec<String>>,
    /// Match books carrying at least one of these category tags. An
    /// empty list, like an absent one, imposes no category filter. The
    /// tags a library carries are listed by `library.categories`; a tag
    /// not listed there matches nothing.
    #[serde(default)]
    pub categories: Option<Vec<String>>,
    /// Match books whose reported language is one of these, compared
    /// as text against the value the row carries (`de`, `en`, ...).
    /// The pipeline does not normalise the tag, so match what
    /// `show_book` reports.
    #[serde(default)]
    pub language: Option<Vec<String>>,
    /// When true, match only scan sources the library holds no text
    /// for: a `needs_ocr` book with no book derived from it that was
    /// ingested. Each row then carries an `awaiting_text` object with
    /// the path of the scan, its SHA-256, its page count, and why its
    /// text layer was rejected. `statuses: ["needs_ocr"]` alone also
    /// lists the scans whose text is already in the library.
    #[serde(default)]
    pub awaiting_text: Option<bool>,
    /// Maximum number of books in this page.
    #[serde(default)]
    pub limit: Option<u32>,
    /// Number of leading rows to skip.
    #[serde(default)]
    pub offset: Option<u32>,
    /// Library short name from the registry. Omit to let the daemon
    /// route the call: the registry default when it is mounted, else
    /// the only mounted library; otherwise the call is refused.
    #[serde(default)]
    pub library: Option<String>,
}

/// Arguments for the tools that address one book by intake id.
// Parallel implementation: frontend-param-mirror.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct BookIdArgs {
    /// Catalog intake id of the book.
    pub intake_id: i64,
    /// Library short name from the registry. Omit to let the daemon
    /// route the call: the registry default when it is mounted, else
    /// the only mounted library; otherwise the call is refused.
    #[serde(default)]
    pub library: Option<String>,
}

/// Arguments for the `library.show_toc` and `library.show_paper_toc`
/// tools.
// Parallel implementation: frontend-param-mirror.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ShowTocArgs {
    /// Catalog intake id of the book or paper.
    pub intake_id: i64,
    /// Number of leading TOC entries to skip. Pass a previous
    /// response's `next_offset` here to read the following page.
    #[serde(default)]
    pub offset: Option<u32>,
    /// Maximum TOC entries in this page. Defaults to and is clamped
    /// by the server-side cap (2000); around 200 keeps responses
    /// small.
    #[serde(default)]
    pub limit: Option<u32>,
    /// Return slim entries carrying only node_id, title, and depth —
    /// the cheap way to scan a book's structure. The node_id feeds
    /// library.read_span.
    #[serde(default)]
    pub titles_only: bool,
    /// Keep only entries at depth <= max_depth. The book root is
    /// depth 0, so 1 keeps the root plus its top-level divisions.
    #[serde(default)]
    pub max_depth: Option<i64>,
    /// Keep only entries whose title contains this substring,
    /// ignoring ASCII case. The cheap way to locate one chapter or
    /// section by name.
    #[serde(default)]
    pub title_substring: Option<String>,
    /// Library short name from the registry. Omit to let the daemon
    /// route the call: the registry default when it is mounted, else
    /// the only mounted library; otherwise the call is refused.
    #[serde(default)]
    pub library: Option<String>,
}

impl ShowTocArgs {
    /// Project the pagination, projection, and filter fields onto the
    /// ops-side args struct.
    fn toc_args(&self) -> bookrack_ops::dto::ShowTocArgs {
        bookrack_ops::dto::ShowTocArgs {
            offset: self.offset.unwrap_or(0),
            limit: self.limit,
            titles_only: self.titles_only,
            max_depth: self.max_depth,
            title_substring: self.title_substring.clone(),
        }
    }
}

/// Arguments for the `library.list_papers` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ListPapersArgs {
    /// Maximum number of papers in this page. Server-side cap applies.
    #[serde(default)]
    pub limit: Option<u32>,
    /// Number of leading rows to skip.
    #[serde(default)]
    pub offset: Option<u32>,
    /// Library short name from the registry. Omit to let the daemon
    /// route the call: the registry default when it is mounted, else
    /// the only mounted library; otherwise the call is refused.
    #[serde(default)]
    pub library: Option<String>,
}

/// Arguments for the `library.find_papers` tool.
// Parallel implementation: frontend-param-mirror.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct FindPapersArgs {
    /// Substring match against the paper title as reported, i.e. with
    /// the curator's corrections applied. The three bibliographic
    /// filters below read the same layer.
    #[serde(default)]
    pub title_substring: Option<String>,
    /// Exact-equality match against a contributor name.
    #[serde(default)]
    pub contributor_name: Option<String>,
    /// Restrict the contributor filter to one role (`author` /
    /// `translator` / `editor` / `other`). Only takes effect with
    /// `contributor_name`.
    #[serde(default)]
    pub contributor_role: Option<String>,
    /// Match papers whose lifecycle status is one of these, named as
    /// they are reported in a row's `status`: `pending`, `extracted`,
    /// `embedded`. Only an `embedded` paper has vectors, so only an
    /// `embedded` paper can be recalled by the search tools. The book
    /// pipeline's three further states are not reachable here and are
    /// refused, as is an unrecognised name.
    #[serde(default)]
    pub statuses: Option<Vec<String>>,
    /// Match papers whose reported language is one of these, compared
    /// as text against the value the row carries (`de`, `en`, ...).
    /// The pipeline does not normalise the tag, so match what
    /// `show_paper` reports.
    #[serde(default)]
    pub language: Option<Vec<String>>,
    /// Exact-equality match against the reported year.
    #[serde(default)]
    pub year: Option<String>,
    /// Substring match against the reported container title (journal,
    /// proceedings, ...).
    #[serde(default)]
    pub venue_substring: Option<String>,
    /// Exact-equality match against the reported DOI.
    #[serde(default)]
    pub doi: Option<String>,
    /// Maximum number of papers in this page.
    #[serde(default)]
    pub limit: Option<u32>,
    /// Number of leading rows to skip.
    #[serde(default)]
    pub offset: Option<u32>,
    /// Library short name from the registry. Omit to let the daemon
    /// route the call: the registry default when it is mounted, else
    /// the only mounted library; otherwise the call is refused.
    #[serde(default)]
    pub library: Option<String>,
}

/// Arguments for the tools that address one paper by intake id.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct PaperIdArgs {
    /// Catalog intake id of the paper.
    pub intake_id: i64,
    /// Library short name from the registry. Omit to let the daemon
    /// route the call: the registry default when it is mounted, else
    /// the only mounted library; otherwise the call is refused.
    #[serde(default)]
    pub library: Option<String>,
}

/// Arguments for the `library.search_in_paper` tool.
// Parallel implementation: frontend-param-mirror.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SearchInPaperArgs {
    /// Catalog intake id of the paper to confine recall to.
    pub intake_id: i64,
    /// The natural-language query.
    pub query: String,
    /// Maximum number of passages to return.
    pub top_k: Option<usize>,
    /// Force a brute-force scan, ignoring any ANN index.
    #[serde(default)]
    pub bypass_index: bool,
    /// Override the IVF probe count for this query only.
    #[serde(default)]
    pub nprobes: Option<usize>,
    /// Override the IVF-PQ refinement multiplier for this query only.
    #[serde(default)]
    pub refine_factor: Option<u32>,
    /// Library short name from the registry. Omit to let the daemon
    /// route the call: the registry default when it is mounted, else
    /// the only mounted library; otherwise the call is refused.
    #[serde(default)]
    pub library: Option<String>,
}

impl SearchInPaperArgs {
    /// Project the override fields onto the underlying [`SearchOptions`]
    /// struct the ops layer consumes.
    fn overrides(&self) -> SearchOptions {
        SearchOptions {
            bypass_index: self.bypass_index,
            nprobes: self.nprobes,
            refine_factor: self.refine_factor,
            exclude_partitions: Vec::new(),
        }
    }
}

/// Arguments for the `library.read_context` tool.
// Parallel implementation: frontend-param-mirror.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ReadContextArgs {
    /// Corpus node id of the anchor leaf — take it from a search
    /// citation's `start_node_id` or from a passage of a previous
    /// read.
    pub node_id: i64,
    /// Which pipeline the anchor node belongs to (`book` for ingest,
    /// `paper` for glean). Defaults to `book` via
    /// [`ItemKind::default`] so existing callers stay green; pass
    /// `paper` to read context from the papers corpus.
    #[serde(default)]
    #[schemars(with = "String")]
    pub kind: ItemKind,
    /// Number of leaves to include before the anchor. Defaults to 3;
    /// clamped server-side.
    #[serde(default)]
    pub before: Option<u32>,
    /// Number of leaves to include after the anchor. Defaults to 3;
    /// clamped server-side.
    #[serde(default)]
    pub after: Option<u32>,
    /// Library short name from the registry. Omit to let the daemon
    /// route the call: the registry default when it is mounted, else
    /// the only mounted library; otherwise the call is refused. Unrelated to `kind`.
    #[serde(default)]
    pub library: Option<String>,
}

/// Arguments for the `library.read_span` tool.
// Parallel implementation: frontend-param-mirror.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ReadSpanArgs {
    /// Corpus node id of the organizing node (chapter, section, ...)
    /// to read — take it from `library.show_toc`.
    pub node_id: i64,
    /// Which pipeline the target node belongs to (`book` for ingest,
    /// `paper` for glean). Defaults to `book` via
    /// [`ItemKind::default`] so existing callers stay green; pass
    /// `paper` to read from the papers corpus.
    #[serde(default)]
    #[schemars(with = "String")]
    pub kind: ItemKind,
    /// Resume cursor: the `next_offset` of the previous page. Omit to
    /// read from the span's start.
    #[serde(default)]
    pub start_after: Option<i64>,
    /// Library short name from the registry. Omit to let the daemon
    /// route the call: the registry default when it is mounted, else
    /// the only mounted library; otherwise the call is refused. Unrelated to `kind`.
    #[serde(default)]
    pub library: Option<String>,
}

/// Arguments shared by `library.list_metadata` and
/// `library.list_pending_reviews`. Identical field set — the two tools
/// differ only in which catalog rows they include.
// Parallel implementation: frontend-param-mirror.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct MetadataPageArgs {
    /// Substring match against the title as extraction and enrichment
    /// wrote it, before any correction — the layer a review pass asks
    /// about. To search the titles rows report, use
    /// `library.find_books`.
    #[serde(default)]
    pub title_substring: Option<String>,
    /// Match the audit's row-level confidence against this set:
    /// `low`, `medium`, `high`. An unrecognised name is refused rather
    /// than dropped.
    #[serde(default)]
    pub confidence_in: Option<Vec<String>>,
    /// Match the review status against this set: `pending`,
    /// `approved`, `acknowledged`, `rejected`. A book never reviewed
    /// counts as `pending`. An unrecognised name is refused rather
    /// than dropped.
    #[serde(default)]
    pub review_status_in: Option<Vec<String>>,
    /// Maximum number of rows in this page.
    #[serde(default)]
    pub limit: Option<u32>,
    /// Number of leading rows to skip.
    #[serde(default)]
    pub offset: Option<u32>,
    /// Library short name from the registry. Omit to let the daemon
    /// route the call: the registry default when it is mounted, else
    /// the only mounted library; otherwise the call is refused.
    #[serde(default)]
    pub library: Option<String>,
}

/// Arguments for `library.stats` and `library.categories`. Carries only
/// the library selector; the tools themselves accept no other inputs.
// Parallel implementation: frontend-param-mirror.
#[derive(Debug, Deserialize, schemars::JsonSchema, Default)]
pub struct LibraryOnlyArgs {
    /// Library short name from the registry. Omit to let the daemon
    /// route the call: the registry default when it is mounted, else
    /// the only mounted library; otherwise the call is refused.
    #[serde(default)]
    pub library: Option<String>,
}

/// Arguments for `session.info`. The tool takes no inputs.
#[derive(Debug, Deserialize, schemars::JsonSchema, Default)]
pub struct SessionInfoArgs {}

/// Response shape returned by `session.info`.
#[derive(Debug, Serialize, schemars::JsonSchema)]
pub struct SessionInfoResult {
    /// A UUIDv7 the daemon drew when it started; distinct for every
    /// start.
    pub instance_id: String,
    /// `bookrack` workspace version the daemon was built from.
    pub version: String,
    /// The daemon's process id.
    pub pid: u32,
    /// The runtime directory holding the daemon's session lock.
    pub runtime_dir: String,
    /// The control-plane endpoint the daemon answers on, when it has
    /// one.
    pub control_sock: Option<String>,
    /// When the daemon entered service, RFC 3339.
    pub started_at: String,
    /// Wall-clock seconds since the daemon started.
    pub uptime_seconds: u64,
    /// Every library this session has mounted, one row each, sorted by
    /// name.
    pub libraries: Vec<SessionLibrary>,
    /// Name of the row in `libraries` marked `default` — the library a
    /// tool call without a `library` selector resolves to — or empty
    /// when no row carries the mark.
    pub default_library: String,
    /// The registered libraries bring-up did not mount, one row each,
    /// sorted by name, each with its root and the reason; empty when
    /// every registered library came up. Read in the same instant as
    /// `libraries`, so no name appears in both.
    pub unmounted: Vec<SessionUnmounted>,
    /// MCP listener address (`host:port`), or `disabled` when the
    /// daemon is running without `/mcp`.
    pub mcp_addr: String,
    /// Ollama HTTP endpoint the daemon will reach.
    pub ollama_url: String,
}

/// One mounted library in a [`SessionInfoResult`]. The control plane's
/// `status.served` rows carry the same three fields plus a `primary`
/// bit, which an MCP client has no use for: it reaches a library by
/// name or through the default.
#[derive(Debug, Serialize, schemars::JsonSchema)]
pub struct SessionLibrary {
    /// The library's registered short name.
    pub name: String,
    /// The library's own data root (rendered), taken from its handle's
    /// configuration.
    pub data_dir: String,
    /// Whether this is the library a tool call without a `library`
    /// selector resolves to.
    pub default: bool,
}

/// One registered library the daemon did not mount, as `session.info`
/// reports it.
#[derive(Debug, Serialize, schemars::JsonSchema)]
pub struct SessionUnmounted {
    /// The library's registered short name.
    pub name: String,
    /// The data root the registry records for it (rendered).
    pub data_dir: String,
    /// Why bring-up did not mount it.
    pub reason: SessionProblem,
}

/// A three-part diagnostic as `session.info` carries it: the same four
/// fields a `Problem` serializes to, mirrored so the tool's schema can
/// describe them.
#[derive(Debug, Serialize, schemars::JsonSchema)]
pub struct SessionProblem {
    /// One line stating what failed.
    pub summary: String,
    /// Implementation-level evidence for the summary.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// What the operator should do next.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    /// Whether the same action, repeated unchanged, may succeed.
    pub retryable: bool,
}

/// Arguments for `session.logs_tail`.
#[derive(Debug, Deserialize, schemars::JsonSchema, Default)]
pub struct SessionLogsTailArgs {
    /// Maximum number of log events to return, from the most recent.
    /// Capped server-side at [`bookrack_obs::stream::TAIL_REQUEST_MAX`];
    /// defaults to [`bookrack_obs::stream::TAIL_REQUEST_DEFAULT`] when
    /// omitted.
    #[serde(default)]
    pub n: Option<usize>,
}

/// Response shape returned by `session.logs_tail`: a slice of the
/// daemon's in-memory log ring buffer, oldest first.
#[derive(Debug, Serialize)]
pub struct SessionLogsTailResult {
    /// The events themselves.
    pub events: Vec<LogEvent>,
    /// How many events the tool returned (`<= n` capped by buffer
    /// occupancy).
    pub returned: usize,
}

/// Arguments for `session.queue_status`.
#[derive(Debug, Deserialize, schemars::JsonSchema, Default)]
pub struct SessionQueueStatusArgs {
    /// List only jobs in this lifecycle state in `recent`, under the
    /// same cap and order. The names are the ones a row reports in its
    /// `state`: `pending`, `running`, `done`, `skipped_duplicate`,
    /// `needs_ocr`, `failed`, `cancelled`. The counts cover the whole
    /// queue either way. An unrecognised name is refused rather than
    /// dropped.
    #[serde(default)]
    pub state: Option<String>,
}

/// Compact projection of one queued ingest job, used in the `recent`
/// list returned by `session.queue_status`.
#[derive(Debug, Serialize)]
pub struct QueueJobSummary {
    /// UUIDv7 string identifying the job.
    pub id: String,
    /// Lifecycle state, lowercased to match the persisted serde form.
    pub state: String,
    /// Library name the job runs against.
    pub library: String,
    /// The file the job reads; absent for a job that reads none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// When the job reached its terminal state; absent while it has not
    /// reached one, as for a pending or running job.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<chrono::DateTime<chrono::Utc>>,
    /// The failure the job recorded — a `failed` job's cause, as one
    /// flattened chain — or absent when it recorded none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The failure as the daemon classified it — summary, detail, hint,
    /// `retryable` — when it did; absent otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub problem: Option<Problem>,
}

/// Response shape returned by `session.queue_status`: counts by state
/// and a small recent-job tail.
#[derive(Debug, Serialize)]
pub struct SessionQueueStatusResult {
    /// Whether the worker is currently paused.
    pub paused: bool,
    /// Jobs in `Pending` state.
    pub pending: usize,
    /// Jobs in `Running` state.
    pub running: usize,
    /// Jobs in `Done` state.
    pub done: usize,
    /// Jobs in `SkippedDuplicate` state: the worker short-circuited
    /// because the source was already in the catalog with matching
    /// stamps, so no new intake row was written.
    pub skipped_duplicate: usize,
    /// Jobs in `NeedsOcr` state: the source had no usable text layer and
    /// was registered as a `needs_ocr` anchor until its text is ingested.
    pub needs_ocr: usize,
    /// Jobs in `Failed` state.
    pub failed: usize,
    /// Jobs in `Cancelled` state.
    pub cancelled: usize,
    /// The [`SESSION_QUEUE_STATUS_RECENT`] most recently enqueued jobs,
    /// newest first; with `state`, the most recently enqueued jobs in
    /// that state.
    pub recent: Vec<QueueJobSummary>,
}

/// Cap on the `recent` field returned by `session.queue_status`.
// setting: mcp.queue_status_recent
pub const SESSION_QUEUE_STATUS_RECENT: usize = 10;

/// Parse a `session.queue_status` `state` filter from the wire token a
/// row reports ([`JobState::as_wire_str`]).
fn parse_job_state(value: &str) -> Result<JobState, UnknownFilterValue> {
    JobState::ALL
        .into_iter()
        .find(|state| state.as_wire_str() == value)
        .ok_or_else(|| UnknownFilterValue {
            parameter: "state",
            value: value.to_string(),
            accepted: JobState::ALL.map(JobState::as_wire_str).to_vec(),
        })
}

/// Arguments for `session.shutdown`. The tool takes no inputs.
#[derive(Debug, Deserialize, schemars::JsonSchema, Default)]
pub struct SessionShutdownArgs {}

/// Arguments for `library.metadata.set`. Requires `library`.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct MetadataSetArgs {
    /// Catalog intake id of the book.
    pub intake_id: i64,
    /// The field to set. Must be a curator-editable bibliographic
    /// field; an unknown name is rejected and the error carries the
    /// full editable list.
    pub field: String,
    /// The new value.
    pub value: String,
    /// Why this value is correct (e.g. the source consulted). Recorded
    /// on the audit row; required so an LLM edit always carries its
    /// justification.
    pub reason: String,
    /// Set true only after checking the value against the source
    /// itself (e.g. the copyright page via `library.read_span`), not
    /// against an external catalog alone. The audit grades a confirmed
    /// override strong unless a validation check fails. Defaults to
    /// false.
    pub confirmed: Option<bool>,
    /// Library short name from the registry. Write tools require an
    /// explicit selector so a misrouted call never silently lands on
    /// the wrong library's catalog.
    pub library: String,
}

/// Arguments for `library.metadata.clear`. Requires `library`.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct MetadataClearArgs {
    /// Catalog intake id of the book.
    pub intake_id: i64,
    /// The field whose override should be removed. A name outside the
    /// editable set is accepted only when an override row with that key
    /// exists (cleanup of stale rows); otherwise it is rejected.
    pub field: String,
    /// Why the override is being removed. Recorded on the audit row;
    /// required so an LLM edit always carries its justification.
    pub reason: String,
    /// Library short name from the registry. Write tools require an
    /// explicit selector so a misrouted call never silently lands on
    /// the wrong library's catalog.
    pub library: String,
}

/// Arguments for `library.metadata.void`. Requires `library`.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct MetadataVoidArgs {
    /// Catalog intake id of the book.
    pub intake_id: i64,
    /// The field whose extracted value should be suppressed. Must be a
    /// curator-editable bibliographic field.
    pub field: String,
    /// Why the extracted value is wrong. Recorded on the audit row;
    /// required so an LLM edit always carries its justification.
    pub reason: String,
    /// Library short name from the registry. Write tools require an
    /// explicit selector so a misrouted call never silently lands on
    /// the wrong library's catalog.
    pub library: String,
}

/// Arguments for `library.metadata.contributor_add`. Requires `library`.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ContributorAddArgs {
    /// Catalog intake id of the book.
    pub intake_id: i64,
    /// Contribution role: `author`, `translator`, `editor`, or `other`.
    pub role: String,
    /// The contributor's name, exactly as it should be searchable.
    pub name: String,
    /// The contributor's nationality, when known.
    #[serde(default)]
    pub nationality: Option<String>,
    /// Why this attribution is correct (e.g. the source consulted).
    /// Recorded on the audit row; required so an LLM edit always
    /// carries its justification.
    pub reason: String,
    /// Library short name from the registry. Write tools require an
    /// explicit selector so a misrouted call never silently lands on
    /// the wrong library's catalog.
    pub library: String,
}

/// Arguments for `library.metadata.contributor_remove`. Requires
/// `library`.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ContributorRemoveArgs {
    /// Catalog intake id of the book.
    pub intake_id: i64,
    /// Surrogate id of the contributor row, as listed by
    /// `library.show_book`.
    pub contributor_id: i64,
    /// Why the attribution is wrong. Recorded on the audit row;
    /// required so an LLM edit always carries its justification.
    pub reason: String,
    /// Library short name from the registry. Write tools require an
    /// explicit selector so a misrouted call never silently lands on
    /// the wrong library's catalog.
    pub library: String,
}

/// Arguments for `library.metadata.reaudit`. Requires `library`.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct MetadataReauditArgs {
    /// Catalog intake id of the book.
    pub intake_id: i64,
    /// Library short name from the registry. Write tools require an
    /// explicit selector so a misrouted call never silently lands on
    /// the wrong library's catalog.
    pub library: String,
}

/// Arguments for `library.metadata.ack`. Requires `library`.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct MetadataAckArgs {
    /// Catalog intake id of the book.
    pub intake_id: i64,
    /// Why the gap is being acknowledged; recorded on the audit row.
    pub reason: String,
    /// Library short name from the registry. Write tools require an
    /// explicit selector so a misrouted call never silently lands on
    /// the wrong library's catalog.
    pub library: String,
}

/// Arguments for `library.metadata.approve`. Requires `library`.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct MetadataApproveArgs {
    /// Catalog intake id of the book.
    pub intake_id: i64,
    /// Optional reason recorded on the audit row.
    #[serde(default)]
    pub reason: Option<String>,
    /// Library short name from the registry. Write tools require an
    /// explicit selector so a misrouted call never silently lands on
    /// the wrong library's catalog.
    pub library: String,
}

/// Arguments for `library.metadata.reject`. Requires `library`.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct MetadataRejectArgs {
    /// Catalog intake id of the book.
    pub intake_id: i64,
    /// Why the book is being rejected; recorded on the audit row.
    pub reason: String,
    /// Library short name from the registry. Write tools require an
    /// explicit selector so a misrouted call never silently lands on
    /// the wrong library's catalog.
    pub library: String,
}

/// MCP request handler. The streamable-HTTP service clones it per
/// session; the heavy state sits behind an `Arc`, so a clone is cheap
/// and every session shares one warm library registry.
#[derive(Clone)]
pub struct BookrackServer {
    registry: Arc<LibraryRegistry<OllamaEmbedClient>>,
    info_context: LibraryInfoContext,
    started_at: Instant,
    identity: DaemonIdentity,
    log_stream: LogStreamHandle,
    queue_state: Arc<Mutex<QueueState>>,
    shutdown_tx: broadcast::Sender<()>,
    event_stream: EventStreamHandle,
    tool_router: ToolRouter<BookrackServer>,
}

#[tool_router(router = tool_router)]
impl BookrackServer {
    /// Build a handler over the given library registry. `info_context`
    /// is the daemon's bring-up snapshot; only its process-level facts
    /// are read here. `session.info` reports its MCP address and ollama
    /// url and takes every library's name and root from the registry;
    /// `library.info` takes only the MCP address from it and builds the
    /// rest from the selected library's handle. `started_at` stamps the daemon's birth so
    /// `session.info` can report uptime; `identity` is the daemon's
    /// own, reported by the same tool. `log_stream` is the shared
    /// in-process log fan-out the `session.logs_tail` tool reads its
    /// ring-buffer snapshot from. `queue_state` is the shared snapshot
    /// of the ingest queue the daemon's worker drives; a host that spawns
    /// no queue worker passes an inert default. `shutdown_tx` carries the session-wide graceful-shutdown
    /// signal so the `session.shutdown` tool can ask the daemon to
    /// stop, and `event_stream` is where that tool publishes the
    /// `stopping` state first. Tools route each call through the registry, scoped to an
    /// explicit `library` selector or, when the selector is absent, to
    /// the library the registry routes an unnamed call to.
    // One handle per subsystem the tools reach, each passed once by the
    // single caller; see `serve` for why they stay separate arguments.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        registry: Arc<LibraryRegistry<OllamaEmbedClient>>,
        info_context: LibraryInfoContext,
        started_at: Instant,
        identity: DaemonIdentity,
        log_stream: LogStreamHandle,
        queue_state: Arc<Mutex<QueueState>>,
        shutdown_tx: broadcast::Sender<()>,
        event_stream: EventStreamHandle,
    ) -> BookrackServer {
        BookrackServer {
            registry,
            info_context,
            started_at,
            identity,
            log_stream,
            queue_state,
            shutdown_tx,
            event_stream,
            tool_router: Self::tool_router(),
        }
    }

    /// Resolve a [`LibraryHandle`] for the given selector. Read tools
    /// pass `args.library.as_deref()`; write tools demand a name up
    /// front (their args carry `library: String`, not `Option`) so the
    /// resolution never falls back silently.
    ///
    /// An unknown name produces an MCP `InvalidParams` error whose
    /// hint lists the registry's names — the same three parts the
    /// control plane puts on its `-32010` envelope.
    fn resolve_handle(
        &self,
        library: Option<&str>,
    ) -> Result<Arc<LibraryHandle<OllamaEmbedClient>>, ErrorData> {
        self.registry.get(library).map_err(|e| registry_err(&e))
    }

    /// Search the library and return cited passages as a JSON array.
    #[tool(
        name = "library.search",
        description = "Search the library for passages relevant to a natural-language \
                       query. Returns cited passages, nearest first, each with a \
                       breadcrumb trail and source location. `kind` selects which \
                       side: `\"book\"` (the default; existing behaviour), `\"paper\"` \
                       (only the paper-side store), or `\"all\"` (both stores, merged \
                       by ascending distance). To suppress books you have already \
                       read or judged irrelevant, pass their intake ids in \
                       `exclude_book_intake_ids` (or `exclude_paper_intake_ids` for \
                       papers); the ids must match the `kind` being searched."
    )]
    async fn library_search(
        &self,
        Parameters(args): Parameters<SearchArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let handle = self.resolve_handle(args.library.as_deref())?;
        let kind = args.checked_kind()?;
        let book_overrides = args.overrides_excluding(&args.exclude_book_intake_ids);
        let paper_overrides = args.overrides_excluding(&args.exclude_paper_intake_ids);
        let hits = match kind {
            "book" => reads::search::search(handle.ops(), &args.query, book_overrides, args.top_k)
                .await
                .map_err(ops_error_to_mcp)?,
            "paper" => {
                reads::search::search_paper(handle.ops(), &args.query, paper_overrides, args.top_k)
                    .await
                    .map_err(ops_error_to_mcp)?
            }
            "all" => reads::search::search_unified(
                handle.ops(),
                &args.query,
                book_overrides,
                paper_overrides,
                args.top_k,
            )
            .await
            .map_err(ops_error_to_mcp)?,
            other => {
                return Err(invalid_params_message(format!(
                    "library.search: kind={other:?} is not one of \"book\", \"paper\", \"all\""
                )));
            }
        };
        tracing::info!(kind = kind, hits = hits.len(), "mcp library.search");
        respond_with(&hits)
    }

    /// Search within one book only — the same ranking as `library.search`
    /// but recall is confined to the chunks owned by `intake_id`.
    // Parallel implementation: mcp-paired-read-tools.
    #[tool(
        name = "library.search_in_book",
        description = "Search a single book for passages relevant to a query. Pass \
                       the book's intake_id (from library.list_books / \
                       library.show_book). Returns cited passages, nearest first."
    )]
    async fn library_search_in_book(
        &self,
        Parameters(args): Parameters<SearchInBookArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let handle = self.resolve_handle(args.library.as_deref())?;
        let overrides = args.overrides();
        let result = reads::search::search_in_book(
            handle.ops(),
            args.intake_id,
            &args.query,
            overrides,
            args.top_k,
        )
        .await;
        match result {
            Ok(hits) => {
                tracing::info!(
                    intake_id = args.intake_id,
                    hits = hits.len(),
                    "mcp library.search_in_book"
                );
                respond_with(&hits)
            }
            // Preserve the prior wire shape: an unknown intake reads
            // as an empty hit list on this tool, not a fault.
            Err(OpsError::IntakeNotFound { .. }) => {
                respond_with::<Vec<bookrack_ops::Citation>>(&Vec::new())
            }
            Err(e) => Err(ops_error_to_mcp(e)),
        }
    }

    /// Aggregate counts over the library (intakes, book states, retrieval
    /// issues).
    #[tool(
        name = "library.stats",
        description = "Return aggregate counts over the library: intakes by status \
                       and format, book states by pipeline stage, and retrieval \
                       issues by triage status."
    )]
    async fn library_stats(
        &self,
        Parameters(args): Parameters<LibraryOnlyArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let handle = self.resolve_handle(args.library.as_deref())?;
        let stats = reads::books::show_stats(handle.ops()).map_err(ops_error_to_mcp)?;
        respond_with(&stats)
    }

    /// The library-wide category distribution.
    #[tool(
        name = "library.categories",
        description = "Count the books under each category tag, most-used first, plus \
                       the books carrying no tag. Read this before passing \
                       `categories` to library.find_books: it is where this \
                       library's tag vocabulary can be seen, and a library nobody \
                       has tagged reports every book as uncategorised."
    )]
    async fn library_categories(
        &self,
        Parameters(args): Parameters<LibraryOnlyArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let handle = self.resolve_handle(args.library.as_deref())?;
        let counts = reads::books::category_counts(handle.ops()).map_err(ops_error_to_mcp)?;
        respond_with(&counts)
    }

    /// List books in the library, paginated.
    // Parallel implementation: mcp-paired-read-tools.
    #[tool(
        name = "library.list_books",
        description = "List books known to the library, paginated. Returns a slice \
                       of book summaries plus the total matching count and a \
                       truncated flag. Each summary carries source_filename, the \
                       basename of the file the book was ingested from, which \
                       identifies a book whose title is missing or is an export-tool \
                       placeholder."
    )]
    async fn library_list_books(
        &self,
        Parameters(args): Parameters<ListBooksArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let handle = self.resolve_handle(args.library.as_deref())?;
        let limit = args.limit.unwrap_or(0);
        let offset = args.offset.unwrap_or(0);
        let page =
            reads::books::list_books(handle.ops(), limit, offset).map_err(ops_error_to_mcp)?;
        tracing::info!(
            returned = page.books.len(),
            total = page.total,
            "mcp library.list_books"
        );
        respond_with(&page)
    }

    /// Find books by title substring, contributor, format, lifecycle
    /// status, or category tags.
    // Parallel implementation: mcp-paired-read-tools.
    #[tool(
        name = "library.find_books",
        description = "Search the book registry by title substring (fuzzy), contributor \
                       name (exact), file format, or category tags. The `categories` \
                       filter matches books carrying at least one of the listed tags; \
                       library.categories lists the tags this library carries. \
                       `awaiting_text` lists the scan sources still without text."
    )]
    async fn library_find_books(
        &self,
        Parameters(args): Parameters<FindBooksArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let handle = self.resolve_handle(args.library.as_deref())?;
        let statuses = parse_statuses(ItemKind::Book, &args.statuses.unwrap_or_default())
            .map_err(|unknown| unknown_filter_value_to_mcp(&unknown))?;
        let filter = BookFilter {
            title_substring: args.title_substring,
            contributor_name: args.contributor_name,
            contributor_role: args.contributor_role,
            format: args.format,
            statuses,
            categories: args.categories.unwrap_or_default(),
            language: args.language.unwrap_or_default(),
            awaiting_text: args.awaiting_text.unwrap_or(false),
        };
        let limit = args.limit.unwrap_or(0);
        let offset = args.offset.unwrap_or(0);
        let page = reads::books::find_books(handle.ops(), filter, limit, offset)
            .map_err(ops_error_to_mcp)?;
        tracing::info!(
            returned = page.books.len(),
            total = page.total,
            "mcp library.find_books"
        );
        respond_with(&page)
    }

    /// Fetch the full bibliographic record for one book.
    // Parallel implementation: mcp-paired-read-tools.
    #[tool(
        name = "library.show_book",
        description = "Fetch the full bibliographic record for one book by intake id. \
                       Returns effective biblio attributes, the active overrides \
                       (which fields are curated rather than extracted, by whom and \
                       when; `value: null` marks a suppressed extracted value), the \
                       contributor list, the source-side record of the ingested file \
                       (source_path / source_filename / source_sha256 / intake_at / \
                       page_count / byte_size; source_path is recorded verbatim at \
                       intake, so it may be relative or no longer exist on disk), and \
                       toc_stats (entry_count / max_depth of the ingested TOC; null \
                       when nothing is ingested) — check toc_stats before \
                       library.show_toc to pick a pagination or projection strategy. \
                       Returns null when no such book is registered."
    )]
    async fn library_show_book(
        &self,
        Parameters(args): Parameters<BookIdArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let handle = self.resolve_handle(args.library.as_deref())?;
        match reads::books::show_book(handle.ops(), args.intake_id) {
            Ok(detail) => respond_with(&Some(detail)),
            Err(OpsError::IntakeNotFound { .. }) => {
                respond_with::<Option<bookrack_ops::dto::BookDetail>>(&None)
            }
            Err(e) => Err(ops_error_to_mcp(e)),
        }
    }

    /// Return one book's table of contents.
    // Parallel implementation: mcp-paired-read-tools.
    #[tool(
        name = "library.show_toc",
        description = "Return the table of contents of one book: a depth-first list \
                       of organizing nodes (chapters, sections, ...) with their \
                       titles, depths, and document-order spans, paginated. To \
                       continue, pass the returned next_offset back as offset until \
                       next_offset is null; total counts every matching entry. A \
                       limit of about 200 keeps responses small. To scan structure, \
                       prefer titles_only (each entry keeps node_id / title / depth; \
                       node_id is what library.read_span takes) and max_depth (1 = \
                       root plus top-level divisions). To locate one chapter or \
                       section by name, filter with title_substring instead of \
                       paging the whole TOC. Returns null when no such book is \
                       ingested."
    )]
    async fn library_show_toc(
        &self,
        Parameters(args): Parameters<ShowTocArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let handle = self.resolve_handle(args.library.as_deref())?;
        match reads::books::show_toc(handle.ops(), args.intake_id, &args.toc_args()) {
            Ok(toc) => respond_with(&Some(toc)),
            Err(OpsError::IntakeNotFound { .. }) => {
                respond_with::<Option<bookrack_ops::dto::Toc>>(&None)
            }
            Err(e) => Err(ops_error_to_mcp(e)),
        }
    }

    /// List papers in the library, paginated.
    // Parallel implementation: mcp-paired-read-tools.
    #[tool(
        name = "library.list_papers",
        description = "List papers known to the library, paginated. Mirrors \
                       library.list_books for the paper pipeline. Returns paper \
                       summaries plus the total matching count and a truncated flag. \
                       Each summary carries source_filename, the basename of the file \
                       the paper was ingested from, which identifies a paper whose \
                       title the identify pass did not extract."
    )]
    async fn library_list_papers(
        &self,
        Parameters(args): Parameters<ListPapersArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let handle = self.resolve_handle(args.library.as_deref())?;
        let limit = args.limit.unwrap_or(0);
        let offset = args.offset.unwrap_or(0);
        let page =
            reads::papers::list_papers(handle.ops(), limit, offset).map_err(ops_error_to_mcp)?;
        tracing::info!(
            returned = page.papers.len(),
            total = page.total,
            "mcp library.list_papers"
        );
        respond_with(&page)
    }

    /// Find papers by title substring, contributor, year, venue, or DOI.
    // Parallel implementation: mcp-paired-read-tools.
    #[tool(
        name = "library.find_papers",
        description = "Search the paper registry by title substring (fuzzy), \
                       contributor name (exact), year (exact), venue substring \
                       (matched against container title), or DOI (exact). Mirrors \
                       library.find_books for the paper pipeline; rows carry \
                       source_filename like library.list_papers."
    )]
    async fn library_find_papers(
        &self,
        Parameters(args): Parameters<FindPapersArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let handle = self.resolve_handle(args.library.as_deref())?;
        let statuses = parse_statuses(ItemKind::Paper, &args.statuses.unwrap_or_default())
            .map_err(|unknown| unknown_filter_value_to_mcp(&unknown))?;
        let filter = PaperFilter {
            title_substring: args.title_substring,
            contributor_name: args.contributor_name,
            contributor_role: args.contributor_role,
            statuses,
            year: args.year,
            venue_substring: args.venue_substring,
            doi: args.doi,
            language: args.language.unwrap_or_default(),
        };
        let limit = args.limit.unwrap_or(0);
        let offset = args.offset.unwrap_or(0);
        let page = reads::papers::find_papers(handle.ops(), filter, limit, offset)
            .map_err(ops_error_to_mcp)?;
        tracing::info!(
            returned = page.papers.len(),
            total = page.total,
            "mcp library.find_papers"
        );
        respond_with(&page)
    }

    /// Fetch the full bibliographic record for one paper.
    // Parallel implementation: mcp-paired-read-tools.
    #[tool(
        name = "library.show_paper",
        description = "Fetch the full bibliographic record for one paper by intake \
                       id. Mirrors library.show_book for the paper pipeline, \
                       toc_stats included; the abstract text is in the detail \
                       response, not in list summaries. Also returns the source-side \
                       record of the ingested file (source_path / source_filename / \
                       source_sha256 / intake_at / page_count / byte_size; \
                       source_path is recorded verbatim at intake, so it may be \
                       relative or no longer exist on disk — papers.fetch_source \
                       locates the archived copy instead). Returns null when no such \
                       paper is registered."
    )]
    async fn library_show_paper(
        &self,
        Parameters(args): Parameters<PaperIdArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let handle = self.resolve_handle(args.library.as_deref())?;
        match reads::papers::show_paper(handle.ops(), args.intake_id) {
            Ok(detail) => respond_with(&Some(detail)),
            Err(OpsError::IntakeNotFound { .. }) => {
                respond_with::<Option<bookrack_ops::dto::PaperDetail>>(&None)
            }
            Err(e) => Err(ops_error_to_mcp(e)),
        }
    }

    /// Return the locator of one paper's archived source PDF.
    #[tool(
        name = "papers.fetch_source",
        description = "Return the absolute path, byte size, and SHA-256 of one \
                       paper's archived source PDF. The client opens the path \
                       with its own file-system primitives — the bytes do not \
                       flow through the control plane. Returns null when the \
                       intake id is unknown; raises an error when the intake \
                       exists but its source PDF was not archived (e.g. glean \
                       ran with `keep_source_pdf = false`)."
    )]
    async fn papers_fetch_source(
        &self,
        Parameters(args): Parameters<PaperIdArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let handle = self.resolve_handle(args.library.as_deref())?;
        match reads::papers::fetch_source(handle.ops(), args.intake_id) {
            Ok(src) => respond_with(&Some(src)),
            Err(OpsError::IntakeNotFound { .. }) => {
                respond_with::<Option<bookrack_ops::dto::PaperSource>>(&None)
            }
            Err(e) => Err(ops_error_to_mcp(e)),
        }
    }

    /// Return one paper's table of contents.
    // Parallel implementation: mcp-paired-read-tools.
    #[tool(
        name = "library.show_paper_toc",
        description = "Return the table of contents of one paper. Papers carry one \
                       Work root plus one prose leaf, so the TOC is effectively \
                       empty for a well-formed paper. The shape, the offset / limit \
                       / next_offset pagination contract, and the titles_only / \
                       max_depth / title_substring parameters mirror \
                       library.show_toc for the book pipeline."
    )]
    async fn library_show_paper_toc(
        &self,
        Parameters(args): Parameters<ShowTocArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let handle = self.resolve_handle(args.library.as_deref())?;
        match reads::papers::show_paper_toc(handle.ops(), args.intake_id, &args.toc_args()) {
            Ok(toc) => respond_with(&Some(toc)),
            Err(OpsError::IntakeNotFound { .. }) => {
                respond_with::<Option<bookrack_ops::dto::Toc>>(&None)
            }
            Err(e) => Err(ops_error_to_mcp(e)),
        }
    }

    /// Search within one paper only — the partition-bounded peer of
    /// `library.search_in_book` for the paper pipeline.
    // Parallel implementation: mcp-paired-read-tools.
    #[tool(
        name = "library.search_in_paper",
        description = "Search a single paper for passages relevant to a query. Pass \
                       the paper's intake_id (from library.list_papers / \
                       library.show_paper). Returns cited passages, nearest first."
    )]
    async fn library_search_in_paper(
        &self,
        Parameters(args): Parameters<SearchInPaperArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let handle = self.resolve_handle(args.library.as_deref())?;
        let overrides = args.overrides();
        let result = reads::search::search_in_paper(
            handle.ops(),
            args.intake_id,
            &args.query,
            overrides,
            args.top_k,
        )
        .await;
        match result {
            Ok(hits) => {
                tracing::info!(
                    intake_id = args.intake_id,
                    hits = hits.len(),
                    "mcp library.search_in_paper"
                );
                respond_with(&hits)
            }
            // Preserve the prior wire shape: an unknown intake reads
            // as an empty hit list on this tool, not a fault.
            Err(OpsError::IntakeNotFound { .. }) => {
                respond_with::<Vec<bookrack_ops::Citation>>(&Vec::new())
            }
            Err(e) => Err(ops_error_to_mcp(e)),
        }
    }

    /// Read the leaves around one anchor leaf, in document order.
    #[tool(
        name = "library.read_context",
        description = "Read the passages surrounding one anchor passage, in document \
                       order: N leaves before and N after, paragraph-precise. Pass the \
                       node_id from a search citation's start_node_id or from a \
                       passage of a previous read. Returns null when no such node \
                       exists; rejects organizing nodes (read those with \
                       library.read_span)."
    )]
    async fn library_read_context(
        &self,
        Parameters(args): Parameters<ReadContextArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let handle = self.resolve_handle(args.library.as_deref())?;
        let before = args
            .before
            .unwrap_or(bookrack_query::dto::DEFAULT_CONTEXT_RADIUS);
        let after = args
            .after
            .unwrap_or(bookrack_query::dto::DEFAULT_CONTEXT_RADIUS);
        let target = KindedNodeId {
            kind: args.kind,
            node_id: NodeId::new(args.node_id),
        };
        match reads::passages::read_context(handle.ops(), target, before, after) {
            Ok(window) => respond_with(&Some(window)),
            Err(OpsError::NodeNotFound { .. }) => {
                respond_with::<Option<bookrack_ops::dto::ContextWindow>>(&None)
            }
            Err(e @ OpsError::NotALeaf { .. }) => Err(invalid_params_err(&e)),
            Err(e) => Err(ops_error_to_mcp(e)),
        }
    }

    /// Read one page of an organizing node's span, in document order.
    #[tool(
        name = "library.read_span",
        description = "Read the full text under one TOC node (chapter, section, ...) \
                       in document order, paginated by a character budget. Pass the \
                       node_id from library.show_toc; to continue, pass the returned \
                       next_offset back as start_after until next_offset is null. \
                       Returns null when no such node exists; rejects leaf nodes \
                       (read around those with library.read_context)."
    )]
    async fn library_read_span(
        &self,
        Parameters(args): Parameters<ReadSpanArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let handle = self.resolve_handle(args.library.as_deref())?;
        let target = KindedNodeId {
            kind: args.kind,
            node_id: NodeId::new(args.node_id),
        };
        match reads::passages::read_span(handle.ops(), target, args.start_after) {
            Ok(span) => respond_with(&Some(span)),
            Err(OpsError::NodeNotFound { .. }) => {
                respond_with::<Option<bookrack_ops::dto::SpanText>>(&None)
            }
            Err(e @ OpsError::NotOrganizing { .. }) => Err(invalid_params_err(&e)),
            Err(e) => Err(ops_error_to_mcp(e)),
        }
    }

    /// Return the metadata-status read for one book.
    #[tool(
        name = "library.show_metadata_audit",
        description = "Return the metadata-status record for one book: the \
                       bibliographic detail plus the persisted audit verdict, \
                       confidence, and current review status. Returns null when \
                       no such book is registered."
    )]
    async fn library_show_metadata_audit(
        &self,
        Parameters(args): Parameters<BookIdArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let handle = self.resolve_handle(args.library.as_deref())?;
        match reads::metadata::show_metadata_audit(handle.ops(), args.intake_id) {
            Ok(report) => respond_with(&Some(report)),
            Err(OpsError::IntakeNotFound { .. }) => {
                respond_with::<Option<bookrack_ops::dto::metadata_report::MetadataReport>>(&None)
            }
            Err(e) => Err(ops_error_to_mcp(e)),
        }
    }

    /// Recompute and return the full per-field metadata audit report
    /// for one book.
    // Parallel implementation: mcp-paired-read-tools.
    #[tool(
        name = "library.show_metadata_report",
        description = "Recompute the metadata plausibility audit for one book from \
                       its cached extraction and return the full per-field report: \
                       origin (extracted / override / override_confirmed / voided), \
                       grade, flags, and hint per field, plus TOC shape flags and \
                       copyright-page block candidates, next to the stored verdict / \
                       confidence rollup for comparison. Use it to see why a book is \
                       `needs_work` / `low` before editing. Runs the default audit \
                       profile; nothing is written back — library.metadata.reaudit \
                       is the write path that refreshes the stored rollup. Returns \
                       null when no such book is registered."
    )]
    async fn library_show_metadata_report(
        &self,
        Parameters(args): Parameters<BookIdArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let handle = self.resolve_handle(args.library.as_deref())?;
        let audit_data = bookrack_ops::AuditData::default_data();
        let audit_profile = bookrack_ops::AuditProfile::default();
        match reads::metadata::show_metadata_report(
            handle.ops(),
            args.intake_id,
            &audit_data,
            &audit_profile,
        ) {
            Ok(report) => respond_with(&Some(report)),
            Err(OpsError::IntakeNotFound { .. }) => respond_with::<
                Option<bookrack_ops::dto::metadata_report::MetadataAuditReport>,
            >(&None),
            Err(e) => Err(ops_error_to_mcp(e)),
        }
    }

    /// Return registered books with their confidence and review
    /// status, optionally narrowed by the extracted title, the audit
    /// verdict, or the review state.
    // Parallel implementation: mcp-paired-read-tools.
    #[tool(
        name = "library.list_metadata",
        description = "List registered books with their current confidence and review \
                       status, regardless of audit verdict. Filters match the metadata as \
                       extracted, before curation, so this is the tool for finding records \
                       that need fixing; `library.find_books` searches the corrected \
                       values. Paginated."
    )]
    async fn library_list_metadata(
        &self,
        Parameters(args): Parameters<MetadataPageArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let handle = self.resolve_handle(args.library.as_deref())?;
        let filter = MetadataFilter::checked(
            args.title_substring,
            args.confidence_in.unwrap_or_default(),
            args.review_status_in.unwrap_or_default(),
        )
        .map_err(|unknown| unknown_filter_value_to_mcp(&unknown))?;
        let limit = args.limit.unwrap_or(0);
        let offset = args.offset.unwrap_or(0);
        let page = reads::metadata::list_metadata(handle.ops(), filter, limit, offset)
            .map_err(ops_error_to_mcp)?;
        respond_with(&page)
    }

    /// Return books still on the metadata review queue.
    // Parallel implementation: mcp-paired-read-tools.
    #[tool(
        name = "library.list_pending_reviews",
        description = "List books whose metadata audit confidence is low or medium \
                       and whose review is still pending or acknowledged. Paginated."
    )]
    async fn library_list_pending_reviews(
        &self,
        Parameters(args): Parameters<MetadataPageArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let handle = self.resolve_handle(args.library.as_deref())?;
        let limit = args.limit.unwrap_or(0);
        let offset = args.offset.unwrap_or(0);
        let page = reads::metadata::list_pending_reviews(handle.ops(), limit, offset)
            .map_err(ops_error_to_mcp)?;
        respond_with(&page)
    }

    /// Return the metadata-edit audit trail for one book.
    // Parallel implementation: mcp-paired-read-tools.
    #[tool(
        name = "library.show_audit_trail",
        description = "Return the metadata-edit audit trail for one book, oldest \
                       first. Returns null when no such book is registered."
    )]
    async fn library_show_audit_trail(
        &self,
        Parameters(args): Parameters<BookIdArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let handle = self.resolve_handle(args.library.as_deref())?;
        match reads::metadata::show_audit_trail(handle.ops(), args.intake_id) {
            Ok(trail) => respond_with(&Some(trail)),
            Err(OpsError::IntakeNotFound { .. }) => {
                respond_with::<Option<Vec<bookrack_ops::dto::audit::AuditTrailEntry>>>(&None)
            }
            Err(e) => Err(ops_error_to_mcp(e)),
        }
    }

    /// Recompute and return the full per-field metadata audit report
    /// for one paper.
    // Parallel implementation: mcp-paired-read-tools.
    #[tool(
        name = "library.show_paper_metadata_report",
        description = "Recompute the metadata plausibility audit for one paper from \
                       its cached extraction and return the full per-field report: \
                       origin (extracted / override / override_confirmed / voided), \
                       grade, flags, and hint per field, plus the cross-field flags \
                       and the CSL type the required-field matrix was selected by. \
                       Each response also carries the judgement stored on the paper's \
                       audit row; the two disagreeing means the paper was edited after \
                       that judgement was made, and papers.metadata.reaudit is the \
                       write path that brings the row back in line. Runs the default \
                       audit profile; nothing is written back. Returns null when no \
                       such paper is registered."
    )]
    async fn library_show_paper_metadata_report(
        &self,
        Parameters(args): Parameters<BookIdArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let handle = self.resolve_handle(args.library.as_deref())?;
        let audit_data = bookrack_ops::PaperAuditData::default_data();
        let audit_profile = bookrack_ops::PaperAuditProfile::default_profile();
        match reads::papers_metadata::show_paper_metadata_report(
            handle.ops(),
            args.intake_id,
            &audit_data,
            &audit_profile,
        ) {
            Ok(report) => respond_with(&Some(report)),
            Err(OpsError::IntakeNotFound { .. }) => respond_with::<
                Option<bookrack_ops::dto::metadata_report::PaperMetadataAuditReport>,
            >(&None),
            Err(e) => Err(ops_error_to_mcp(e)),
        }
    }

    /// Return registered papers with their confidence and review
    /// status.
    // Parallel implementation: mcp-paired-read-tools.
    #[tool(
        name = "library.list_paper_metadata",
        description = "List registered papers with their current confidence and \
                       review status, regardless of audit verdict. Filters match \
                       the metadata as extracted, before curation, so this is the \
                       tool for finding records that need fixing; \
                       `library.find_papers` searches the corrected values. \
                       Paginated."
    )]
    async fn library_list_paper_metadata(
        &self,
        Parameters(args): Parameters<MetadataPageArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let handle = self.resolve_handle(args.library.as_deref())?;
        let filter = MetadataFilter::checked(
            args.title_substring,
            args.confidence_in.unwrap_or_default(),
            args.review_status_in.unwrap_or_default(),
        )
        .map_err(|unknown| unknown_filter_value_to_mcp(&unknown))?;
        let limit = args.limit.unwrap_or(0);
        let offset = args.offset.unwrap_or(0);
        let page = reads::papers_metadata::list_paper_metadata(handle.ops(), filter, limit, offset)
            .map_err(ops_error_to_mcp)?;
        respond_with(&page)
    }

    /// Return papers still on the metadata review queue.
    // Parallel implementation: mcp-paired-read-tools.
    #[tool(
        name = "library.list_paper_pending_reviews",
        description = "List papers whose metadata audit confidence is low or medium \
                       and whose review is still pending or acknowledged. Paginated."
    )]
    async fn library_list_paper_pending_reviews(
        &self,
        Parameters(args): Parameters<MetadataPageArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let handle = self.resolve_handle(args.library.as_deref())?;
        let limit = args.limit.unwrap_or(0);
        let offset = args.offset.unwrap_or(0);
        let page = reads::papers_metadata::list_paper_pending_reviews(handle.ops(), limit, offset)
            .map_err(ops_error_to_mcp)?;
        respond_with(&page)
    }

    /// Return the metadata-edit audit trail for one paper.
    // Parallel implementation: mcp-paired-read-tools.
    #[tool(
        name = "library.show_paper_audit_trail",
        description = "Return the metadata-edit audit trail for one paper, oldest \
                       first: who changed which field, what it said before, and why. \
                       Returns null when no such paper is registered and no edits \
                       were ever recorded against the id."
    )]
    async fn library_show_paper_audit_trail(
        &self,
        Parameters(args): Parameters<BookIdArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let handle = self.resolve_handle(args.library.as_deref())?;
        match reads::papers_metadata::show_paper_audit_trail(handle.ops(), args.intake_id) {
            Ok(trail) => respond_with(&Some(trail)),
            Err(OpsError::IntakeNotFound { .. }) => {
                respond_with::<Option<Vec<bookrack_ops::dto::audit::AuditTrailEntry>>>(&None)
            }
            Err(e) => Err(ops_error_to_mcp(e)),
        }
    }

    /// Return the book-level pipeline audit trail for one book.
    #[tool(
        name = "library.show_pipeline_trail",
        description = "Return the book-level pipeline audit trail for one book, \
                       oldest first. Each row records a pipeline sub-step (stage, \
                       outcome, duration, run id). Returns null when no such book \
                       is registered."
    )]
    async fn library_show_pipeline_trail(
        &self,
        Parameters(args): Parameters<BookIdArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let handle = self.resolve_handle(args.library.as_deref())?;
        match reads::pipeline::show_pipeline_trail(handle.ops(), args.intake_id) {
            Ok(trail) => respond_with(&Some(trail)),
            Err(OpsError::IntakeNotFound { .. }) => {
                respond_with::<Option<Vec<bookrack_ops::dto::audit::PipelineAuditEntry>>>(&None)
            }
            Err(e) => Err(ops_error_to_mcp(e)),
        }
    }

    /// Return the one-page library status card.
    #[tool(
        name = "library.info",
        description = "Return a one-page status card for the open library: schema \
                       versions, embedder configuration, stamped index parameters, \
                       live row count, intake counts, and approximate disk usage."
    )]
    async fn library_info(
        &self,
        Parameters(args): Parameters<LibraryOnlyArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let handle = self.resolve_handle(args.library.as_deref())?;
        // The card's identity comes from the library the handle names,
        // not from the bring-up snapshot: the counts below are this
        // handle's, and the two halves of one card describe one root.
        // The Ollama endpoint and the MCP address are properties of the
        // process and are carried over from the snapshot.
        let ctx = bookrack_runtime::daemon::library_info_context_for(
            handle.cfg(),
            &self.info_context.ollama_url,
            &self.info_context.mcp_addr,
        )
        .map_err(|e| report_to_mcp("library.info", e))?;
        let info = reads::info::show_library_info(handle.ops(), ctx)
            .await
            .map_err(ops_error_to_mcp)?;
        respond_with(&info)
    }

    /// Return a one-page status card for the daemon process itself.
    #[tool(
        name = "session.info",
        description = "Daemon runtime summary: bookrack version, uptime, the libraries \
                       this session has mounted (each with its data root and whether \
                       it is the default), the registered libraries it did not mount \
                       (each with its data root and the reason), the default library, \
                       MCP listener address, and Ollama endpoint."
    )]
    async fn session_info(
        &self,
        Parameters(_): Parameters<SessionInfoArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        // One registry read yields the mounted rows, the default name,
        // and the unmounted rows, so a default pointer moved mid-call
        // cannot leave the card naming one default and marking another,
        // and a mount landing mid-call cannot list one name twice.
        let snapshot = self
            .registry
            .snapshot()
            .map_err(|e| internal_message(format!("read library registry: {e}")))?;
        let libraries: Vec<SessionLibrary> = snapshot
            .mounted
            .into_iter()
            .map(|s| SessionLibrary {
                name: s.name,
                data_dir: s.data_dir.display().to_string(),
                default: s.is_default,
            })
            .collect();
        let unmounted: Vec<SessionUnmounted> = snapshot
            .unmounted
            .iter()
            .map(|library| SessionUnmounted {
                name: library.name().to_string(),
                data_dir: library.data_dir().display().to_string(),
                reason: SessionProblem {
                    summary: library.reason().summary.clone(),
                    detail: library.reason().data.detail.clone(),
                    hint: library.reason().data.hint.clone(),
                    retryable: library.reason().data.retryable,
                },
            })
            .collect();
        let default_library = libraries
            .iter()
            .find(|row| row.default)
            .map(|row| row.name.clone())
            .unwrap_or_default();
        let result = SessionInfoResult {
            instance_id: self.identity.instance_id.clone(),
            version: self.identity.version.clone(),
            pid: self.identity.pid,
            runtime_dir: self.identity.runtime_dir.clone(),
            control_sock: self.identity.control_sock.clone(),
            started_at: self.identity.started_at.clone(),
            uptime_seconds: self.started_at.elapsed().as_secs(),
            libraries,
            default_library,
            unmounted,
            mcp_addr: self.info_context.mcp_addr.clone(),
            ollama_url: self.info_context.ollama_url.clone(),
        };
        respond_with(&result)
    }

    /// Return the most recent log events from the daemon's in-memory
    /// ring buffer. Hands clients a one-shot snapshot; the live
    /// SSE endpoint at `/session/logs` is the streaming counterpart.
    #[tool(
        name = "session.logs_tail",
        description = "Return the most recent N log events from the daemon's in-memory \
                       ring buffer (oldest first within the returned slice). N defaults \
                       to 100 and is capped server-side at 1024."
    )]
    async fn session_logs_tail(
        &self,
        Parameters(args): Parameters<SessionLogsTailArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let n = args
            .n
            .unwrap_or(bookrack_obs::stream::TAIL_REQUEST_DEFAULT)
            .min(bookrack_obs::stream::TAIL_REQUEST_MAX);
        let events = self.log_stream.tail(n);
        let returned = events.len();
        respond_with(&SessionLogsTailResult { events, returned })
    }

    /// Snapshot the daemon's ingest queue: counts by lifecycle
    /// state plus the most recent jobs, optionally only those in one
    /// state. The filter applies before the cap, so an early failure in
    /// a long batch stays reachable.
    ///
    /// Against a host that spawns no queue worker this tool reports
    /// an inert empty state.
    #[tool(
        name = "session.queue_status",
        description = "Snapshot of the ingest queue: counts by lifecycle state across the \
                       whole queue, plus the most recently enqueued jobs (newest first, \
                       capped at 10). `state` lists only jobs in that state, so \
                       `{\"state\": \"failed\"}` finds failures however early they were \
                       enqueued; a failed job carries its `error` and, when the daemon \
                       classified the failure, a `problem` with summary, detail, hint and \
                       retryable. Returns an empty snapshot when run against a daemon that \
                       does not host a queue worker."
    )]
    async fn session_queue_status(
        &self,
        Parameters(args): Parameters<SessionQueueStatusArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let wanted = args
            .state
            .as_deref()
            .map(parse_job_state)
            .transpose()
            .map_err(|unknown| unknown_filter_value_to_mcp(&unknown))?;
        let state = self
            .queue_state
            .lock()
            .map_err(|e| internal_message(format!("queue state lock: {e}")))?;
        let mut counts = [0usize; 7];
        for job in &state.jobs {
            let idx = match job.state {
                JobState::Pending => 0,
                JobState::Running => 1,
                JobState::Done => 2,
                JobState::SkippedDuplicate => 3,
                JobState::NeedsOcr => 4,
                JobState::Failed => 5,
                JobState::Cancelled => 6,
            };
            counts[idx] += 1;
        }
        let recent: Vec<QueueJobSummary> = state
            .jobs
            .iter()
            .rev()
            .filter(|j| wanted.is_none_or(|state| j.state == state))
            .take(SESSION_QUEUE_STATUS_RECENT)
            .map(|j| QueueJobSummary {
                id: j.id.clone(),
                // The stable snake_case wire token, not `Debug`, so a
                // multi-word state reads `needs_ocr` rather than
                // `needsocr`.
                state: j.state.as_wire_str().to_string(),
                library: j.library.clone(),
                path: j.source_path().map(|path| path.display().to_string()),
                finished_at: j.finished_at,
                error: j.error.clone(),
                problem: j.problem.clone(),
            })
            .collect();
        let result = SessionQueueStatusResult {
            paused: state.paused,
            pending: counts[0],
            running: counts[1],
            done: counts[2],
            skipped_duplicate: counts[3],
            needs_ocr: counts[4],
            failed: counts[5],
            cancelled: counts[6],
            recent,
        };
        respond_with(&result)
    }

    /// Ask the daemon to perform a graceful shutdown. Publishes the
    /// `stopping` state to control-plane subscribers, then fires the
    /// session-wide broadcast signal that the signal listener, the
    /// control-plane socket, the queue worker, and the MCP listener all
    /// subscribe to; the daemon's
    /// own join logic then closes everything in order.
    ///
    /// The tool returns immediately once the signal is sent — the
    /// shutdown itself happens asynchronously in the daemon's main
    /// loop, and the calling client sees the connection close as the
    /// listener winds down.
    #[tool(
        name = "session.shutdown",
        description = "Ask the daemon to perform a graceful shutdown. Returns immediately \
                       after firing the shutdown signal; the listener and queue worker \
                       then wind down asynchronously."
    )]
    async fn session_shutdown(
        &self,
        Parameters(_): Parameters<SessionShutdownArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        bookrack_runtime::control::events::initiate_shutdown(&self.event_stream, &self.shutdown_tx);
        respond_with(&serde_json::json!({"status": "shutting down"}))
    }

    /// Snapshot the vector store.
    #[tool(
        name = "library.vectors_status",
        description = "Snapshot the vector store: chunk-table row count, every ANN \
                       index LanceDB enumerates with its per-shard statistics, the \
                       persisted ANN config, and any drift between the on-disk meta \
                       and the indices LanceDB actually carries."
    )]
    async fn library_vectors_status(
        &self,
        Parameters(args): Parameters<LibraryOnlyArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let handle = self.resolve_handle(args.library.as_deref())?;
        let status = reads::vectors::status(handle.ops())
            .await
            .map_err(ops_error_to_mcp)?;
        respond_with(&status)
    }

    /// Set an override on one bibliographic field of a book.
    #[tool(
        name = "library.metadata.set",
        description = "Set an override on one editable bibliographic field of one \
                       book. An unknown field name is rejected with the editable \
                       list in the error. The extracted value is preserved; the \
                       override wins on read. Appends one audit row tagged \
                       `actor_kind=llm` carrying the required `reason`. Pass \
                       `confirmed: true` only after verifying the value against \
                       the source itself; the audit then grades the field strong."
    )]
    async fn library_metadata_set(
        &self,
        Parameters(args): Parameters<MetadataSetArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let handle = self.resolve_handle(Some(args.library.as_str()))?;
        let req = bookrack_ops::dto::writes::SetMetadataFieldRequest {
            intake_id: args.intake_id,
            field: args.field,
            value: args.value,
            reason: Some(args.reason),
            confirmed: args.confirmed.unwrap_or(false),
        };
        let outcome =
            writes::metadata::set_metadata_field(handle.ops(), req).map_err(ops_error_to_mcp)?;
        respond_with(&outcome)
    }

    /// Remove an override on one bibliographic field, reverting to the
    /// extracted value.
    #[tool(
        name = "library.metadata.clear",
        description = "Remove an override on one bibliographic field of one book, \
                       reverting to the extracted value. An editable field with no \
                       override still appends an audit row recording the attempt; \
                       an unknown field name is rejected unless a stale override \
                       row with that key exists. The required `reason` lands on \
                       the audit row."
    )]
    async fn library_metadata_clear(
        &self,
        Parameters(args): Parameters<MetadataClearArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let handle = self.resolve_handle(Some(args.library.as_str()))?;
        let req = bookrack_ops::dto::writes::ClearMetadataFieldRequest {
            intake_id: args.intake_id,
            field: args.field,
            reason: Some(args.reason),
        };
        let outcome =
            writes::metadata::clear_metadata_field(handle.ops(), req).map_err(ops_error_to_mcp)?;
        respond_with(&outcome)
    }

    /// Suppress one field's extracted value with a NULL override.
    #[tool(
        name = "library.metadata.void",
        description = "Suppress one field's extracted value without supplying a \
                       replacement: the field reads as absent until a correct \
                       value is set. For extracted values known to be wrong when \
                       no right value is at hand. `library.metadata.clear` \
                       removes the suppression. Appends one audit row tagged \
                       `actor_kind=llm` carrying the required `reason`."
    )]
    async fn library_metadata_void(
        &self,
        Parameters(args): Parameters<MetadataVoidArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let handle = self.resolve_handle(Some(args.library.as_str()))?;
        let req = bookrack_ops::dto::writes::VoidMetadataFieldRequest {
            intake_id: args.intake_id,
            field: args.field,
            reason: Some(args.reason),
        };
        let outcome =
            writes::metadata::void_metadata_field(handle.ops(), req).map_err(ops_error_to_mcp)?;
        respond_with(&outcome)
    }

    /// Attribute a contributor to one book with `origin = "user"`.
    #[tool(
        name = "library.metadata.contributor_add",
        description = "Attribute a contributor (role: author / translator / editor \
                       / other) to one book. The row is written with origin `user`, \
                       survives re-ingest, and is immediately searchable via \
                       `library.find_books` `contributor_name`. Appends one audit \
                       row tagged `actor_kind=llm` carrying the required `reason`. \
                       Returns the new row's `contributor_id`."
    )]
    async fn library_metadata_contributor_add(
        &self,
        Parameters(args): Parameters<ContributorAddArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let handle = self.resolve_handle(Some(args.library.as_str()))?;
        let req = bookrack_ops::dto::writes::AddContributorRequest {
            intake_id: args.intake_id,
            role: args.role,
            name: args.name,
            nationality: args.nationality,
            reason: Some(args.reason),
        };
        let outcome =
            writes::metadata::add_contributor(handle.ops(), req).map_err(ops_error_to_mcp)?;
        respond_with(&outcome)
    }

    /// Remove one contributor row by its surrogate id.
    #[tool(
        name = "library.metadata.contributor_remove",
        description = "Remove one contributor row from one book by the \
                       `contributor_id` listed in `library.show_book`, whatever \
                       its origin — the path for stripping a wrong extracted \
                       attribution (e.g. an ebook packager credited as the \
                       author). Appends one audit row tagged `actor_kind=llm` \
                       carrying the required `reason`. A forced re-ingest \
                       re-seeds extracted rows, so such a removal may need \
                       repeating after one."
    )]
    async fn library_metadata_contributor_remove(
        &self,
        Parameters(args): Parameters<ContributorRemoveArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let handle = self.resolve_handle(Some(args.library.as_str()))?;
        let req = bookrack_ops::dto::writes::RemoveContributorRequest {
            intake_id: args.intake_id,
            contributor_id: args.contributor_id,
            reason: Some(args.reason),
        };
        let outcome =
            writes::metadata::remove_contributor(handle.ops(), req).map_err(ops_error_to_mcp)?;
        respond_with(&outcome)
    }

    /// Re-run the metadata plausibility audit from the cached extraction.
    #[tool(
        name = "library.metadata.reaudit",
        description = "Re-run the metadata plausibility audit for one book from \
                       its cached extraction, refreshing the stored verdict and \
                       confidence so they reflect the current effective metadata \
                       (overrides included). Use after correcting fields so the \
                       stored `needs_work` / `low` can catch up. Runs the default \
                       audit profile; the review status is untouched. Returns the \
                       previous and new verdict / confidence pair."
    )]
    async fn library_metadata_reaudit(
        &self,
        Parameters(args): Parameters<MetadataReauditArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let handle = self.resolve_handle(Some(args.library.as_str()))?;
        let req = bookrack_ops::dto::writes::ReauditMetadataRequest {
            intake_id: args.intake_id,
        };
        let audit_data = bookrack_ops::AuditData::default_data();
        let audit_profile = bookrack_ops::AuditProfile::default();
        let outcome =
            writes::metadata::reaudit_metadata(handle.ops(), req, &audit_data, &audit_profile)
                .map_err(ops_error_to_mcp)?;
        respond_with(&outcome)
    }

    /// Acknowledge a metadata gap: flip the review row to `acknowledged`
    /// with a recorded reason.
    #[tool(
        name = "library.metadata.ack",
        description = "Acknowledge a metadata gap on one book: the audit verdict \
                       is unchanged; the review row is flipped to `acknowledged` \
                       with the given reason. The book stays on the review queue \
                       until approved or rejected."
    )]
    async fn library_metadata_ack(
        &self,
        Parameters(args): Parameters<MetadataAckArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let handle = self.resolve_handle(Some(args.library.as_str()))?;
        let req = bookrack_ops::dto::writes::AcknowledgeMetadataGapRequest {
            intake_id: args.intake_id,
            reason: args.reason,
        };
        let outcome = writes::metadata::acknowledge_metadata_gap(handle.ops(), req)
            .map_err(ops_error_to_mcp)?;
        respond_with(&outcome)
    }

    /// Approve the metadata record: flip the review row to `approved`.
    #[tool(
        name = "library.metadata.approve",
        description = "Approve the metadata record on one book: assert that the \
                       effective metadata matches the source. Flips the review \
                       row to `approved`. The audit verdict is unchanged."
    )]
    async fn library_metadata_approve(
        &self,
        Parameters(args): Parameters<MetadataApproveArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let handle = self.resolve_handle(Some(args.library.as_str()))?;
        let req = bookrack_ops::dto::writes::ApproveMetadataRequest {
            intake_id: args.intake_id,
            reason: args.reason,
        };
        let outcome =
            writes::metadata::approve_metadata(handle.ops(), req).map_err(ops_error_to_mcp)?;
        respond_with(&outcome)
    }

    /// Reject the book: flip the review row to `rejected`.
    #[tool(
        name = "library.metadata.reject",
        description = "Reject one book: flip the review row to `rejected`. \
                       Pipeline rows stay in place so downstream consumers can \
                       filter on `rejected`. Records the reason on the audit row."
    )]
    async fn library_metadata_reject(
        &self,
        Parameters(args): Parameters<MetadataRejectArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let handle = self.resolve_handle(Some(args.library.as_str()))?;
        let req = bookrack_ops::dto::writes::RejectMetadataRequest {
            intake_id: args.intake_id,
            reason: args.reason,
        };
        let outcome =
            writes::metadata::reject_metadata(handle.ops(), req).map_err(ops_error_to_mcp)?;
        respond_with(&outcome)
    }

    // ----- reference-book surface (v2 distill phase 9) -----

    /// Polymorphic reference-book lookup. Returns the
    /// disambiguation array shape even for a single-hit query, so
    /// callers do not branch on cardinality.
    #[tool(
        name = "reference.lookup",
        description = "Look up a reference-book entry by its normalized key. \
                       `book` is either a specific book slug or `*` to query \
                       every registered book and rank cross-book hits by \
                       authority_rank. `fields` optionally restricts which \
                       payload keys appear on each hit; `min_severity` \
                       (ok | info | warn | error) drops hits whose quality_flags \
                       carry no concern at or above that severity. Single-hit \
                       redirect entries auto-follow one hop."
    )]
    async fn reference_lookup(
        &self,
        Parameters(args): Parameters<reference::ReferenceLookupArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let handle = self.resolve_handle(args.library.as_deref())?;
        let catalogs = reads::reference::catalogs().map_err(reference_lookup_error_to_mcp)?;
        let result = reads::reference::lookup_at(
            &handle.ops().reference_db_path(),
            catalogs,
            &args.to_lookup(),
        )
        .map_err(reference_lookup_error_to_mcp)?;
        respond_with(&result)
    }

    /// Layer or replace one entry's overlay. The overlay JSON's keys
    /// are validated against the property catalog before the row is
    /// written; mismatches raise `invalid_params`.
    #[tool(
        name = "reference.overlay_set",
        description = "Layer a user edit on top of one reference entry. Every key \
                       in `overlay` must be in property_catalog.toml. `reason` is \
                       a free-text edit summary recorded on the overlay row. The \
                       `edited_at` stamp is set to the daemon's current UTC time."
    )]
    async fn reference_overlay_set(
        &self,
        Parameters(args): Parameters<reference::ReferenceOverlaySetArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let handle = self.resolve_handle(Some(args.library.as_str()))?;
        // The arguments are judged before the store is opened: the
        // write door creates a missing store, and a refused call leaves
        // nothing behind.
        let catalogs = reference::catalogs().map_err(reference_error_to_mcp)?;
        reference::validate_overlay_args(catalogs, &args).map_err(reference_error_to_mcp)?;
        let refs_path = handle.ops().reference_db_path();
        // The write door refuses a store this build cannot serve before
        // it migrates anything; such a refusal is mapped as the lookup
        // maps it.
        let refs = bookrack_refs::Refs::open_for_write(&refs_path, handle.ops().backup_dir())
            .map_err(|source| {
                reference_lookup_error_to_mcp(reads::reference::ReferenceLookupError::Open {
                    path: refs_path.clone(),
                    source,
                })
            })?;
        let edited_at = chrono::Utc::now().to_rfc3339();
        let receipt = reference::reference_overlay_set_logic(&refs, &args, edited_at)
            .map_err(reference_error_to_mcp)?;
        respond_with(&receipt)
    }

    // ----- translation read surface -----

    /// The full package a translation prompt for one segment needs.
    #[tool(
        name = "translate.fetch_segment",
        description = "Fetch everything a translation prompt for one segment needs: the \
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
                       library has no translation data."
    )]
    async fn translate_fetch_segment(
        &self,
        Parameters(args): Parameters<translate::TranslateFetchSegmentArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let handle = self.resolve_handle(args.library.as_deref())?;
        let ops = handle.ops();
        // The stores are released before the memory is consulted: that
        // lookup awaits the embedder, and the handles are not `Sync`.
        let (mut package, stored_stamps) = {
            let translate_store = translate::probe_translate(&ops.translate_db_path())
                .map_err(translate_error_to_mcp)?;
            let corpus = bookrack_corpus::Corpus::open_read_only(ops.corpus_db())
                .map_err(|e| translate_error_to_mcp(e.into()))?;
            let refs =
                translate::probe_refs(&ops.reference_db_path()).map_err(translate_error_to_mcp)?;
            let catalogs = reference::catalogs().map_err(reference_error_to_mcp)?;
            let catalog = bookrack_catalog::Catalog::open_read_only(ops.catalog_db())
                .map_err(|e| translate_error_to_mcp(e.into()))?;
            let package = translate::fetch_segment_logic(
                translate_store.as_ref(),
                &corpus,
                refs.as_ref(),
                catalogs,
                Some(&catalog),
                &args,
            )
            .map_err(translate_error_to_mcp)?;
            let stored_stamps = match &translate_store {
                Some(store) => store
                    .tm_stamps()
                    .map_err(|e| translate_error_to_mcp(e.into()))?,
                None => None,
            };
            (package, stored_stamps)
        };
        if let Some(package) = package.as_mut() {
            let tm = translate_tm::tm_context(ops).ok();
            translate_tm::complete_package_tm(tm.as_ref(), stored_stamps.as_ref(), package).await;
        }
        respond_with(&package)
    }

    /// Translation-memory search.
    #[tool(
        name = "translate.tm_search",
        description = "Search the translation memory for sealed segments whose source \
                       resembles `text` in the same language pair (`source_lang` to \
                       `target_lang`). `score` is cosine similarity weighted by \
                       `source_kind`, so a person's rendering ranks above a machine's; \
                       `intake_id_scope` confines hits to one book; `limit` is clamped to \
                       1..=50 (default 10). A library nobody has sealed into answers an \
                       empty list; a memory built with another embedding model is refused \
                       until translate.tm_rebuild runs."
    )]
    async fn translate_tm_search(
        &self,
        Parameters(args): Parameters<translate::TranslateTmSearchArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let handle = self.resolve_handle(args.library.as_deref())?;
        let ops = handle.ops();
        let stored_stamps = {
            let translate_store = translate::probe_translate(&ops.translate_db_path())
                .map_err(translate_error_to_mcp)?;
            match &translate_store {
                Some(store) => store
                    .tm_stamps()
                    .map_err(|e| translate_error_to_mcp(e.into()))?,
                None => None,
            }
        };
        let tm = translate_tm::tm_context(ops).ok();
        let result = translate::tm_search_logic(tm.as_ref(), stored_stamps.as_ref(), &args)
            .await
            .map_err(translate_error_to_mcp)?;
        respond_with(&result)
    }

    /// Units of one book and target language that still carry
    /// unsealed segments.
    #[tool(
        name = "translate.list_pending",
        description = "List the units of one book (`intake_id`) and target language that \
                       still carry draft or proposed segments, in unit order, each with \
                       its pending segment ids and counts, plus totals over the whole \
                       book. An empty list means the translation is complete; a library \
                       with no translation data answers an empty list with zero totals."
    )]
    async fn translate_list_pending(
        &self,
        Parameters(args): Parameters<translate::TranslateListPendingArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let handle = self.resolve_handle(args.library.as_deref())?;
        let translate_store = translate::probe_translate(&handle.ops().translate_db_path())
            .map_err(translate_error_to_mcp)?;
        let result = translate::list_pending_logic(translate_store.as_ref(), &args)
            .map_err(translate_error_to_mcp)?;
        respond_with(&result)
    }

    // ----- translation write surface -----

    /// Open the translation store for writing and the corpus for
    /// reading, with the caller and timestamp every write stamps.
    fn translate_write_stores(
        &self,
        library: &str,
    ) -> Result<(Translate, bookrack_corpus::Corpus, Caller, String), ErrorData> {
        let handle = self.resolve_handle(Some(library))?;
        let ops = handle.ops();
        let translate = Translate::open(&ops.translate_db_path())
            .map_err(|e| translate_error_to_mcp(e.into()))?;
        let corpus = bookrack_corpus::Corpus::open_read_only(ops.corpus_db())
            .map_err(|e| translate_error_to_mcp(e.into()))?;
        Ok((
            translate,
            corpus,
            ops.effective_caller(),
            chrono::Utc::now().to_rfc3339(),
        ))
    }

    /// Plan one book's units and segments for one target language.
    #[tool(
        name = "translate.plan",
        description = "Plan the translation of one book (`intake_id`) into `target_lang`: one \
                       unit per chapter or section that directly holds text, one segment per \
                       paragraph, heading, footnote or caption; quotations and poems stay \
                       whole; formulas, code and tables are skipped and listed with the reason. \
                       A paragraph longer than the threshold (`max_chars`; by default 1200 \
                       chars for Latin and 600 for CJK text) is cut at sentence boundaries. \
                       `chapter_node_id` narrows the plan to one subtree; `witnesses` anchors \
                       other books on the planned units. Idempotent: existing units and \
                       segments come back marked `existed` and are never re-sliced. Creates the \
                       translation store when the library has none. Records one audit row \
                       carrying `reason`."
    )]
    async fn translate_plan(
        &self,
        Parameters(args): Parameters<translate_write::TranslatePlanArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let (translate, corpus, caller, now) = self.translate_write_stores(&args.library)?;
        let ctx = translate_write::WriteContext {
            caller: &caller,
            now: &now,
        };
        let result = translate_write::plan_logic(&translate, &corpus, &ctx, &args)
            .map_err(translate_error_to_mcp)?;
        respond_with(&result)
    }

    /// Replace the virgin segments of one unit with new spans.
    #[tool(
        name = "translate.resegment",
        description = "Replace the virgin segments of one unit (`unit_id`), those never \
                       proposed, imported or re-sliced, with `new_spans`: each a start leaf \
                       and char offset and an end leaf and char offset over the unit's own \
                       leaves, start inclusive and end exclusive. Merge adjacent short \
                       paragraphs into one span, or split one differently. Segments that carry \
                       work stay and no new span may touch their leaves. Records one audit \
                       row carrying `reason`."
    )]
    async fn translate_resegment(
        &self,
        Parameters(args): Parameters<translate_write::TranslateResegmentArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let (translate, corpus, caller, now) = self.translate_write_stores(&args.library)?;
        let ctx = translate_write::WriteContext {
            caller: &caller,
            now: &now,
        };
        let result = translate_write::resegment_logic(&translate, &corpus, &ctx, &args)
            .map_err(translate_error_to_mcp)?;
        respond_with(&result)
    }

    /// Record one stage of a proposal on a segment.
    #[tool(
        name = "translate.propose",
        description = "Record one stage of a translation on a segment: `draft` with `text`, \
                       `reflection` with `notes` (free text or a review-note JSON array, plus \
                       an optional revised `text`), or `final` with `text`, which moves the \
                       segment to proposed. Pass the `current_version` from \
                       translate.fetch_segment as `expected_version`; a segment that has moved \
                       on refuses the write. `rationale` is required and lands on the audit \
                       row with `cost_tokens`."
    )]
    async fn translate_propose(
        &self,
        Parameters(args): Parameters<translate_write::TranslateProposeArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let (translate, _corpus, caller, now) = self.translate_write_stores(&args.library)?;
        let ctx = translate_write::WriteContext {
            caller: &caller,
            now: &now,
        };
        let result = translate_write::propose_logic(&translate, &ctx, &args)
            .map_err(translate_error_to_mcp)?;
        respond_with(&result)
    }

    /// Lock a proposed segment's final text.
    #[tool(
        name = "translate.seal",
        description = "Lock the final text of a proposed segment. `source_kind` names where the \
                       text came from (`human`, `llm-draft`, `llm-reflected`, `edited`, \
                       `imported`) and is derived from the segment's history when absent; \
                       `actor_kind_override: \"human\"` records that a person approved it. \
                       Pass the `current_version` as `expected_version`. Records one audit row \
                       carrying `rationale` and `cost_tokens`. Embeds the source text and \
                       indexes the sealed segment in the translation memory, so the embed \
                       backend must be reachable; `tm_indexed` in the receipt says whether \
                       the memory took the row."
    )]
    async fn translate_seal(
        &self,
        Parameters(args): Parameters<translate_write::TranslateSealArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let (translate, corpus, caller, now) = self.translate_write_stores(&args.library)?;
        let handle = self.resolve_handle(Some(&args.library))?;
        let ops = handle.ops();
        let tm = translate_tm::tm_context(ops).map_err(translate_error_to_mcp)?;
        let ctx = translate_write::WriteContext {
            caller: &caller,
            now: &now,
        };
        // The corpus and catalog are released before the embedder is
        // awaited; the translation store travels into the seal.
        let plan = {
            let corpus = corpus;
            let catalog = bookrack_catalog::Catalog::open_read_only(ops.catalog_db())
                .map_err(|e| translate_error_to_mcp(e.into()))?;
            translate_write::seal_prepare(&translate, &corpus, Some(&catalog), &ctx, &args)
                .map_err(translate_error_to_mcp)?
        };
        let result = translate_write::seal_logic(translate, plan, &tm, &ctx, &args)
            .await
            .map_err(translate_error_to_mcp)?;
        respond_with(&result)
    }

    /// Fill a unit's empty segments with an existing translation.
    #[tool(
        name = "translate.import",
        description = "Fill the empty draft segments of one unit (`unit_id`) with an existing \
                       translation, one `fills` entry per segment, aligned by the caller. \
                       Each filled segment becomes proposed with `source_kind: imported` and \
                       reads as review work. All or nothing: a segment that already carries \
                       text refuses the whole batch. Records one audit row carrying `reason`."
    )]
    async fn translate_import(
        &self,
        Parameters(args): Parameters<translate_write::TranslateImportArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let (translate, _corpus, caller, now) = self.translate_write_stores(&args.library)?;
        let ctx = translate_write::WriteContext {
            caller: &caller,
            now: &now,
        };
        let result = translate_write::import_logic(&translate, &ctx, &args)
            .map_err(translate_error_to_mcp)?;
        respond_with(&result)
    }

    /// Rebuild the translation memory from the sealed segments.
    #[tool(
        name = "translate.tm_rebuild",
        description = "Rebuild the translation memory from every sealed segment of the \
                       library, or of one book with `intake_id`: drop the existing rows, \
                       embed each sealed segment's source text with the library's embedding \
                       model, and stamp the memory. Run it after switching the embedding \
                       model, or once to index segments sealed before the memory existed. \
                       A rebuild of one book requires a memory already stamped by this \
                       build; a rebuild cut short leaves an unstamped memory that every \
                       read refuses until a whole rebuild runs. Records one audit row \
                       carrying `reason`."
    )]
    async fn translate_tm_rebuild(
        &self,
        Parameters(args): Parameters<translate_write::TranslateTmRebuildArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let (translate, corpus, caller, now) = self.translate_write_stores(&args.library)?;
        let handle = self.resolve_handle(Some(&args.library))?;
        let ops = handle.ops();
        let tm = translate_tm::tm_context(ops).map_err(translate_error_to_mcp)?;
        let plan = {
            let corpus = corpus;
            let catalog = bookrack_catalog::Catalog::open_read_only(ops.catalog_db())
                .map_err(|e| translate_error_to_mcp(e.into()))?;
            translate_write::tm_rebuild_prepare(&translate, &corpus, Some(&catalog), &args)
                .map_err(translate_error_to_mcp)?
        };
        let ctx = translate_write::WriteContext {
            caller: &caller,
            now: &now,
        };
        let result = translate_write::tm_rebuild_logic(translate, plan, &tm, &ctx, &args)
            .await
            .map_err(translate_error_to_mcp)?;
        respond_with(&result)
    }

    /// Propose a glossary term, rendering or primary choice.
    #[tool(
        name = "translate.glossary_propose",
        description = "Propose to the glossary. `mode: create_term` records a new source term \
                       (`scope`, `scope_ref`, `source_lang`, `source_term`, `term_kind`) with \
                       its first rendering into `target_lang` (`target_term`, absent for a \
                       do-not-translate verdict; `faction`, `translator`, `citation`, \
                       `authority_ref`), made active and primary; a term already on that key is \
                       named as `existing_term_id` instead. `mode: add_translation` adds a \
                       candidate rendering to `term_id`; an identical one already recorded is \
                       named as `existing_translation_id`. `mode: set_primary` makes \
                       `translation_id` the primary rendering of `term_id`. The reply lists \
                       the term's renderings afterwards. `rationale` is required and lands on \
                       the audit row."
    )]
    async fn translate_glossary_propose(
        &self,
        Parameters(args): Parameters<translate_write::TranslateGlossaryProposeArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let (translate, _corpus, caller, now) = self.translate_write_stores(&args.library)?;
        let ctx = translate_write::WriteContext {
            caller: &caller,
            now: &now,
        };
        let result = translate_write::glossary_propose_logic(&translate, &ctx, &args)
            .map_err(translate_error_to_mcp)?;
        respond_with(&result)
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for BookrackServer {
    /// The published identity is this workspace's own, not the SDK's:
    /// rmcp's default fills `serverInfo` from the environment of the
    /// crate that compiled it, which names the SDK rather than the
    /// server. Agent clients list what this returns, and
    /// `bookrack doctor` matches the name to tell this daemon apart
    /// from another service on the same address.
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(rmcp::model::Implementation::new(
                bookrack_config::MCP_SERVER_NAME,
                env!("CARGO_PKG_VERSION"),
            ))
            .with_instructions(
                "Search and browse a local, offline library of books. Tools: \
             `library.stats` (counts), `library.list_books` / `library.find_books` \
             (browse and search the registry), `library.show_book` / `library.show_toc` \
             (per-book metadata and table of contents), `library.search` (vector \
             search across the whole library), `library.search_in_book` (vector \
             search confined to one book). Curation tools also write: the \
             `library.metadata.*` family edits a book's bibliographic record and \
             review status, and `reference.overlay_set` edits a reference entry. The \
             `translate.*` tools read the translation store: `translate.list_pending` \
             (what is left to translate), `translate.fetch_segment` (the package for \
             one segment), `translate.tm_search` (translation memory)."
                    .to_string(),
            )
    }

    /// Override the `#[tool_handler]`-generated dispatch so every tool
    /// call runs attributed to [`Caller::mcp`], regardless of the
    /// [`Caller`] baked into the shared [`Ops`] handle. The daemon
    /// builds one [`Ops`] tagged with its launch surface
    /// (`Caller::cli()`) and shares it across REPL,
    /// HTTP, and queue worker; without this wrap, both the recorded
    /// tool-call `source` and the `actor_kind` / `actor_detail` on
    /// write audit rows would carry the host surface's identity
    /// instead of `llm` / `mcp`.
    async fn call_tool(
        &self,
        request: rmcp::model::CallToolRequestParams,
        context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<rmcp::model::CallToolResponse, rmcp::ErrorData> {
        let tcc = rmcp::handler::server::tool::ToolCallContext::new(self, request, context);
        with_caller_override(Caller::mcp(), self.tool_router.call(tcc)).await
    }
}

/// Serve the streamable-HTTP surface on an already-bound `listener`
/// until the shutdown channel fires.
///
/// The socket arrives bound rather than as an address to bind: the
/// daemon takes it during bring-up
/// ([`bookrack_runtime::mcp_endpoint::bind_listener`]) so a port it
/// cannot have refuses the whole start, instead of failing inside a
/// task nobody observes until shutdown.
///
/// Two HTTP routes are mounted:
///
/// * `/mcp` — the MCP streamable-HTTP service. Connect an MCP client
///   to `http://<addr>/mcp`. Every tool resolves its target library
///   through the registry — by the `library` selector when present,
///   by the registry's rule for an unnamed call when absent. Write tools
///   require an explicit `library` name in their input; read tools
///   accept `library` as optional.
/// * `/session/logs` — a Server-Sent Events endpoint that streams
///   `LogEvent`s from `log_stream` as soon as they are produced. Each
///   SSE frame's `data:` payload is one log event serialised as JSON;
///   the stream stays open until the client disconnects or the
///   daemon shuts down.
///
/// `started_at` stamps the wall-clock instant the host daemon
/// considers itself "up"; `session.info` reports the elapsed seconds
/// against it. Callers typically capture this at the very top of their
/// `main` so the reported uptime spans configuration resolution and
/// embedding-store warm-up, not just the listener's lifetime.
///
/// `log_stream` is the in-process log fan-out handle returned by
/// `bookrack_obs::init`; the `session.logs_tail` tool reads its ring
/// buffer through it and the `/session/logs` SSE endpoint subscribes
/// to its broadcast channel.
///
/// `queue_state` is the shared snapshot of the ingest queue the
/// daemon's worker drives; a host that spawns no queue worker passes an
/// inert default.
///
/// `shutdown_tx` is the session-wide graceful-shutdown broadcaster
/// that the signal listener, the control-plane socket, the queue
/// worker, and this listener all subscribe to. The `session.shutdown` MCP tool fires it, after
/// publishing the `stopping` state on `event_stream`; this function also subscribes through `shutdown_rx` (the
/// receiver side of the same broadcast) for its own listener loop.
// Eight separate handles are the natural shape here: each is owned by a
// distinct subsystem (registry, info, log fan-out, queue, shutdown
// fan-in/out, listener address) that the caller threaded through its
// own state machine. Bundling them into a struct buys nothing — the
// only two call sites are already passing each handle exactly once —
// and would just trade names for repetition.
#[allow(clippy::too_many_arguments)]
pub async fn serve(
    registry: Arc<LibraryRegistry<OllamaEmbedClient>>,
    info_context: LibraryInfoContext,
    started_at: Instant,
    identity: DaemonIdentity,
    log_stream: LogStreamHandle,
    queue_state: Arc<Mutex<QueueState>>,
    shutdown_tx: broadcast::Sender<()>,
    event_stream: EventStreamHandle,
    listener: tokio::net::TcpListener,
    mut shutdown_rx: broadcast::Receiver<()>,
) -> eyre::Result<()> {
    let log_stream_for_sse = log_stream.clone();
    let service = StreamableHttpService::new(
        move || {
            Ok(BookrackServer::new(
                registry.clone(),
                info_context.clone(),
                started_at,
                identity.clone(),
                log_stream.clone(),
                queue_state.clone(),
                shutdown_tx.clone(),
                event_stream.clone(),
            ))
        },
        LocalSessionManager::default().into(),
        StreamableHttpServerConfig::default(),
    );
    let app = axum::Router::new().nest_service("/mcp", service).route(
        "/session/logs",
        axum::routing::get(move || {
            let handle = log_stream_for_sse.clone();
            sse_logs_handler(handle)
        }),
    );
    let addr = listener
        .local_addr()
        .map(|a| a.to_string())
        .unwrap_or_else(|_| "unknown".to_string());
    tracing::info!(%addr, "bookrack MCP server listening on /mcp");
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            let _ = shutdown_rx.recv().await;
        })
        .await
        .context("serve MCP server")?;
    Ok(())
}

/// SSE handler for `/session/logs`. Subscribes to the shared
/// [`LogStreamHandle`] broadcast channel and emits each event as one
/// SSE frame whose `data:` payload is the JSON-serialised event.
///
/// Receivers that fall behind get a `Lagged` error from the broadcast
/// channel and are silently skipped — the SSE stream stays open and
/// catches up with subsequent events rather than tearing the
/// connection down. Events whose JSON serialisation fails (which
/// should not happen for a well-formed `LogEvent`) are dropped the
/// same way.
///
/// `KeepAlive::default()` emits a comment-only frame every 15 seconds
/// so proxies that prune idle TCP connections leave the stream alone
/// during quiet periods.
async fn sse_logs_handler(
    handle: LogStreamHandle,
) -> Sse<impl Stream<Item = Result<Event, std::convert::Infallible>>> {
    let rx = handle.subscribe();
    let stream = BroadcastStream::new(rx).filter_map(
        |item| -> Option<Result<Event, std::convert::Infallible>> {
            let ev = item.ok()?;
            let data = serde_json::to_string(&ev).ok()?;
            Some(Ok(Event::default().data(data)))
        },
    );
    Sse::new(stream).keep_alive(KeepAlive::default())
}

/// Spawn the MCP listener as a session-scoped task against a running
/// [`DaemonRuntime`](bookrack_runtime::DaemonRuntime), taking the
/// socket the runtime bound during bring-up. Returns `None` when the
/// runtime came up with MCP disabled (`--no-mcp`), so the daemon runs
/// without an HTTP surface. Shared by every daemon host (CLI, GUI,
/// headless) so the listener wiring has one source.
///
/// Takes `&mut` because the bound socket moves out of the runtime and
/// into the task: a second call finds nothing left to serve and is a
/// caller-side bug, reported as such rather than silently leaving the
/// session without the endpoint it announced.
pub fn spawn_listener(
    runtime: &mut bookrack_runtime::DaemonRuntime,
) -> Option<tokio::task::JoinHandle<eyre::Result<()>>> {
    let Some(listener) = runtime.mcp_listener.take() else {
        if runtime.mcp_label == "disabled" {
            tracing::info!("MCP listener disabled (--no-mcp); session running without /mcp");
        } else {
            tracing::error!(
                mcp = %runtime.mcp_label,
                "MCP socket already taken; session running without /mcp",
            );
        }
        return None;
    };
    let registry = Arc::clone(&runtime.registry);
    let info_context = runtime.info_context.clone();
    let started_at = runtime.started_at;
    let identity = runtime.identity.clone();
    let log_stream = runtime.log_stream.clone();
    let queue_state = Arc::clone(&runtime.queue_state);
    let shutdown_tx = runtime.shutdown_tx.clone();
    let event_stream = runtime.event_stream.clone();
    let rx = runtime.shutdown_tx.subscribe();
    Some(tokio::spawn(async move {
        serve(
            registry,
            info_context,
            started_at,
            identity,
            log_stream,
            queue_state,
            shutdown_tx,
            event_stream,
            listener,
            rx,
        )
        .await
    }))
}

bookrack_core::fixed_settings! {
    owner = "mcp";
    "mcp.queue_status_recent" = SESSION_QUEUE_STATUS_RECENT,
        "recent jobs one queue-status answer carries alongside the counts",
        acts on "session.queue_status";
    "translate.neighbors_default" = translate::DEFAULT_NEIGHBORS,
        "neighbouring segments on each side of a fetched one when the caller does not say",
        acts on "translate.fetch_segment";
    "translate.neighbors_max" = translate::MAX_NEIGHBORS,
        "most neighbouring segments a caller may ask for on each side",
        acts on "translate.fetch_segment";
    "translate.tm_limit_default" = translate::DEFAULT_TM_LIMIT,
        "translation-memory hits returned when the caller does not say",
        acts on "translate.tm_search";
    "translate.tm_limit_max" = translate::MAX_TM_LIMIT,
        "most translation-memory hits a caller may ask for",
        acts on "translate.tm_search";
    "translate.plan.max_chars_latin" = translate_write::MAX_CHARS_LATIN,
        "chars a Latin-script leaf may hold before a plan cuts it at sentence boundaries",
        acts on "translate.plan";
    "translate.plan.max_chars_cjk" = translate_write::MAX_CHARS_CJK,
        "chars a CJK-script leaf may hold before a plan cuts it at sentence boundaries",
        acts on "translate.plan";
    "translate.tm_weight_human" = translate_tm::TM_WEIGHT_HUMAN,
        "score weight of a memory row a person wrote or approved",
        acts on "translate.tm_search";
    "translate.tm_weight_edited" = translate_tm::TM_WEIGHT_EDITED,
        "score weight of a memory row imported and then reviewed by a person",
        acts on "translate.tm_search";
    "translate.tm_weight_llm_reflected" = translate_tm::TM_WEIGHT_LLM_REFLECTED,
        "score weight of a memory row a machine drafted and reflected on",
        acts on "translate.tm_search";
    "translate.tm_weight_llm_draft" = translate_tm::TM_WEIGHT_LLM_DRAFT,
        "score weight of a memory row a machine sealed straight from its draft",
        acts on "translate.tm_search";
    "translate.tm_weight_imported" = translate_tm::TM_WEIGHT_IMPORTED,
        "score weight of a memory row imported and never reviewed",
        acts on "translate.tm_search";
    "translate.tm_overfetch" = translate_tm::TM_OVERFETCH,
        "memory candidates fetched per hit wanted before weighting reorders them",
        acts on "translate.tm_search";
    "translate.tm_package_hits" = translate_tm::TM_PACKAGE_HITS,
        "most memory hits a fetched segment package carries",
        acts on "translate.fetch_segment";
    "translate.tm_embed_batch" = translate_tm::TM_EMBED_BATCH,
        "sealed segments embedded per request when the memory is rebuilt",
        acts on "translate.tm_rebuild";
}

/// Enumerate every MCP tool the live server exposes. Calls into the
/// static [`BookrackServer::tool_router`] generated by rmcp's
/// `#[tool_router]` macro, so the list stays in lockstep with the
/// `#[tool]` annotations above without a separate registry.
///
/// The daemon's control plane reaches for this list at startup so
/// `daemon.mcp_tools` can answer without spinning up an MCP transport.
pub fn list_tools() -> Vec<bookrack_runtime::control::methods::meta::McpToolInfo> {
    BookrackServer::tool_router()
        .list_all()
        .into_iter()
        .map(
            |tool| bookrack_runtime::control::methods::meta::McpToolInfo {
                name: tool.name.to_string(),
                description: tool.description.map(|d| d.to_string()).unwrap_or_default(),
            },
        )
        .collect()
}

#[cfg(test)]
mod tests {
    use bookrack_core::ItemKind;
    use bookrack_ops::Citation;
    use bookrack_ops::dto::{
        BookDetail, BookSummary, ContextWindow, ContributorEntry, LibraryStats, ListBooksResult,
        Passage, SpanText, Toc, TocNode, TocNodes, TocSlimEntry,
    };
    use bookrack_query::NodeId;

    fn citation(node: i64) -> Citation {
        Citation {
            text: "passage".to_string(),
            breadcrumb: "A Test Book \u{203a} Chapter One".to_string(),
            intake_id: NodeId::new(node).partition().get(),
            kind: ItemKind::Book,
            toc_position: Some(0),
            enclosing_node_id: Some(NodeId::new(node).partition().root()),
            start_node_id: NodeId::new(node),
            start_char_offset: 0,
            end_node_id: NodeId::new(node),
            end_char_offset: 7,
            norm_chunk_sha256: "sha".to_string(),
            distance: 0.1,
            rerank_score: None,
        }
    }

    #[test]
    fn search_citations_serialize_as_an_array_with_bare_int_node_ids() {
        let json = serde_json::to_string(&[citation(100_000_001)]).expect("serialize");
        let value: serde_json::Value = serde_json::from_str(&json).expect("parse");
        assert!(value.is_array());
        assert_eq!(value[0]["start_node_id"], serde_json::json!(100_000_001));
        assert_eq!(value[0]["breadcrumb"], "A Test Book \u{203a} Chapter One");
    }

    #[test]
    fn book_summary_serializes_with_owned_strings() {
        let summary = BookSummary {
            intake_id: 1,
            title: Some("A Title".to_string()),
            format: Some("epub".to_string()),
            status: "extracted".to_string(),
            top_contributor: Some("An Author".to_string()),
            source_filename: Some("book.epub".to_string()),
            awaiting_text: None,
        };
        let value = serde_json::to_value(&summary).expect("serialize");
        assert_eq!(value["intake_id"], 1);
        assert_eq!(value["title"], "A Title");
        assert_eq!(value["status"], "extracted");
        assert_eq!(value["source_filename"], "book.epub");
    }

    #[test]
    fn book_detail_carries_an_ordered_effective_biblio_map() {
        let mut biblio = std::collections::BTreeMap::new();
        biblio.insert("title".to_string(), "T".to_string());
        biblio.insert("publisher".to_string(), "P".to_string());
        let detail = BookDetail {
            intake_id: 7,
            title: Some("T".to_string()),
            format: Some("pdf".to_string()),
            status: "embedded".to_string(),
            source_path: Some("library/book.pdf".to_string()),
            source_filename: Some("book.pdf".to_string()),
            source_sha256: "0".repeat(64),
            intake_at: "2026-01-01T00:00:00Z".to_string(),
            page_count: Some(612),
            byte_size: Some(4096),
            effective_biblio: biblio,
            overrides: Vec::new(),
            contributors: vec![ContributorEntry {
                contributor_id: 1,
                role: "author".to_string(),
                ordinal: 0,
                name: "An Author".to_string(),
                nationality: None,
                origin: "extracted".to_string(),
            }],
            toc_stats: Some(bookrack_ops::dto::TocStats {
                entry_count: 885,
                max_depth: 2,
            }),
        };
        let value = serde_json::to_value(&detail).expect("serialize");
        assert_eq!(value["toc_stats"]["entry_count"], 885);
        assert_eq!(value["toc_stats"]["max_depth"], 2);
        assert_eq!(value["effective_biblio"]["title"], "T");
        assert_eq!(value["contributors"][0]["role"], "author");
        assert_eq!(value["source_filename"], "book.pdf");
        assert_eq!(value["source_path"], "library/book.pdf");
        assert_eq!(value["intake_at"], "2026-01-01T00:00:00Z");
        assert_eq!(value["page_count"], 612);
        assert_eq!(value["byte_size"], 4096);
        assert!(
            value["source_sha256"]
                .as_str()
                .is_some_and(|s| s.len() == 64)
        );
    }

    #[test]
    fn list_books_result_carries_total_and_truncated_flag() {
        let page = ListBooksResult {
            books: Vec::new(),
            total: 42,
            truncated: true,
        };
        let value = serde_json::to_value(&page).expect("serialize");
        assert_eq!(value["total"], 42);
        assert_eq!(value["truncated"], true);
    }

    #[test]
    fn empty_library_stats_serialize_as_empty_maps() {
        let stats = LibraryStats::default();
        let value = serde_json::to_value(&stats).expect("serialize");
        assert!(value["intake_counts_by_status"].is_object());
        assert_eq!(
            value["intake_counts_by_status"].as_object().unwrap().len(),
            0
        );
    }

    #[test]
    fn toc_serializes_with_its_pagination_fields() {
        let toc = Toc {
            intake_id: 1,
            nodes: TocNodes::Full(vec![TocNode {
                node_id: 100_000_001,
                parent_id: None,
                title: Some("Root".to_string()),
                depth: 0,
                ordinal: 0,
                toc_lo: Some(1),
                toc_hi: Some(50),
            }]),
            total: 3,
            next_offset: Some(1),
            truncated: true,
        };
        let value = serde_json::to_value(&toc).expect("serialize");
        assert_eq!(value["intake_id"], 1);
        assert_eq!(value["nodes"][0]["node_id"], 100_000_001);
        assert_eq!(value["nodes"][0].as_object().unwrap().len(), 7);
        assert_eq!(value["total"], 3);
        assert_eq!(value["next_offset"], 1);
        assert_eq!(value["truncated"], true);
    }

    #[test]
    fn slim_toc_entries_serialize_as_a_bare_three_field_array() {
        let toc = Toc {
            intake_id: 1,
            nodes: TocNodes::Slim(vec![TocSlimEntry {
                node_id: 100_000_001,
                title: Some("Chapter One".to_string()),
                depth: 1,
            }]),
            total: 1,
            next_offset: None,
            truncated: false,
        };
        let value = serde_json::to_value(&toc).expect("serialize");
        // The untagged enum must not wrap the array in a variant tag.
        assert!(value["nodes"].is_array());
        let entry = value["nodes"][0].as_object().expect("entry object");
        assert_eq!(entry.len(), 3);
        assert_eq!(entry["node_id"], 100_000_001);
        assert_eq!(entry["title"], "Chapter One");
        assert_eq!(entry["depth"], 1);
    }

    #[test]
    fn context_window_serializes_with_its_anchor_and_passages() {
        let window = ContextWindow {
            intake_id: 1,
            anchor_node_id: 100_000_002,
            passages: vec![Passage {
                node_id: 100_000_002,
                node_type: "paragraph".to_string(),
                toc_position: 7,
                page_index_start: Some(3),
                text: "the passage body".to_string(),
            }],
            truncated: false,
        };
        let value = serde_json::to_value(&window).expect("serialize");
        assert_eq!(value["intake_id"], 1);
        assert_eq!(value["anchor_node_id"], 100_000_002);
        assert_eq!(value["passages"][0]["node_type"], "paragraph");
        assert_eq!(value["passages"][0]["toc_position"], 7);
        assert_eq!(value["passages"][0]["text"], "the passage body");
        assert_eq!(value["truncated"], false);
    }

    #[test]
    fn span_text_serializes_with_its_cursor() {
        let span = SpanText {
            intake_id: 1,
            node_id: 100_000_001,
            title: Some("Chapter One".to_string()),
            toc_lo: Some(0),
            toc_hi: Some(42),
            passages: Vec::new(),
            next_offset: Some(17),
            truncated: true,
        };
        let value = serde_json::to_value(&span).expect("serialize");
        assert_eq!(value["node_id"], 100_000_001);
        assert_eq!(value["title"], "Chapter One");
        assert_eq!(value["toc_lo"], 0);
        assert_eq!(value["next_offset"], 17);
        assert_eq!(value["truncated"], true);
    }

    #[test]
    fn search_args_default_to_no_exclusions() {
        let args: super::SearchArgs =
            serde_json::from_value(serde_json::json!({ "query": "hello" })).expect("parse");
        assert!(args.exclude_book_intake_ids.is_empty());
        assert!(args.exclude_paper_intake_ids.is_empty());
        assert!(
            args.overrides_excluding(&args.exclude_book_intake_ids)
                .exclude_partitions
                .is_empty(),
            "an omitted list must reach the store as no filter at all",
        );
    }

    #[test]
    fn search_args_project_each_sides_exclusions_separately() {
        let args: super::SearchArgs = serde_json::from_value(serde_json::json!({
            "query": "hello",
            "kind": "all",
            "exclude_book_intake_ids": [2, 5],
            "exclude_paper_intake_ids": [9],
        }))
        .expect("parse");
        use bookrack_core::PartitionIdx;
        assert_eq!(
            args.overrides_excluding(&args.exclude_book_intake_ids)
                .exclude_partitions,
            vec![PartitionIdx::new(2), PartitionIdx::new(5)],
        );
        assert_eq!(
            args.overrides_excluding(&args.exclude_paper_intake_ids)
                .exclude_partitions,
            vec![PartitionIdx::new(9)],
        );
    }

    #[test]
    fn search_args_reject_the_other_sides_exclusion_list() {
        for (kind, field) in [
            ("book", "exclude_paper_intake_ids"),
            ("paper", "exclude_book_intake_ids"),
        ] {
            let args: super::SearchArgs = serde_json::from_value(serde_json::json!({
                "query": "hello",
                "kind": kind,
                field: [9],
            }))
            .expect("parse");
            let err = args
                .checked_kind()
                .expect_err("the mismatched list is refused");
            assert_eq!(err.code, rmcp::model::ErrorCode::INVALID_PARAMS);
            assert!(
                err.message.contains(field) && err.message.contains(kind),
                "the message must name the field and the kind: {}",
                err.message
            );
        }
        // Each kind admits the list that belongs to it.
        for (kind, field) in [
            ("book", "exclude_book_intake_ids"),
            ("paper", "exclude_paper_intake_ids"),
        ] {
            let args: super::SearchArgs = serde_json::from_value(serde_json::json!({
                "query": "hello",
                "kind": kind,
                field: [9],
            }))
            .expect("parse");
            assert_eq!(args.checked_kind().expect("admissible"), kind);
        }
        // `all` searches both sides, so both lists apply at once.
        let args: super::SearchArgs = serde_json::from_value(serde_json::json!({
            "query": "hello",
            "kind": "all",
            "exclude_book_intake_ids": [2],
            "exclude_paper_intake_ids": [9],
        }))
        .expect("parse");
        assert_eq!(args.checked_kind().expect("admissible"), "all");
    }

    #[test]
    fn search_args_kind_defaults_to_none_for_book_side_behavior() {
        let args: super::SearchArgs =
            serde_json::from_value(serde_json::json!({ "query": "hello" })).expect("parse");
        assert!(
            args.kind.is_none(),
            "omitting kind must leave the field absent so the handler defaults to book",
        );
    }

    #[test]
    fn search_args_kind_accepts_paper_and_all() {
        for value in ["book", "paper", "all"] {
            let args: super::SearchArgs = serde_json::from_value(serde_json::json!({
                "query": "hello",
                "kind": value,
            }))
            .expect("parse");
            assert_eq!(args.kind.as_deref(), Some(value));
        }
    }

    #[test]
    fn paper_summary_serializes_paper_specific_fields() {
        use bookrack_ops::dto::PaperSummary;
        let summary = PaperSummary {
            intake_id: 1,
            title: Some("On Test Spaces".to_string()),
            format: Some("pdf".to_string()),
            status: "embedded".to_string(),
            top_contributor: Some("First Author".to_string()),
            doi: Some("10.5555/x.1".to_string()),
            arxiv_id: Some("0000.00001".to_string()),
            container_title: Some("Synthetic Journal".to_string()),
            year: Some("2020".to_string()),
            source_filename: Some("paper.pdf".to_string()),
        };
        let value = serde_json::to_value(&summary).expect("serialize");
        assert_eq!(value["intake_id"], 1);
        assert_eq!(value["doi"], "10.5555/x.1");
        assert_eq!(value["arxiv_id"], "0000.00001");
        assert_eq!(value["container_title"], "Synthetic Journal");
        assert_eq!(value["year"], "2020");
        assert_eq!(value["source_filename"], "paper.pdf");
    }

    #[test]
    fn library_stats_papers_section_is_omitted_when_absent() {
        let stats = LibraryStats {
            intake_counts_by_status: std::collections::BTreeMap::new(),
            intake_count_by_format: std::collections::BTreeMap::new(),
            book_state_counts_by_stage: std::collections::BTreeMap::new(),
            retrieval_issue_counts_by_status: std::collections::BTreeMap::new(),
            papers: None,
        };
        let value = serde_json::to_value(&stats).expect("serialize");
        assert!(
            value.get("papers").is_none(),
            "the papers section must be omitted when the book-only handle reports stats"
        );
    }

    #[test]
    fn read_context_args_without_kind_default_to_book() {
        let payload = serde_json::json!({ "node_id": 42 });
        let args: super::ReadContextArgs = serde_json::from_value(payload).expect("deserialize");
        assert_eq!(args.kind, ItemKind::Book);
    }

    #[test]
    fn read_context_args_accept_an_explicit_paper_kind() {
        let payload = serde_json::json!({ "node_id": 42, "kind": "paper" });
        let args: super::ReadContextArgs = serde_json::from_value(payload).expect("deserialize");
        assert_eq!(args.kind, ItemKind::Paper);
    }

    #[test]
    fn read_span_args_without_kind_default_to_book() {
        let payload = serde_json::json!({ "node_id": 7 });
        let args: super::ReadSpanArgs = serde_json::from_value(payload).expect("deserialize");
        assert_eq!(args.kind, ItemKind::Book);
    }

    #[test]
    fn reference_errors_split_into_caller_input_and_environmental() {
        use rmcp::model::ErrorCode;

        use super::reference::ReferenceError;

        let invalid = [
            ReferenceError::InvalidArgument("bad".to_string()),
            ReferenceError::UnknownOverlayProperty {
                key: "bogus".to_string(),
            },
        ];
        for err in invalid {
            let mapped = super::reference_error_to_mcp(err);
            assert_eq!(mapped.code, ErrorCode::INVALID_PARAMS, "{}", mapped.message);
        }
        let mapped = super::reference_error_to_mcp(ReferenceError::Refs(
            bookrack_refs::RefsError::SchemaTooNew {
                found: 99,
                supported: 1,
            },
        ));
        assert_eq!(mapped.code, ErrorCode::INTERNAL_ERROR);
    }

    #[test]
    fn the_find_books_schema_does_not_disclaim_the_category_filter() {
        // A field's doc comment becomes that parameter's `description`
        // in the published tool schema, which is all a client reads
        // before deciding whether a parameter is worth sending. A
        // disclaimer there makes an implemented, tested filter
        // unreachable in practice, however the tool description and
        // `docs/control-plane.md` word it.
        let tool = super::BookrackServer::tool_router()
            .list_all()
            .into_iter()
            .find(|tool| tool.name == "library.find_books")
            .expect("library.find_books is a published tool");
        let schema = serde_json::to_string(&tool.input_schema).expect("serialise input schema");

        for disclaimer in ["not honoured", "Reserved hook", "future release"] {
            assert!(
                !schema.contains(disclaimer),
                "the parameter schema says {disclaimer:?} about a filter the server applies: \
                 {schema}"
            );
        }
        assert!(
            schema.contains("categories"),
            "the schema carries no `categories` parameter at all: {schema}"
        );
    }
}
