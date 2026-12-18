//! `bookrack papers <action>` and `bookrack glean` — paper-side surface
//! implemented as thin control-plane clients. `glean` submits to the
//! glean queue (`glean.submit`, the paper-side peer of
//! `ingest.submit`); list /
//! find / show / toc route to the read-side `library.*` reads added
//! alongside the book-side surface; `export-csl` calls the
//! `papers.export_csl` read; `remove` calls the `papers.remove`
//! write.

use std::path::{Path, PathBuf};

use bookrack_cli::daemon_call::DEFAULT_AWAIT_STALL_TIMEOUT;
use bookrack_cli::error::BookrackCliError;
use bookrack_cli::library_param::prepare;
use bookrack_cli::render::confirm::ConfirmMode;
use bookrack_cli::render::dryrun::RenderDryrun;
use bookrack_cli::render::human::truncate_to;
use bookrack_cli::render::progress::SurfaceKind;
use bookrack_cli::render::table::{KvTable, RowTable};
use bookrack_cli::render::{OutputMode, ctx};
use bookrack_cli_grammar::{
    PapersAction, PapersCorpusAction, PapersDryrunArgs, PapersFindArgs, PapersIngestArgs,
    PapersListArgs, PapersRemoveArgs, PapersStampsAction, PapersVectorsAction,
};
use bookrack_core::{ItemKind, TypedItemId};
use bookrack_ops::pipeline::dryrun::{DryrunOutcome, DryrunPaperSummary};
use eyre::Result;
use serde_json::{Value, json};

use super::helpers;
use super::helpers::DestructivePrompt;
use super::job_wait::{self, Daemon};
use super::listing::{page_footer, row_id};
use super::show;

pub async fn run(
    action: PapersAction,
    runtime_dir: Option<PathBuf>,
    default_audit_profile: Option<String>,
) -> Result<()> {
    match action {
        PapersAction::List(args) => list(args, runtime_dir).await,
        PapersAction::Find(args) => find(args, runtime_dir).await,
        PapersAction::Show { intake_id } => show(intake_id, runtime_dir).await,
        PapersAction::Toc { intake_id } => toc(intake_id, runtime_dir).await,
        PapersAction::ExportCsl { intake_id } => export_csl(intake_id, runtime_dir).await,
        PapersAction::Source { intake_id } => source(intake_id, runtime_dir).await,
        PapersAction::Remove(args) => remove(args, runtime_dir).await,
        PapersAction::Corpus { action } => corpus(action, runtime_dir).await,
        PapersAction::Vectors { action } => vectors(action, runtime_dir).await,
        PapersAction::Stamps { action } => stamps(action, runtime_dir).await,
        PapersAction::Dryrun(args) => dryrun(args, runtime_dir).await,
        PapersAction::Metadata { action } => {
            metadata(action, runtime_dir, default_audit_profile).await
        }
    }
}

