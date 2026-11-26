// SPDX-License-Identifier: Apache-2.0

//! `bookrack status` — the one-screen daemon/library/queue card.
//!
//! Unlike its `cli_client` siblings, this module does not open with
//! [`helpers::connect`]: connect translates "no daemon" into
//! [`BookrackCliError::DaemonNotRunning`] (exit 2), while for a status
//! card "not running" is a legal answer, not an error. The module
//! therefore classifies the session lock first
//! (`control::classify_session_lock`) and only connects once the probe
//! reports a healthy daemon:
//!
//! - no lock, or a leftover lock nobody holds → short card, exit 0;
//! - flock held but the control plane does not answer the probe
//!   (stale) → [`BookrackCliError::StaleSessionLock`], exit 3;
//! - flock held but the lock names no control socket (unprobeable) →
//!   short card with the recorded pid, exit 0 — the probe made no
//!   verdict that the daemon is dead, so neither does the card;
//! - flock held but the lock cannot be read, or names a control socket
//!   its daemon does not bind →
//!   [`BookrackCliError::SessionLockUnreadable`], exit 1;
//! - healthy → one connection, one `status` RPC, full card, exit 0. A
//!   daemon whose `status` carries no identity is asked
//!   `daemon.version` as well.
//!
//! The card is about the daemon: which one is answering, the libraries
//! it serves and the ones it does not, and its queue. No library is its
//! subject, so it reports no library's counts; `libraries info --name`
//! does, one library at a time. The lock only feeds the liveness probe
//! and the pid / endpoint rows.

use std::path::{Path, PathBuf};

use bookrack_cli::error::BookrackCliError;
use bookrack_cli::render::ctx;
use bookrack_cli::render::table::{KvTable, flatten_into_kv};
use bookrack_cli::render::time::uptime_from_iso;
use bookrack_runtime::control::{HealthProbe, SessionLockState, classify_session_lock};
use bookrack_session::LockInfo;
use eyre::{Context, Result};
use serde_json::{Value, json};

use super::helpers;

pub async fn run(runtime_dir: Option<PathBuf>) -> Result<()> {
    let state = classify_session_lock(runtime_dir.as_deref())
        .await
        .context("resolve BOOKRACK_RUNTIME_DIR for `bookrack status`")?;
    match state {
        // A crashed daemon leaves lock content behind but the kernel
        // released the flock; the next `bookrack run` takes over
        // without operator cleanup, so this is "not running", not
        // "stale".
        SessionLockState::NotHeld { lock_path } => not_running_card(&lock_path),
        SessionLockState::Unreadable { error, .. } => {
            Err(BookrackCliError::SessionLockUnreadable {
                message: format!("{error:#}"),
            }
            .into())
        }
        SessionLockState::Held {
            lock_path,
            info,
            probe,
        } => match probe {
            HealthProbe::Stale => Err(BookrackCliError::StaleSessionLock {
                path: lock_path,
                pid: info.pid,
            }
            .into()),
            HealthProbe::Unprobeable => unprobeable_card(&lock_path, &info),
            HealthProbe::InvalidEndpoint(reason) => {
                Err(BookrackCliError::invalid_lock_endpoint(&lock_path, &reason, None).into())
            }
            // A daemon that exits between the probe and the connect
            // surfaces as `DaemonNotRunning` (exit 2); no second short
            // card for that race.
            HealthProbe::Healthy { .. } => {
                full_card(runtime_dir.as_deref(), &lock_path, &info).await
            }
        },
    }
}

async fn full_card(runtime_dir: Option<&Path>, lock_path: &Path, info: &LockInfo) -> Result<()> {
    let client = helpers::connect(runtime_dir).await?;
    let status = helpers::dispatch(&client, "status", Value::Null).await?;
    // `status` carries the daemon's identity; a daemon that predates
    // that answers `daemon.version` with the two fields it has.
    let identity = if status.get("version").is_some() {
        status.clone()
    } else {
        helpers::dispatch(&client, "daemon.version", Value::Null).await?
    };
    let card = compose_card(lock_path, info, &identity, &status);
    let hint = card_hint(&card);
    emit_card(&card, &hint)
}

