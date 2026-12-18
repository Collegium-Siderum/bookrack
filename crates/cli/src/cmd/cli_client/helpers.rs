//! Shared connection, rendering, and progress plumbing for the
//! one-shot CLI clients in this module tree.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use bookrack_cli::daemon_call::{DEFAULT_AWAIT_STALL_TIMEOUT, DEFAULT_CALL_TIMEOUT};
use bookrack_cli::error::BookrackCliError;
use bookrack_cli::library_param::PreparedCall;
use bookrack_cli::render::confirm::{ConfirmMode, Confirmation};
use bookrack_cli::render::human::short_id;
use bookrack_cli::render::job_report::JobOutcomeReport;
use bookrack_cli::render::progress::SurfaceKind;
use bookrack_cli::render::{OutputMode, ctx};
use bookrack_control_client::{ControlClient, ControlError};
use bookrack_core::ProblemData;
use bookrack_runtime::cmd::libraries::DaemonLibraries;
use bookrack_runtime::control::jsonrpc::{INVALID_PARAMS, METHOD_NOT_FOUND};
use eyre::{Context, Result};
use serde_json::Value;
use tokio::sync::broadcast;

use super::job_wait;
use super::progress_view::ProgressView;

/// Discover the daemon and open a control-plane connection. Returns
/// [`BookrackCliError::DaemonNotRunning`] when no daemon is listening
/// and [`BookrackCliError::DaemonUnreachable`] for every other
/// transport failure, so the top-level reporter in `main` can render
/// a uniform "bookrack: …" prefix and map to the right exit code
/// instead of every call site re-rolling its own `eprintln!`.
///
/// Sets a default per-RPC timeout of [`DEFAULT_CALL_TIMEOUT`] on the
/// returned client so a hung daemon surfaces as
/// [`ControlError::Timeout`] instead of an unkillable foreground.
///
/// A command prepares its library-level calls before it connects, so a
/// call naming no library is refused whether or not a daemon is there.
pub async fn connect(runtime_dir: Option<&Path>) -> Result<Arc<ControlClient>> {
    let socket = match bookrack_control_client::discover(runtime_dir) {
        Ok(socket) => socket,
        Err(ControlError::NotRunning) => return Err(BookrackCliError::DaemonNotRunning.into()),
        Err(source) => return Err(BookrackCliError::DaemonUnreachable { source }.into()),
    };
    let client =
        match bookrack_control_client::connect_with_default_timeout(&socket, DEFAULT_CALL_TIMEOUT)
            .await
        {
            Ok(client) => Arc::new(client),
            Err(ControlError::NotRunning) => return Err(BookrackCliError::DaemonNotRunning.into()),
            Err(source) => return Err(BookrackCliError::DaemonUnreachable { source }.into()),
        };
    Ok(client)
}

/// How long to wait for a daemon to answer a best-effort question
/// nobody asked for. Matches the health-probe window `bookrack status`
/// uses, so "is a daemon there" is decided on the same budget wherever
/// it is asked.
// setting: internal -- the wait on a question the operator did not ask;
// exceeding it drops one annotation column, so there is nothing to tune
const SERVED_PROBE_WINDOW: Duration = Duration::from_secs(2);

/// What a running daemon says about the registered libraries — the
/// served names and the skipped ones with their reasons — or `None`
/// when no daemon answered.
///
/// Deliberately below the gate the ordinary call path goes through: no
/// [`PreparedCall`], since `daemon.status` takes no selection and this
/// call is the command's own rather than the operator's, so a command
/// that only wanted to annotate a listing cannot fail on a selection it
/// never used.
///
/// Every failure collapses to `None`: no daemon, an unreachable socket,
/// a daemon that does not answer inside [`SERVED_PROBE_WINDOW`], or a
/// reply in an unexpected shape. A caller therefore cannot tell an
/// unserved library from an unanswered question, and must render
/// neither as the other. A daemon that predates the `unmounted` list
/// reports an empty one.
pub async fn daemon_library_view(runtime_dir: Option<&Path>) -> Option<DaemonLibraries> {
    let socket = bookrack_control_client::discover(runtime_dir).ok()?;
    tokio::time::timeout(SERVED_PROBE_WINDOW, async move {
        let client =
            bookrack_control_client::connect_with_default_timeout(&socket, SERVED_PROBE_WINDOW)
                .await
                .ok()?;
        let status = client.call_raw("daemon.status", Value::Null).await.ok()?;
        daemon_libraries_from(&status)
    })
    .await
    .ok()?
}

/// Ask the running daemon for its configuration, for `config
/// effective` to set beside this shell's own resolution.
///
/// Like [`daemon_library_view`], a probe: it settles no selection and
/// sends none, since `daemon.config` answers for the whole process. A
/// daemon that refuses the method as unknown is one that predates it;
/// every other failure — no daemon, no answer in time, a reply in
/// another shape — reads as no daemon.
pub async fn daemon_config_view(
    runtime_dir: Option<&Path>,
) -> bookrack_cli::config_effective::DaemonView {
    use bookrack_cli::config_effective::DaemonView;
    use bookrack_control_client::ControlError;

    let Ok(socket) = bookrack_control_client::discover(runtime_dir) else {
        return DaemonView::NoDaemon;
    };
    tokio::time::timeout(SERVED_PROBE_WINDOW, async move {
        let Ok(client) =
            bookrack_control_client::connect_with_default_timeout(&socket, SERVED_PROBE_WINDOW)
                .await
        else {
            return DaemonView::NoDaemon;
        };
        match client.call_raw("daemon.config", Value::Null).await {
            Ok(reply) => serde_json::from_value(reply)
                .map(|snapshot| DaemonView::Snapshot(Box::new(snapshot)))
                .unwrap_or(DaemonView::NoDaemon),
            Err(ControlError::Rpc { code: -32601, .. }) => DaemonView::NoSnapshot,
            Err(_) => DaemonView::NoDaemon,
        }
    })
    .await
    .unwrap_or(DaemonView::NoDaemon)
}

/// The listing's view of a `daemon.status` reply: `None` when the reply
/// carries no served rows, since the served column cannot then be
/// filled.
pub(super) fn daemon_libraries_from(status: &Value) -> Option<DaemonLibraries> {
    let served = status
        .get("served")?
        .as_array()?
        .iter()
        .filter_map(|row| row["name"].as_str().map(String::from))
        .collect::<Vec<String>>();
    let unmounted = status
        .get("unmounted")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(|row| {
                    let name = row["name"].as_str()?.to_string();
                    let reason: bookrack_core::Problem =
                        serde_json::from_value(row["reason"].clone()).ok()?;
                    Some((name, reason))
                })
                .collect::<Vec<(String, bookrack_core::Problem)>>()
        })
        .unwrap_or_default();
    Some(DaemonLibraries { served, unmounted })
}