// Parallel implementation: cli-kind-verbs.
async fn metadata(
    action: bookrack_cli_grammar::PapersMetadataAction,
    runtime_dir: Option<PathBuf>,
    default_audit_profile: Option<String>,
) -> Result<()> {
    use bookrack_cli_grammar::PapersMetadataAction;
    let runtime_dir = runtime_dir.as_deref();
    match action {
        PapersMetadataAction::Reaudit {
            intake_id,
            audit_profile,
        } => {
            let mut params = json!({ "intake_id": intake_id });
            if let Some(name) = audit_profile.or(default_audit_profile) {
                params["audit_profile"] = Value::String(name);
            }
            let response =
                helpers::send(runtime_dir, prepare("papers.metadata.reaudit", params)?).await?;
            let verdict = response
                .get("verdict")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let confidence = response
                .get("confidence")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let previous_verdict = response
                .get("previous_verdict")
                .and_then(Value::as_str)
                .unwrap_or("unset");
            let previous_confidence = response
                .get("previous_confidence")
                .and_then(Value::as_str)
                .unwrap_or("unset");
            let sentence = format!(
                "Reaudited paper {intake_id}: verdict {verdict} (was {previous_verdict}), \
                 confidence {confidence} (was {previous_confidence})."
            );
            emit_metadata_outcome(&response, sentence);
            Ok(())
        }
        PapersMetadataAction::Set {
            intake_id,
            field,
            value,
            reason,
            confirmed,
        } => {
            let mut params = json!({
                "intake_id": intake_id,
                "field": field,
                "value": value,
                "confirmed": confirmed,
            });
            if let Some(reason) = reason {
                params["reason"] = Value::String(reason);
            }
            let response =
                helpers::send(runtime_dir, prepare("papers.metadata.set", params)?).await?;
            emit_metadata_outcome(
                &response,
                format!("Set {field} on paper {intake_id} to {value:?}."),
            );
            Ok(())
        }
        PapersMetadataAction::Clear {
            intake_id,
            field,
            reason,
        } => {
            let mut params = json!({ "intake_id": intake_id, "field": field });
            if let Some(reason) = reason {
                params["reason"] = Value::String(reason);
            }
            let response =
                helpers::send(runtime_dir, prepare("papers.metadata.clear", params)?).await?;
            let removed = response
                .get("removed")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let sentence = if removed {
                format!("Cleared override on {field} for paper {intake_id}.")
            } else {
                format!("No override on {field} for paper {intake_id} to clear.")
            };
            emit_metadata_outcome(&response, sentence);
            Ok(())
        }
        PapersMetadataAction::Void {
            intake_id,
            field,
            reason,
        } => {
            let mut params = json!({ "intake_id": intake_id, "field": field });
            if let Some(reason) = reason {
                params["reason"] = Value::String(reason);
            }
            let response =
                helpers::send(runtime_dir, prepare("papers.metadata.void", params)?).await?;
            emit_metadata_outcome(&response, format!("Voided {field} on paper {intake_id}."));
            Ok(())
        }
        PapersMetadataAction::Ack { intake_id, reason } => {
            review_status_call(
                runtime_dir,
                "papers.metadata.ack",
                intake_id,
                Some(reason),
                "acknowledged",
            )
            .await
        }
        PapersMetadataAction::Approve { intake_id, reason } => {
            review_status_call(
                runtime_dir,
                "papers.metadata.approve",
                intake_id,
                reason,
                "approved",
            )
            .await
        }
        PapersMetadataAction::Reject { intake_id, reason } => {
            review_status_call(
                runtime_dir,
                "papers.metadata.reject",
                intake_id,
                Some(reason),
                "rejected",
            )
            .await
        }
        PapersMetadataAction::Reopen { intake_id, reason } => {
            review_status_call(
                runtime_dir,
                "papers.metadata.reopen",
                intake_id,
                reason,
                "pending",
            )
            .await
        }
        PapersMetadataAction::ContributorAdd {
            intake_id,
            role,
            name,
            family,
            given,
            orcid,
            reason,
        } => {
            let mut params = json!({
                "intake_id": intake_id,
                "role": role,
                "name": name,
            });
            if let Some(family) = family {
                params["family"] = Value::String(family);
            }
            if let Some(given) = given {
                params["given"] = Value::String(given);
            }
            if let Some(orcid) = orcid {
                params["orcid"] = Value::String(orcid);
            }
            if let Some(reason) = reason {
                params["reason"] = Value::String(reason);
            }
            let response = helpers::send(
                runtime_dir,
                prepare("papers.metadata.contributor_add", params)?,
            )
            .await?;
            let id = response.get("contributor_id").and_then(Value::as_i64);
            let sentence = format!(
                "Added contributor to paper {intake_id} (contributor_id={}).",
                id.map_or("unknown".to_string(), |i| i.to_string()),
            );
            emit_metadata_outcome(&response, sentence);
            Ok(())
        }
        PapersMetadataAction::ContributorRemove {
            intake_id,
            contributor_id,
            reason,
        } => {
            let mut params = json!({
                "intake_id": intake_id,
                "contributor_id": contributor_id,
            });
            if let Some(reason) = reason {
                params["reason"] = Value::String(reason);
            }
            let response = helpers::send(
                runtime_dir,
                prepare("papers.metadata.contributor_remove", params)?,
            )
            .await?;
            let removed = response
                .get("removed")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let sentence = if removed {
                format!("Removed contributor {contributor_id}.")
            } else {
                format!("No contributor {contributor_id} to remove.")
            };
            emit_metadata_outcome(&response, sentence);
            Ok(())
        }
    }
}

async fn review_status_call(
    runtime_dir: Option<&Path>,
    method: &str,
    intake_id: i64,
    reason: Option<String>,
    pretty_status: &str,
) -> Result<()> {
    let mut params = json!({ "intake_id": intake_id });
    if let Some(reason) = reason {
        params["reason"] = Value::String(reason);
    }
    let response = helpers::send(runtime_dir, prepare(method, params)?).await?;
    emit_metadata_outcome(
        &response,
        format!("Paper {intake_id} review status is now {pretty_status}."),
    );
    Ok(())
}

/// Prints the outcome of one `papers metadata` write in the mode the
/// operator asked for; the human sentence names the library the reply
/// reports.
fn emit_metadata_outcome(response: &Value, sentence: String) {
    helpers::emit_outcome(response, Some(name_library(response, sentence)));
}

/// `sentence` followed by ` Library: <name>.` when the reply names the
/// library the write acted on, and unchanged when it does not.
fn name_library(response: &Value, sentence: String) -> String {
    match response.get("library").and_then(Value::as_str) {
        Some(library) => format!("{sentence} Library: {library}."),
        None => sentence,
    }
}