/// Assemble the full card from the lock snapshot and the daemon's RPC
/// responses. Endpoint rows (`lock`, `pid`, `mcp`, `control`) come from
/// the lock; everything else comes from the daemon.
///
/// The `library` section holds the served set, the unserved one when
/// there is one, and where an unnamed call lands. A daemon whose
/// `status` carries no `served` predates the set, and its card has no
/// such section: the libraries it serves are not something the card can
/// say.
fn compose_card(lock_path: &Path, info: &LockInfo, identity: &Value, status: &Value) -> Value {
    let mut card = json!({
        "daemon": {
            "version": identity.get("version").cloned().unwrap_or(Value::Null),
            "instance_id": identity.get("instance_id").cloned().unwrap_or(Value::Null),
            "runtime_dir": identity.get("runtime_dir").cloned().unwrap_or(Value::Null),
            "lock": lock_path.display().to_string(),
            "pid": info.pid,
            "uptime": identity
                .get("started_at")
                .and_then(Value::as_str)
                .map(uptime_from_iso),
            "state": status.get("state").cloned().unwrap_or(Value::Null),
            "mcp": info.mcp,
            "control": info.control_sock.as_deref().map(|p| p.display().to_string()),
            "fds": status.get("fds").cloned().unwrap_or(Value::Null),
        },
        "queue": {
            "pending": status.get("queue_pending").cloned().unwrap_or(Value::Null),
            "running": status.get("queue_running").cloned().unwrap_or(Value::Null),
            "worker": worker_label(status.get("queue_worker_enabled")),
        },
    });
    let Some(served) = status.get("served") else {
        return card;
    };
    card["library"] = json!({ "served": served });
    if let Some(reached) = unnamed_calls_reach(served) {
        card["library"]["default_library"] = Value::String(reached.to_string());
    }
    // The libraries the daemon does not serve: a section only when
    // there is one, each with its root and reason.
    if let Some(unmounted) = unmounted_libraries(status) {
        card["library"]["unmounted"] = unmounted;
    }
    card
}

/// The libraries the daemon does not serve, keyed by name, each
/// `{ data_dir, reason }`; `None` when it serves every registered
/// library or predates the field.
fn unmounted_libraries(status: &Value) -> Option<Value> {
    let rows = status.get("unmounted")?.as_array()?;
    let mut out = serde_json::Map::new();
    for row in rows {
        let Some(name) = row["name"].as_str() else {
            continue;
        };
        out.insert(
            name.to_string(),
            json!({
                "data_dir": row.get("data_dir").cloned().unwrap_or(Value::Null),
                "reason": row.get("reason").cloned().unwrap_or(Value::Null),
            }),
        );
    }
    (!out.is_empty()).then_some(Value::Object(out))
}

/// The library a call naming none reaches: the served row the registry
/// marks default, `None` when no served row carries the mark.
fn unnamed_calls_reach(served: &Value) -> Option<&str> {
    default_served(served)
}

/// The name of the served row the registry marks default — the library
/// a call naming none resolves to.
///
/// Read off the daemon's own served set rather than inferred from
/// anything the client knows.
pub(super) fn default_served(served: &Value) -> Option<&str> {
    served
        .as_array()?
        .iter()
        .find(|row| row["default"] == true)?["name"]
        .as_str()
}

/// The footer a full card ends on: the one next step the card's
/// findings call for, else the health checks.
fn card_hint(card: &Value) -> String {
    // A daemon that predates the served set has a card that cannot say
    // what it serves; the difference in versions is why.
    if card.get("library").is_none() {
        let running = card["daemon"]["version"].as_str().unwrap_or("unknown");
        return format!(
            "the running daemon is version {running} while this CLI is version {} -- restart \
             it with 'bookrack quit' and 'bookrack run' to see the libraries it serves",
            env!("CARGO_PKG_VERSION")
        );
    }
    // A library the daemon does not serve has its own next step: the
    // mount command serves it, or — for one skipped or refused with a
    // repair to make — answers with that repair. An unmounted library
    // has nothing to fix, so the hint does not presume one.
    if let Some(unmounted) = card["library"].get("unmounted").and_then(Value::as_object)
        && !unmounted.is_empty()
    {
        let names: Vec<&str> = unmounted.keys().map(String::as_str).collect();
        return format!(
            "a registered library is not mounted -- 'bookrack libraries mount {}' serves it, \
             or says what to repair first",
            names.join(" ")
        );
    }
    if card
        .pointer("/library/served")
        .and_then(Value::as_array)
        .is_some_and(Vec::is_empty)
    {
        return "no library is mounted -- register one with 'bookrack libraries register \
                <path>', then serve it with 'bookrack libraries mount <name>'"
            .to_string();
    }
    if card.pointer("/daemon/fds/pressure").and_then(Value::as_str) == Some("high") {
        return "the daemon holds most of its file descriptor limit -- restart it \
                ('bookrack quit', then 'bookrack run') to release them"
            .to_string();
    }
    "run 'bookrack doctor' for health checks".to_string()
}