/// The daemon's `status` payload.
///
/// Calls `status` directly rather than through a [`PreparedCall`]:
/// `status` reports on the process itself and is one of the methods
/// that refuses a library selection. Its callers read process-level fields only —
/// the queue verbs act on the process, and `index-profile apply` names
/// its own target on every action it sends afterwards — so a selection
/// has nowhere to go here.
pub(super) async fn daemon_status(client: &ControlClient) -> Result<Value> {
    call_rpc(client, "status", Value::Null)
        .await
        .context("status rpc")
}

/// Whether a `status` payload reports a queue worker. A payload without
/// the field reads as a worker present.
pub(super) fn reports_queue_worker(status: &Value) -> bool {
    status
        .get("queue_worker_enabled")
        .and_then(Value::as_bool)
        .unwrap_or(true)
}

/// Whether the daemon runs a queue worker, read off [`daemon_status`].
pub(super) async fn queue_worker_enabled(client: &ControlClient) -> Result<bool> {
    Ok(reports_queue_worker(&daemon_status(client).await?))
}

/// Send one request and return its result, the operator's call as
/// opposed to a probe the command makes on its own behalf.
///
/// A refusal as an unknown method or as bad parameters is what a client
/// and a daemon of different versions produce when one names something
/// the other does not have. On either code the daemon is asked its
/// version, on this same connection and inside
/// [`SERVED_PROBE_WINDOW`]; when it differs from this binary's, the
/// refusal's hint gains a sentence saying so. Nothing else about the
/// error changes, and no other failure asks.
pub(super) async fn call_rpc(
    client: &ControlClient,
    method: &str,
    params: Value,
) -> Result<Value, ControlError> {
    let (code, message, data) = match client.call_raw(method, params).await {
        Err(ControlError::Rpc {
            code,
            message,
            data,
        }) if matches!(code, METHOD_NOT_FOUND | INVALID_PARAMS) && method != "daemon.version" => {
            (code, message, data)
        }
        other => return other,
    };
    let running = client
        .call_raw_with_timeout("daemon.version", Value::Null, Some(SERVED_PROBE_WINDOW))
        .await
        .ok()
        .and_then(|answer| answer.get("version")?.as_str().map(str::to_owned));
    let data = match running {
        Some(running) => attach_version_skew_hint(data, &running, env!("CARGO_PKG_VERSION")),
        None => data,
    };
    Err(ControlError::Rpc {
        code,
        message,
        data,
    })
}

/// `data` with a sentence naming the two versions appended to its hint,
/// or `data` unchanged when the versions are the same.
///
/// A hint the daemon sent is kept and the sentence follows it; every
/// other key of `data` is left as it was. `data` that is absent, or is
/// not an object, becomes the three-part shape carrying the sentence
/// alone.
fn attach_version_skew_hint(data: Option<Value>, running: &str, this: &str) -> Option<Value> {
    if running == this {
        return data;
    }
    let note = format!(
        "The running daemon is version {running} while this CLI is version {this}; restart \
         the daemon with 'bookrack quit' and 'bookrack run' if they should match."
    );
    match data {
        Some(Value::Object(mut fields)) => {
            let hint = match fields.get("hint").and_then(Value::as_str) {
                Some(hint) if !hint.trim().is_empty() => format!("{hint} {note}"),
                _ => note,
            };
            fields.insert("hint".to_string(), Value::String(hint));
            Some(Value::Object(fields))
        }
        _ => serde_json::to_value(ProblemData {
            detail: None,
            hint: Some(note),
            retryable: false,
        })
        .ok(),
    }
}

/// Send one prepared call and return its `result` payload.
///
/// Pure RPC: no event subscription, no rendering, no printing. The unit
/// of work subcommands compose with the wait in `job_wait` when they
/// want to wait for queue completion.
pub async fn dispatch(client: &ControlClient, call: PreparedCall) -> Result<Value> {
    let (method, params) = call.into_parts();
    call_rpc(client, &method, params)
        .await
        .with_context(|| format!("{method} rpc"))
}

/// Send one prepared call, await the response, and pretty-print the
/// `result` on stdout.
pub async fn call_and_print(client: &ControlClient, call: PreparedCall) -> Result<()> {
    let value = dispatch(client, call).await?;
    print_value(&value);
    Ok(())
}

/// Connect to the daemon and send `call` through
/// [`call_with_progress_value`]. Taking the prepared call as an
/// argument is what orders the two: a call the client refuses is
/// refused before a connection is opened, whether or not a daemon is
/// there.
pub async fn send(runtime_dir: Option<&Path>, call: PreparedCall) -> Result<Value> {
    let client = connect(runtime_dir).await?;
    call_with_progress_value(client, call).await
}

/// Connect to the daemon and send `call` through [`call_queued`]: a
/// write the daemon may queue as a maintenance job, answered with the
/// job's report. The call is prepared before the connection is opened,
/// as for [`send`].
pub async fn send_queued(runtime_dir: Option<&Path>, call: PreparedCall) -> Result<Value> {
    let client = connect(runtime_dir).await?;
    call_queued(client, call).await
}

/// Run a long-lived command and return its result: subscribe to the
/// broadcast, kick off the call concurrently, and render every event
/// that arrives while the call is in flight.
///
/// The subscription comes after the call is prepared, so a call the
/// client refuses never subscribes.
pub async fn call_with_progress_value(
    client: Arc<ControlClient>,
    call: PreparedCall,
) -> Result<Value> {
    let (method, params) = call.into_parts();
    let method = method.as_str();
    let mut events = client
        .subscribe()
        .await
        .context("subscribe to control-plane events")?;
    let method_owned = method.to_string();
    let client_for_call = Arc::clone(&client);
    let call_future = async move {
        call_rpc(&client_for_call, &method_owned, params)
            .await
            .map_err(eyre::Report::from)
    };
    tokio::pin!(call_future);
    let mut view = ProgressView::for_call(method);
    let value = loop {
        tokio::select! {
            biased;
            res = &mut call_future => break res?,
            ev = events.recv() => match ev {
                Ok(event) => {
                    view.apply(&event);
                }
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => {
                    break (&mut call_future).await?;
                }
            },
        }
    };
    Ok(value)
}