// Parallel implementation: cli-kind-verbs.
async fn dryrun(args: PapersDryrunArgs, runtime_dir: Option<PathBuf>) -> Result<()> {
    let params = json!({
        "path": args.path,
        "out": args.out,
        "no_chunk": args.no_chunk,
    });
    let value = helpers::send(runtime_dir.as_deref(), prepare("papers.dryrun", params)?).await?;
    let outcome: DryrunOutcome<DryrunPaperSummary> = serde_json::from_value(value)
        .map_err(|e| eyre::eyre!("papers.dryrun response did not match: {e}"))?;
    outcome.render(args.stdout)
}

// Parallel implementation: cli-kind-verbs.
async fn corpus(action: PapersCorpusAction, runtime_dir: Option<PathBuf>) -> Result<()> {
    match action {
        PapersCorpusAction::Rebuild {
            include_vectors,
            paper,
            stale_only,
            dry_run,
            yes,
        } => {
            let call = prepare(
                "papers.corpus_rebuild",
                json!({
                    "include_vectors": include_vectors,
                    "paper": paper,
                    "stale_only": stale_only,
                }),
            )?;
            let prompt = if include_vectors {
                "About to overwrite papers_corpus.db node rows for the intakes\n\
                 above, then re-embed each paper's abstract into lancedb_papers.\n\
                 This is irreversible (the existing corpus tree is replaced).\n\
                 Type 'yes' to continue: "
                    .to_string()
            } else {
                format!(
                    "About to overwrite papers_corpus.db node rows for the intakes\n\
                     above. lancedb_papers will retain its current chunks; the\n\
                     index_meta build stamps are re-stamped from the existing chunks\n\
                     so search can continue to run. Re-embed with\n\
                     `bookrack papers vectors reembed --library {}` if you bumped the\n\
                     chunking or normalization algorithm. This is irreversible (the\n\
                     existing corpus tree is replaced).\n\
                     Type 'yes' to continue: ",
                    call.library().unwrap_or("<name>")
                )
            };
            let client = helpers::connect(runtime_dir.as_deref()).await?;
            helpers::run_pinned_destructive(client, call, dry_run, yes, &prompt).await
        }
    }
}

// Parallel implementation: cli-kind-verbs.
async fn vectors(action: PapersVectorsAction, runtime_dir: Option<PathBuf>) -> Result<()> {
    let runtime_dir = runtime_dir.as_deref();
    match action {
        PapersVectorsAction::Rebuild {
            kind,
            num_partitions,
            num_sub_vectors,
            num_bits,
            nprobes,
            refine_factor,
        } => {
            let params = json!({
                "kind": kind,
                "num_partitions": num_partitions,
                "num_sub_vectors": num_sub_vectors,
                "num_bits": num_bits,
                "nprobes": nprobes,
                "refine_factor": refine_factor,
            });
            let reply =
                helpers::send_queued(runtime_dir, prepare("papers.vectors_rebuild", params)?)
                    .await?;
            helpers::emit_outcome(&reply, super::vectors::rebuild_sentence(&reply));
            Ok(())
        }
        PapersVectorsAction::Drop { yes } => {
            let call = prepare("papers.vectors_drop", json!({}))?;
            let client = helpers::connect(runtime_dir).await?;
            helpers::run_destructive(
                client,
                call,
                yes,
                false,
                DestructivePrompt {
                    mode: ConfirmMode::Soft,
                    text: "About to drop the ANN index over the paper vector store.\n\
                           Search falls back to a full scan until the next\n\
                           `papers vectors rebuild`. Type 'yes' to continue:",
                    unanswered_hint:
                        "papers vectors drop removes the paper ANN index; pass --yes to confirm",
                    outcome: super::vectors::drop_sentence,
                },
            )
            .await
        }
        PapersVectorsAction::Reembed {
            paper,
            stale_only,
            dry_run,
            yes,
        } => {
            let call = prepare(
                "papers.vectors_reembed",
                json!({
                    "paper": paper,
                    "stale_only": stale_only,
                }),
            )?;
            let client = helpers::connect(runtime_dir).await?;
            helpers::run_pinned_destructive(
                client,
                call,
                dry_run,
                yes,
                "About to delete-and-rewrite the paper chunk rows above.\n\
                 Existing vectors will be overwritten by fresh embeddings\n\
                 from the currently configured model. This is irreversible.\n\
                 Type 'yes' to continue: ",
            )
            .await
        }
        PapersVectorsAction::Reset { yes, resume } => {
            let call = prepare("papers.vectors_reset", json!({ "resume": resume }))?;
            let client = helpers::connect(runtime_dir).await?;
            helpers::run_destructive(
                client,
                call,
                yes,
                resume,
                DestructivePrompt {
                    mode: ConfirmMode::Hard { token: "RESET" },
                    text: "This drops the paper chunks table and re-embeds every paper abstract from the corpus tree.\n\
                           The old vectors are unrecoverable.\n\
                           Type RESET (exact, uppercase) to continue:",
                    unanswered_hint:
                        "papers vectors reset drops the existing paper vectors; pass --yes to confirm",
                    outcome: |reply| super::vectors::reset_sentence(reply, "paper intake"),
                },
            )
            .await
        }
    }
}

