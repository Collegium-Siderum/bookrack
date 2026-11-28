// SPDX-License-Identifier: Apache-2.0

//! Carries the invocation's `--library` onto the wire, and refuses a
//! library-level call that names none before it is sent.
//!
//! A control-plane method either takes a library selection or it does
//! not, and which one it is belongs to the handler that reads the
//! parameter. The client therefore asks the runtime's method registry
//! — [`library_key_for`], [`requires_library`], and
//! [`refuses_library`] — rather than keeping a list of its own that
//! would have to be corrected twice.
//!
//! Every call this client sends is a [`PreparedCall`], and the only way
//! to get one is [`prepare`]. Four outcomes, one per row of that
//! registry:
//!
//! * a method that acts on one library gets the selection injected
//!   under the key it declares (`library` everywhere but
//!   `library.info`, whose own `name` parameter predates the shared
//!   spelling), and is **refused** when the params end up naming none:
//!   the daemon would refuse it anyway, and refusing here comes before
//!   the connection, a confirmation prompt, or an event subscription;
//! * a method whose library is optional — `doctor.gather` — gets the
//!   selection when there is one and goes out without it otherwise;
//! * a method that describes the process rather than a library —
//!   `daemon.*`, the queue verbs, `logs.tail` — is left alone: the
//!   selection is meaningless there, and meaningless is not the same
//!   as wrong;
//! * a method that answers about the daemon or about every library at
//!   once is **refused** when a selection is held. Sending the call and
//!   letting the selection evaporate would answer a question the
//!   operator did not ask.
//!
//! A selection the caller wrote out by hand always wins: the injection
//! only fills a key that is absent, so `bookrack rpc call` stays an
//! escape hatch rather than a surface with opinions. A method this
//! build does not know is forwarded untouched.
//!
//! A command that acts on one library in this process, with no daemon,
//! takes its library through [`offline_library`] or [`resolve_offline`]
//! instead, and is refused in the same words when it names none.

use std::sync::OnceLock;

use bookrack_config::{
    Config, ConfigError, DaemonConfig, DaemonFlags, EnvSnapshot, LibrarySelection,
};
use bookrack_core::{Problem, ProblemData};
use bookrack_runtime::control::methods::{library_key_for, refuses_library, requires_library};
use serde_json::Value;

use crate::error::BookrackCliError;

static SELECTED: OnceLock<Option<Selected>> = OnceLock::new();

/// The library a daemon-routed invocation acts on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Selected {
    /// The registry name the daemon serves the library under.
    pub name: String,
}

impl Selected {
    /// A selection by registry name.
    pub fn named(name: impl Into<String>) -> Selected {
        Selected { name: name.into() }
    }
}

/// Install the library this invocation names, once, before any call is
/// prepared. A second call is ignored, mirroring [`crate::render::init`]:
/// the selection is a property of the process, not of a call site. A
/// locally resolving command installs nothing: its selection never
/// travels.
pub fn init(selected: Option<Selected>) {
    let _ = SELECTED.set(selected);
}

/// The library this invocation acts on, or `None` when it names none.
pub fn selected() -> Option<&'static str> {
    selection().map(|s| s.name.as_str())
}

/// The installed selection.
fn selection() -> Option<&'static Selected> {
    SELECTED.get().and_then(|s| s.as_ref())
}

/// One call ready to send: its method and its params, with the
/// invocation's selection applied and the library rule checked.
///
/// Built only by [`prepare`], so a helper that takes one can rely on
/// the refusal having happened already: whatever it does before sending
/// — connect, ask for confirmation, subscribe — comes after.
#[derive(Debug, Clone, PartialEq)]
pub struct PreparedCall {
    method: String,
    params: Value,
}

impl PreparedCall {
    /// The method the call goes to.
    pub fn method(&self) -> &str {
        &self.method
    }

    /// The params the call carries.
    pub fn params(&self) -> &Value {
        &self.params
    }

    /// The library the call names, when its method takes one and the
    /// params carry it as a string.
    pub fn library(&self) -> Option<&str> {
        let key = library_key_for(&self.method)?;
        self.params.get(key)?.as_str()
    }