/// Send a write's `call` as [`call_with_progress_value`] does and
/// answer with the write's report, whether the daemon ran the write on
/// the call or queued it.
///
/// A reply naming no job is the write's own report and is returned as
/// it came. A reply naming one job is a maintenance write the daemon
/// queued: the job is waited on, and the reply is what the job
/// reported, or the error the call would have answered with
/// ([`job_wait::maintenance_reply`]). The subscription that wait reads
/// is made before the queue is first read, which is all the wait needs:
/// a job that ended before that read is found in it.
pub async fn call_queued(client: Arc<ControlClient>, call: PreparedCall) -> Result<Value> {
    let method = call.method().to_string();
    let reply = call_with_progress_value(Arc::clone(&client), call).await?;
    let id = match extract_job_ids(&reply).as_slice() {
        [] => return Ok(reply),
        [id] => id.clone(),
        many => {
            return Err(eyre::eyre!(
                "{method}: the daemon queued {} jobs for one write: {reply}",
                many.len()
            ));
        }
    };
    let rx = client
        .subscribe()
        .await
        .context("subscribe to control-plane events")?;
    job_wait::maintenance_reply(
        &job_wait::Daemon(&client),
        rx,
        &method,
        &id,
        SurfaceKind::from_context().build(),
        DEFAULT_AWAIT_STALL_TIMEOUT,
    )
    .await
}

/// Extract `job_ids` (an array of strings) or `job_id` (a single
/// string) from an enqueue-style RPC response, returning the empty
/// vector when neither shape is present.
pub fn extract_job_ids(value: &Value) -> Vec<String> {
    if let Some(arr) = value.get("job_ids").and_then(Value::as_array) {
        return arr
            .iter()
            .filter_map(|v| v.as_str().map(String::from))
            .collect();
    }
    if let Some(s) = value.get("job_id").and_then(Value::as_str) {
        return vec![s.to_string()];
    }
    Vec::new()
}

/// Print a one-shot summary for a finished batch of async jobs.
///
/// Mode-aware: silent in `Quiet`; a pretty-printed
/// [`JobOutcomeReport`] in `Json`; the single-line
/// `format_one_line` rendering in `Human`. `action` is the verb stem
/// (`"Ingested"`, `"OCR-ingested"`, ...) and `label` is the noun the
/// operator can recognise (typically a file basename).
pub fn emit_job_summary(report: &JobOutcomeReport, action: &str, label: &str) {
    if ctx().is_quiet() {
        return;
    }
    if ctx().is_json() {
        match serde_json::to_string_pretty(report) {
            Ok(text) => println!("{text}"),
            Err(_) => println!("{{}}"),
        }
        return;
    }
    println!("{}", report.format_one_line(action, label));
    for line in report.hint_lines() {
        println!("  {line}");
    }
}

/// Render the per-batch summary and translate a non-success outcome
/// into a typed [`BookrackCliError::JobBatchPartialFailure`] so the
/// binary exits with code `5` instead of `0`. Centralised here so
/// every waiting command shares the same surface; per-job
/// detail in the rendered summary is the operator-facing diagnostic.
/// `scope` names the waiting command in the error.
pub fn finalize_job_batch(
    report: &JobOutcomeReport,
    scope: &'static str,
    action: &str,
    label: &str,
) -> Result<()> {
    emit_job_summary(report, action, label);
    if report.all_succeeded() {
        Ok(())
    } else {
        Err(BookrackCliError::JobBatchPartialFailure {
            scope,
            failed: report.totals.failed,
            cancelled: report.totals.cancelled,
            total: report.jobs.len() as u32,
        }
        .into())
    }
}

/// Pretty-print a JSON value on stdout.
pub fn print_value(value: &Value) {
    if ctx().is_quiet() {
        return;
    }
    println!("{}", pretty(value));
}

fn pretty(value: &Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string())
}

/// The human sentence for a submission the caller does not wait on:
/// one job by `label` and the short id `queue` commands accept, several
/// by count. `None` when the reply names no job, so [`emit_outcome`]
/// prints the reply as it came.
pub fn queued_sentence(job_ids: &[String], label: &str) -> Option<String> {
    match job_ids {
        [] => None,
        [only] => Some(format!("Queued {label} as {}", short_id(only))),
        many => Some(format!("Queued {} jobs for {label}", many.len())),
    }
}

/// Print the outcome of one write in the mode the operator asked for.
/// See [`outcome_line`] for what each mode prints.
pub fn emit_outcome(response: &Value, sentence: Option<String>) {
    if let Some(text) = outcome_line(ctx().output(), response, sentence) {
        println!("{text}");
    }
}

/// Output-mode gate shared by every write that renders its reply as a
/// sentence: `Quiet` prints nothing and lets the exit code answer,
/// `Json` prints the server's response payload so a script parses one
/// object, `Human` prints `sentence`.
///
/// A caller builds `sentence` only when the reply carries every field
/// the sentence states, and passes `None` otherwise; `Human` then
/// prints the payload as `Json` does, so a reply from a daemon that
/// does not report a field is shown as it is rather than worded with
/// a value nobody sent.
pub fn outcome_line(
    mode: OutputMode,
    response: &Value,
    sentence: Option<String>,
) -> Option<String> {
    match (mode, sentence) {
        (OutputMode::Quiet, _) => None,
        (OutputMode::Human, Some(sentence)) => Some(sentence),
        (OutputMode::Json | OutputMode::Human, _) => Some(pretty(response)),
    }
}

/// Drive the two-step pinned destructive RPC protocol used by
/// `corpus.rebuild`, `vectors.reembed`, `remove`, and their paper
/// peers. Sends the dry-run leg `call`, prints the structured plan,
/// then — unless the user passed `--dry-run` or declined a
/// confirmation prompt — sends the execute leg with the returned
/// `plan_id` and prints the outcome.
///
/// `call` carries the selectors that name what the dry run should plan
/// for (e.g. `{ "book": 7, "stale_only": true }`). The helper merges in
/// `dry_run = true` for the first leg; the second carries
/// `{ yes = true, plan_id = … }` and the library the first one named.
///
/// When `user_yes` is `false` the helper prompts via
/// [`bookrack_cli::render::confirm::confirm_destructive`] in `Soft`
/// mode; a declined answer aborts before the execute leg runs. A stdin
/// that carries no answer at all is a user error rather than a
/// decline, so a caller whose stdin is closed cannot read exit 0 out
/// of a run that changed nothing.
pub async fn run_pinned_destructive(
    client: std::sync::Arc<ControlClient>,
    call: PreparedCall,
    user_dry_run: bool,
    user_yes: bool,
    confirm_prompt: &str,
) -> Result<()> {
    use bookrack_cli::render::confirm::{ConfirmMode, confirm_destructive};

    run_pinned_destructive_with(client, call, user_dry_run, confirm_prompt, |text| {
        confirm_destructive(text, ConfirmMode::Soft, user_yes)
    })
    .await
}

