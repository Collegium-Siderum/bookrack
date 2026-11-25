// SPDX-License-Identifier: Apache-2.0

//! Redirecting the *test binary's own* environment into a sandbox.
//!
//! The tests that build a [`bookrack_runtime::DaemonRuntime`] in
//! process cannot be isolated by a child's environment: they read the
//! host through this process. [`process_env`] is the one implementation
//! of that redirection, replacing the per-file `OnceLock<TempDir>`
//! copies that each isolated a different subset.
//!
//! Unlike [`crate::Spawn`], this side does **not** move the working
//! directory: in-process tests locate their fixtures relative to
//! `CARGO_MANIFEST_DIR`, and a process-wide `chdir` is an action at a
//! distance. The `.env` that a stable working directory would have shut
//! out is closed off by [`bookrack_config::NO_DOTENV_ENV`] instead.

use std::path::PathBuf;
use std::sync::OnceLock;

use bookrack_config::{MCP_ADDR_ENV, NO_DOTENV_ENV, OLLAMA_URL_ENV, REGISTRY_ENV};

use crate::embed_stub::EmbedStub;
use crate::sandbox::Sandbox;

const BOOKRACK_PREFIX: &str = "BOOKRACK_";

static ENV: OnceLock<(ProcessEnv, Sandbox)> = OnceLock::new();

/// What a test binary needs its own environment to look like.
///
/// Start from a preset and weaken it with the named methods, the same
/// discipline [`crate::Spawn`] follows: there is no way to ask for less
/// isolation without writing down which part.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessEnv {
    embedder: bool,
    host_pdfium: bool,
    registry: RegistrySpec,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RegistrySpec {
    /// The sandbox's own registry file, which exists and is empty.
    Sandbox,
    /// A path inside the sandbox that is deliberately never created,
    /// for the tests that assert something else creates it.
    Absent(String),
}

impl ProcessEnv {
    /// Home, registry, runtime directory, and daemon state directory
    /// all inside a sandbox. No data root is selected: a test reaches a
    /// library by registering it and naming it. No embedder: the crates
    /// that never open a library do not need one. No native library
    /// either: the sandbox's managed directories are empty, whatever
    /// the host has installed.
    pub fn isolated() -> ProcessEnv {
        ProcessEnv {
            embedder: false,
            host_pdfium: false,
            registry: RegistrySpec::Sandbox,
        }
    }

    /// [`ProcessEnv::isolated`] plus a loopback embedder and the host's
    /// PDFium, for the binaries that bring a daemon up: every library
    /// open probes the configured embedder for its vector width, and a
    /// daemon that ingests a PDF binds the library from the sandbox's
    /// managed directory (see [`Sandbox::with_host_pdfium`]).
    pub fn daemon() -> ProcessEnv {
        ProcessEnv {
            embedder: true,
            host_pdfium: true,
            ..ProcessEnv::isolated()
        }
    }

    /// Name a registry file inside the sandbox that is not created, so
    /// a test can assert the code under test creates it.
    pub fn registry_absent(mut self, name: &str) -> ProcessEnv {
        self.registry = RegistrySpec::Absent(name.to_string());
        self
    }
}

/// Redirect this process's environment into a sandbox once, and return
/// the sandbox every later caller shares.
///
/// Call it as the first statement of every test in the binary. The
/// sandbox outlives the process, so a `&'static Sandbox` can be handed
/// straight to [`bookrack_cmd!`](crate::bookrack_cmd) — parent and
/// child then read one tree by construction rather than by two matching
/// sets of assignments.
///
/// Panics when a second caller in the same binary asks for a different
/// [`ProcessEnv`]: initialisation happens once, so the second request
/// would otherwise be discarded in silence.
pub fn process_env(spec: ProcessEnv) -> &'static Sandbox {
    let (stored, sandbox) = ENV.get_or_init(|| {
        // Read before `apply` moves the home directory: afterwards the
        // platform data directory is the sandbox's own.
        crate::host_slot::host_pdfium_root();
        let sandbox = Sandbox::new();
        apply(&spec, &sandbox);
        let sandbox = if spec.host_pdfium {
            sandbox.with_host_pdfium()
        } else {
            sandbox
        };
        (spec.clone(), sandbox)
    });
    assert_eq!(
        *stored, spec,
        "this binary already installed a different process environment; \
         one binary gets one spec, and the second is discarded",
    );
    sandbox
}

/// The location variables `spec` sets, each pointing into `sandbox`:
/// the one list [`Sandbox::host_vars`] holds, plus the registry the
/// spec asks for.
fn planned(spec: &ProcessEnv, sandbox: &Sandbox) -> Vec<(&'static str, PathBuf)> {
    let mut vars = sandbox.host_vars();
    match &spec.registry {
        RegistrySpec::Sandbox => vars.push((REGISTRY_ENV, sandbox.registry_path())),
        RegistrySpec::Absent(name) => vars.push((REGISTRY_ENV, sandbox.path().join(name))),
    }
    vars
}

