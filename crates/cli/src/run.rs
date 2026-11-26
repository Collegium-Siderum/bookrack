// SPDX-License-Identifier: Apache-2.0

//! `bookrack run` — the daemon process entry point.
//!
//! One [`run_daemon`] call brings up the session-scoped process: it
//! acquires the machine-wide TTY lock, opens the
//! [`bookrack_ops::registry::LibraryRegistry`] that every later subsystem
//! routes through, mounts the MCP listener as an in-process task, spawns
//! the queue worker, and joins a coordinated shutdown channel that signal
//! handlers and the control-plane `daemon.shutdown` RPC all write to.
//!
//! The daemon owns no stdin and runs headless. Operators reach it through
//! the control-plane JSON-RPC socket: one-shot subcommands (`bookrack
//! ingest`, `bookrack metadata set`, ...), `bookrack rpc call <method>`
//! for ad-hoc calls, the desktop tray, and the MCP server for agent
//! clients.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use bookrack_cli::error::BookrackCliError;
use bookrack_config::{DaemonConfig, DaemonFlags, EnvSnapshot, LibrarySelection};
use bookrack_core::Explain;
use bookrack_ops::registry::UnmountedLibrary;
use bookrack_runtime::backend_probe::PreflightRefusal;
use bookrack_runtime::control::{HealthProbe, SessionLockState, classify_session_lock_at};
use bookrack_runtime::mcp_endpoint::McpBindRefusal;
use bookrack_runtime::queue::QueueLoadError;
use bookrack_runtime::unmounted::StartRefusal;
use bookrack_runtime::{DaemonRuntime, RuntimeOpts};
use eyre::{Context, Result};

/// The line that follows the ready line when the daemon serves no
/// library and has none on the record either: nothing is registered.
const NOTHING_REGISTERED: &str = "no library is mounted; register one with bookrack libraries \
                                  register <path> or create one with bookrack init";

/// The lines that follow the ready line when bring-up skipped a
/// library: each skipped library with its reason's summary, then where
/// the full reason and the mount command are. `None` when every
/// registered library came up.
fn not_mounted_lines(unmounted: &[UnmountedLibrary]) -> Option<String> {
    if unmounted.is_empty() {
        return None;
    }
    let skipped: Vec<String> = unmounted
        .iter()
        .map(|library| format!("{} ({})", library.name(), library.reason().summary))
        .collect();
    Some(format!(
        "not mounted: {}\nsee `bookrack libraries list` for each reason and the mount command",
        skipped.join("; ")
    ))
}

/// CLI inputs for [`run_daemon`]. Parsed from the `Run` clap variant.
pub struct RunOpts {
    /// The library the start is named with: `--library x` mounts `x`
    /// alone, and none mounts every registry entry whose
    /// `mount_at_start` is on.
    pub selection: LibrarySelection,
    /// Override the MCP listener address; falls back to the variable,
    /// then the compiled-in default.
    pub mcp_addr: Option<SocketAddr>,
    /// Skip binding the MCP listener. The daemon still acquires the
    /// TTY lock and opens the registry; useful for development and for
    /// running the daemon on a host where another tool already owns
    /// the MCP port.
    pub no_mcp: bool,
    /// Override the runtime directory. Falls back to
    /// `BOOKRACK_RUNTIME_DIR` or the platform default. Primarily a
    /// test hook so suites can isolate the TTY lock from the
    /// operator's session.
    pub runtime_dir: Option<PathBuf>,
}