/// [`run_pinned_destructive`] with the confirmation step supplied by
/// the caller, so the two-leg protocol can be driven without a
/// terminal. `confirm` receives the prompt text and answers for the
/// operator; anything but [`Confirmation::Agreed`] must leave the
/// execute leg unsent.
// Parallel implementation: destructive-roundtrip.
async fn run_pinned_destructive_with<F>(
    client: std::sync::Arc<ControlClient>,
    call: PreparedCall,
    user_dry_run: bool,
    confirm_prompt: &str,
    confirm: F,
) -> Result<()>
where
    F: FnOnce(&str) -> std::io::Result<Confirmation>,
{
    let method = call.method().to_string();
    let method = method.as_str();
    let dry_run = call.clone().with("dry_run", Value::Bool(true));
    let plan = call_with_progress_value(client.clone(), dry_run).await?;
    print_value(&plan);

    if user_dry_run {
        return Ok(());
    }

    let plan_id = plan
        .get("plan_id")
        .and_then(Value::as_str)
        .map(String::from)
        .ok_or_else(|| {
            eyre::eyre!("{method}: daemon dry-run response did not include a plan_id")
        })?;

    let confirmed = confirm(confirm_prompt)
        .context("read destructive-action confirmation")?
        .agreed_or_refuse(method, "re-run with --yes to confirm without a prompt")?;
    if !confirmed {
        eprintln!("aborted; no changes written");
        return Ok(());
    }

    let execute = call.follow_up(serde_json::json!({
        "yes": true,
        "plan_id": plan_id,
    }));
    let outcome = call_queued(client, execute).await?;
    print_value(&outcome);
    Ok(())
}

/// Outcome of the pre-prompt decision made by
/// [`destructive_confirmation_decision`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DestructiveConfirmation {
    /// The caller has already vouched for the operation
    /// (`--yes`) or it is on a daemon-exempt path (e.g. `resume`);
    /// no prompt is shown.
    Skip,
    /// The operator must confirm interactively before the RPC fires.
    Prompt,
}

/// Pure decision for whether a destructive command needs an
/// interactive confirmation prompt. Factored out so the matrix of
/// `(user_yes, confirmation_exempt)` cases is unit-testable without
/// touching stdin.
pub fn destructive_confirmation_decision(
    user_yes: bool,
    confirmation_exempt: bool,
) -> DestructiveConfirmation {
    if user_yes || confirmation_exempt {
        DestructiveConfirmation::Skip
    } else {
        DestructiveConfirmation::Prompt
    }
}

/// What the operator sees around one [`run_destructive`] call: the
/// confirmation it asks for, and how the reply is worded once the call
/// succeeds. Grouped so the function signature stays readable.
pub struct DestructivePrompt<'a> {
    /// Confirmation strength — `Soft` (`yes`/`y`) or
    /// `Hard { token: "RESET" }`.
    pub mode: ConfirmMode<'a>,
    /// Multi-line text written to stderr before reading the
    /// confirmation. The final line should be the actual prompt
    /// (e.g. `Type 'yes' to continue:`).
    pub text: &'a str,
    /// Remedy offered when stdin carried no answer. Should explain
    /// what the command does and how to opt in without a prompt.
    pub unanswered_hint: &'a str,
    /// The human-mode sentence for the reply, or `None` when the reply
    /// lacks a field the sentence states; see [`emit_outcome`].
    pub outcome: fn(&Value) -> Option<String>,
}

/// One-shot destructive RPC wrapper for methods that do not need a
/// pinned plan id (`vectors.reset`, `vectors.drop`, and their paper
/// peers). Sister of [`run_pinned_destructive`].
///
/// `call`'s params MUST be a JSON object; the helper merges `yes: true`
/// into them before dispatching, so call sites should construct them as
/// `json!({})` or `json!({ "resume": resume })` rather than
/// `Value::Null`. The assertion at the top of the function catches the
/// misuse loudly instead of silently turning a malformed payload into
/// `{ "yes": true }`.
///
/// The call is prepared before the prompt, so a call the client
/// refuses is refused before anyone is asked to confirm it.
///
/// Confirmation behaviour:
///
/// * When `user_yes` (i.e. `--yes`) or `confirmation_exempt` (e.g.
///   `--resume` on `reset`) is set, the prompt is skipped and the RPC
///   fires immediately with `yes: true`.
/// * Otherwise the helper writes `prompt.text` to stderr through
///   [`bookrack_cli::render::confirm::confirm_destructive`] in
///   `prompt.mode`; a rejected answer prints `aborted; no changes
///   written` and returns `Ok(())` without firing the RPC, while a
///   stdin that carries no answer at all is a user error carrying
///   `prompt.unanswered_hint`.
///
/// A caller without a terminal is asked like any other. Bounding the
/// read so an idle pipe cannot park the command is
/// `render::confirm`'s job, not this one.
///
/// The reply is printed through [`emit_outcome`], worded by
/// `prompt.outcome`.
pub async fn run_destructive(
    client: Arc<ControlClient>,
    call: PreparedCall,
    user_yes: bool,
    confirmation_exempt: bool,
    prompt: DestructivePrompt<'_>,
) -> Result<()> {
    use bookrack_cli::render::confirm::confirm_destructive;

    run_destructive_with(
        client,
        call,
        user_yes,
        confirmation_exempt,
        prompt,
        |text, mode| confirm_destructive(text, mode, false),
    )
    .await
}