// Parallel implementation: cli-kind-verbs.
async fn stamps(action: PapersStampsAction, runtime_dir: Option<PathBuf>) -> Result<()> {
    match action {
        PapersStampsAction::Reconcile => {
            let call = prepare("papers.stamps_reconcile", json!({}))?;
            let reply = helpers::send_queued(runtime_dir.as_deref(), call).await?;
            helpers::emit_outcome(&reply, super::stamps::reconcile_sentence(&reply));
            Ok(())
        }
    }
}

// Parallel implementation: cli-kind-verbs.
async fn remove(args: PapersRemoveArgs, runtime_dir: Option<PathBuf>) -> Result<()> {
    let call = prepare(
        "papers.remove",
        json!({
            "intake_id": args.intake_id,
            "sha": args.sha,
        }),
    )?;
    let client = helpers::connect(runtime_dir.as_deref()).await?;
    helpers::run_pinned_destructive(
        client,
        call,
        args.dry_run,
        args.yes,
        "About to delete this paper from every store. This is\n\
         irreversible (vector tombstones are not recoverable).\n\
         Audit rows are preserved. Type 'yes' to continue: ",
    )
    .await
}

// Parallel implementation: cli-kind-verbs.
pub async fn glean(args: PapersIngestArgs, runtime_dir: Option<PathBuf>) -> Result<()> {
    let label_owned = args
        .path
        .file_name()
        .and_then(|f| f.to_str())
        .map(String::from)
        .unwrap_or_else(|| args.path.display().to_string());

    let paths = if args.path.is_dir() {
        if !args.recursive {
            eyre::bail!(
                "{} is a directory; pass --recursive to enqueue every .pdf under it",
                args.path.display(),
            );
        }
        let mut collected = crate::util::collect_pdf_files(&args.path);
        if collected.is_empty() {
            eyre::bail!(
                "no supported paper files found under {}",
                args.path.display()
            );
        }
        collected.sort();
        collected
    } else {
        vec![args.path]
    };
    let mut params = json!({
        "paths": paths,
        "force": args.force,
    });
    if let Some(level) = args.priority {
        params["priority"] = Value::String(level);
    }
    let call = prepare("glean.submit", params)?;
    let client = helpers::connect(runtime_dir.as_deref()).await?;

    // Subscribe before issuing the RPC so `queue.tick` events fired
    // by the worker between submit-ack and the wait loop's first
    // `recv` cannot slip past us; after preparing it, so a submit the
    // client refuses subscribes to nothing.
    let rx = client
        .subscribe()
        .await
        .map_err(eyre::Report::from)
        .map_err(|e| e.wrap_err("subscribe to control-plane events"))?;
    let response = helpers::dispatch(&client, call).await?;
    let job_ids = helpers::extract_job_ids(&response);

    if args.no_wait || job_ids.is_empty() {
        helpers::emit_outcome(&response, helpers::queued_sentence(&job_ids, &label_owned));
        return Ok(());
    }

    let end = job_wait::wait_on_ids(
        &Daemon(&client),
        rx,
        &job_ids,
        SurfaceKind::from_context().build(),
        DEFAULT_AWAIT_STALL_TIMEOUT,
    )
    .await?;
    job_wait::finalize(end, "ingest", "Ingested", &label_owned)
}

// Parallel implementation: cli-kind-verbs.
async fn list(args: PapersListArgs, runtime_dir: Option<PathBuf>) -> Result<()> {
    let params = json!({
        "limit": args.limit,
        "offset": args.offset,
    });
    let call = prepare("library.list_papers", params)?;
    let client = helpers::connect(runtime_dir.as_deref()).await?;
    let response = helpers::dispatch(&client, call).await?;
    emit_paper_list(&response);
    Ok(())
}

// Parallel implementation: cli-kind-verbs.
async fn find(args: PapersFindArgs, runtime_dir: Option<PathBuf>) -> Result<()> {
    let call = prepare("library.find_papers", find_params(&args))?;
    let client = helpers::connect(runtime_dir.as_deref()).await?;
    let response = helpers::dispatch(&client, call).await?;
    emit_paper_list(&response);
    Ok(())
}

