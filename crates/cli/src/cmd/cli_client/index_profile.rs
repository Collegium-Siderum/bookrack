// SPDX-License-Identifier: Apache-2.0

//! `bookrack index-profile apply` — derive the reconciliation plan
//! offline, confirm it, write the target declaration, then drive the
//! low-level control-plane methods in plan order.
//!
//! The declaration is written before the first action runs: every action
//! handler resolves its target model through the effective-profile chain
//! at execution time, so a declaration written afterwards would have the
//! actions run against the old profile. A failure mid-plan therefore
//! leaves the declaration ahead of the stamps; `index-profile current`
//! reports the divergence and re-running `apply` re-derives only the
//! remaining actions.
//!
//! The truth is the manifest write; the rest is cache maintenance.

use std::path::Path;
use std::sync::Arc;

use bookrack_cli::error::BookrackCliError;
use bookrack_cli::render::confirm::{ConfirmMode, Confirmation, confirm_destructive};
use bookrack_cli::render::ctx;
use bookrack_config::{
    LibraryEntryFields, LibrarySelection, ManifestIdentitySeed, load_manifest,
    registry_target_path, set_manifest_index_profile, upsert_library_entry,
};
use bookrack_control_client::ControlClient;
use bookrack_runtime::cmd::index_profile::{
    ApplyPlan, ApplyRefusal, PipelineFilter, plan_apply, render_apply_plan,
};
use bookrack_runtime::profile::{Pipeline, PlannedAction, acknowledge_advice};
use eyre::{Context, Result};
use serde_json::{Value, json};

use bookrack_cli::library_param::{PreparedCall, prepare};

use super::helpers;

pub async fn run(
    name: &str,
    selection: &LibrarySelection,
    pipeline: PipelineFilter,
    dry_run: bool,
    yes: bool,
    runtime_dir: Option<&Path>,
) -> Result<()> {
    // The library comes first: an invocation that names none is
    // refused before a plan is derived, dry run included.
    let library = bookrack_cli::library_param::offline_library(selection, "index-profile apply")?;
    // Plan derivation is offline and read-only; refusals that are the
    // operator's to fix map to the user-error exit code.
    let mut plan = plan_apply(name, library, pipeline)
        .await
        .map_err(as_user_error)?;
    // The registry's remarks are for a person reading the plan: a
    // machine-readable or quiet run neither prints them nor records them
    // as shown, so the next human-facing write still does.
    let show_advice = !ctx().is_json() && !ctx().is_quiet();
    if !show_advice {
        plan.advice.clear();
    }

    if dry_run {
        render_apply_plan(&plan, None);
        if plan.is_noop() {
            println!(
                "nothing to execute: the built index already matches '{name}' \
                 (apply would still declare the reference)"
            );
        } else if plan.has_destructive() {
            print_destructive_paths(plan.target.label());
        }
        return Ok(());
    }

    // With no action to run the declaration is still the point of the
    // command: a library whose stamps happen to match a profile it
    // never referenced gets pinned to it here.
    if plan.is_noop() {
        render_apply_plan(&plan, None);
        declare_target(&plan, name)?;
        if show_advice {
            acknowledge_advice(plan.target.data_dir(), Some(&plan.profile));
        }
        println!("nothing else to do: the built index already matches '{name}'");
        // The reranker is query-time behaviour: no index action, but a
        // running daemon supervises its backend per the profile it
        // started under.
        if plan.enables_reranker() {
            println!("restart the daemon so it brings up the reranker backend.");
        }
        return Ok(());
    }

    // Executing routes through the daemon that owns the library, and
    // every action names the plan's own target.
    let client = helpers::connect(runtime_dir).await?;
    let status = helpers::daemon_status(&client).await?;
    if !helpers::reports_queue_worker(&status) {
        return Err(BookrackCliError::LocalUserError {
            message: "queue worker unavailable: the daemon runs headless without one, so \
                      apply cannot execute any action; restart the daemon with a queue \
                      worker and re-run"
                .to_string(),
        }
        .into());
    }
    // `status` does not carry the pause flag; a `queue.list` capped at
    // no rows does, beside the summary.
    let queue = helpers::dispatch(&client, prepare("queue.list", json!({ "limit": 0 }))?).await?;
    if queue.get("paused").and_then(Value::as_bool) == Some(true) {
        return Err(BookrackCliError::LocalUserError {
            message: "queue paused: apply queues each action for the queue worker, which pulls \
                      no job while the queue is paused; run `bookrack queue resume` and re-run"
                .to_string(),
        }
        .into());
    }
    let queue_busy = ["queue_pending", "queue_running"]
        .iter()
        .map(|k| status.get(k).and_then(Value::as_u64).unwrap_or(0))
        .sum::<u64>() as u32;

    render_apply_plan(&plan, Some(queue_busy));
    if !confirm_plan(&plan, yes)? {
        println!("aborted; no changes written");
        if plan.has_destructive() {
            print_destructive_paths(plan.target.label());
        }
        return Ok(());
    }

    declare_target(&plan, name)?;
    if show_advice {
        acknowledge_advice(plan.target.data_dir(), Some(&plan.profile));
    }
    execute_plan(&client, &plan, name).await?;

    // Self-check: re-derive against the on-disk state the actions left
    // behind. Anything but a no-op plan means the apply did not
    // converge and the operator should look before re-running.
    let verify = plan_apply(name, library, pipeline).await?;
    if !verify.is_noop() {
        eyre::bail!(
            "every action completed but the library still diverges from '{name}'{}; \
             `bookrack index-profile current --library {}` shows the remaining findings",
            dimension_divergence(&verify),
            plan.target.label()
        );
    }
    println!("profile applied and verified");
    if plan
        .actions()
        .iter()
        .any(|(_, a)| matches!(a, PlannedAction::Reset | PlannedAction::Reembed))
    {
        println!("restart the daemon so search picks up the new model.");
    } else if plan.enables_reranker() {
        println!("restart the daemon so it brings up the reranker backend.");
    }
    Ok(())
}