pub async fn run_daemon(opts: RunOpts) -> Result<()> {
    let runtime_dir = bookrack_session::resolve_runtime_dir(opts.runtime_dir.as_deref())
        .context("resolve BOOKRACK_RUNTIME_DIR")?;
    let lock_path = runtime_dir.join(bookrack_session::tty_lock_name());

    // A first install — no registry file, and no library named — is
    // offered the wizard on a terminal, unless a daemon already holds
    // the session; whatever the answer, the daemon then starts. Off a
    // terminal it starts serving nothing and says how to add a library.
    if opts.selection.library.is_none()
        && bookrack_config::registry_target_path().is_some_and(|path| !path.exists())
        && std::io::IsTerminal::is_terminal(&std::io::stdin())
        && matches!(
            classify_session_lock_at(&lock_path).await,
            SessionLockState::NotHeld { .. }
        )
    {
        offer_init().await?;
    }

    // The process-level configuration is resolved here, once, before
    // the daemon takes the session lock: the environment and these
    // flags are everything that can set it.
    let daemon_config = DaemonConfig::resolve(
        &EnvSnapshot::capture(),
        &DaemonFlags {
            mcp_addr: opts.mcp_addr.map(|addr| addr.to_string()),
            no_mcp: opts.no_mcp,
            ..DaemonFlags::default()
        },
    );
    let runtime_opts = RuntimeOpts {
        selection: opts.selection,
        runtime_dir: opts.runtime_dir,
        daemon_config,
        claimed_variables: Some(bookrack_cli::config_knobs::claimed_variables()),
        spawn_queue_worker: true,
        mcp_tools: bookrack_mcp::list_tools(),
    };

    let mut runtime = match DaemonRuntime::start(runtime_opts).await {
        Ok(rt) => rt,
        Err(err) => {
            if bookrack_session::is_lock_conflict(&err) {
                return handle_lock_conflict(err, &lock_path).await;
            }
            // A refused pre-flight is operator input, not a bug: hand
            // it to the typed CLI error so it picks up exit 2 and the
            // three-part reporter. `runtime` cannot depend on `cli`,
            // so the conversion has to happen on this side.
            if let Some(refusal) = err.downcast_ref::<PreflightRefusal>() {
                return Err(BookrackCliError::PreflightRefused {
                    problem: refusal.problem.clone(),
                }
                .into());
            }
            // An endpoint the daemon cannot take is the same class of
            // failure: refuse before announcing an address, so no
            // success line goes out for a surface that is not there.
            if let Some(refusal) = err.downcast_ref::<McpBindRefusal>() {
                return Err(BookrackCliError::PreflightRefused {
                    problem: refusal.problem.clone(),
                }
                .into());
            }
            // A registry that cannot be read, or a `--library` it does
            // not carry: the start cannot be honoured, and the refusal
            // says why and what to do.
            if let Some(refusal) = err.downcast_ref::<StartRefusal>() {
                return Err(BookrackCliError::PreflightRefused {
                    problem: refusal.explain(),
                }
                .into());
            }
            // A queue document this binary will not read is the third:
            // the state is intact and the version that wrote it still
            // reads it, so the operator has a next step and the failure
            // is not a bug report.
            if let Some(refusal) = err.downcast_ref::<QueueLoadError>() {
                return Err(BookrackCliError::PreflightRefused {
                    problem: refusal.explain(),
                }
                .into());
            }
            return Err(err);
        }
    };

    // The listener socket is bound by now, so `mcp_label` is the
    // address a client can connect to — including the port the kernel
    // assigned when the configuration asked for `port 0`.
    println!(
        "bookrack daemon running: pid={} mcp={} control_sock={}",
        std::process::id(),
        runtime.mcp_label,
        runtime.control_sock.path.display(),
    );
    // The libraries bring-up did not mount, after the ready line and
    // never in it: tooling matches the first line as it always has. A
    // daemon serving none with none on the record has nothing
    // registered, and says how to add a library.
    let unmounted = runtime.registry.unmounted().unwrap_or_default();
    if let Some(lines) = not_mounted_lines(&unmounted) {
        println!("{lines}");
    } else if runtime.registry.is_empty() {
        println!("{NOTHING_REGISTERED}");
    }
    println!("stop with Ctrl-C or `bookrack quit`");

    let mcp_handle = bookrack_mcp::spawn_listener(&mut runtime);

    // Foreground task: an async future that resolves on the shutdown
    // broadcast. The foreground handle is required by
    // `run_until_shutdown`; a no-op blocking thread would stall tokio
    // teardown after a control-plane `daemon.shutdown`.
    let mut shutdown_rx = runtime.shutdown_tx.subscribe();
    let fg_handle = tokio::spawn(async move {
        let _ = shutdown_rx.recv().await;
        eyre::Ok(())
    });

    runtime.run_until_shutdown(mcp_handle, fg_handle).await
}

/// Offer the setup wizard on a first install, and run it on a yes. A no
/// leaves the daemon to start serving nothing.
async fn offer_init() -> Result<()> {
    use std::io::{BufRead, Write};
    eprintln!("No library is registered yet.");
    print!("Launch the setup wizard now? [Y/n]: ");
    std::io::stdout().flush().context("flush stdout")?;
    let mut buf = String::new();
    std::io::stdin()
        .lock()
        .read_line(&mut buf)
        .context("read line")?;
    let answer = buf.trim();
    if !(answer.is_empty()
        || answer.eq_ignore_ascii_case("y")
        || answer.eq_ignore_ascii_case("yes"))
    {
        return Ok(());
    }
    crate::init::run(crate::init::Args {
        data_dir: None,
        non_interactive: false,
        force: false,
        no_smoke: false,
    })
    .await
    .context("setup wizard")
}

/// Resolve a session-lock conflict by probing the running daemon. A
/// healthy daemon prints the recorded pid and control socket and
/// returns `Ok` so a second `bookrack run` invocation is a no-op; one
/// that reports another version than this binary's gets a second line
/// saying so. A
/// held lock whose recorded daemon does not answer returns
/// [`BookrackCliError::StaleSessionLock`] (exit 3). Every other reading
/// returns [`BookrackCliError::SessionLockUnreadable`] (exit 1): a lock
/// that cannot be read, one that names no control socket or an invalid
/// one, and one its holder released before it could be read again.
async fn handle_lock_conflict(err: eyre::Report, lock_path: &Path) -> Result<()> {
    let acquire_error = || BookrackCliError::SessionLockUnreadable {
        message: format!("{err:#}"),
    };
    match classify_session_lock_at(lock_path).await {
        SessionLockState::NotHeld { .. } | SessionLockState::Unreadable { .. } => {
            Err(acquire_error().into())
        }
        SessionLockState::Held { info, probe, .. } => match probe {
            HealthProbe::Healthy {
                pid,
                sock_path,
                version,
            } => {
                println!(
                    "bookrack daemon already running: pid={pid} control_sock={}",
                    sock_path.display()
                );
                let this = env!("CARGO_PKG_VERSION");
                if let Some(running) = version.filter(|running| running != this) {
                    println!(
                        "note: running daemon is version {running}; this CLI is version {this} \
                         (run 'bookrack quit' before 'bookrack run' to switch)"
                    );
                }
                Ok(())
            }
            HealthProbe::Stale => Err(BookrackCliError::StaleSessionLock {
                path: lock_path.to_path_buf(),
                pid: info.pid,
            }
            .into()),
            HealthProbe::Unprobeable => Err(acquire_error().into()),
            HealthProbe::InvalidEndpoint(reason) => {
                Err(BookrackCliError::invalid_lock_endpoint(lock_path, &reason, None).into())
            }
        },
    }
}
