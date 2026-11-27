//! `bookrack libraries {info,mount,unmount,fork}` — control-plane
//! wrapper.

use std::path::{Path, PathBuf};

use bookrack_cli::error::BookrackCliError;
use bookrack_cli::libraries_local::Registered;
use bookrack_cli::library_param::{PreparedCall, prepare};
use bookrack_cli::render::confirm::{ConfirmMode, Confirmation, confirm_destructive};
use bookrack_cli::render::ctx;
use bookrack_cli::render::table::{KvTable, flatten_into_kv};
use bookrack_runtime::cmd::libraries::{CopyMode, DaemonLibraries};
use eyre::{Context, Result};
use serde_json::{Value, json};

use crate::LibrariesAction;

use super::helpers;

/// Ask before forking, with the answer supplied by the caller so the
/// three outcomes are reachable without a terminal. `yes` short-circuits
/// before the prompt is built. Returns whether the operator agreed; a
/// stdin that carries no answer is a user error rather than a decline.
///
/// The question is put only about a prepared `fork` call, so a fork the
/// client refuses is refused before anyone is asked; the prompt names
/// the library being forked.
fn confirm_fork<F>(
    fork: &PreparedCall,
    new_name: &str,
    data_dir: &Path,
    yes: bool,
    confirm: F,
) -> Result<bool>
where
    F: FnOnce(&str, ConfirmMode<'_>) -> std::io::Result<Confirmation>,
{
    if yes {
        return Ok(true);
    }
    let source = fork.library().unwrap_or("the library");
    let prompt = format!(
        "Fork '{source}' to '{new_name}' at {}? Type 'yes' to continue:",
        data_dir.display(),
    );
    let outcome = confirm(&prompt, ConfirmMode::Soft)
        .map_err(|e| eyre::eyre!("read fork confirmation: {e}"))?;
    Ok(outcome.agreed_or_refuse(
        "libraries fork",
        "re-run with --yes to fork without a prompt",
    )?)
}

/// What follows a `libraries add` or `register` that registered a
/// library: with `mount`, ask the running daemon to serve it, or say
/// when it will be served when none is running; without, name the
/// mount when a running daemon does not serve it.
///
/// `daemon` is the best-effort view taken before the registration. A
/// mount asked for decides on the daemon itself rather than on that
/// view: a daemon found but not reachable is an error, not "no daemon".
pub async fn after_registration(
    registered: Option<Registered>,
    mount: bool,
    daemon: Option<&DaemonLibraries>,
    runtime_dir: Option<&Path>,
) -> Result<()> {
    let Some(Registered {
        name,
        mount_at_start,
    }) = registered
    else {
        return Ok(());
    };
    let speak = !ctx().is_json() && !ctx().is_quiet();
    if !mount {
        if speak && daemon.is_some_and(|daemon| !daemon.serves(&name)) {
            println!("  a running daemon serves it after 'bookrack libraries mount {name}'");
        }
        return Ok(());
    }
    let client = match helpers::connect(runtime_dir).await {
        Ok(client) => client,
        Err(err)
            if matches!(
                err.downcast_ref::<BookrackCliError>(),
                Some(BookrackCliError::DaemonNotRunning)
            ) =>
        {
            if speak && mount_at_start {
                println!("  the daemon is not running; the library mounts at the next start");
            } else if speak {
                println!(
                    "  the daemon is not running, and mount_at_start is off for it: mount it \
                     with 'bookrack libraries mount {name}' once one runs"
                );
            }
            return Ok(());
        }
        Err(err) => return Err(err),
    };
    let status = helpers::daemon_status(&client).await?;
    if helpers::daemon_libraries_from(&status).is_some_and(|served| served.serves(&name)) {
        if speak {
            println!("  the running daemon serves it already");
        }
        return Ok(());
    }
    let call = prepare("library.mount", json!({ "name": name }))?;
    helpers::dispatch(&client, call).await?;
    if speak {
        println!("  the running daemon serves it now");
    }
    Ok(())
}

pub async fn run(action: LibrariesAction, runtime_dir: Option<PathBuf>) -> Result<()> {
    let runtime_dir = runtime_dir.as_deref();
    match action {
        LibrariesAction::List { .. } => {
            // `list` renders the on-disk registry offline; `main`
            // dispatches it before reaching this daemon-routed path.
            unreachable!("libraries list is handled offline in main")
        }
        LibrariesAction::Info { name } => {
            let params = match name {
                Some(name) => json!({ "name": name }),
                None => Value::Null,
            };
            let call = prepare("library.info", params)?;
            let client = helpers::connect(runtime_dir).await?;
            let response = helpers::dispatch(&client, call).await?;
            if ctx().is_json() {
                helpers::print_value(&response);
                return Ok(());
            }
            if ctx().is_quiet() {
                return Ok(());
            }
            render_library_info(&response);
            Ok(())
        }
        LibrariesAction::Default { .. } => {
            // `libraries default` is retired; `main` refuses it before
            // reaching this daemon-routed path.
            unreachable!("libraries default is refused in main")
        }
        LibrariesAction::Detect { .. } | LibrariesAction::Scan { .. } => {
            // `detect` / `scan` are read-only and resolve locally; `main`
            // dispatches them before reaching this daemon-routed path.
            unreachable!("libraries detect/scan are handled offline in main")
        }
        LibrariesAction::Add { .. }
        | LibrariesAction::Register { .. }
        | LibrariesAction::Remove { .. }
        | LibrariesAction::Config { .. }
        | LibrariesAction::Reissue { .. } => {
            // `add` / `register` / `remove` / `config` / `reissue` edit
            // the registry or a root offline; `main` dispatches them
            // before reaching this daemon path.
            unreachable!("libraries add/register/remove/config/reissue are handled offline in main")
        }
        LibrariesAction::Mount { name } => {
            let call = prepare("library.mount", json!({ "name": name }))?;
            let client = helpers::connect(runtime_dir).await?;
            let response = helpers::dispatch(&client, call).await?;
            if ctx().is_json() {
                helpers::print_value(&response);
                return Ok(());
            }
            if ctx().is_quiet() {
                return Ok(());
            }
            println!("Mounted library '{name}'; the daemon serves it from now on.");
            Ok(())
        }
        LibrariesAction::Unmount { name } => {
            let call = prepare("library.unmount", json!({ "name": name }))?;
            let client = helpers::connect(runtime_dir).await?;
            let response = helpers::dispatch(&client, call).await?;
            if ctx().is_json() {
                helpers::print_value(&response);
                return Ok(());
            }
            if ctx().is_quiet() {
                return Ok(());
            }
            println!(
                "Unmounted library '{name}'; its data root is released once any call still \
                 using it finishes."
            );
            Ok(())
        }
        LibrariesAction::Fork {
            new_name,
            data_dir,
            copy_mode,
            yes,
        } => {
            // The daemon has no view of this process's working
            // directory, so a relative target is resolved here, before
            // it is confirmed or sent.
            let data_dir = std::path::absolute(&data_dir)
                .with_context(|| format!("resolve --data-dir {}", data_dir.display()))?;
            let mode = match copy_mode {
                CopyMode::Hardlink => "hardlink",
                CopyMode::Copy => "copy",
            };
            let call = prepare(
                "library.fork",
                json!({
                    "new_name": new_name.clone(),
                    "data_dir": data_dir.clone(),
                    "copy_mode": mode,
                    "yes": true,
                }),
            )?;
            let confirmed = confirm_fork(&call, &new_name, &data_dir, yes, |prompt, mode| {
                confirm_destructive(prompt, mode, false)
            })?;
            if !confirmed {
                eprintln!("aborted; no changes written");
                return Ok(());
            }
            let client = helpers::connect(runtime_dir).await?;
            let response = helpers::dispatch(&client, call).await?;
            if ctx().is_json() {
                helpers::print_value(&response);
                return Ok(());
            }
            if ctx().is_quiet() {
                return Ok(());
            }
            // Printed here rather than in the handler: the handler runs
            // inside the daemon, whose stdout the operator who typed
            // this is not watching.
            println!(
                "Forked library to '{new_name}' at {} ({mode}).",
                data_dir.display()
            );
            if response["mounted"] == Value::Bool(true) {
                println!("The daemon serves it now; no restart needed.");
            } else {
                println!("Built and registered, but the daemon is not serving it.");
                if let Some(reason) = response["mount_error"].as_str() {
                    println!("  {reason}");
                }
                println!("  bookrack libraries mount {new_name}");
            }
            println!();
            println!("next steps:");
            println!("  bookrack libraries config {new_name} index_profile=<profile>");
            println!("  bookrack --library {new_name} vectors reset");
            Ok(())
        }
    }
}

fn render_library_info(response: &Value) {
    let mut table = KvTable::new();
    flatten_into_kv(&mut table, "", response);
    println!("{}", table.render());
}

#[cfg(test)]
mod tests {
    use super::*;
    use bookrack_cli::error::BookrackCliError;
    use bookrack_cli::render::confirm::NoAnswer;

    fn target() -> PathBuf {
        PathBuf::from("/data/copy")
    }

    /// A fork of `alpha`, prepared as the command prepares it.
    fn fork() -> PreparedCall {
        bookrack_cli::library_param::prepare_with(
            Some(&bookrack_cli::library_param::Selected::named("alpha")),
            "library.fork",
            json!({ "new_name": "copy", "data_dir": "/data/copy" }),
        )
        .expect("a fork with a library is prepared")
    }

    #[test]
    fn yes_forks_without_asking() {
        let agreed = confirm_fork(&fork(), "copy", &target(), true, |_, _| {
            panic!("--yes must not prompt")
        })
        .expect("--yes confirms");
        assert!(agreed);
    }

    /// The prompt has to name what it copies and what it is about to
    /// create, because the operator is agreeing to a second copy of one
    /// library, not to a generic action.
    #[test]
    fn the_prompt_names_the_fork_target() {
        let seen = std::cell::RefCell::new(None);
        let agreed = confirm_fork(&fork(), "copy", &target(), false, |text, mode| {
            *seen.borrow_mut() = Some(text.to_string());
            assert!(matches!(mode, ConfirmMode::Soft), "a fork takes a soft yes");
            Ok(Confirmation::Agreed)
        })
        .expect("an answered fork is not an error");
        assert!(agreed);
        let text = seen.into_inner().expect("the prompt ran");
        assert!(text.contains("'alpha'"), "names the library forked: {text}");
        assert!(text.contains("copy"), "names the new library: {text}");
        assert!(text.contains("/data/copy"), "names the target: {text}");
    }

    #[test]
    fn a_declined_fork_is_a_clean_abort() {
        let agreed = confirm_fork(&fork(), "copy", &target(), false, |_, _| {
            Ok(Confirmation::Declined)
        })
        .expect("a declined fork is not an error");
        assert!(!agreed);
    }

    #[test]
    fn an_unanswered_fork_is_a_user_error() {
        let err = confirm_fork(&fork(), "copy", &target(), false, |_, _| {
            Ok(Confirmation::Unanswerable(NoAnswer::EndOfStream))
        })
        .expect_err("an unanswered fork is refused");
        let cli = err
            .downcast_ref::<BookrackCliError>()
            .expect("the refusal is a typed CLI error");
        assert_eq!(cli.exit_code(), 2);
        assert!(cli.to_string().contains("--yes"), "{cli}");
    }
}