/// The stamped dimension of every selected pipeline whose index
/// disagrees with the profile's `embed.dim`, as a clause for the
/// self-check's refusal; empty when the dimensions agree. The actions
/// stamp what the backend produced, so a declared dimension the backend
/// does not produce is the one divergence a re-run cannot clear.
fn dimension_divergence(plan: &ApplyPlan) -> String {
    let declared = plan.profile.embed.dim;
    let mut clauses = Vec::new();
    for section in &plan.sections {
        let pipeline = section.pipeline;
        let stamped =
            bookrack_runtime::profile::built_stamps(&pipeline.corpus_db(plan.target.data_dir()))
                .ok()
                .flatten()
                .and_then(|built| built.vector_dim);
        if let Some(stamped) = stamped.filter(|&d| d != declared) {
            clauses.push(format!(
                "the {} index is stamped {stamped} dimensions, but '{}' declares {declared}",
                pipeline.as_str(),
                plan.profile.name
            ));
        }
    }
    if clauses.is_empty() {
        String::new()
    } else {
        format!(": {}", clauses.join("; "))
    }
}

/// Map a planning refusal to the CLI's user-error exit path; every
/// other failure keeps the internal-error one.
fn as_user_error(err: eyre::Report) -> eyre::Report {
    match err.downcast_ref::<ApplyRefusal>() {
        Some(refusal) => BookrackCliError::LocalUserError {
            message: refusal.to_string(),
        }
        .into(),
        None => err,
    }
}

/// The two ways forward when the destructive guardrail stops a plan.
fn print_destructive_paths(library: &str) {
    println!("the plan contains a destructive reset; two ways to proceed:");
    println!(
        "  1. rehearse: `bookrack libraries fork` a copy, apply there, verify, then apply here"
    );
    println!(
        "  2. execute in place: re-run with `--yes`, or confirm with the library name '{library}'"
    );
}

/// How strongly a plan must be confirmed, from its worst action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConfirmStrength {
    /// Only non-destructive index/metadata work: run unprompted, same
    /// as the underlying verbs.
    None,
    /// A re-embed overwrites vectors in place, an index drop degrades
    /// search to a scan: a soft `yes`.
    Soft,
    /// A reset discards data irrecoverably: the library name retyped
    /// verbatim — the confirmation is about this library, not one verb.
    Hard,
}