    /// The call with `key` set to `value` in its params. The library key
    /// is not one of them: what the call names was settled by
    /// [`prepare`]. Params that are not an object are left as they are.
    pub fn with(mut self, key: &str, value: Value) -> PreparedCall {
        debug_assert!(
            library_key_for(&self.method) != Some(key),
            "the library of a prepared call is not rewritten"
        );
        if let Some(object) = self.params.as_object_mut() {
            object.insert(key.to_string(), value);
        }
        self
    }

    /// A second call to the same method carrying `params` and the
    /// library this one names: the execute leg of a two-step write,
    /// which goes to the library its dry run named without settling the
    /// selection again.
    pub fn follow_up(&self, mut params: Value) -> PreparedCall {
        if let (Some(key), Some(library)) = (library_key_for(&self.method), self.library())
            && let Some(object) = params.as_object_mut()
        {
            object.insert(key.to_string(), Value::String(library.to_string()));
        }
        PreparedCall {
            method: self.method.clone(),
            params,
        }
    }

    /// The method and the params, to send.
    pub fn into_parts(self) -> (String, Value) {
        (self.method, self.params)
    }
}

/// Prepare one call under the process-wide selection.
pub fn prepare(method: &str, params: Value) -> Result<PreparedCall, BookrackCliError> {
    prepare_with(selection(), method, params)
}

/// [`prepare`] against an explicit selection rather than the global one.
pub fn prepare_with(
    selected: Option<&Selected>,
    method: &str,
    mut params: Value,
) -> Result<PreparedCall, BookrackCliError> {
    if let Some(selected) = selected {
        if refuses_library(method) {
            return Err(BookrackCliError::LibraryNotRoutable {
                problem: not_routable(&selected.name, method),
            });
        }
        if let Some(key) = library_key_for(method) {
            if params.is_null() {
                params = Value::Object(serde_json::Map::new());
            }
            // Params that are neither an object nor absent are the
            // daemon's to reject; rewriting them here would replace its
            // report with a different one.
            if let Some(object) = params.as_object_mut() {
                object
                    .entry(key)
                    .or_insert_with(|| Value::String(selected.name.clone()));
            }
        }
    }
    if requires_library(method)
        && let Some(key) = library_key_for(method)
        && !names_a_library(&params, key)
    {
        return Err(BookrackCliError::LibraryRequired {
            problem: library_required(method, key),
        });
    }
    Ok(PreparedCall {
        method: method.to_string(),
        params,
    })
}

/// Whether `params` name a library under `key`, by the rule the daemon
/// refuses with: absent, `null`, and empty are no name, and a value of
/// any other shape is left for the daemon to judge.
fn names_a_library(params: &Value, key: &str) -> bool {
    match params.get(key) {
        None | Some(Value::Null) => false,
        Some(Value::String(name)) => !name.is_empty(),
        Some(_) => true,
    }
}

/// The refusal a library-level call that names no library earns.
///
/// This process holds no connection when it refuses, so the names it
/// can offer are the registry's, through the listing command. The flag
/// is the one the command spells the key with.
fn library_required(method: &str, key: &str) -> Problem {
    let flag = if key == "name" { "--name" } else { "--library" };
    names_no_library(
        format!(
            "The `{method}` call behind it acts on one library, and the invocation names none."
        ),
        flag,
    )
}

/// The three parts of a refusal for an invocation that names no
/// library: `detail` says what needed one, the hint names `flag`.
fn names_no_library(detail: String, flag: &str) -> Problem {
    Problem {
        summary: "this command names no library".to_string(),
        data: ProblemData {
            detail: Some(detail),
            hint: Some(format!(
                "Pass `{flag} <name>`; `bookrack libraries list` shows the registered names."
            )),
            retryable: false,
        },
    }
}

/// The library `command`, which acts on one library in this process,
/// is run against: the invocation's `--library`. An invocation that
/// names none is refused before anything is resolved, in the words a
/// daemon-routed command is refused in.
pub fn offline_library<'a>(
    selection: &'a LibrarySelection,
    command: &str,
) -> Result<&'a str, BookrackCliError> {
    selection
        .library
        .as_deref()
        .ok_or_else(|| BookrackCliError::LibraryRequired {
            problem: names_no_library(
                format!("`bookrack {command}` acts on one library, and the invocation names none."),
                "--library",
            ),
        })
}

