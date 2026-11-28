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
//!
//! The mock answers step 1 with whatever root and name a test gives it
//! and judges neither, so a test can hand the runner an answer a
//! well-behaved driver would have refused.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use async_trait::async_trait;
use bookrack_config::{
    LibraryKind, MANIFEST_FILENAME, ROOT_CONFIG_NAME, new_manifest, write_manifest,
};
use bookrack_runtime::library_create::CreateRefusal;
use bookrack_runtime::wizard::{
    DataRootChoice, DataRootHint, FinalizeSummary, LibraryNameHint, MountOutcome, OllamaStep,
    PdfiumChoice, PdfiumInstallOutcome, PdfiumReport, RegisterSummary, SmokeOutcome, Wizard,
    WizardDriver, WizardError, WizardOpts,
};
use bookrack_test_support::{ProcessEnv, Sandbox, process_env};
use eyre::Result;

/// Runs during the smoke step, between the judgement of step 1 and the
/// writes of step 5.
type SmokeHook = Box<dyn Fn() + Send + Sync>;

#[derive(Default)]
struct MockDriver {
    visited: Mutex<Vec<&'static str>>,
    data_root: PathBuf,
    /// The name the mock answers the name question with.
    name: String,
    /// Answer step 1 with a registration of `data_root` rather than a
    /// root to create.
    register: bool,
    registered: Mutex<Option<(String, PathBuf, MountOutcome)>>,
    /// The directory name the runner offered for the name question.
    suggested: Mutex<Option<String>>,
    during_smoke: Option<SmokeHook>,
}

impl MockDriver {
    /// A driver that creates a library named `name` at `data_root`.
    fn creating(data_root: &Path, name: &str) -> MockDriver {
        MockDriver {
            data_root: data_root.to_path_buf(),
            name: name.to_string(),
            ..Default::default()
        }
    }

    fn visited(&self) -> Vec<&'static str> {
        self.visited.lock().unwrap().clone()
    }
}

/// Wizard options that skip the smoke run.
fn no_smoke() -> WizardOpts {
    WizardOpts {
        no_smoke: true,
        ..Default::default()
    }
}

/// Nothing a run writes is under `root`: no skeleton, no manifest.
fn assert_root_untouched(root: &Path) {
    for sub in ["sources", "books", "logs", "audit-rules", MANIFEST_FILENAME] {
        assert!(!root.join(sub).exists(), "the run created {sub}");
    }
}