/// The `daemon.fds` object as one table cell: `412 of 8192 open`, with
/// `(high)` appended under high pressure. `None` leaves the object for
/// the table to flatten as it is: a daemon that predates the field
/// reports `null`, which renders as an empty cell.
fn fds_cell(fds: &Value) -> Option<String> {
    let fds = fds.as_object()?;
    let count = match (
        fds.get("open").and_then(Value::as_u64),
        fds.get("soft_limit"),
    ) {
        (Some(open), Some(Value::Number(limit))) => format!("{open} of {limit} open"),
        (Some(open), _) => format!("{open} open, no limit"),
        (None, _) => "(not counted)".to_string(),
    };
    Some(match fds.get("pressure").and_then(Value::as_str) {
        Some("high") => format!("{count} (high)"),
        _ => count,
    })
}

fn worker_label(enabled: Option<&Value>) -> Value {
    match enabled.and_then(Value::as_bool) {
        Some(true) => Value::String("enabled".to_string()),
        Some(false) => Value::String("disabled".to_string()),
        None => Value::Null,
    }
}

/// Short card for "no daemon": no lock, or a leftover lock nobody
/// holds. Exit 0 — the question was answered.
///
/// Carries one row the full card has no use for: the registry's default
/// library, the one an unqualified command reaches.
fn not_running_card(lock_path: &Path) -> Result<()> {
    let card = json!({
        "daemon": {
            "running": false,
            "lock": lock_path.display().to_string(),
        },
        "registry": {
            // root identity: registry
            "default": registry_default(bookrack_config::list_libraries()),
        },
    });
    emit_card(&card, "start a daemon with 'bookrack run'")
}

/// The `registry.default` row's three states, from one registry read.
///
/// A registry that cannot be read is reported **in the row** rather
/// than bubbled: this card's whole job is to answer "is a daemon
/// running" for a machine that may not be configured at all, and
/// failing the command over the follow-up question would take the
/// answer away with it. The card still exits 0.
///
/// * a `default` entry — its name;
/// * no registry, or a registry naming no default — `null`, rendered
///   `(none)`. Both are "nobody has been chosen", and a card that
///   distinguished them would be answering a question about files;
/// * a registry that could not be read — `{"error": "<one line>"}`,
///   rendered `(unreadable: …)`, so a machine-readable consumer can
///   tell it from a name and from `null`.
fn registry_default(
    entries: Result<Option<Vec<bookrack_config::LibraryEntry>>, bookrack_config::ConfigError>,
) -> Value {
    match entries {
        Ok(entries) => entries
            .unwrap_or_default()
            .into_iter()
            .find(|e| e.is_default)
            .map(|e| Value::String(e.name))
            .unwrap_or(Value::Null),
        Err(e) => json!({ "error": e.to_string() }),
    }
}

/// Short card for a held lock that names no control socket: the
/// daemon may well be alive, there is just no address to probe, so
/// the card reports what the lock records and exits 0.
fn unprobeable_card(lock_path: &Path, info: &LockInfo) -> Result<()> {
    let mut card = json!({
        "daemon": {
            "running": true,
            "lock": lock_path.display().to_string(),
            "pid": info.pid,
            "mcp": info.mcp,
            "control": Value::Null,
        },
    });
    if !ctx().is_json() {
        card["daemon"]["control"] =
            Value::String("(not recorded — daemon started without a control listener)".to_string());
    }
    emit_card(
        &card,
        "restart with 'bookrack run' to bring up a control listener",
    )
}

