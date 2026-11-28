// SPDX-License-Identifier: Apache-2.0

//! A profile that promises a reranker model the managed install cannot
//! provide is refused its reranker slot with a way out that works.
//!
//! The managed installer downloads only the pinned models, so a tag with
//! no pin is never fixed by `setup reranker`; the refusal has
//! to point at the one route that does serve it — an operator-run
//! server behind `BOOKRACK_RERANKER_URL`.

#![cfg(unix)]

use bookrack_config::{
    Config, DEFAULT_EMBED_MODEL, DaemonConfig, DaemonFlags, EnvSnapshot, LibraryKind,
    ManifestIdentitySeed, set_manifest_index_profile,
};
use bookrack_index_profile::USER_PROFILE_DIR_NAME;
use bookrack_runtime::rerank_slots::RerankSlots;
use bookrack_test_support::{ProcessEnv, process_env};

const PROFILE: &str = "unpinned-reranker";
const UNPINNED_TAG: &str = "synthetic-reranker:unpinned";

fn profile_toml() -> String {
    format!(
        "schema_version = 1\n\
         name = \"{PROFILE}\"\n\
         description = \"A cross-encoder stage on a model with no pinned download.\"\n\
         \n\
         [embed]\n\
         backend = \"ollama\"\n\
         model = \"{DEFAULT_EMBED_MODEL}\"\n\
         dim = 1024\n\
         \n\
         [ann]\n\
         kind = \"brute-force\"\n\
         num_partitions = 1\n\
         num_bits = 8\n\
         nprobes = 1\n\
         refine_factor = 1\n\
         \n\
         [reranker]\n\
         kind = \"cross-encoder\"\n\
         backend = \"llama-server\"\n\
         model = \"{UNPINNED_TAG}\"\n\
         top_k_in = 50\n\
         top_k_out = 10\n"
    )
}

#[tokio::test]
async fn an_unpinned_reranker_model_is_not_sent_to_the_installer() {
    let sandbox = process_env(ProcessEnv::isolated());
    let profiles = sandbox
        .registry_path()
        .parent()
        .expect("the sandbox registry has a parent")
        .join(USER_PROFILE_DIR_NAME);
    std::fs::create_dir_all(&profiles).expect("create the user profile directory");
    std::fs::write(profiles.join(format!("{PROFILE}.toml")), profile_toml())
        .expect("write the user profile");
    let root = tempfile::tempdir().expect("tempdir");
    set_manifest_index_profile(
        root.path(),
        Some(PROFILE),
        ManifestIdentitySeed {
            name: "default",
            kind: &LibraryKind::Test,
            description: None,
            registered_uuid: None,
        },
    )
    .expect("declare the profile");
    let cfg = Config::new(root.path().to_path_buf());
    let runtime_dir = tempfile::tempdir().expect("tempdir");

    let daemon = DaemonConfig::resolve(&EnvSnapshot::capture(), &DaemonFlags::default());
    let slots = RerankSlots::new(&daemon.reranker, runtime_dir.path().to_path_buf(), None);
    let refusal = slots
        .acquire_for("default", &cfg)
        .await
        .map(|_| ())
        .expect_err("a reranker model nothing can provide must refuse the slot");
    assert_eq!(refusal.summary, "cannot mount library \"default\"");
    assert!(!refusal.data.retryable, "{refusal:?}");
    let detail = refusal.data.detail.as_deref().unwrap_or_default();
    assert!(
        detail.contains(PROFILE)
            && detail.contains(UNPINNED_TAG)
            && detail.contains("no pinned download"),
        "{refusal:?}"
    );
    let hint = refusal.data.hint.as_deref().unwrap_or_default();
    assert!(
        !hint.contains("--install-reranker") && !hint.contains("setup reranker"),
        "the installer cannot provide an unpinned model: {hint}"
    );
    assert!(
        !hint.contains("BOOKRACK_RERANKER_MODEL"),
        "no search reads a variable naming a model file: {hint}"
    );
    assert!(hint.contains(bookrack_config::RERANKER_URL_ENV), "{hint}");
    assert!(
        slots.backends().await.is_empty(),
        "a refused slot holds nothing"
    );
}