fn confirm_strength(has_destructive: bool, needs_soft: bool) -> ConfirmStrength {
    if has_destructive {
        ConfirmStrength::Hard
    } else if needs_soft {
        ConfirmStrength::Soft
    } else {
        ConfirmStrength::None
    }
}

/// Confirm the plan at [`confirm_strength`]. `--yes` skips every
/// prompt; without it the operator is asked, whatever stdin is.
fn confirm_plan(plan: &ApplyPlan, yes: bool) -> Result<bool> {
    confirm_plan_with(
        plan.target.label(),
        confirm_strength(plan.has_destructive(), plan.needs_soft_confirm()),
        yes,
        |prompt, mode| confirm_destructive(prompt, mode, false),
    )
}

/// [`confirm_plan`] over the plan facts it actually reads, with the
/// prompt itself supplied by the caller, so both prompt strengths and
/// the unanswered case are reachable without a terminal.
fn confirm_plan_with<F>(
    library: &str,
    strength: ConfirmStrength,
    yes: bool,
    confirm: F,
) -> Result<bool>
where
    F: FnOnce(&str, ConfirmMode<'_>) -> std::io::Result<Confirmation>,
{
    let mode = match strength {
        ConfirmStrength::None => None,
        ConfirmStrength::Hard => Some((
            ConfirmMode::Hard { token: library },
            format!(
                "This plan RESETS the vector store: existing vectors are dropped and\n\
                 re-embedded; the old vectors are unrecoverable.\n\
                 Type the library name '{library}' (exact) to continue:"
            ),
        )),
        ConfirmStrength::Soft => Some((
            ConfirmMode::Soft,
            "This plan overwrites vectors in place (re-embed) or drops the ANN index\n\
             (search degrades to a scan until the next rebuild).\n\
             Type 'yes' to continue:"
                .to_string(),
        )),
    };
    let Some((mode, prompt)) = mode else {
        return Ok(true);
    };
    if yes {
        return Ok(true);
    }
    Ok(confirm(&prompt, mode)
        .context("read index-profile apply confirmation")?
        .agreed_or_refuse(
            &format!("index-profile apply on '{library}'"),
            "re-run with --yes, or rehearse on a fork first (`bookrack libraries fork`)",
        )?)
}

/// Write the target declaration before any action runs, so every handler
/// resolves the new profile at execution time.
///
/// The manifest write is the declaration; the registry refresh after it
/// is cache maintenance. Its failure mode is correspondingly mild: a
/// crash in between leaves a stale cache that `doctor` reports and
/// `libraries scan` repairs. It cannot split the truth, because there is
/// only one copy of it.
fn declare_target(plan: &ApplyPlan, name: &str) -> Result<()> {
    let data_dir = plan.target.data_dir();
    let had_manifest = matches!(load_manifest(data_dir), Ok(Some(_)));
    set_manifest_index_profile(
        data_dir,
        Some(name),
        ManifestIdentitySeed {
            name: plan.target.label(),
            kind: &plan.target.kind(),
            description: plan.target.description(),
            registered_uuid: plan.target.entry.uuid.as_deref(),
        },
    )
    .with_context(|| {
        format!(
            "declare index_profile in {}/{}",
            data_dir.display(),
            bookrack_config::MANIFEST_FILENAME,
        )
    })?;

    let entry = &plan.target.entry;
    let registry_path = registry_target_path().ok_or_else(|| {
        eyre::eyre!(
            "no registry location: set BOOKRACK_REGISTRY=<path> or ensure the platform \
             config directory is available"
        )
    })?;
    let fields = LibraryEntryFields {
        data_dir: data_dir.to_path_buf(),
        kind: entry.kind.clone(),
        description: entry.description.clone(),
        index_profile: Some(name.to_string()),
        created_at: entry.created_at.clone(),
        uuid: entry.uuid.clone(),
        mount_at_start: None,
    };
    upsert_library_entry(&registry_path, &entry.name, &fields).with_context(|| {
        format!(
            "record index_profile on '{}' in {}",
            entry.name,
            registry_path.display()
        )
    })?;

    println!("declared: index_profile = '{name}' (library manifest)");
    if !had_manifest {
        println!("  wrote a library manifest for this root (it had none)");
    }
    Ok(())
}

/// Execute the plan's actions in order, one RPC at a time. A failure
/// stops the run immediately, prints what completed and what never
/// started, and leaves recovery to a re-derived apply — plans and
/// `plan_id`s are never persisted or reused across runs.
async fn execute_plan(client: &Arc<ControlClient>, plan: &ApplyPlan, name: &str) -> Result<()> {
    let actions = plan.actions();
    let total = actions.len();
    for (index, (pipeline, action)) in actions.iter().enumerate() {
        let label = action_label(*pipeline, *action);
        println!("[{}/{total}] {label} ...", index + 1);
        if let Err(err) = execute_action(client, *pipeline, *action, plan).await {
            print_interruption(&actions, index, name, plan.target.label());
            return Err(err);
        }
        println!("[{}/{total}] {label}: done", index + 1);
    }
    Ok(())
}

/// One action's display label, namespaced by pipeline.
fn action_label(pipeline: Pipeline, action: PlannedAction) -> String {
    format!("{} {}", pipeline.as_str(), action.as_str())
}

/// The completed / not-started summary and the recovery pointers an
/// interrupted apply leaves behind.
fn print_interruption(
    actions: &[(Pipeline, PlannedAction)],
    failed: usize,
    name: &str,
    library: &str,
) {
    println!();
    for line in interruption_lines(actions, failed, name, library) {
        println!("{line}");
    }
}

/// The lines [`print_interruption`] prints.
fn interruption_lines(
    actions: &[(Pipeline, PlannedAction)],
    failed: usize,
    name: &str,
    library: &str,
) -> Vec<String> {
    let mut lines = vec![format!(
        "apply interrupted at {}",
        action_label(actions[failed].0, actions[failed].1)
    )];
    if failed == 0 {
        lines.push("completed: none".to_string());
    } else {
        for (pipeline, action) in &actions[..failed] {
            lines.push(format!("completed: {}", action_label(*pipeline, *action)));
        }
    }
    for (pipeline, action) in &actions[failed + 1..] {
        lines.push(format!("not started: {}", action_label(*pipeline, *action)));
    }
    lines.push(format!(
        "the declaration is already written, so `bookrack index-profile current --library \
         {library}` reports the remaining divergence"
    ));
    lines.push(
        "check `bookrack queue list` before retrying — the daemon-side job may still be running"
            .to_string(),
    );
    let rerun = format!("`bookrack index-profile apply {name} --library {library}`");
    let (pipeline, action) = actions[failed];
    if action == PlannedAction::Reset {
        let reset = match pipeline {
            Pipeline::Books => "vectors reset",
            Pipeline::Papers => "papers vectors reset",
        };
        lines.push(format!(
            "finish the reset first with the step its error's hint names: `bookrack {reset} \
             --library {library}`, with --resume only when the hint offers it; then rerun \
             {rerun} to re-derive the remaining actions"
        ));
    } else {
        lines.push(format!("rerun {rerun} to re-derive the remaining actions"));
    }
    lines
}

/// The control-plane method one action maps to for one pipeline.
fn method_for(pipeline: Pipeline, action: PlannedAction) -> &'static str {
    match (pipeline, action) {
        (Pipeline::Books, PlannedAction::Reset) => "vectors.reset",
        (Pipeline::Books, PlannedAction::Reembed) => "vectors.reembed",
        (Pipeline::Books, PlannedAction::Rebuild) => "vectors.rebuild",
        (Pipeline::Books, PlannedAction::DropIndex) => "vectors.drop",
        (Pipeline::Books, PlannedAction::ReconcileStamps) => "stamps.reconcile",
        (Pipeline::Papers, PlannedAction::Reset) => "papers.vectors_reset",
        (Pipeline::Papers, PlannedAction::Reembed) => "papers.vectors_reembed",
        (Pipeline::Papers, PlannedAction::Rebuild) => "papers.vectors_rebuild",
        (Pipeline::Papers, PlannedAction::DropIndex) => "papers.vectors_drop",
        (Pipeline::Papers, PlannedAction::ReconcileStamps) => "papers.stamps_reconcile",
    }
}