/// [`run_destructive`] with the confirmation step supplied by the
/// caller, so each outcome — and the RPC it does or does not emit —
/// is observable without a terminal.
async fn run_destructive_with<F>(
    client: Arc<ControlClient>,
    call: PreparedCall,
    user_yes: bool,
    confirmation_exempt: bool,
    prompt: DestructivePrompt<'_>,
    confirm: F,
) -> Result<()>
where
    F: FnOnce(&str, ConfirmMode<'_>) -> std::io::Result<Confirmation>,
{
    assert!(
        call.params().is_object(),
        "run_destructive: params must be a JSON object; got {:?}",
        call.params()
    );
    let method = call.method().to_string();
    let method = method.as_str();

    match destructive_confirmation_decision(user_yes, confirmation_exempt) {
        DestructiveConfirmation::Skip => {}
        DestructiveConfirmation::Prompt => {
            let confirmed = confirm(prompt.text, prompt.mode)
                .with_context(|| format!("read {method} confirmation"))?
                .agreed_or_refuse(method, prompt.unanswered_hint)?;
            if !confirmed {
                eprintln!("aborted; no changes written");
                return Ok(());
            }
        }
    }

    let call = call.with("yes", Value::Bool(true));
    let reply = call_queued(client, call).await?;
    emit_outcome(&reply, (prompt.outcome)(&reply));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use bookrack_cli::render::job_report::{JobOutcomeRecord, JobOutcomeState};
    use bookrack_runtime::control::methods::method_signatures;
    use serde_json::json;

    #[test]
    fn the_version_note_follows_a_hint_the_daemon_sent_and_keeps_other_keys() {
        let data = json!({ "detail": "d", "hint": "Do this.", "retryable": true, "plan": 7 });
        let out = attach_version_skew_hint(Some(data), "0.14.0", "0.15.0").unwrap();
        let hint = out["hint"].as_str().unwrap();
        assert!(hint.starts_with("Do this. The running daemon is version 0.14.0"));
        assert!(hint.contains("this CLI is version 0.15.0"));
        assert_eq!(out["detail"], "d");
        assert_eq!(out["retryable"], true);
        assert_eq!(out["plan"], 7);
    }

    #[test]
    fn the_version_note_stands_alone_without_a_hint_to_follow() {
        for data in [None, Some(json!({ "hint": "  " })), Some(json!("text"))] {
            let out = attach_version_skew_hint(data, "0.14.0", "0.15.0").unwrap();
            let hint = out["hint"].as_str().unwrap();
            assert!(
                hint.starts_with("The running daemon is version 0.14.0"),
                "{out}"
            );
        }
    }

    #[test]
    fn the_same_version_leaves_the_data_untouched() {
        let data = Some(json!({ "hint": "Do this." }));
        assert_eq!(
            attach_version_skew_hint(data.clone(), "0.15.0", "0.15.0"),
            data
        );
        assert_eq!(attach_version_skew_hint(None, "0.15.0", "0.15.0"), None);
    }

    /// Every method name this module tree sends must be one the
    /// daemon answers.
    ///
    /// The two tables have different granularity — `rpc call` forwards
    /// whatever the operator types, and a few call sites build their
    /// method from a match — so the relation asserted is containment,
    /// not equality. Reading the call sites out of the source is what
    /// makes it a check on the surface rather than on a list somebody
    /// remembered to update.
    #[test]
    fn every_method_name_the_client_sends_is_one_the_daemon_answers() {
        let sent = method_literals_in_call_position();
        assert!(
            sent.len() >= 40,
            "found only {} call sites; the scan stopped seeing them",
            sent.len()
        );
        for (file, method) in &sent {
            assert!(
                method_signatures().iter().any(|sig| sig.name == method),
                "{file} sends `{method}`, which the daemon's method table does not carry"
            );
        }
    }

    /// The selection gate is [`PreparedCall`]: the call helpers take
    /// nothing else. `call_raw` and `call_rpc`, which wraps it, take a
    /// method and params, so a call site that reaches for either on its
    /// own is a call that can skip the gate.
    ///
    /// Two files legitimately do: `doctor` sits between two
    /// no-daemon fallbacks and `quit` swallows the shutdown race.
    /// Both prepare their call anyway, and this asserts that they do —
    /// an exemption from the call shape is not an exemption from the
    /// rules.
    #[test]
    fn call_raw_stays_behind_the_selection_gate() {
        let mut offenders: Vec<String> = Vec::new();
        for (name, source) in client_sources() {
            let bare = source.contains("call_raw(") || source.contains("call_rpc(");
            if !bare || name == "helpers.rs" {
                continue;
            }
            if !matches!(name.as_str(), "doctor.rs" | "quit.rs") {
                offenders.push(format!("{name} sends a bare call outside helpers"));
                continue;
            }
            assert!(
                source.contains("library_param::prepare("),
                "{name} sends a bare call without passing the selection gate"
            );
        }
        assert!(offenders.is_empty(), "{}", offenders.join("; "));
    }

    /// `(file, method)` for every string literal sitting in the method
    /// argument of a control-plane call. A site whose method comes
    /// from a variable contributes nothing — the literal behind it, if
    /// any, is out of reach from here.
    fn method_literals_in_call_position() -> Vec<(String, String)> {
        const CALLS: [&str; 3] = ["prepare(", "call_raw(", "call_rpc("];
        let mut found = Vec::new();
        for (name, source) in client_sources() {
            for call in CALLS {
                let mut from = 0;
                while let Some(at) = source[from..].find(call) {
                    let start = from + at + call.len();
                    from = start;
                    let window = &source[start..source.len().min(start + 200)];
                    let Some(open) = window.find('"') else {
                        continue;
                    };
                    let Some(len) = window[open + 1..].find('"') else {
                        continue;
                    };
                    let literal = &window[open + 1..open + 1 + len];
                    if literal.contains('.')
                        && literal
                            .chars()
                            .all(|c| c.is_ascii_lowercase() || c == '.' || c == '_')
                    {
                        found.push((name.clone(), literal.to_string()));
                    }
                }
            }
        }
        found
    }

    /// The source of every client module, read from the crate the test
    /// is compiled in rather than from the current directory.
    fn client_sources() -> Vec<(String, String)> {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/cmd/cli_client");
        let mut sources = Vec::new();
        for entry in std::fs::read_dir(&dir).expect("read the client module directory") {
            let path = entry.expect("read a client module").path();
            if path.extension().and_then(|e| e.to_str()) != Some("rs") {
                continue;
            }
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .expect("client module file name")
                .to_string();
            let source = std::fs::read_to_string(&path).expect("read a client module");
            // Production call sites only: a test in one of these files
            // may name a method no daemon answers precisely because it
            // is testing what happens then.
            let source = match source.find("\n#[cfg(test)]\nmod tests") {
                Some(at) => source[..at].to_string(),
                None => source,
            };
            sources.push((name, source));
        }
        assert!(!sources.is_empty(), "no client modules found at {dir:?}");
        sources
    }

    #[test]
    fn destructive_decision_matrix() {
        use DestructiveConfirmation::{Prompt, Skip};
        assert_eq!(destructive_confirmation_decision(false, false), Prompt);
        assert_eq!(destructive_confirmation_decision(true, false), Skip);
        assert_eq!(destructive_confirmation_decision(false, true), Skip);
        assert_eq!(destructive_confirmation_decision(true, true), Skip);
    }

    fn rec(id: &str, state: JobOutcomeState) -> JobOutcomeRecord {
        JobOutcomeRecord {
            job_id: id.into(),
            kind: "book".into(),
            state,
            error: None,
            problem: None,
            finished_at: "2026-01-01T00:00:00Z".into(),
        }
    }

    /// A reply that names no job has no sentence, so the human mode
    /// prints the reply itself rather than claiming nothing was queued.
    #[test]
    fn a_submission_reply_without_jobs_has_no_queued_sentence() {
        assert_eq!(queued_sentence(&[], "alpha.epub"), None);
        assert_eq!(
            outcome_line(
                OutputMode::Human,
                &serde_json::json!({}),
                queued_sentence(&[], "alpha.epub"),
            ),
            Some("{}".to_string())
        );
    }

    #[test]
    fn finalize_job_batch_returns_ok_when_every_job_succeeded() {
        let report = JobOutcomeReport::new(
            vec![
                rec("a", JobOutcomeState::Done),
                rec("b", JobOutcomeState::Done),
            ],
            Duration::from_millis(0),
        );
        finalize_job_batch(&report, "ingest", "Ingested", "label")
            .expect("all-done batch returns Ok");
    }

    #[test]
    fn finalize_job_batch_surfaces_typed_error_for_failed_jobs() {
        let report = JobOutcomeReport::new(
            vec![
                rec("a", JobOutcomeState::Done),
                rec("b", JobOutcomeState::Failed),
            ],
            Duration::from_millis(0),
        );
        let err = finalize_job_batch(&report, "ingest", "Ingested", "label").unwrap_err();
        let cli = err
            .downcast_ref::<BookrackCliError>()
            .expect("typed CLI error must surface directly");
        match cli {
            BookrackCliError::JobBatchPartialFailure {
                scope: "ingest",
                failed,
                cancelled,
                total,
            } => {
                assert_eq!(*failed, 1);
                assert_eq!(*cancelled, 0);
                assert_eq!(*total, 2);
            }
            other => panic!("unexpected variant: {other:?}"),
        }
        assert_eq!(cli.exit_code(), 5);
    }

    #[test]
    fn finalize_job_batch_surfaces_typed_error_for_cancelled_jobs() {
        let report = JobOutcomeReport::new(
            vec![rec("a", JobOutcomeState::Cancelled)],
            Duration::from_millis(0),
        );
        let err = finalize_job_batch(&report, "ingest", "Ingested", "label").unwrap_err();
        let cli = err.downcast_ref::<BookrackCliError>().unwrap();
        assert!(matches!(
            cli,
            BookrackCliError::JobBatchPartialFailure {
                scope: "ingest",
                failed: 0,
                cancelled: 1,
                total: 1,
            }
        ));
    }

    #[test]
    fn finalize_job_batch_error_survives_context_wrappers_for_classify_eyre() {
        use bookrack_cli::error::classify_eyre;

        let report = JobOutcomeReport::new(
            vec![rec("a", JobOutcomeState::Failed)],
            Duration::from_millis(0),
        );
        let err = finalize_job_batch(&report, "ingest", "Ingested", "label")
            .unwrap_err()
            .wrap_err("await ingest jobs")
            .wrap_err("bookrack ingest");
        let cause = classify_eyre(&err).expect("typed CLI error must be reachable");
        assert!(matches!(
            cause.as_cli(),
            BookrackCliError::JobBatchPartialFailure { .. }
        ));
        assert_eq!(cause.as_cli().exit_code(), 5);
    }
    const SENTENCE: &str = "Cleared override on title for paper 7.";

    fn write_response() -> Value {
        json!({ "removed": true, "field": "title", "intake_id": 7 })
    }

    #[test]
    fn a_write_outcome_prints_nothing_in_quiet_mode() {
        assert_eq!(
            outcome_line(
                OutputMode::Quiet,
                &write_response(),
                Some(SENTENCE.to_string())
            ),
            None
        );
        assert_eq!(
            outcome_line(OutputMode::Quiet, &write_response(), None),
            None
        );
    }

    #[test]
    fn a_write_outcome_prints_the_server_payload_in_json_mode() {
        for sentence in [Some(SENTENCE.to_string()), None] {
            let line = outcome_line(OutputMode::Json, &write_response(), sentence)
                .expect("json mode prints the payload");
            assert!(
                !line.contains(SENTENCE),
                "the human sentence reached a --json stream:\n{line}"
            );
            let parsed: Value =
                serde_json::from_str(&line).expect("json mode prints one JSON object");
            assert_eq!(parsed, write_response());
        }
    }

    #[test]
    fn a_write_outcome_prints_the_sentence_in_human_mode() {
        assert_eq!(
            outcome_line(
                OutputMode::Human,
                &write_response(),
                Some(SENTENCE.to_string())
            ),
            Some(SENTENCE.to_string())
        );
    }

    /// A reply too thin to word is shown as it came, not as a sentence
    /// with a value filled in.
    #[test]
    fn a_write_outcome_without_a_sentence_prints_the_payload_in_human_mode() {
        let line = outcome_line(OutputMode::Human, &write_response(), None)
            .expect("human mode prints something");
        let parsed: Value = serde_json::from_str(&line).expect("the payload, as JSON");
        assert_eq!(parsed, write_response());
    }
}

/// Wire-level tests for the destructive helpers: what the confirmation
/// gate decides has to show up as requests that do or do not reach the
/// daemon, so the assertions run against a stub control socket and read
/// back everything that arrived on it.
///
/// Unix-only because the stub speaks the Unix-domain half of the
/// transport; the platform-independent decision logic is covered by
/// [`tests::destructive_decision_matrix`] above.
#[cfg(all(test, unix))]
mod destructive_wire_tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use bookrack_cli::render::confirm::{ConfirmMode, Confirmation};
    use bookrack_control_client::{ControlClient, ControlSocket};
    use serde_json::{Value, json};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::sync::Mutex;

    use super::{
        DestructivePrompt, PreparedCall, run_destructive_with, run_pinned_destructive_with,
    };

    /// A control socket that answers every request with one canned
    /// result and records the `(method, params)` pairs it received, in
    /// arrival order.
    struct StubDaemon {
        socket: PathBuf,
        seen: Arc<Mutex<Vec<(String, Value)>>>,
        _dir: tempfile::TempDir,
    }

    impl StubDaemon {
        /// Bind a fresh socket and start answering. Every request is
        /// recorded *before* its reply is written, so a completed
        /// round-trip proves every earlier request on the connection
        /// is already recorded.
        fn start(result: Value) -> Self {
            let dir = tempfile::tempdir().expect("stub socket dir");
            let socket = dir.path().join("control.sock");
            let listener = tokio::net::UnixListener::bind(&socket).expect("bind stub socket");
            let seen: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
            let seen_for_task = Arc::clone(&seen);
            tokio::spawn(async move {
                while let Ok((stream, _)) = listener.accept().await {
                    let seen = Arc::clone(&seen_for_task);
                    let result = result.clone();
                    tokio::spawn(async move {
                        let (read, mut write) = tokio::io::split(stream);
                        let mut lines = BufReader::new(read).lines();
                        while let Ok(Some(line)) = lines.next_line().await {
                            let Ok(request) = serde_json::from_str::<Value>(&line) else {
                                continue;
                            };
                            let id = request["id"].as_u64().unwrap_or_default();
                            let method = request["method"].as_str().unwrap_or_default().to_string();
                            seen.lock().await.push((method, request["params"].clone()));
                            let mut frame = serde_json::to_vec(&json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": result,
                            }))
                            .expect("encode stub reply");
                            frame.push(b'\n');
                            if write.write_all(&frame).await.is_err() {
                                break;
                            }
                            let _ = write.flush().await;
                        }
                    });
                }
            });
            Self {
                socket,
                seen,
                _dir: dir,
            }
        }

        async fn client(&self) -> Arc<ControlClient> {
            let socket = ControlSocket::from_path(&self.socket);
            Arc::new(
                bookrack_control_client::connect(&socket)
                    .await
                    .expect("connect to the stub control socket"),
            )
        }

        /// Round-trip a sentinel request so the connection is drained,
        /// then return every request the stub saw, minus the sentinel
        /// and the event subscription that `call_with_progress_value` opens.
        /// Absence in the returned list therefore means "never sent",
        /// not "not yet arrived".
        async fn drain(&self, client: &ControlClient) -> Vec<(String, Value)> {
            client
                .call_raw("stub.sentinel", json!({}))
                .await
                .expect("stub answers the sentinel");
            self.seen
                .lock()
                .await
                .iter()
                .filter(|(method, _)| method != "stub.sentinel" && method != "events.subscribe")
                .cloned()
                .collect()
        }
    }

    /// `method` with `params`, prepared under a selection of `alpha`.
    fn alpha(method: &str, params: Value) -> PreparedCall {
        bookrack_cli::library_param::prepare_with(
            Some(&bookrack_cli::library_param::Selected::named("alpha")),
            method,
            params,
        )
        .expect("a routed method takes the selection")
    }

    fn prompt() -> DestructivePrompt<'static> {
        DestructivePrompt {
            mode: ConfirmMode::Hard { token: "RESET" },
            text: "Type RESET to continue:",
            unanswered_hint: "vectors reset drops the existing vectors; pass --yes to confirm",
            outcome: |_| None,
        }
    }

    #[tokio::test]
    async fn run_destructive_declined_sends_nothing() {
        let stub = StubDaemon::start(json!({"ok": true}));
        let client = stub.client().await;
        run_destructive_with(
            Arc::clone(&client),
            alpha("vectors.reset", json!({})),
            false,
            false,
            prompt(),
            |_, _| Ok(Confirmation::Declined),
        )
        .await
        .expect("a declined confirmation is not an error");
        assert!(
            stub.drain(&client).await.is_empty(),
            "a declined confirmation must not put the destructive RPC on the wire"
        );
    }

    #[tokio::test]
    async fn run_destructive_confirmed_dispatches_with_yes_merged() {
        let stub = StubDaemon::start(json!({"ok": true}));
        let client = stub.client().await;
        run_destructive_with(
            Arc::clone(&client),
            alpha("vectors.reset", json!({"resume": false})),
            false,
            false,
            prompt(),
            |_, _| Ok(Confirmation::Agreed),
        )
        .await
        .expect("a confirmed reset dispatches");
        let calls = stub.drain(&client).await;
        assert_eq!(
            calls,
            vec![(
                "vectors.reset".to_string(),
                json!({"resume": false, "library": "alpha", "yes": true})
            )],
            "the confirmed call is dispatched exactly once, with yes merged in"
        );
    }

    /// A caller without a terminal is asked, not refused. The window
    /// that keeps an idle pipe from parking the command lives in
    /// `render::confirm`; the helper's job is only to put the question
    /// and act on the answer, so an answer that arrives over a pipe
    /// dispatches exactly as one typed at a terminal would.
    #[tokio::test]
    async fn run_destructive_prompts_a_non_tty_rather_than_refusing_it() {
        let stub = StubDaemon::start(json!({"ok": true}));
        let client = stub.client().await;
        let asked = std::cell::Cell::new(false);
        run_destructive_with(
            Arc::clone(&client),
            alpha("vectors.reset", json!({})),
            false,
            false,
            prompt(),
            |_, _| {
                asked.set(true);
                Ok(Confirmation::Agreed)
            },
        )
        .await
        .expect("an answered prompt dispatches");
        assert!(asked.get(), "the operator must be asked, not refused");
        assert_eq!(
            stub.drain(&client).await,
            vec![(
                "vectors.reset".to_string(),
                json!({"library": "alpha", "yes": true})
            )],
            "an answer that agrees dispatches regardless of where it came from"
        );
    }

    /// When the answer cannot be obtained at all, the caller's hint is
    /// what reaches the operator and nothing reaches the daemon.
    #[tokio::test]
    async fn run_destructive_unanswerable_sends_nothing_and_is_a_user_error() {
        use bookrack_cli::render::confirm::NoAnswer;

        let stub = StubDaemon::start(json!({"ok": true}));
        let client = stub.client().await;
        let err = run_destructive_with(
            Arc::clone(&client),
            alpha("vectors.reset", json!({})),
            false,
            false,
            prompt(),
            |_, _| Ok(Confirmation::Unanswerable(NoAnswer::EndOfStream)),
        )
        .await
        .expect_err("a confirmation nobody answered is a user error");
        let cli = bookrack_cli::error::classify_eyre(&err).expect("the typed error must survive");
        assert_eq!(cli.as_cli().exit_code(), 2);
        assert!(
            err.to_string().contains("pass --yes to confirm"),
            "the refusal must carry the caller's directed hint: {err:#}"
        );
        assert!(
            stub.drain(&client).await.is_empty(),
            "an unanswered call must not reach the daemon"
        );
    }

    #[tokio::test]
    async fn run_destructive_skips_the_prompt_when_the_caller_consented() {
        for (user_yes, confirmation_exempt) in [(true, false), (false, true)] {
            let stub = StubDaemon::start(json!({"ok": true}));
            let client = stub.client().await;
            run_destructive_with(
                Arc::clone(&client),
                alpha("vectors.reset", json!({})),
                user_yes,
                confirmation_exempt,
                prompt(),
                |_, _| panic!("consent already given; the prompt must not run"),
            )
            .await
            .expect("consent dispatches without a prompt");
            assert_eq!(
                stub.drain(&client).await,
                vec![(
                    "vectors.reset".to_string(),
                    json!({"library": "alpha", "yes": true})
                )],
            );
        }
    }

    #[tokio::test]
    async fn pinned_declined_sends_the_dry_run_leg_only() {
        let stub = StubDaemon::start(json!({"plan_id": "plan-7", "books": 3}));
        let client = stub.client().await;
        run_pinned_destructive_with(
            Arc::clone(&client),
            alpha("corpus.rebuild", json!({"stale_only": true})),
            false,
            "Type 'yes' to continue:",
            |_| Ok(Confirmation::Declined),
        )
        .await
        .expect("a declined confirmation is not an error");
        assert_eq!(
            stub.drain(&client).await,
            vec![(
                "corpus.rebuild".to_string(),
                json!({"stale_only": true, "library": "alpha", "dry_run": true})
            )],
            "declining must leave the execute leg unsent"
        );
    }

    /// A stdin that carries no answer leaves the execute leg unsent —
    /// same as a decline — but the run is a user error, not a clean
    /// abort. The confirmation sits behind the dry-run RPC, so this is
    /// the only place the mapping can be asserted through the real
    /// two-leg entry point.
    #[tokio::test]
    async fn pinned_unanswerable_sends_the_dry_run_leg_only_and_is_a_user_error() {
        use bookrack_cli::render::confirm::NoAnswer;

        let stub = StubDaemon::start(json!({"plan_id": "plan-7", "books": 3}));
        let client = stub.client().await;
        let err = run_pinned_destructive_with(
            Arc::clone(&client),
            alpha("corpus.rebuild", json!({"stale_only": true})),
            false,
            "Type 'yes' to continue:",
            |_| Ok(Confirmation::Unanswerable(NoAnswer::EndOfStream)),
        )
        .await
        .expect_err("an unanswerable confirmation is a user error");
        let cli = bookrack_cli::error::classify_eyre(&err)
            .expect("the typed CLI error must survive the context wrappers");
        assert!(
            matches!(
                cli.as_cli(),
                bookrack_cli::error::BookrackCliError::ConfirmationUnanswerable { .. }
            ),
            "unexpected variant: {:?}",
            cli.as_cli()
        );
        assert_eq!(cli.as_cli().exit_code(), 2);
        assert_eq!(
            stub.drain(&client).await,
            vec![(
                "corpus.rebuild".to_string(),
                json!({"stale_only": true, "library": "alpha", "dry_run": true})
            )],
            "an unanswered confirmation must leave the execute leg unsent"
        );
    }

    #[tokio::test]
    async fn pinned_confirmed_executes_against_the_plan_id_the_dry_run_returned() {
        let stub = StubDaemon::start(json!({"plan_id": "plan-7", "books": 3}));
        let client = stub.client().await;
        run_pinned_destructive_with(
            Arc::clone(&client),
            alpha("corpus.rebuild", json!({"stale_only": true})),
            false,
            "Type 'yes' to continue:",
            |_| Ok(Confirmation::Agreed),
        )
        .await
        .expect("a confirmed rebuild executes");
        assert_eq!(
            stub.drain(&client).await,
            vec![
                (
                    "corpus.rebuild".to_string(),
                    json!({"stale_only": true, "library": "alpha", "dry_run": true})
                ),
                (
                    "corpus.rebuild".to_string(),
                    json!({"yes": true, "plan_id": "plan-7", "library": "alpha"})
                ),
            ],
            "the execute leg carries the plan id the daemon pinned, not the selectors"
        );
    }

    #[tokio::test]
    async fn pinned_dry_run_stops_before_the_confirmation() {
        let stub = StubDaemon::start(json!({"plan_id": "plan-7"}));
        let client = stub.client().await;
        run_pinned_destructive_with(
            Arc::clone(&client),
            alpha("corpus.rebuild", json!({"book": 4})),
            true,
            "Type 'yes' to continue:",
            |_| panic!("--dry-run must return before any confirmation"),
        )
        .await
        .expect("a dry run reports the plan and stops");
        assert_eq!(
            stub.drain(&client).await,
            vec![(
                "corpus.rebuild".to_string(),
                json!({"book": 4, "library": "alpha", "dry_run": true})
            )],
        );
    }

    /// A daemon that answers the dry run without a `plan_id` is a
    /// protocol violation: the helper must fail loudly rather than
    /// prompt for an execute leg it cannot pin.
    #[tokio::test]
    async fn pinned_rejects_a_dry_run_response_without_a_plan_id() {
        let stub = StubDaemon::start(json!({"books": 3}));
        let client = stub.client().await;
        let err = run_pinned_destructive_with(
            Arc::clone(&client),
            alpha("corpus.rebuild", json!({})),
            false,
            "Type 'yes' to continue:",
            |_| panic!("an unpinnable plan must not reach the confirmation"),
        )
        .await
        .expect_err("a plan-less dry-run response is an error");
        assert!(
            err.to_string().contains("did not include a plan_id"),
            "unexpected message: {err:#}"
        );
    }
}