/// [`offline_library`], resolved: the named library's configuration,
/// against a daemon configuration resolved from this process's
/// environment.
pub fn resolve_offline(selection: &LibrarySelection, command: &str) -> eyre::Result<Config> {
    let name = offline_library(selection, command)?;
    // root identity: gated; every caller of resolve_offline carries its own marker
    Ok(resolve_named(name)?)
}

/// Resolve the library registered as `name` against a daemon
/// configuration resolved from this process's environment: the one
/// resolution every command that reads a library in this process makes.
pub fn resolve_named(name: &str) -> Result<Config, ConfigError> {
    let daemon = DaemonConfig::resolve(&EnvSnapshot::capture(), &DaemonFlags::default());
    // root identity: gated; every caller of resolve_named carries its own marker
    Config::resolve(name, &daemon)
}

/// The refusal a method that cannot take a selection earns.
///
/// The hint names commands rather than RPC methods: an operator asked
/// to run something can run a command, and the method name is a detail
/// of how the command gets there.
fn not_routable(name: &str, method: &str) -> Problem {
    let alternative = match method {
        "status" | "daemon.status" => {
            "Run `bookrack libraries info --name <library>` for one library's counts, \
             or drop the flag to report on the daemon."
        }
        "library.list" => {
            "`bookrack libraries list` reports every registered library and marks \
             the ones the daemon serves; drop the flag."
        }
        _ => "Drop the flag: this command does not act on a single library.",
    };
    Problem {
        summary: format!("cannot run this command against library '{name}'"),
        data: ProblemData {
            detail: Some(format!(
                "The `{method}` call behind it reports on the daemon itself, or on \
                 every library it serves, so it takes no library selection."
            )),
            hint: Some(alternative.to_string()),
            retryable: false,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn named(name: &str) -> Option<Selected> {
        Some(Selected::named(name))
    }

    /// The params [`prepare_with`] would send.
    fn sent(
        selected: Option<&Selected>,
        method: &str,
        params: Value,
    ) -> Result<Value, BookrackCliError> {
        prepare_with(selected, method, params).map(|call| call.params().clone())
    }

    /// The key comes from the registry, not from this module:
    /// `library.info` selects under `name`, every other routed method
    /// under `library`. Asserting both directions here is what makes a
    /// hand-written key in the injector fail.
    #[test]
    fn injection_uses_the_key_the_registry_declares() {
        let params = sent(named("beta").as_ref(), "library.stats", json!({})).unwrap();
        assert_eq!(params, json!({"library": "beta"}));

        let params = sent(named("beta").as_ref(), "library.info", json!({})).unwrap();
        assert_eq!(params, json!({"name": "beta"}));
    }

    #[test]
    fn null_params_become_an_object_so_the_selection_survives() {
        let params = sent(named("beta").as_ref(), "library.stats", Value::Null).unwrap();
        assert_eq!(params, json!({"library": "beta"}));
    }

    /// `rpc call` hands through whatever the operator typed. A key
    /// already in the params is their decision and outranks the flag.
    #[test]
    fn a_hand_written_key_outranks_the_flag() {
        let params = sent(
            named("beta").as_ref(),
            "library.stats",
            json!({"library": "alpha"}),
        )
        .unwrap();
        assert_eq!(params, json!({"library": "alpha"}));
    }

    /// Process-facing methods are left exactly as they were: no
    /// injection, no refusal, with a selection or without one.
    #[test]
    fn process_methods_pass_through_untouched() {
        for method in ["queue.list", "daemon.version", "logs.tail"] {
            for selected in [named("beta"), None] {
                let params = sent(selected.as_ref(), method, json!({"n": 5})).unwrap();
                assert_eq!(params, json!({"n": 5}), "{method} must not be rewritten");
            }
        }
    }

    /// The refusal is the half that keeps a selection from evaporating,
    /// so it is asserted on the two shapes it has to cover: a card
    /// about the daemon and a listing of every library.
    #[test]
    fn methods_that_cannot_route_are_refused_with_three_parts() {
        for method in ["status", "daemon.status", "library.list"] {
            let err = sent(named("beta").as_ref(), method, json!({}))
                .expect_err("{method} must refuse an explicit selection");
            let BookrackCliError::LibraryNotRoutable { problem } = err else {
                panic!("{method} refused with the wrong variant");
            };
            assert!(
                problem.summary.contains("beta"),
                "{method} must name the library it cannot use: {}",
                problem.summary
            );
            assert!(
                problem.data.hint.is_some(),
                "{method} must say what to run instead"
            );
            assert!(
                !problem.summary.contains(method),
                "the summary states the failure, not the method behind it: {}",
                problem.summary
            );
        }
    }

    /// The two diagnostics gather one library's data among the
    /// process-wide rest, so a selection reaches them under `library`
    /// rather than being dropped or refused.
    #[test]
    fn the_two_diagnostics_take_the_selection_under_library() {
        for method in ["doctor.gather", "diagnose.run"] {
            let params = sent(named("beta").as_ref(), method, Value::Null).unwrap();
            assert_eq!(params, json!({"library": "beta"}), "{method}");
        }
    }

    /// A method that acts on one library and ends up naming none is
    /// refused here, and the hint names the flag that spells its key:
    /// absent, `null`, and empty alike. `doctor.gather`, whose library
    /// is optional, goes out unnamed.
    #[test]
    fn a_library_level_call_naming_no_library_is_refused() {
        for (method, params, flag) in [
            ("library.stats", json!({}), "--library"),
            ("library.stats", Value::Null, "--library"),
            ("library.stats", json!({"library": null}), "--library"),
            ("library.stats", json!({"library": ""}), "--library"),
            ("diagnose.run", json!({"days": 3}), "--library"),
            ("library.info", json!({}), "--name"),
        ] {
            let err = sent(None, method, params.clone())
                .expect_err("a call naming no library must be refused");
            let BookrackCliError::LibraryRequired { problem } = err else {
                panic!("{method} {params} refused with the wrong variant");
            };
            assert_eq!(problem.summary, "this command names no library");
            assert!(
                problem
                    .data
                    .detail
                    .as_deref()
                    .is_some_and(|d| d.contains(method)),
                "{problem:?}"
            );
            let hint = problem.data.hint.as_deref().unwrap_or("");
            assert!(hint.contains(flag), "{method}: {hint}");
            assert!(hint.contains("libraries list"), "{method}: {hint}");
        }
        assert_eq!(
            sent(None, "doctor.gather", Value::Null).unwrap(),
            Value::Null
        );
        for written in [json!({"library": "alpha"}), json!({"library": 7})] {
            assert_eq!(
                sent(None, "library.stats", written.clone()).unwrap(),
                written,
                "a key the caller wrote is the daemon's to judge"
            );
        }
    }

    /// The execute leg goes to the library the dry run named, whatever
    /// its own params say, and keeps them otherwise.
    #[test]
    fn a_follow_up_names_the_library_of_the_call_it_follows() {
        let dry = prepare_with(named("beta").as_ref(), "remove", json!({"dry_run": true})).unwrap();
        assert_eq!(dry.library(), Some("beta"));
        let execute = dry.follow_up(json!({"yes": true, "plan_id": "p"}));
        assert_eq!(execute.method(), "remove");
        assert_eq!(
            execute.params(),
            &json!({"yes": true, "plan_id": "p", "library": "beta"})
        );
        let marked = dry.with("yes", json!(true));
        assert_eq!(
            marked.params(),
            &json!({"dry_run": true, "library": "beta", "yes": true})
        );
    }

    /// A name this build does not know is forwarded untouched: `rpc
    /// call` may address a method a newer daemon has, and inventing a
    /// parameter for it would put words in the caller's mouth.
    #[test]
    fn an_unknown_method_is_neither_injected_nor_refused() {
        for selected in [named("beta"), None] {
            let params = sent(selected.as_ref(), "library.no_such_method", json!({})).unwrap();
            assert_eq!(params, json!({}));
        }
    }
}