/// The `library.find_papers` parameters one invocation of `papers
/// find` sends.
// Parallel implementation: cli-kind-verbs.
fn find_params(args: &PapersFindArgs) -> Value {
    let mut params = json!({
        "title_substring": args.title.substring(),
        "contributor_name": args.contributor,
        "contributor_role": args.contributor_role,
        "year": args.year,
        "venue_substring": args.venue,
        "doi": args.doi,
        "limit": args.limit,
        "offset": args.offset,
    });
    // Sent only when passed: the method reads an absent list and an
    // empty one the same way, and an empty array on the wire says the
    // operator asked for a filter they did not.
    if !args.language.is_empty() {
        params["language"] = Value::from(args.language.clone());
    }
    if !args.status.is_empty() {
        params["statuses"] = Value::from(args.status.clone());
    }
    params
}

// Parallel implementation: cli-kind-verbs.
async fn show(intake_id: i64, runtime_dir: Option<PathBuf>) -> Result<()> {
    let call = prepare("library.show_paper", json!({ "intake_id": intake_id }))?;
    let library = call.library().map(String::from);
    let client = helpers::connect(runtime_dir.as_deref()).await?;
    let response = helpers::dispatch(&client, call).await?;
    if show::is_null(&response) {
        return Err(BookrackCliError::ItemNotFound {
            problem: show::not_found_problem(&TypedItemId::Paper(intake_id), library.as_deref()),
        }
        .into());
    }
    if ctx().is_json() {
        helpers::print_value(&response);
        return Ok(());
    }
    if ctx().is_quiet() {
        return Ok(());
    }
    render_paper_detail(&response);
    Ok(())
}

fn emit_paper_list(response: &Value) {
    if let Some(text) = paper_list_output(ctx().output(), response) {
        println!("{text}");
    }
}

/// What one listing page prints, by output mode.
///
/// `--json` forwards the control-plane response verbatim. The typed id
/// a row prints is composed by the human renderer alone, so a script
/// reading the payload still sees the wire shape the method documents:
/// an `intake_id` beside a `kind`.
pub(super) fn paper_list_output(mode: OutputMode, response: &Value) -> Option<String> {
    match mode {
        OutputMode::Quiet => None,
        OutputMode::Json => {
            Some(serde_json::to_string_pretty(response).unwrap_or_else(|_| response.to_string()))
        }
        OutputMode::Human => Some(format_paper_list(response)),
    }
}

/// Renders one `library.list_papers` / `library.find_papers` page as
/// a table of `id`, `title`, `author`, `year`, and `container`, each
/// cell cut to a fixed width. A row whose title the identify pass did
/// not extract shows its `source_filename` in the title cell instead,
/// so the row is still identifiable without widening the table; the
/// cell reads `-` only when neither is recorded. A page that covers
/// less than the whole result set carries a trailing count line; an
/// empty page is one sentence and no table.
// Parallel implementation: cli-item-rendering.
pub(super) fn format_paper_list(response: &Value) -> String {
    let papers = response.get("papers").and_then(Value::as_array);
    let rows = match papers {
        Some(arr) if !arr.is_empty() => arr,
        _ => return "no papers match".to_string(),
    };
    let mut table = RowTable::new(["id", "title", "author", "year", "container"]);
    for row in rows {
        let id = row
            .get("intake_id")
            .and_then(Value::as_i64)
            .and_then(|i| row_id(ItemKind::Paper, i))
            .map(|id| id.to_string())
            .unwrap_or_else(|| "-".to_string());
        let title = row
            .get("title")
            .and_then(Value::as_str)
            .or_else(|| row.get("source_filename").and_then(Value::as_str))
            .map(|s| truncate_to(s, 48))
            .unwrap_or_else(|| "-".to_string());
        let author = row
            .get("top_contributor")
            .and_then(Value::as_str)
            .map(|s| truncate_to(s, 24))
            .unwrap_or_else(|| "-".to_string());
        let year = row
            .get("year")
            .and_then(Value::as_str)
            .unwrap_or("-")
            .to_string();
        let container = row
            .get("container_title")
            .and_then(Value::as_str)
            .map(|s| truncate_to(s, 24))
            .unwrap_or_else(|| "-".to_string());
        table.push_row([id, title, author, year, container]);
    }
    let mut out = table.render();
    if let Some(footer) = page_footer(response, rows.len()) {
        out.push('\n');
        out.push_str(&footer);
    }
    out
}

fn render_paper_detail(response: &Value) {
    println!("{}", format_paper_detail(response));
}

/// Keys the detail card renders as their own row, from the top-level
/// response fields that carry the same values. The `effective_biblio`
/// section skips them: the title would repeat verbatim, and the
/// abstract body would land in the card unbounded next to the
/// one-line `abstract` row. Both stay in the `--json` payload.
const BIBLIO_KEYS_ROWED_SEPARATELY: [&str; 2] = ["abstract_text", "title"];

