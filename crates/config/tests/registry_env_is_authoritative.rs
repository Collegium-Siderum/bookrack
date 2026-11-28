// SPDX-License-Identifier: Apache-2.0

//! `BOOKRACK_REGISTRY` names the only registry a resolution consults.
//!
//! These go through the impure [`bookrack_config::Config::resolve`]
//! rather than the pure layer underneath it, because the claim is about
//! what the process reads from the host — and that is exactly what a
//! pure test cannot see. The isolation comes from
//! `bookrack_test_support`, which redirects the platform config
//! directory into a sandbox so this file can write a "platform-default"
//! registry and know the binary would otherwise have found it.

use std::sync::OnceLock;

use bookrack_config::{Config, ConfigError, DaemonConfig, DaemonFlags, EnvSnapshot};
use bookrack_test_support::{ProcessEnv, Sandbox, process_env};

/// The name of the one library the platform-default registry carries.
/// Any leak of that registry into a resolution shows up as this name
/// resolving.
const PLATFORM: &str = "platform";

/// A sandbox carrying two registries: the one the environment names,
/// holding a single entry, and a platform-default one carrying a
/// library of another name, which would resolve if that registry were
/// ever consulted.
fn world() -> &'static Sandbox {
    static SEEDED: OnceLock<()> = OnceLock::new();
    let sandbox = process_env(ProcessEnv::isolated());
    SEEDED.get_or_init(|| {
        let pinned = sandbox.data_root("pinned");
        sandbox.write_registry_entries(&[("pinned", pinned.as_path())]);

        // Written through the path the code under test computes, not a
        // hand-rolled per-platform join: if the redirection did not take,
        // this write lands outside the sandbox and the assertion below
        // catches it before any test asserts anything else.
        let platform_path =
            bookrack_config::default_registry_path().expect("a platform config directory");
        assert!(
            platform_path.starts_with(sandbox.path()),
            "the platform registry path {} is outside the sandbox at {}; \
             the home redirection did not take",
            platform_path.display(),
            sandbox.path().display(),
        );
        std::fs::create_dir_all(platform_path.parent().expect("a parent directory"))
            .expect("create the platform config directory");
        let platform_root = sandbox.data_root(PLATFORM);
        std::fs::write(
            &platform_path,
            format!(
                "[libraries.{PLATFORM}]\ndata_dir = {:?}\n",
                platform_root.display().to_string(),
            ),
        )
        .expect("write the platform registry");
    });
    sandbox
}

/// A name the pinned registry lacks is unknown, even though the
/// platform-default registry carries it: that registry must not answer
/// a lookup the pinned one has already ended.
#[test]
fn a_pinned_registry_does_not_fall_through_to_the_platform_one() {
    let sandbox = world();
    let daemon = DaemonConfig::resolve(&EnvSnapshot::capture(), &DaemonFlags::default());
    match Config::resolve(PLATFORM, &daemon) {
        Ok(config) => panic!(
            "resolution reached {} via {:?}; the platform-default registry \
             answered a lookup the pinned registry had already ended",
            config.data_dir().display(),
            config.source(),
        ),
        Err(ConfigError::UnknownLibrary { name, available }) => {
            assert_eq!(name, PLATFORM);
            assert_eq!(available, ["pinned"], "only the pinned registry is listed");
            assert!(sandbox.path().is_dir());
        }
        Err(other) => panic!("expected an unknown library, got {other}"),
    }
    let pinned = Config::resolve("pinned", &daemon).expect("the pinned entry resolves");
    assert_eq!(pinned.library(), Some("pinned"));
}
