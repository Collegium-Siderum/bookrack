// SPDX-License-Identifier: Apache-2.0

//! Wizard runner integration tests, driven through a mock driver.
//!
//! The tests that create a library pass `no_smoke = true`, so the only
//! network touchpoint is step 3's embed-backend check, which resolves
//! to an `Unreachable` state (never an `Err`) when no daemon listens —
//! the mock driver accepts any state, keeping the tests deterministic
//! offline. The tests that register an existing library reach no
//! backend at all; the daemon they would ask to mount it is not
//! running in the sandbox.

use std::path::PathBuf;
use std::sync::Mutex;

use async_trait::async_trait;
use bookrack_config::{LibraryKind, ROOT_CONFIG_NAME, new_manifest, write_manifest};
use bookrack_runtime::wizard::{
    DataRootChoice, DataRootHint, FinalizeSummary, MountOutcome, OllamaStep, PdfiumChoice,
    PdfiumInstallOutcome, PdfiumReport, RegisterSummary, SmokeOutcome, Wizard, WizardDriver,
    WizardError, WizardOpts,
};
use bookrack_test_support::{ProcessEnv, process_env};
use eyre::Result;

#[derive(Default)]
struct MockDriver {
    visited: Mutex<Vec<&'static str>>,
    data_root: PathBuf,
    /// Answer step 1 with a registration of `data_root` rather than a
    /// root to create.
    register: bool,
    registered: Mutex<Option<(String, PathBuf, MountOutcome)>>,
}

#[async_trait]
impl WizardDriver for MockDriver {
    async fn step_data_root(&self, _hint: DataRootHint) -> Result<DataRootChoice> {
        self.visited.lock().unwrap().push("data_root");
        Ok(if self.register {
            DataRootChoice::RegisterPortable(self.data_root.clone())
        } else {
            DataRootChoice::Create(self.data_root.clone())
        })
    }
    async fn step_registered(&self, s: &RegisterSummary) -> Result<()> {
        self.visited.lock().unwrap().push("registered");
        *self.registered.lock().unwrap() =
            Some((s.name.clone(), s.data_root.clone(), s.mount.clone()));
        Ok(())
    }
    async fn step_pdfium(&self, _r: &PdfiumReport) -> Result<PdfiumChoice> {
        self.visited.lock().unwrap().push("pdfium");
        Ok(PdfiumChoice::Continue)
    }
    async fn step_pdfium_install(&self, _o: &PdfiumInstallOutcome) -> Result<()> {
        self.visited.lock().unwrap().push("pdfium_install");
        Ok(())
    }
    async fn step_ollama(&self, _s: &OllamaStep<'_>) -> Result<()> {
        self.visited.lock().unwrap().push("ollama");
        Ok(())
    }
    async fn step_smoke(&self, _o: &SmokeOutcome) -> Result<()> {
        self.visited.lock().unwrap().push("smoke");
        Ok(())
    }
    async fn step_finalize(&self, _s: &FinalizeSummary) -> Result<()> {
        self.visited.lock().unwrap().push("finalize");
        Ok(())
    }
}

#[tokio::test]
async fn five_steps_in_fixed_order_no_smoke() {
    process_env(ProcessEnv::isolated());
    let dir = tempfile::tempdir().unwrap();
    let driver = MockDriver {
        data_root: dir.path().to_path_buf(),
        ..Default::default()
    };
    // no_smoke=true so the test never ingests; step_smoke still fires
    // with SmokeOutcome::Skipped.
    let opts = WizardOpts {
        no_smoke: true,
        ..Default::default()
    };
    Wizard::run(&driver, opts).await.unwrap();
    let visited = driver.visited.lock().unwrap().clone();
    assert_eq!(
        visited,
        vec!["data_root", "pdfium", "ollama", "smoke", "finalize"]
    );
}

#[tokio::test]
async fn finalize_writes_config_and_skeleton() {
    process_env(ProcessEnv::isolated());
    let dir = tempfile::tempdir().unwrap();
    let driver = MockDriver {
        data_root: dir.path().to_path_buf(),
        ..Default::default()
    };
    let opts = WizardOpts {
        no_smoke: true,
        ..Default::default()
    };
    Wizard::run(&driver, opts).await.unwrap();

    // The library's preferences start at the defaults: the wizard
    // writes no `config.toml`, and the root loads without one.
    assert!(
        !dir.path().join(ROOT_CONFIG_NAME).exists(),
        "the wizard wrote a config.toml"
    );
    let loaded = bookrack_config::load_root_config(dir.path())
        .expect("a freshly initialized root must load");
    assert!(loaded.notices.is_empty(), "{:?}", loaded.notices);

    for sub in ["sources", "books", "logs", "audit-rules"] {
        assert!(dir.path().join(sub).is_dir(), "{sub} missing");
    }
}