/// Renders one `library.show_paper` response as a key-value card:
/// the typed id the listings print, the basename of the ingested file, the audit
/// verdict and the profile that produced it, the effective biblio
/// section, contributor and override counts, and the first line of the
/// abstract. The rest of the source-side record — the recorded path,
/// the hash, the intake timestamp, the page count and the byte size —
/// stays in the `--json` payload: the card names the file, it does not
/// reproduce the intake row.
// Parallel implementation: cli-item-rendering.
pub(super) fn format_paper_detail(response: &Value) -> String {
    let mut t = KvTable::new();
    if let Some(id) = response.get("intake_id").and_then(Value::as_i64) {
        t.push("id", TypedItemId::Paper(id).to_string());
    }
    for key in ["title", "status", "format", "source_filename"] {
        if let Some(val) = response.get(key).and_then(Value::as_str) {
            t.push(key, val);
        }
    }
    if let Some(audit) = response.get("audit").and_then(Value::as_object) {
        let verdict = audit.get("verdict").and_then(Value::as_str).unwrap_or("-");
        let confidence = audit
            .get("confidence")
            .and_then(Value::as_str)
            .unwrap_or("-");
        t.push("audit", format!("{verdict} ({confidence})"));
        let name = audit
            .get("profile_name")
            .and_then(Value::as_str)
            .unwrap_or("-");
        let profile = match audit.get("profile_fingerprint").and_then(Value::as_str) {
            Some(fp) => format!("{name} @ {fp}"),
            None => name.to_string(),
        };
        t.push("profile", profile);
    }
    if let Some(biblio) = response.get("effective_biblio").and_then(Value::as_object) {
        for (k, v) in biblio {
            if BIBLIO_KEYS_ROWED_SEPARATELY.contains(&k.as_str()) {
                continue;
            }
            let s = v
                .as_str()
                .map(String::from)
                .unwrap_or_else(|| v.to_string());
            t.push(format!("biblio.{k}"), s);
        }
    }
    if let Some(arr) = response.get("contributors").and_then(Value::as_array) {
        t.push("contributors", arr.len().to_string());
    }
    if let Some(arr) = response.get("overrides").and_then(Value::as_array) {
        t.push("overrides", arr.len().to_string());
    }
    if let Some(abs) = response.get("abstract_text").and_then(Value::as_str) {
        let first_line = abs.lines().next().unwrap_or("");
        t.push("abstract", truncate_to(first_line, 80));
    }
    t.render()
}

async fn toc(intake_id: i64, runtime_dir: Option<PathBuf>) -> Result<()> {
    let call = prepare("library.show_paper_toc", json!({ "intake_id": intake_id }))?;
    let client = helpers::connect(runtime_dir.as_deref()).await?;
    helpers::call_and_print(&client, call).await
}

async fn export_csl(intake_id: i64, runtime_dir: Option<PathBuf>) -> Result<()> {
    let call = prepare("papers.export_csl", json!({ "intake_id": intake_id }))?;
    let client = helpers::connect(runtime_dir.as_deref()).await?;
    helpers::call_and_print(&client, call).await
}

async fn source(intake_id: i64, runtime_dir: Option<PathBuf>) -> Result<()> {
    let call = prepare("papers.fetch_source", json!({ "intake_id": intake_id }))?;
    let client = helpers::connect(runtime_dir.as_deref()).await?;
    helpers::call_and_print(&client, call).await
}

#[cfg(test)]
mod tests {
    use super::*;

    const ABSTRACT: &str = "We revisit the sampler and show that the bound is tight for every \
                            admissible input, then extend the argument to the streaming case.";

    fn detail_response() -> Value {
        json!({
            "intake_id": 7,
            "title": "On Tight Bounds",
            "status": "Ready",
            "format": "pdf",
            "effective_biblio": {
                "title": "On Tight Bounds",
                "year": "2020",
                "container_title": "Proceedings of Nothing",
                "abstract_text": ABSTRACT,
            },
            "contributors": [{ "name": "Rivera" }],
            "overrides": [],
            "abstract_text": ABSTRACT,
            "source_path": "inbox/2020/tight-bounds.pdf",
            "source_filename": "tight-bounds.pdf",
            "source_sha256": "0000000000000000000000000000000000000000000000000000000000000000",
            "intake_at": "2026-01-01T00:00:00Z",
            "page_count": 14,
            "byte_size": 402_137,
        })
    }

    /// The `papers find` arguments one command line parses to, through
    /// the binary's own grammar.
    fn parse_find(argv: &[&str]) -> Result<PapersFindArgs, clap::Error> {
        use clap::Parser;
        let cli =
            crate::Cli::try_parse_from(std::iter::once("bookrack").chain(argv.iter().copied()))?;
        match cli.command {
            crate::Command::Papers {
                action: PapersAction::Find(args),
            } => Ok(args),
            _ => panic!("{argv:?} parsed as another command"),
        }
    }