/// The library name every call in this apply carries: the plan's own
/// target, taken from [`ApplyPlan`] at each call site.
fn plan_library(plan: &ApplyPlan) -> &str {
    plan.target.label()
}

/// Name `library` on an outgoing call, overriding whatever selection
/// the client would otherwise inject.
///
/// The plan was derived against the target this apply resolved, and
/// naming that target on every action is what keeps the actions on the
/// library the plan was computed for, whatever else the client would
/// inject.
fn with_library(name: &str, mut params: Value) -> Value {
    if params.is_null() {
        params = Value::Object(serde_json::Map::new());
    }
    if let Some(object) = params.as_object_mut() {
        object.insert("library".to_string(), json!(name));
    }
    params
}

/// Drive one action through its method. The orchestrator satisfies
/// every handler-side `yes` requirement itself — the operator already
/// confirmed the whole plan, so no step asks again.
// Parallel implementation: destructive-roundtrip.
async fn execute_action(
    client: &Arc<ControlClient>,
    pipeline: Pipeline,
    action: PlannedAction,
    plan: &ApplyPlan,
) -> Result<()> {
    let method = method_for(pipeline, action);
    match action {
        PlannedAction::Reset => {
            queued(
                client,
                prepare(
                    method,
                    with_library(plan_library(plan), json!({ "resume": false, "yes": true })),
                )?,
            )
            .await
        }
        PlannedAction::Rebuild => {
            let ann = &plan.profile.ann;
            queued(
                client,
                prepare(
                    method,
                    with_library(
                        plan_library(plan),
                        json!({
                            "kind": ann.kind.as_str(),
                            "num_partitions": ann.num_partitions,
                            "num_sub_vectors": ann.num_sub_vectors,
                            "num_bits": ann.num_bits,
                            "nprobes": ann.nprobes,
                            "refine_factor": ann.refine_factor,
                        }),
                    ),
                )?,
            )
            .await
        }
        PlannedAction::DropIndex => {
            queued(
                client,
                prepare(
                    method,
                    with_library(plan_library(plan), json!({ "yes": true })),
                )?,
            )
            .await
        }
        PlannedAction::ReconcileStamps => {
            queued(
                client,
                prepare(method, with_library(plan_library(plan), Value::Null))?,
            )
            .await
        }
        PlannedAction::Reembed => {
            // The pinned two-leg protocol: a fresh dry-run leg computes
            // and registers the plan, the execute leg presents its id.
            // The id is single-use and scoped to this connection, so an
            // interrupted run re-derives from scratch instead of
            // reusing a stale plan.
            let reembed_plan = helpers::call_with_progress_value(
                Arc::clone(client),
                prepare(
                    method,
                    with_library(
                        plan_library(plan),
                        json!({ "stale_only": false, "dry_run": true }),
                    ),
                )?,
            )
            .await?;
            helpers::print_value(&reembed_plan);
            let plan_id = reembed_plan
                .get("plan_id")
                .and_then(Value::as_str)
                .map(String::from)
                .ok_or_else(|| {
                    eyre::eyre!("{method}: daemon dry-run response did not include a plan_id")
                })?;
            queued(
                client,
                prepare(
                    method,
                    with_library(
                        plan_library(plan),
                        json!({ "plan_id": plan_id, "yes": true }),
                    ),
                )?,
            )
            .await
        }
    }
}