fn registry_text(sandbox: &Sandbox) -> String {
    std::fs::read_to_string(sandbox.registry_path()).unwrap_or_default()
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
    async fn step_library_name(&self, hint: &LibraryNameHint<'_>) -> Result<String> {
        self.visited.lock().unwrap().push("library_name");
        *self.suggested.lock().unwrap() = hint.suggested.map(str::to_string);
        Ok(self.name.clone())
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
        if let Some(hook) = &self.during_smoke {
            hook();
        }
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
    let driver = MockDriver::creating(dir.path(), "fresh");
    // no_smoke=true so the test never ingests; step_smoke still fires
    // with SmokeOutcome::Skipped.
    Wizard::run(&driver, no_smoke()).await.unwrap();
    assert_eq!(
        driver.visited(),
        vec![
            "data_root",
            "library_name",
            "pdfium",
            "ollama",
            "smoke",
            "finalize"
        ]
    );
}

#[tokio::test]
async fn finalize_writes_config_and_skeleton() {
    process_env(ProcessEnv::isolated());
    let dir = tempfile::tempdir().unwrap();
    let driver = MockDriver::creating(dir.path(), "fresh");
    Wizard::run(&driver, no_smoke()).await.unwrap();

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
    let before = sandbox.write_registry_entries(&[("stick", other.as_path())]);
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

/// The manifest's name breaks the library-name rule: the run is refused
/// with the alias command as its way out, and nothing is registered.
#[tokio::test]
async fn a_manifest_name_that_breaks_the_rule_refuses_the_registration() {
    let sandbox = process_env(ProcessEnv::isolated());
    let before = sandbox.write_registry("");
    let root = sandbox.data_root("portable-library");
    write_manifest(&root, &new_manifest("my stick", LibraryKind::Prod, None)).expect("manifest");
    let driver = MockDriver {
        data_root: root.clone(),
        register: true,
        ..Default::default()
    };

    let err = Wizard::run(&driver, WizardOpts::default())
        .await
        .expect_err("a name that breaks the rule must refuse");

    let refusal = err
        .downcast_ref::<WizardError>()
        .unwrap_or_else(|| panic!("the refusal is typed: {err:#}"));
    assert!(
        matches!(refusal, WizardError::PortableNameInvalid { name, .. } if name == "my stick"),
        "{refusal:?}"
    );
    let problem = bookrack_core::Explain::explain(refusal);
    assert!(
        problem
            .data
            .detail
            .unwrap_or_default()
            .contains(bookrack_config::LIBRARY_NAME_RULE)
    );
    let hint = problem.data.hint.unwrap_or_default();
    assert!(
        hint.contains(&format!(
            "bookrack libraries register {} --name <alias>",
            root.display()
        )),
        "{hint}"
    );
    assert_eq!(
        std::fs::read_to_string(&before).expect("read the registry"),
        ""
    );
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
    let before = sandbox.write_registry_entries(&[("original", original.as_path())]);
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
    assert!(
        hint.contains(&format!(
            "bookrack libraries add original {} --repoint",
            copy.display()
        )),
        "{hint}"
    );
    assert!(hint.contains("--new-uuid"), "{hint}");
    assert_eq!(
        std::fs::read_to_string(sandbox.registry_path()).expect("read the registry"),
        before
    );
}

/// The library beside the binary is already registered, under another
/// name than its manifest's: it is that library, so the refusal names
/// it and offers neither a move nor a re-minted identity, and the
/// registry and the manifest are left as they were.
#[tokio::test]
async fn a_root_registered_under_another_name_refuses_the_registration_naming_it() {
    let sandbox = process_env(ProcessEnv::isolated());
    let root = sandbox.data_root("portable-library");
    write_manifest(&root, &new_manifest("stick", LibraryKind::Prod, None)).expect("manifest");
    let manifest_path = root.join(bookrack_config::MANIFEST_FILENAME);
    let manifest_before = std::fs::read(&manifest_path).expect("read the manifest");
    let before = sandbox.write_registry_entries(&[("original", root.as_path())]);
    let before = std::fs::read_to_string(&before).expect("read the registry");
    let driver = MockDriver {
        data_root: root.clone(),
        register: true,
        ..Default::default()
    };

    let err = Wizard::run(&driver, WizardOpts::default())
        .await
        .expect_err("a registered root must refuse a second name");

    let refusal = err
        .downcast_ref::<WizardError>()
        .unwrap_or_else(|| panic!("the refusal is typed: {err:#}"));
    let problem = bookrack_core::Explain::explain(refusal);
    assert!(
        problem
            .summary
            .contains("is already registered as \"original\""),
        "{problem:?}"
    );
    let hint = problem.data.hint.unwrap_or_default();
    assert!(hint.contains("--library original"), "{hint}");
    assert!(
        !hint.contains("--repoint") && !hint.contains("--new-uuid"),
        "a registered root is neither moved nor copied: {hint}"
    );
    assert_eq!(
        std::fs::read_to_string(sandbox.registry_path()).expect("read the registry"),
        before
    );
    assert_eq!(
        std::fs::read(&manifest_path).expect("read the manifest"),
        manifest_before
    );
}

/// The library is registered, and its manifest named, under the name
/// the name question settles; the question is offered the data root's
/// directory name.
#[tokio::test]
async fn the_library_is_registered_under_the_name_step_one_settles() {
    let sandbox = process_env(ProcessEnv::isolated());
    let root = sandbox.data_root("shelf");
    let driver = MockDriver::creating(&root, "novels");

    Wizard::run(&driver, no_smoke())
        .await
        .expect("the run succeeds");

    assert_eq!(driver.suggested.lock().unwrap().as_deref(), Some("shelf"));
    let manifest = bookrack_config::load_manifest(&root)
        .expect("read the manifest")
        .expect("the run writes a manifest");
    assert_eq!(manifest.name, "novels");
    let entry = bookrack_config::find_library(&sandbox.registry_path(), "novels")
        .expect("read the registry")
        .unwrap_or_else(|| panic!("no entry named novels: {}", registry_text(sandbox)));
    assert_eq!(entry.data_dir, root);
    assert_eq!(entry.uuid.as_deref(), Some(manifest.uuid.as_str()));
    assert!(
        entry.mount_at_start,
        "a new library mounts at the next start"
    );
}

/// A host with no registry location is refused before the first
/// question: the run would have nowhere to record the library.
#[tokio::test]
async fn a_host_with_no_registry_location_is_refused_before_the_first_question() {
    let sandbox = process_env(ProcessEnv::isolated());
    let root = sandbox.data_root("shelf");
    let driver = MockDriver::creating(&root, "shelf");

    let err = Wizard::run_with_registry(&driver, no_smoke(), None)
        .await
        .expect_err("nowhere to register");

    assert!(
        matches!(
            err.downcast_ref::<WizardError>(),
            Some(WizardError::NoRegistryLocation)
        ),
        "{err:#}"
    );
    assert!(driver.visited().is_empty(), "{:?}", driver.visited());
    assert_root_untouched(&root);
}

/// The runner judges the name a driver returns, so a driver that skips
/// the judgement cannot carry a taken or ill-formed name past step 1.
#[tokio::test]
async fn a_name_the_driver_did_not_judge_is_refused_before_the_probes() {
    let sandbox = process_env(ProcessEnv::isolated());
    let other = sandbox.data_root("other");
    sandbox.write_registry_entries(&[("novels", other.as_path())]);
    let before = registry_text(sandbox);
    for (name, taken) in [("novels", true), ("my lib", false)] {
        let root = sandbox.data_root("shelf");
        let driver = MockDriver::creating(&root, name);

        let err = Wizard::run(&driver, no_smoke())
            .await
            .expect_err("the runner judges the name");

        let refusal = err
            .downcast_ref::<WizardError>()
            .unwrap_or_else(|| panic!("the refusal is typed: {err:#}"));
        if taken {
            assert!(
                matches!(
                    refusal,
                    WizardError::Refused {
                        refusal: CreateRefusal::NameTaken { .. },
                        ..
                    }
                ),
                "{refusal:?}"
            );
        } else {
            assert!(
                matches!(
                    refusal,
                    WizardError::Refused {
                        refusal: CreateRefusal::InvalidName { .. },
                        ..
                    }
                ),
                "{refusal:?}"
            );
        }
        assert_eq!(driver.visited(), vec!["data_root", "library_name"]);
        assert_root_untouched(&root);
        assert_eq!(registry_text(sandbox), before);
    }
}

/// The runner judges the root a driver returns, so a driver that skips
/// the judgement cannot carry a root holding a library past step 1.
#[tokio::test]
async fn a_root_the_driver_did_not_judge_is_refused_before_the_name_question() {
    let sandbox = process_env(ProcessEnv::isolated());
    let root = sandbox.data_root("shelf");
    let manifest = new_manifest("shelf", LibraryKind::Prod, None);
    write_manifest(&root, &manifest).expect("write manifest");
    let driver = MockDriver::creating(&root, "shelf");

    let err = Wizard::run(&driver, no_smoke())
        .await
        .expect_err("the runner judges the root");

    assert!(
        matches!(
            err.downcast_ref::<WizardError>(),
            Some(WizardError::Refused {
                refusal: CreateRefusal::InUse { .. },
                ..
            })
        ),
        "{err:#}"
    );
    assert_eq!(driver.visited(), vec!["data_root"]);
    assert_eq!(
        bookrack_config::load_manifest(&root)
            .expect("read")
            .expect("kept")
            .uuid,
        manifest.uuid
    );
    assert!(
        bookrack_config::find_library(&sandbox.registry_path(), "shelf")
            .expect("read the registry")
            .is_none()
    );
}

/// The name is judged again before the writes: one another command
/// registers while the probes run is refused, and the root is left
/// without a skeleton or a manifest.
#[tokio::test]
async fn a_name_registered_during_the_probes_is_refused_before_the_writes() {
    let sandbox = process_env(ProcessEnv::isolated());
    let root = sandbox.data_root("shelf");
    let other = sandbox.data_root("other");
    let registry = sandbox.registry_path();
    let driver = MockDriver {
        during_smoke: Some(Box::new(move || {
            bookrack_test_support::register_root(&registry, "shelf", &other);
        })),
        ..MockDriver::creating(&root, "shelf")
    };

    let err = Wizard::run(&driver, no_smoke())
        .await
        .expect_err("the name went to another root");

    assert!(
        matches!(
            err.downcast_ref::<WizardError>(),
            Some(WizardError::Refused {
                refusal: CreateRefusal::NameTaken { .. },
                ..
            })
        ),
        "{err:#}"
    );
    assert_eq!(
        driver.visited(),
        vec!["data_root", "library_name", "pdfium", "ollama", "smoke"]
    );
    assert_root_untouched(&root);
}
