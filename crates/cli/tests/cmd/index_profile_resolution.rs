// SPDX-License-Identifier: Apache-2.0

//! Which library the `index-profile` verbs act on.
//!
//! The two library-selecting verbs — `current` and `apply` — resolve
//! their data root through the shared resolver: `--library`, and
//! nothing else, a registry `default` included. These tests drive the
//! real binary and assert on the root it names, because the failure mode
//! being pinned is silent: a verb that ignored a selector answered a
//! question about a different library without saying so.
//!
//! Every case sets `BOOKRACK_REGISTRY` explicitly, so nothing here reads
//! the platform-default registry of the machine running the suite.

#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::Output;

use bookrack_config::{LibraryKind, new_manifest, write_manifest};
use bookrack_test_support::{Sandbox, bookrack_cmd};

/// One test's isolated world: a sandbox whose registry the test writes,
/// and two data roots with stable basenames (`alpha`, `beta`) so an
/// assertion can name the root it expects, each carrying an identity
/// manifest the hand-written entries cache nothing of. `beta` exists
/// only as a registry target, reached through the `{beta}` placeholder
/// in the registry body.
struct World {
    sandbox: Sandbox,
    registry: PathBuf,
    alpha: PathBuf,
}

impl World {
    fn new(registry_body: &str) -> World {
        let sandbox = Sandbox::new();
        let alpha = sandbox.data_root("alpha");
        let beta = sandbox.data_root("beta");
        for (name, root) in [("alpha", &alpha), ("beta", &beta)] {
            write_manifest(root, &new_manifest(name, LibraryKind::Test, None))
                .expect("write the root's manifest");
        }
        let body = registry_body
            .replace("{alpha}", alpha.to_str().expect("utf-8 path"))
            .replace("{beta}", beta.to_str().expect("utf-8 path"));
        let registry = sandbox.write_registry(&body);
        World {
            sandbox,
            registry,
            alpha,
        }
    }

    /// Run the binary against this world's registry.
    fn run(&self, args: &[&str]) -> Output {
        bookrack_cmd!(&self.sandbox)
            .build()
            .args(args)
            .output()
            .expect("spawn bookrack")
    }

    fn registry_text(&self) -> String {
        std::fs::read_to_string(&self.registry).expect("read registry")
    }

    fn manifest_text(&self, data_dir: &Path) -> Option<String> {
        std::fs::read_to_string(data_dir.join("bookrack-library.toml")).ok()
    }
}

fn stdout_of(output: &Output, what: &str) -> String {
    assert_eq!(
        output.status.code(),
        Some(0),
        "{what} should exit 0; stdout={:?} stderr={:?}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// A registry carrying `alpha` and `beta`, with `beta` the default, so
/// any verb that reads the default alone lands on `beta` and an
/// assertion naming `alpha` fails.
const ALPHA_AND_BETA_IS_DEFAULT: &str = "default = \"beta\"\n\
     [libraries.alpha]\n\
     data_dir = \"{alpha}\"\n\
     kind = \"test\"\n\
     [libraries.beta]\n\
     data_dir = \"{beta}\"\n\
     kind = \"test\"\n";

/// `--library` selects the library `current` reports on, and a registry
/// `default` naming another root selects nothing: neither the root nor
/// the name of the library it names reaches the report.
#[test]
fn the_library_flag_selects_and_the_registry_default_does_not() {
    let world = World::new(ALPHA_AND_BETA_IS_DEFAULT);
    let out = world.run(&["--library", "alpha", "index-profile", "current", "--json"]);
    let stdout = stdout_of(&out, "current --library alpha");
    let value: serde_json::Value = serde_json::from_str(&stdout).expect("current --json is JSON");
    assert_eq!(
        value["data_dir"],
        serde_json::json!(world.alpha.to_str().expect("utf-8 path")),
        "the flag's root must be the one reported: {stdout}",
    );
    assert!(
        !stdout.contains("beta"),
        "the registry default must not leak into the report: {stdout}",
    );
}

/// The same on both verbs with a registry that has no default at all:
/// the flag stands on its own, and a machine with no default is not a
/// machine where these verbs stop working.
#[test]
fn the_library_flag_alone_resolves_both_verbs() {
    let world = World::new(
        "[libraries.alpha]\n\
         data_dir = \"{alpha}\"\n\
         kind = \"test\"\n",
    );

    let stdout = stdout_of(
        &world.run(&["--library", "alpha", "index-profile", "current"]),
        "current --library alpha",
    );
    assert!(
        stdout.contains(&format!("library: alpha ({})", world.alpha.display())),
        "current must name the flag's root: {stdout}",
    );

    let stdout = stdout_of(
        &world.run(&[
            "--library",
            "alpha",
            "index-profile",
            "apply",
            "qwen3-0.6b-default",
            "--dry-run",
        ]),
        "apply --dry-run --library alpha",
    );
    assert!(
        stdout.contains(&format!("library: alpha ({})", world.alpha.display())),
        "the plan must be derived against the flag's root: {stdout}",
    );
}

/// Refreshing the cached copy is the whole of the registry leg: a
/// registry with no `default` recorded keeps none after `apply`, so the
/// verb never chooses a default library on the operator's behalf.
#[test]
fn apply_does_not_set_an_absent_registry_default() {
    let world = World::new(
        "[libraries.alpha]\n\
         data_dir = \"{alpha}\"\n\
         kind = \"test\"\n",
    );
    stdout_of(
        &world.run(&[
            "--library",
            "alpha",
            "index-profile",
            "apply",
            "qwen3-0.6b-default",
            "--yes",
        ]),
        "apply on a registered root with no default",
    );
    let registry = world.registry_text();
    assert!(
        registry.contains("index_profile = \"qwen3-0.6b-default\""),
        "the registry cache must be refreshed: {registry}",
    );
    assert!(
        !registry.contains("default = "),
        "apply must not set a registry default: {registry}",
    );
}

/// The registry leg runs for the named library: the entry's cached
/// `index_profile` is refreshed alongside the manifest, and a registry
/// `default` the file carries is kept as written.
#[test]
fn apply_refreshes_the_cached_copy_for_a_registered_root() {
    let world = World::new(
        "default = \"alpha\"\n\
         [libraries.alpha]\n\
         data_dir = \"{alpha}\"\n\
         kind = \"test\"\n",
    );
    let stdout = stdout_of(
        &world.run(&[
            "--library",
            "alpha",
            "index-profile",
            "apply",
            "qwen3-0.6b-default",
            "--yes",
        ]),
        "apply on alpha",
    );
    assert!(
        stdout.contains(&format!("library: alpha ({})", world.alpha.display())),
        "the named library must resolve to its own root: {stdout}",
    );

    let manifest = world
        .manifest_text(&world.alpha)
        .expect("alpha carries its manifest");
    assert!(
        manifest.contains("index_profile = \"qwen3-0.6b-default\""),
        "{manifest}",
    );
    let registry = world.registry_text();
    assert!(
        registry.contains("index_profile = \"qwen3-0.6b-default\""),
        "the registry cache must be refreshed: {registry}",
    );
    assert!(
        registry.contains("default = \"alpha\""),
        "the retired default is kept as written: {registry}",
    );
}