    /// A bare word after `papers find` is the title filter: the method
    /// is sent exactly what `--title` with the same word sends it.
    #[test]
    fn a_bare_word_is_the_title_filter() {
        let bare = parse_find(&["papers", "find", "attention"])
            .expect("papers find takes the title as its positional argument");
        let flagged =
            parse_find(&["papers", "find", "--title", "attention"]).expect("--title parses");
        let params = find_params(&bare);
        assert_eq!(params["title_substring"], json!("attention"), "{params}");
        assert_eq!(params, find_params(&flagged));
    }

    /// The bare word and `--title` together are refused as a conflict
    /// rather than one silently winning over the other.
    #[test]
    fn a_bare_word_and_the_title_flag_conflict() {
        let refused = parse_find(&["papers", "find", "attention", "--title", "sampler"])
            .expect_err("two titles in one invocation");
        assert_eq!(
            refused.kind(),
            clap::error::ErrorKind::ArgumentConflict,
            "{refused}"
        );
    }

    #[test]
    fn papers_metadata_human_line_names_the_library() {
        let sentence = "Set title on paper 12 to \"x\".".to_string();
        assert_eq!(
            name_library(
                &json!({ "ok": true, "intake_id": 12, "library": "alpha" }),
                sentence.clone()
            ),
            "Set title on paper 12 to \"x\". Library: alpha."
        );
        assert_eq!(
            name_library(&json!({ "ok": true, "intake_id": 12 }), sentence.clone()),
            sentence,
            "a reply that names no library leaves the sentence as it was"
        );
    }

    fn list_response(papers: Value, total: Option<u64>, truncated: bool) -> Value {
        let mut response = json!({ "papers": papers, "truncated": truncated });
        if let Some(total) = total {
            response["total"] = json!(total);
        }
        response
    }

    fn one_paper() -> Value {
        json!([{
            "intake_id": 12,
            "title": "Title Title Title Title Title Title Title Title Title Title ",
            "top_contributor": "Contributor Name Goes Here",
            "year": "1999",
            "container_title": "Journal of Long Container Names",
        }])
    }

    #[test]
    fn list_table_carries_the_five_documented_columns_in_order() {
        let table = format_paper_list(&list_response(one_paper(), Some(1), false));
        let header = table.lines().nth(1).expect("a header row");
        let mut at = 0;
        for column in ["id", "title", "author", "year", "container"] {
            let found = header[at..]
                .find(column)
                .unwrap_or_else(|| panic!("column {column:?} out of order in:\n{table}"));
            at += found + column.len();
        }
    }

    #[test]
    fn list_cells_are_cut_to_their_column_width() {
        let table = format_paper_list(&list_response(one_paper(), Some(1), false));
        for needle in [
            "Title Title Title Title Title Title Title Title…",
            "Contributor Name Goes H…",
            "Journal of Long Contain…",
        ] {
            assert!(table.contains(needle), "missing {needle:?} in:\n{table}");
        }
    }

    #[test]
    fn list_cells_fall_back_to_a_dash_when_a_field_is_absent() {
        let table = format_paper_list(&list_response(json!([{}]), Some(1), false));
        // Borders are drawn with box-drawing characters, so the only
        // ASCII hyphens in the render are the fallback cells.
        let row = table
            .lines()
            .find(|line| line.contains('-'))
            .expect("one body row");
        assert_eq!(
            row.matches('-').count(),
            5,
            "every absent field should read as a dash in:\n{table}"
        );
    }

    #[test]
    fn an_empty_page_is_one_sentence_and_no_table() {
        for papers in [json!([]), Value::Null] {
            let out = format_paper_list(&list_response(papers, Some(0), false));
            assert_eq!(out, "no papers match");
        }
    }

    #[test]
    fn a_truncated_page_names_the_full_total() {
        let out = format_paper_list(&list_response(one_paper(), Some(9), true));
        assert!(
            out.ends_with("\n(showing 1 of 9; pass --limit to see more)"),
            "missing the truncation hint in:\n{out}"
        );
    }

    #[test]
    fn a_partial_page_reports_its_share_of_the_total() {
        let out = format_paper_list(&list_response(one_paper(), Some(9), false));
        assert!(
            out.ends_with("\n(1 of 9)"),
            "missing the share line in:\n{out}"
        );
    }

    #[test]
    fn a_page_that_covers_the_result_set_has_no_count_line() {
        let out = format_paper_list(&list_response(one_paper(), Some(1), false));
        assert!(!out.contains('('), "unexpected count line in:\n{out}");
    }

    #[test]
    fn a_page_without_a_total_has_no_count_line() {
        for truncated in [false, true] {
            let out = format_paper_list(&list_response(one_paper(), None, truncated));
            assert!(
                !out.contains('('),
                "a missing total should print no count line, got:\n{out}"
            );
        }
    }