/// Send one action's write and print what it reported: the report of a
/// write the daemon queued as a maintenance job once that job has run
/// ([`helpers::call_queued`]), or the reply of one it ran on the call.
async fn queued(client: &Arc<ControlClient>, call: PreparedCall) -> Result<()> {
    let outcome = helpers::call_queued(Arc::clone(client), call).await?;
    helpers::print_value(&outcome);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A reset that stopped while clearing leaves nothing for a resumed
    /// reset to pick up, so the pointer for a stopped reset names that
    /// pipeline's whole reset, with `--resume` only as the error offers
    /// it; an action that is not a reset points at no reset at all.
    #[test]
    fn a_stopped_reset_points_at_its_pipelines_whole_reset() {
        for (pipeline, command) in [
            (Pipeline::Books, "`bookrack vectors reset --library alpha`"),
            (
                Pipeline::Papers,
                "`bookrack papers vectors reset --library alpha`",
            ),
        ] {
            let actions = [
                (pipeline, PlannedAction::Reset),
                (pipeline, PlannedAction::Rebuild),
            ];
            let text = interruption_lines(&actions, 0, "next", "alpha").join("\n");
            assert!(
                text.contains(command),
                "a stopped reset is finished by {command}: {text}"
            );
        }

        let actions = [
            (Pipeline::Books, PlannedAction::Reembed),
            (Pipeline::Papers, PlannedAction::Rebuild),
        ];
        let text = interruption_lines(&actions, 0, "next", "alpha").join("\n");
        assert!(!text.contains("vectors reset"), "{text}");
        assert!(
            text.contains("`bookrack index-profile apply next --library alpha`"),
            "{text}"
        );
    }

    /// Every action an apply drives names the plan's own target, and
    /// that name outranks the one the client would inject from the
    /// invocation's `--library`.
    ///
    /// Both halves matter and neither alone is enough: without the
    /// first, the actions inherit whatever the invocation selected —
    /// another library than the one the plan was computed against, or
    /// none, which the client refuses. Without the second, the injection
    /// overwrites the plan's target on its way out. The two production functions are composed here in the order
    /// the real call takes.
    #[test]
    fn the_plans_target_outranks_the_invocations_selection() {
        let params = with_library("beta", json!({ "yes": true }));
        assert_eq!(params["library"], "beta");

        let prepared = bookrack_cli::library_param::prepare_with(
            Some(&bookrack_cli::library_param::Selected::named("alpha")),
            "vectors.reset",
            params.clone(),
        )
        .expect("a routed method accepts a selection");
        let sent = prepared.params();
        assert_eq!(
            sent["library"], "beta",
            "the plan's target must survive the client's injection: {sent}"
        );
        assert_eq!(
            sent["yes"], true,
            "the action's own params must survive too"
        );
    }

    /// A null-params action still ends up carrying the library: an
    /// action with nothing else to say is the easiest one to deliver to
    /// the wrong store.
    #[test]
    fn an_action_with_no_params_still_names_its_library() {
        let params = with_library("beta", Value::Null);
        assert_eq!(params, json!({ "library": "beta" }));
    }

    /// A plan with nothing destructive and nothing soft runs
    /// unprompted.
    #[test]
    fn a_noop_plan_is_confirmed_without_a_prompt() {
        assert!(
            confirm_plan_with("shelf", ConfirmStrength::None, false, |_, _| panic!(
                "a plan with no destructive or soft action must not prompt"
            ))
            .expect("an unprompted plan confirms"),
        );
    }

    /// `--yes` stands in for the answer at every strength.
    #[test]
    fn yes_confirms_every_strength_without_a_prompt() {
        for strength in [
            ConfirmStrength::Hard,
            ConfirmStrength::Soft,
            ConfirmStrength::None,
        ] {
            assert!(
                confirm_plan_with("shelf", strength, true, |_, _| panic!(
                    "--yes must not prompt"
                ))
                .expect("--yes confirms"),
            );
        }
    }

    /// Without `--yes`, a plan whose confirmation went unanswered is a
    /// user error (exit 2), not a read that blocks and not a silent
    /// no-op. The message has to carry both ways forward, because the
    /// caller that hits this has no terminal to read a longer one on.
    #[test]
    fn an_unanswered_plan_is_a_user_error() {
        use bookrack_cli::render::confirm::NoAnswer;

        for strength in [ConfirmStrength::Hard, ConfirmStrength::Soft] {
            let err = confirm_plan_with("shelf", strength, false, |_, _| {
                Ok(Confirmation::Unanswerable(NoAnswer::EndOfStream))
            })
            .expect_err("an unanswered plan is refused");
            let cli = err
                .downcast_ref::<BookrackCliError>()
                .expect("the refusal is a typed CLI error");
            assert_eq!(cli.exit_code(), 2);
            let rendered = cli.to_string();
            assert!(rendered.contains("shelf"), "names the library: {rendered}");
            assert!(rendered.contains("--yes"), "{rendered}");
            assert!(rendered.contains("libraries fork"), "{rendered}");
        }
    }

    /// A caller without a terminal is asked like any other: the answer
    /// it pipes in is honoured. Bounding the read so an idle pipe
    /// cannot park the command belongs to `render::confirm`, not here.
    #[test]
    fn an_answer_is_honoured_whatever_stdin_is() {
        for strength in [ConfirmStrength::Hard, ConfirmStrength::Soft] {
            let asked = std::cell::Cell::new(false);
            let agreed = confirm_plan_with("shelf", strength, false, |_, _| {
                asked.set(true);
                Ok(Confirmation::Agreed)
            })
            .expect("an answered plan is not an error");
            assert!(asked.get(), "the operator must be asked");
            assert!(agreed, "an answer that agrees confirms the plan");
        }
    }

    /// The prompt the operator actually sees: a destructive plan
    /// demands the library name retyped, a soft one takes `yes`.
    #[test]
    fn the_prompt_strength_reaches_the_reader() {
        /// The mode as an owned value: `ConfirmMode` borrows the token
        /// for the call only, so it cannot leave the closure.
        fn describe(mode: ConfirmMode<'_>) -> String {
            match mode {
                ConfirmMode::Soft => "soft".to_string(),
                ConfirmMode::Hard { token } => format!("hard:{token}"),
            }
        }

        let seen = std::cell::RefCell::new(None);
        assert!(
            !confirm_plan_with("shelf", ConfirmStrength::Hard, false, |text, mode| {
                *seen.borrow_mut() = Some((text.to_string(), describe(mode)));
                Ok(Confirmation::Declined)
            })
            .expect("a declined plan is not an error"),
        );
        let (text, mode) = seen.into_inner().expect("the prompt ran");
        assert_eq!(
            mode, "hard:shelf",
            "a destructive plan must demand the library name retyped"
        );
        assert!(text.contains("RESETS the vector store"), "{text}");
        assert!(
            text.contains("Type the library name 'shelf' (exact) to continue:"),
            "the prompt must name the token it will compare against: {text}"
        );

        let seen = std::cell::RefCell::new(None);
        assert!(
            confirm_plan_with("shelf", ConfirmStrength::Soft, false, |text, mode| {
                *seen.borrow_mut() = Some((text.to_string(), describe(mode)));
                Ok(Confirmation::Agreed)
            })
            .expect("a confirmed plan"),
        );
        let (text, mode) = seen.into_inner().expect("the prompt ran");
        assert_eq!(mode, "soft", "a re-embed asks for the soft answer");
        assert!(text.contains("Type 'yes' to continue:"), "{text}");
    }

    #[test]
    fn confirm_strength_tracks_the_worst_action() {
        // A destructive reset dominates everything else.
        assert_eq!(confirm_strength(true, false), ConfirmStrength::Hard);
        assert_eq!(confirm_strength(true, true), ConfirmStrength::Hard);
        // A re-embed alone is soft; anything else runs unprompted.
        assert_eq!(confirm_strength(false, true), ConfirmStrength::Soft);
        assert_eq!(confirm_strength(false, false), ConfirmStrength::None);
    }

    #[test]
    fn every_pipeline_action_pair_maps_to_its_namespace() {
        // Books map to the bare namespaces, papers to the prefixed
        // ones; the pairing is what keeps apply from resetting the
        // wrong store.
        assert_eq!(
            method_for(Pipeline::Books, PlannedAction::Reset),
            "vectors.reset"
        );
        assert_eq!(
            method_for(Pipeline::Books, PlannedAction::Reembed),
            "vectors.reembed"
        );
        assert_eq!(
            method_for(Pipeline::Books, PlannedAction::Rebuild),
            "vectors.rebuild"
        );
        assert_eq!(
            method_for(Pipeline::Books, PlannedAction::DropIndex),
            "vectors.drop"
        );
        assert_eq!(
            method_for(Pipeline::Books, PlannedAction::ReconcileStamps),
            "stamps.reconcile"
        );
        assert_eq!(
            method_for(Pipeline::Papers, PlannedAction::Reset),
            "papers.vectors_reset"
        );
        assert_eq!(
            method_for(Pipeline::Papers, PlannedAction::Reembed),
            "papers.vectors_reembed"
        );
        assert_eq!(
            method_for(Pipeline::Papers, PlannedAction::Rebuild),
            "papers.vectors_rebuild"
        );
        assert_eq!(
            method_for(Pipeline::Papers, PlannedAction::DropIndex),
            "papers.vectors_drop"
        );
        assert_eq!(
            method_for(Pipeline::Papers, PlannedAction::ReconcileStamps),
            "papers.stamps_reconcile"
        );
    }
}