/// A library already built at the root step 1 answers with is
/// registered under the name its manifest carries, and the run ends
/// there: no probe, no smoke run, nothing created.
#[tokio::test]
async fn registering_a_library_ends_the_run_after_the_registration() {
    let sandbox = process_env(ProcessEnv::isolated());
    let root = sandbox.data_root("portable-library");
    let manifest = new_manifest("stick", LibraryKind::Prod, None);
    write_manifest(&root, &manifest).expect("write manifest");
    sandbox.write_registry("");
    let driver = MockDriver {
        data_root: root.clone(),
        register: true,
        ..Default::default()
    };

    Wizard::run(&driver, WizardOpts::default())
        .await
        .expect("the registration succeeds");

    assert_eq!(
        *driver.visited.lock().unwrap(),
        vec!["data_root", "registered"]
    );
    let registered = driver.registered.lock().unwrap().clone();
    assert_eq!(
        registered,
        Some(("stick".to_string(), root.clone(), MountOutcome::NotRunning))
    );
    let entry = bookrack_config::find_library(&sandbox.registry_path(), "stick")
        .expect("read the registry")
        .expect("the library is registered under its manifest name");
    assert_eq!(entry.data_dir, root);
    assert_eq!(entry.uuid.as_deref(), Some(manifest.uuid.as_str()));
    for sub in ["sources", "books", "logs", "audit-rules"] {
        assert!(!root.join(sub).exists(), "the run created {sub}");
    }
}

/// The manifest's name already registers another root: the run is
/// refused with the alias command as its way out, and the registry is
/// left as it was.
#[tokio::test]
async fn a_name_another_root_holds_refuses_the_registration() {
    let sandbox = process_env(ProcessEnv::isolated());
    let other = sandbox.data_root("other-library");
    let before = sandbox.write_registry_entries(None, &[("stick", other.as_path())]);
    let before = std::fs::read_to_string(&before).expect("read the registry");
    let root = sandbox.data_root("portable-library");
    write_manifest(&root, &new_manifest("stick", LibraryKind::Prod, None)).expect("manifest");
    let driver = MockDriver {
        data_root: root.clone(),
        register: true,
        ..Default::default()
    };

    let err = Wizard::run(&driver, WizardOpts::default())
        .await
        .expect_err("a taken name must refuse");

    let refusal = err
        .downcast_ref::<WizardError>()
        .unwrap_or_else(|| panic!("the refusal is typed: {err:#}"));
    assert!(
        matches!(refusal, WizardError::PortableNameTaken { name, .. } if name == "stick"),
        "{refusal:?}"
    );
    let hint = bookrack_core::Explain::explain(refusal)
        .data
        .hint
        .unwrap_or_default();
    assert!(hint.contains("--name <alias>"), "{hint}");
    assert_eq!(
        std::fs::read_to_string(sandbox.registry_path()).expect("read the registry"),
        before
    );
    assert_eq!(*driver.visited.lock().unwrap(), vec!["data_root"]);
}

/// The manifest's identity is registered under another name: the run
/// is refused naming both ways out, and the registry is left as it was.
#[tokio::test]
async fn an_identity_registered_under_another_name_refuses_the_registration() {
    let sandbox = process_env(ProcessEnv::isolated());
    // Registered under a name other than the one its manifest was born
    // with, so the copy's derived name is free and only its identity
    // collides.
    let original = sandbox.data_root("original-library");
    write_manifest(&original, &new_manifest("stick", LibraryKind::Prod, None)).expect("manifest");
    let before = sandbox.write_registry_entries(None, &[("original", original.as_path())]);
    let before = std::fs::read_to_string(&before).expect("read the registry");
    let copy = sandbox.data_root("portable-library");
    std::fs::copy(
        original.join(bookrack_config::MANIFEST_FILENAME),
        copy.join(bookrack_config::MANIFEST_FILENAME),
    )
    .expect("copy the manifest");
    let driver = MockDriver {
        data_root: copy.clone(),
        register: true,
        ..Default::default()
    };

    let err = Wizard::run(&driver, WizardOpts::default())
        .await
        .expect_err("a registered identity must refuse");

    let refusal = err
        .downcast_ref::<WizardError>()
        .unwrap_or_else(|| panic!("the refusal is typed: {err:#}"));
    assert!(
        matches!(refusal, WizardError::PortableIdentityTaken { name, .. } if name == "original"),
        "{refusal:?}"
    );
    let hint = bookrack_core::Explain::explain(refusal)
        .data
        .hint
        .unwrap_or_default();
    assert!(hint.contains("libraries add original"), "{hint}");
    assert!(hint.contains("--new-uuid"), "{hint}");
    assert_eq!(
        std::fs::read_to_string(sandbox.registry_path()).expect("read the registry"),
        before
    );
}