/// Output-mode gate shared by every card shape: `--json` prints the
/// combined object (a short card is still one legal JSON object),
/// `--quiet` prints nothing and lets the exit code answer, human mode
/// renders one flattened [`KvTable`] plus the hint line.
fn emit_card(card: &Value, hint: &str) -> Result<()> {
    let ctx = ctx();
    if ctx.is_json() {
        helpers::print_value(card);
        return Ok(());
    }
    if ctx.is_quiet() {
        return Ok(());
    }
    let mut table = KvTable::new();
    flatten_into_kv(&mut table, "", &for_human(card));
    println!("{}", table.render());
    println!("hint: {hint}");
    Ok(())
}

/// The card rewritten where the table renders a value worse than a
/// sentence does. Three places qualify.
///
/// The descriptor count: the `daemon.fds` object would flatten to three
/// rows, one of them a bare `null` for no limit. [`fds_cell`] makes it
/// the one line an operator reads it as.
///
/// The served set: [`flatten_into_kv`] renders an array as a single
/// line of compact JSON, which for this array is a screenful of quoted
/// paths on one row. Keying each entry by its library name gives the
/// table what it renders well — one `library.served.<name>` row each —
/// and an empty set reads `(none)`.
///
/// The registry row: `null` flattens to an empty cell and the
/// unreadable state to a nested `registry.default.error` row, neither
/// of which reads as the answer it is. Both become words.
///
/// The `--json` twin keeps the shapes the daemon and the registry
/// reported, so no consumer has to parse these strings back.
fn for_human(card: &Value) -> Value {
    let mut human = card.clone();
    if let Some(cell) = card.pointer("/daemon/fds").and_then(fds_cell) {
        human["daemon"]["fds"] = Value::String(cell);
    }
    if let Some(served) = card.pointer("/library/served").and_then(Value::as_array) {
        human["library"]["served"] = if served.is_empty() {
            Value::String("(none)".to_string())
        } else {
            Value::Object(served_rows(served))
        };
    }
    if let Some(unmounted) = card
        .pointer("/library/unmounted")
        .and_then(Value::as_object)
    {
        human["library"]["unmounted"] = Value::Object(unmounted_rows(unmounted));
    }
    match card.pointer("/registry/default") {
        Some(Value::Null) => {
            human["registry"]["default"] = Value::String("(none)".to_string());
        }
        Some(Value::Object(state)) => {
            if let Some(reason) = state.get("error").and_then(Value::as_str) {
                human["registry"]["default"] = Value::String(format!("(unreadable: {reason})"));
            }
        }
        _ => {}
    }
    human
}

/// One `<name>: <root>: <summary>` entry per library the daemon does
/// not serve.
fn unmounted_rows(unmounted: &serde_json::Map<String, Value>) -> serde_json::Map<String, Value> {
    let mut rows = serde_json::Map::new();
    for (name, row) in unmounted {
        let root = row["data_dir"].as_str().unwrap_or("(unknown root)");
        let summary = row["reason"]["summary"]
            .as_str()
            .unwrap_or("(no reason recorded)");
        rows.insert(name.clone(), Value::String(format!("{root}: {summary}")));
    }
    rows
}