/// Install `spec` into this process's environment.
fn apply(spec: &ProcessEnv, sandbox: &Sandbox) {
    let vars = planned(spec, sandbox);
    let mut installed: Vec<&str> = vars.iter().map(|(name, _)| *name).collect();
    installed.push(NO_DOTENV_ENV);
    installed.push(MCP_ADDR_ENV);
    if spec.embedder {
        installed.push(OLLAMA_URL_ENV);
    }
    let swept: Vec<std::ffi::OsString> = std::env::vars_os()
        .map(|(key, _)| key)
        .filter(|key| {
            key.to_str()
                .is_some_and(|k| k.starts_with(BOOKRACK_PREFIX) && !installed.contains(&k))
        })
        .collect();

    // SAFETY: the environment is mutated exactly once per process,
    // inside `OnceLock::get_or_init`'s single-initialization guarantee,
    // as the first statement of every test in the binary and therefore
    // before any concurrent reader exists. `cargo nextest` gives each
    // test its own process, which is what makes "first statement of
    // every test" enough.
    unsafe {
        for key in swept {
            std::env::remove_var(key);
        }
        for (key, value) in vars {
            std::env::set_var(key, value);
        }
        if spec.embedder {
            std::env::set_var(OLLAMA_URL_ENV, EmbedStub::shared().url());
        }
        // An in-process daemon binds its MCP address during bring-up,
        // so leaving the built-in default in place would make one
        // fixed port on the host decide whether a test starts. A
        // kernel-assigned port is contended by nobody; a test about
        // the address sets `RuntimeOpts::mcp_addr`, which outranks
        // this.
        std::env::set_var(MCP_ADDR_ENV, "127.0.0.1:0");
        // Cargo runs a test binary from its package root, so dotenv's
        // upward search reaches the repository's own `.env` — and,
        // because dotenv does not overwrite what is already set, it
        // would refill precisely the variables this function just
        // removed. There is no working directory to move here, so the
        // load is switched off instead.
        std::env::set_var(NO_DOTENV_ENV, "1");
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::ffi::OsString;

    use bookrack_config::DAEMON_STATE_DIR_ENV;
    use bookrack_session::RUNTIME_DIR_ENV;

    use super::*;
    use crate::spawn::Spawn;

    /// The process side and the child side name the same seven
    /// locations, each pointing into the same sandbox. The seven are
    /// written out here rather than read off `host_vars`: both sides
    /// read that list, so comparing them along it would stay green with
    /// an entry dropped from the list or a line added beside it.
    #[test]
    fn the_process_env_and_the_spawn_name_the_same_locations() {
        let sandbox = Sandbox::new();
        let expected: BTreeMap<OsString, OsString> = [
            ("HOME", sandbox.home()),
            ("XDG_CONFIG_HOME", sandbox.config_home()),
            ("XDG_DATA_HOME", sandbox.data_home()),
            ("XDG_CACHE_HOME", sandbox.cache_home()),
            ("XDG_RUNTIME_DIR", sandbox.xdg_runtime_dir()),
            (RUNTIME_DIR_ENV, sandbox.runtime_dir()),
            (DAEMON_STATE_DIR_ENV, sandbox.daemon_state_dir()),
        ]
        .into_iter()
        .map(|(k, v)| (OsString::from(k), v.into_os_string()))
        .collect();

        let process_side: BTreeMap<OsString, OsString> = planned(&ProcessEnv::isolated(), &sandbox)
            .into_iter()
            .filter(|(k, _)| *k != REGISTRY_ENV)
            .map(|(k, v)| (OsString::from(k), v.into_os_string()))
            .collect();
        assert_eq!(process_side, expected, "the process side's locations");

        let child_side: BTreeMap<OsString, OsString> =
            Spawn::__with_bin("/nonexistent/bookrack", &sandbox)
                .without_registry()
                .plan(std::iter::empty())
                .set
                .into_iter()
                .filter(|(k, _)| k != MCP_ADDR_ENV)
                .collect();
        assert_eq!(child_side, expected, "the child side's locations");
    }

    /// Neither preset sets a retired variable — the data-root one
    /// earlier releases selected a root by among them — so the sweep
    /// removes a value the host carries and a library is reached only
    /// by name.
    #[test]
    fn no_preset_sets_a_retired_variable() {
        let sandbox = Sandbox::new();
        for spec in [ProcessEnv::isolated(), ProcessEnv::daemon()] {
            let names: Vec<&str> = planned(&spec, &sandbox)
                .into_iter()
                .map(|(name, _)| name)
                .collect();
            for retired in bookrack_config::RETIRED_ENV_VARS {
                assert!(
                    !names.contains(&retired.name),
                    "{spec:?} sets the retired {}: {names:?}",
                    retired.name
                );
            }
        }
    }

    /// The presets differ, and the deviation is distinguishable — the
    /// equality the `OnceLock` guard compares has to be able to tell
    /// them apart.
    #[test]
    fn the_presets_and_their_deviations_are_distinct() {
        assert_ne!(ProcessEnv::isolated(), ProcessEnv::daemon());
        assert_ne!(
            ProcessEnv::isolated(),
            ProcessEnv::isolated().registry_absent("pinned-registry.toml")
        );
    }
}