    #[test]
    fn detail_card_pairs_the_verdict_with_the_confidence_and_the_profile() {
        let mut response = detail_response();
        response["audit"] = json!({
            "verdict": "needs_work",
            "confidence": "low",
            "profile_name": "default",
            "profile_fingerprint": "9f2c1a",
        });
        let card = format_paper_detail(&response);
        assert!(card.contains("needs_work (low)"), "in:\n{card}");
        assert!(card.contains("default @ 9f2c1a"), "in:\n{card}");
    }

    #[test]
    fn detail_card_names_the_profile_alone_without_a_fingerprint() {
        let mut response = detail_response();
        response["audit"] = json!({
            "verdict": "clean",
            "confidence": "high",
            "profile_name": "trust-source",
        });
        let card = format_paper_detail(&response);
        assert!(card.contains("clean (high)"), "in:\n{card}");
        assert!(card.contains("trust-source"), "in:\n{card}");
        assert!(!card.contains(" @ "), "in:\n{card}");
    }

    #[test]
    fn detail_card_counts_contributors_and_overrides() {
        let mut response = detail_response();
        response["contributors"] = json!([{ "name": "Rivera" }, { "name": "Okonkwo" }]);
        response["overrides"] = json!([{ "field": "year" }]);
        let card = format_paper_detail(&response);
        for (key, count) in [("contributors", '2'), ("overrides", '1')] {
            let row = card
                .lines()
                .find(|line| line.contains(key))
                .unwrap_or_else(|| panic!("no {key} row in:\n{card}"));
            assert!(row.contains(count), "{key} row reads {row:?} in:\n{card}");
        }
    }

    #[test]
    fn detail_card_carries_the_abstract_once_and_truncated() {
        let card = format_paper_detail(&detail_response());
        assert!(
            !card.contains(ABSTRACT),
            "the abstract body reached the card verbatim:\n{card}"
        );
        assert!(
            !card.contains("biblio.abstract_text"),
            "the abstract has its own row already:\n{card}"
        );
        assert!(
            card.contains(
                "We revisit the sampler and show that the bound is tight for every admissible in…"
            ),
            "missing the truncated abstract row:\n{card}"
        );
    }

    #[test]
    fn detail_card_names_the_title_once() {
        let card = format_paper_detail(&detail_response());
        assert!(
            !card.contains("biblio.title"),
            "the title has its own row already:\n{card}"
        );
        assert_eq!(
            card.matches("On Tight Bounds").count(),
            1,
            "the title is rendered more than once:\n{card}"
        );
    }

    #[test]
    fn detail_card_names_the_source_file_and_nothing_else_of_the_intake_row() {
        let card = format_paper_detail(&detail_response());
        assert!(
            card.contains("tight-bounds.pdf"),
            "the card must name the file the paper was ingested from:\n{card}"
        );
        for needle in [
            "inbox/2020/tight-bounds.pdf",
            "0000000000000000000000000000000000000000000000000000000000000000",
            "2026-01-01T00:00:00Z",
            "402137",
        ] {
            assert!(
                !card.contains(needle),
                "{needle:?} belongs to the --json payload, not the card:\n{card}"
            );
        }
    }

    #[test]
    fn detail_card_omits_the_source_row_when_no_path_was_recorded() {
        let mut response = detail_response();
        response["source_filename"] = Value::Null;
        let card = format_paper_detail(&response);
        assert!(
            !card.contains("source_filename"),
            "an intake with no recorded path has no source row to render:\n{card}"
        );
    }

    #[test]
    fn a_list_row_without_a_title_falls_back_to_its_source_filename() {
        let papers = json!([{ "intake_id": 12, "source_filename": "untitled-scan.pdf" }]);
        let table = format_paper_list(&list_response(papers, Some(1), false));
        assert!(
            table.contains("untitled-scan.pdf"),
            "a titleless row must name its source file:\n{table}"
        );
    }

    #[test]
    fn a_titled_list_row_keeps_its_title() {
        let papers = json!([{
            "intake_id": 12,
            "title": "On Tight Bounds",
            "source_filename": "untitled-scan.pdf",
        }]);
        let table = format_paper_list(&list_response(papers, Some(1), false));
        assert!(table.contains("On Tight Bounds"), "in:\n{table}");
        assert!(
            !table.contains("untitled-scan.pdf"),
            "the filename is a fallback, not a second title cell:\n{table}"
        );
    }

    #[test]
    fn detail_card_keeps_the_remaining_biblio_fields() {
        let card = format_paper_detail(&detail_response());
        for needle in [
            "biblio.year",
            "2020",
            "biblio.container_title",
            "Proceedings of Nothing",
        ] {
            assert!(card.contains(needle), "missing {needle:?} in:\n{card}");
        }
    }
}