/// One `<name>: <root>` entry per served library, the root marked
/// `(default)` on the library an unnamed call reaches.
fn served_rows(served: &[Value]) -> serde_json::Map<String, Value> {
    let mut rows = serde_json::Map::new();
    for row in served {
        let Some(name) = row["name"].as_str() else {
            continue;
        };
        let root = row["data_dir"].as_str().unwrap_or("(unknown root)");
        let rendered = if row["default"] == true {
            format!("{root} (default)")
        } else {
            root.to_string()
        };
        rows.insert(name.to_string(), Value::String(rendered));
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lock_info(control: Option<&str>) -> LockInfo {
        LockInfo {
            pid: 4242,
            mcp: "127.0.0.1:8391".to_string(),
            control_sock: control.map(PathBuf::from),
        }
    }

    fn card(identity: &Value, status: &Value) -> Value {
        compose_card(
            Path::new("/run/bookrack.tty.lock"),
            &lock_info(Some("/run/control.sock")),
            identity,
            status,
        )
    }

    #[test]
    fn compose_card_sections_daemon_library_and_queue() {
        let version = json!({
            "version": "0.1.0",
            "started_at": "2026-01-01T00:00:00Z",
            "instance_id": "018f0000-0000-7000-8000-000000000000",
            "runtime_dir": "/run",
        });
        let status = json!({
            "state": "idle",
            "queue_pending": 1,
            "queue_running": 0,
            "queue_worker_enabled": true,
            "served": [{ "name": "main", "data_dir": "/data/main", "default": true }],
            "unmounted": [],
        });
        let card = card(&version, &status);
        assert_eq!(card["daemon"]["version"], "0.1.0");
        assert_eq!(
            card["daemon"]["instance_id"],
            "018f0000-0000-7000-8000-000000000000"
        );
        assert_eq!(card["daemon"]["runtime_dir"], "/run");
        assert_eq!(card["daemon"]["pid"], 4242);
        // The lock path is on every card shape: the full card is the
        // only place a running daemon's lock file can be looked up.
        assert_eq!(card["daemon"]["lock"], "/run/bookrack.tty.lock");
        assert_eq!(card["daemon"]["state"], "idle");
        assert_eq!(card["daemon"]["mcp"], "127.0.0.1:8391");
        assert_eq!(card["daemon"]["control"], "/run/control.sock");
        assert!(card["daemon"]["uptime"].is_string());
        assert_eq!(card["library"]["served"], status["served"]);
        assert_eq!(card["queue"]["pending"], 1);
        assert_eq!(card["queue"]["running"], 0);
        assert_eq!(card["queue"]["worker"], "enabled");
    }

    #[test]
    fn the_footer_points_at_the_check_that_answers_what_the_card_shows() {
        let healthy = json!({
            "library": { "served": [{ "name": "main", "data_dir": "/data/main" }] },
        });
        assert!(card_hint(&healthy).contains("doctor"));
    }

    #[test]
    fn the_card_carries_the_descriptor_object_the_daemon_reported() {
        let fds = json!({ "open": 412, "soft_limit": 8192, "pressure": "normal" });
        let card_now = card(
            &json!({ "version": "0.1.0" }),
            &json!({ "served": [], "fds": fds }),
        );
        assert_eq!(card_now["daemon"]["fds"], fds);
        // A daemon that predates the field: the row is there and empty.
        let older = card(&json!({ "version": "0.1.0" }), &json!({ "served": [] }));
        assert_eq!(older["daemon"]["fds"], Value::Null);
    }

    #[test]
    fn the_descriptor_row_reads_as_one_line() {
        let cell =
            |fds: Value| for_human(&json!({ "daemon": { "fds": fds } }))["daemon"]["fds"].clone();
        assert_eq!(
            cell(json!({ "open": 412, "soft_limit": 8192, "pressure": "normal" })),
            "412 of 8192 open"
        );
        assert_eq!(
            cell(json!({ "open": 7000, "soft_limit": 8192, "pressure": "high" })),
            "7000 of 8192 open (high)"
        );
        assert_eq!(
            cell(json!({ "open": 412, "soft_limit": null, "pressure": "normal" })),
            "412 open, no limit"
        );
        assert_eq!(
            cell(json!({ "open": null, "soft_limit": 8192, "pressure": "unknown" })),
            "(not counted)"
        );
        assert_eq!(cell(Value::Null), Value::Null);
    }

    #[test]
    fn high_descriptor_pressure_turns_the_hint_to_a_restart() {
        let high = json!({ "open": 7000, "soft_limit": 8192, "pressure": "high" });
        let normal = json!({ "open": 412, "soft_limit": 8192, "pressure": "normal" });
        let served = json!([{ "name": "main", "data_dir": "/data/main" }]);
        let hint =
            card_hint(&json!({ "daemon": { "fds": high }, "library": { "served": served } }));
        assert!(
            hint.contains("bookrack quit") && hint.contains("bookrack run"),
            "{hint}"
        );
        let hint =
            card_hint(&json!({ "daemon": { "fds": normal }, "library": { "served": served } }));
        assert!(hint.contains("doctor"), "{hint}");
        // A library not mounted is a problem a restart does not fix;
        // its hint comes first.
        let hint = card_hint(&json!({
            "daemon": { "fds": high },
            "library": { "served": served, "unmounted": { "beta": {} } },
        }));
        assert!(hint.contains("libraries mount beta"), "{hint}");
    }

    /// The three states of the short card's registry row, and how each
    /// reads once the table has it. The unreadable one is the reason
    /// this is a row rather than a bubbled error: the card's own
    /// question — is a daemon running — was answered.
    #[test]
    fn the_registry_row_separates_a_name_from_nobody_from_unreadable() {
        use bookrack_config::{ConfigError, LibraryEntry, LibraryKind};

        let entry = |name: &str, is_default: bool| LibraryEntry {
            name: name.to_string(),
            data_dir: PathBuf::from(format!("/data/{name}")),
            is_default,
            kind: LibraryKind::Prod,
            description: None,
            index_profile: None,
            created_at: None,
            uuid: None,
            mount_at_start: true,
        };

        assert_eq!(
            registry_default(Ok(Some(vec![entry("alpha", false), entry("beta", true)]))),
            "beta",
        );

        // No registry and a registry naming no default are the same
        // answer: nobody has been chosen.
        assert_eq!(registry_default(Ok(None)), Value::Null);
        assert_eq!(
            registry_default(Ok(Some(vec![entry("alpha", false)]))),
            Value::Null
        );

        let unreadable = registry_default(Err(ConfigError::RegistryUnreadable {
            path: PathBuf::from("/x/registry.toml"),
            source: std::io::Error::other("unexpected character"),
        }));
        assert!(
            unreadable["error"].as_str().is_some_and(|e| !e.is_empty()),
            "the state is machine-distinguishable from a name and from null: {unreadable}",
        );

        let human = for_human(&json!({ "registry": { "default": Value::Null } }));
        assert_eq!(human["registry"]["default"], "(none)");
        let human = for_human(&json!({ "registry": { "default": { "error": "boom" } } }));
        assert_eq!(human["registry"]["default"], "(unreadable: boom)");
    }

    /// More than one library: every one is listed, and the row saying
    /// where an unnamed call lands names the default.
    #[test]
    fn a_multi_library_daemon_lists_them_and_names_where_unnamed_calls_land() {
        let status = json!({
            "served": [
                { "name": "alpha", "data_dir": "/data/alpha", "default": true },
                { "name": "beta", "data_dir": "/data/beta", "default": false },
            ],
        });
        let card = card(&json!({ "version": "0.1.0" }), &status);
        let served = card["library"]["served"]
            .as_array()
            .unwrap_or_else(|| panic!("served list missing: {card}"));
        assert_eq!(served.len(), 2, "{card}");
        assert_eq!(card["library"]["default_library"], "alpha", "{card}");

        // The human table gets one row per library, the default marked;
        // the JSON twin above keeps the array.
        let human = for_human(&card);
        assert_eq!(
            human["library"]["served"]["alpha"], "/data/alpha (default)",
            "{human}",
        );
        assert_eq!(human["library"]["served"]["beta"], "/data/beta", "{human}");
    }

    /// A served set with no default row carries no row saying where an
    /// unnamed call lands.
    #[test]
    fn no_default_among_the_served_is_no_default_row() {
        let status = json!({
            "served": [{ "name": "beta", "data_dir": "/data/beta", "default": false }],
        });
        let card = card(&json!({ "version": "0.1.0" }), &status);
        assert!(card["library"].get("default_library").is_none(), "{card}");
    }

    /// A library the daemon does not serve gets a section with its root
    /// and reason, a human line that reads `<root>: <summary>`, and a
    /// hint naming the mount command without presuming a repair; a
    /// daemon that serves every registered library gets neither.
    #[test]
    fn a_skipped_library_gets_a_section_a_line_and_the_mount_hint() {
        let status = json!({
            "served": [{ "name": "alpha", "data_dir": "/data/alpha", "default": true }],
            "unmounted": [{
                "name": "beta",
                "data_dir": "/data/beta",
                "reason": {
                    "summary": "cannot read the catalog",
                    "hint": "Upgrade bookrack.",
                    "retryable": false,
                },
            }],
        });
        let card_now = card(&json!({ "version": "0.1.0" }), &status);
        assert_eq!(
            card_now["library"]["unmounted"]["beta"]["reason"]["summary"],
            "cannot read the catalog",
            "{card_now}"
        );
        assert_eq!(
            card_now["library"]["unmounted"]["beta"]["data_dir"],
            "/data/beta"
        );
        let human = for_human(&card_now);
        assert_eq!(
            human["library"]["unmounted"]["beta"], "/data/beta: cannot read the catalog",
            "{human}"
        );
        assert_eq!(
            card_hint(&card_now),
            "a registered library is not mounted -- 'bookrack libraries mount beta' serves it, \
             or says what to repair first"
        );

        let mut quiet = status.clone();
        quiet["unmounted"] = json!([]);
        let card_now = card(&json!({ "version": "0.1.0" }), &quiet);
        assert!(card_now["library"].get("unmounted").is_none(), "{card_now}");
        assert!(card_hint(&card_now).contains("bookrack doctor"));
    }

    /// A daemon serving no library with some on the record: the hint
    /// is the mount, not the registration.
    #[test]
    fn a_daemon_serving_none_with_libraries_on_the_record_points_at_the_mount() {
        let status = json!({
            "served": [],
            "unmounted": [{
                "name": "beta",
                "data_dir": "/data/beta",
                "reason": { "summary": "unmounted by the operator", "retryable": false },
            }],
        });
        let card = card(&json!({ "version": "0.1.0" }), &status);
        assert!(
            card_hint(&card).contains("'bookrack libraries mount beta'"),
            "{}",
            card_hint(&card)
        );
    }

    /// A daemon serving no library: the JSON card carries the empty
    /// set, the table says so in words, and the hint says how to add a
    /// library and serve it.
    #[test]
    fn a_daemon_serving_no_library_gets_the_empty_state() {
        let status = json!({ "served": [], "unmounted": [] });
        let card = card(&json!({ "version": "0.1.0" }), &status);
        assert_eq!(card["library"]["served"], json!([]), "{card}");
        assert_eq!(for_human(&card)["library"]["served"], "(none)", "{card}");
        assert_eq!(
            card_hint(&card),
            "no library is mounted -- register one with 'bookrack libraries register <path>', \
             then serve it with 'bookrack libraries mount <name>'"
        );
    }

    /// One served library is listed like several: the card names no
    /// library of its own, so the served set is the only place its name
    /// and root appear.
    #[test]
    fn a_single_library_daemon_lists_it() {
        let status = json!({
            "served": [{ "name": "main", "data_dir": "/data/main", "default": true }],
            "unmounted": [],
        });
        let card = card(&json!({ "version": "0.1.0" }), &status);
        assert_eq!(card["library"]["served"], status["served"], "{card}");
        assert_eq!(
            for_human(&card)["library"]["served"]["main"],
            "/data/main (default)",
            "{card}"
        );
    }

    /// The JSON card's library section holds the sets the daemon
    /// reported and no single library's name, root, or counts.
    #[test]
    fn the_json_library_section_holds_only_the_served_and_unmounted_sets() {
        let status = json!({
            "served": [
                { "name": "alpha", "data_dir": "/data/alpha", "default": true },
                { "name": "beta", "data_dir": "/data/beta", "default": false },
            ],
            "unmounted": [{
                "name": "gamma",
                "data_dir": "/data/gamma",
                "reason": { "summary": "unmounted by the operator", "retryable": false },
            }],
        });
        let card = card(&json!({ "version": "0.1.0" }), &status);
        let mut keys: Vec<&str> = card["library"]
            .as_object()
            .map(|section| section.keys().map(String::as_str).collect())
            .unwrap_or_default();
        keys.sort_unstable();
        assert_eq!(keys, ["default_library", "served", "unmounted"], "{card}");
        assert_eq!(card["library"]["default_library"], "alpha", "{card}");
    }

    /// A daemon that predates the served set gets the process card
    /// alone, and the hint says the two versions differ.
    #[test]
    fn an_older_daemon_without_served_gets_the_process_card_and_the_version_note() {
        let card = card(
            &json!({ "version": "0.10.0" }),
            &json!({ "state": "idle", "library": "main", "data_dir": "/data/main" }),
        );
        assert!(card.get("library").is_none(), "{card}");
        assert_eq!(card["daemon"]["version"], "0.10.0", "{card}");
        let hint = card_hint(&card);
        assert!(
            hint.contains("version 0.10.0") && hint.contains(env!("CARGO_PKG_VERSION")),
            "{hint}"
        );
    }
}
