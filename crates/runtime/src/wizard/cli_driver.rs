// SPDX-License-Identifier: Apache-2.0

//! Terminal implementation of [`WizardDriver`].
//!
//! Reads stdin for prompts, writes progress to stdout, errors to
//! stderr. Owns every operator-facing string of the wizard except the
//! first-run sequence on the closing screen, which
//! [`bookrack_cli_grammar::first_step_lines`] renders for every surface
//! that offers it; the runner hands over structured reports only.
//!
//! Every one of those strings goes through [`Console`], so what the
//! operator reads is what a test reads. Writing to the process streams
//! directly from a step would put that claim back out of reach.

use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};

use bookrack_cli_grammar::{first_step_lines_for, next_step_lines_for};
use bookrack_config::{LibraryEntry, validate_library_name};
use bookrack_core::Explain;
use eyre::{Context, Result};

use super::runner::{judge_library_name, judge_new_root};
use super::{
    DataRootChoice, DataRootHint, FinalizeSummary, LibraryNameHint, MountOutcome, OllamaStep,
    PdfiumChoice, PdfiumInstallOutcome, PdfiumReport, RegisterSummary, SmokeOutcome, WizardDriver,
    WizardError,
};
use crate::backend_probe::EmbedBackendState;

/// Terminal I/O the driver needs, injected so the operator-facing
/// strings can be asserted without a TTY.
pub(super) trait Console: Send + Sync {
    /// Progress the operator reads as the run proceeds.
    fn line(&self, text: &str);
    /// A warning or a failure: the same text, on the error stream.
    fn warn(&self, text: &str);
    /// Render a prompt and read one trimmed answer.
    fn prompt(&self, prompt: &str) -> Result<String>;
}

/// The real terminal: stdout for progress, stderr for warnings, stdin
/// for answers.
struct TerminalConsole;

impl Console for TerminalConsole {
    fn line(&self, text: &str) {
        println!("{text}");
    }

    fn warn(&self, text: &str) {
        eprintln!("{text}");
    }

    fn prompt(&self, prompt: &str) -> Result<String> {
        print!("{prompt}");
        std::io::stdout().flush().context("flush stdout")?;
        let stdin = std::io::stdin();
        let mut buf = String::new();
        stdin.lock().read_line(&mut buf).context("read line")?;
        Ok(buf.trim().to_string())
    }
}

pub struct CliWizardDriver {
    /// Mirrors `WizardOpts::non_interactive`: suppresses every prompt
    /// this driver would otherwise issue after step 1.
    non_interactive: bool,
    console: Box<dyn Console>,
}

/// How many times each question of step 1 asks before it gives up. A
/// refused path or name is usually a typo, and retyping it beats
/// rerunning the whole wizard; an unbounded loop would spin against a
/// stdin already at end of file.
// setting: internal -- how many tries one prompt allows, not a value to tune
const MAX_STEP_ONE_ATTEMPTS: usize = 3;

impl CliWizardDriver {
    /// Drive the wizard against the process's own terminal.
    pub fn terminal(non_interactive: bool) -> Self {
        Self {
            non_interactive,
            console: Box::new(TerminalConsole),
        }
    }

    /// Ask the data-root question once and judge the answer. An empty
    /// answer takes `offered`; anything else is resolved against the
    /// working directory. Renders nothing on success — the caller
    /// echoes the choice, so a refused root never gets a `Using` line.
    fn answer_data_root(
        &self,
        question: &str,
        offered: Option<&PathBuf>,
        registered: &[LibraryEntry],
    ) -> Result<PathBuf> {
        let typed = self.console.prompt(question)?;
        let chosen = if typed.is_empty() {
            offered.cloned().ok_or(WizardError::NoDefaultDataRoot)?
        } else {
            PathBuf::from(typed)
        };
        let abs = absolutise(&chosen)?;
        judge_new_root(&abs, registered)?;
        Ok(abs)
    }

    /// Ask the name question once. An empty answer takes `offered`, the
    /// data root's directory name; the bool says the name came from it.
    fn answer_library_name(
        &self,
        question: &str,
        offered: Option<&str>,
        data_root: &Path,
    ) -> Result<(String, bool)> {
        let typed = self.console.prompt(question)?;
        if !typed.is_empty() {
            return Ok((typed, false));
        }
        let offered = offered.ok_or_else(|| WizardError::LibraryNameRequired {
            root: data_root.to_path_buf(),
        })?;
        Ok((offered.to_string(), true))
    }
}

#[async_trait::async_trait]
impl WizardDriver for CliWizardDriver {
    /// Step 1: pick the data root.
    ///
    /// In interactive mode this is the only prompt the wizard issues
    /// for a new library. It carries a Press-Enter default: an existing
    /// portable layout beside the running binary when there is one,
    /// otherwise the platform's suggested root. Only a host whose data
    /// directory cannot be located leaves the prompt without one, and
    /// there an empty answer is the one remaining way to fail.
    /// Validation runs before the choice is echoed, so a refused root
    /// never renders a `Using` line.
    ///
    /// A portable layout that already carries a library's manifest is
    /// offered for registration first; accepting ends the question.
    /// Declined, it is no longer the default: the root it names holds a
    /// library already, and the question goes on as for a host without
    /// one. `--data-dir` and `--non-interactive` never see the offer.
    async fn step_data_root(&self, hint: DataRootHint) -> Result<DataRootChoice> {
        let console = &*self.console;
        print_intro(console);
        console.line("[1/5] Data root");
        if let Some(path) = &hint.data_dir {
            let abs = absolutise(path)?;
            judge_new_root(&abs, &hint.registered)?;
            console.line(&format!("      Using {}", abs.display()));
            return Ok(DataRootChoice::Create(abs));
        }
        if hint.non_interactive {
            return Err(WizardError::DataRootRequired.into());
        }
        if let Some(portable) = &hint.portable
            && let Some(manifest) = &portable.manifest
        {
            console.line(&format!(
                "      Library \"{}\" is already set up at {}.",
                manifest.name,
                portable.path.display()
            ));
            let answer = console.prompt("      Register it and finish? [Y/n]: ")?;
            if answer.is_empty()
                || answer.eq_ignore_ascii_case("y")
                || answer.eq_ignore_ascii_case("yes")
            {
                return Ok(DataRootChoice::RegisterPortable(portable.path.clone()));
            }
        }
        // A discovered layout outranks a suggested one: something is
        // already there, and defaulting past it would strand it. One
        // that holds a library was just offered as itself.
        let portable = hint
            .portable
            .as_ref()
            .filter(|portable| portable.manifest.is_none())
            .map(|portable| &portable.path);
        let offered = portable.or(hint.default_root.as_ref());
        let question = match (portable, &hint.default_root) {
            (Some(portable), _) => {
                console.line(&format!(
                    "      Portable layout detected at {}.",
                    portable.display()
                ));
                "      Press Enter to use it, or type another path: ".to_string()
            }
            (None, Some(default_root)) => format!(
                "      Press Enter to use {}, or type another path: ",
                default_root.display()
            ),
            (None, None) => "      Where should books, indexes, and logs live? Path: ".to_string(),
        };
        let mut attempt = 1;
        loop {
            match self.answer_data_root(&question, offered, &hint.registered) {
                Ok(abs) => {
                    console.line(&format!("      Using {}", abs.display()));
                    return Ok(DataRootChoice::Create(abs));
                }
                // The last reason stands as the failure: re-asking is a
                // convenience, and running out of tries must not reword
                // what was wrong with the final answer.
                Err(e) if attempt >= MAX_STEP_ONE_ATTEMPTS => return Err(e),
                Err(e) => {
                    warn_refusal(console, &e);
                    attempt += 1;
                }
            }
        }
    }

    /// Step 1, second half: name the library.
    ///
    /// `--name` is taken as given, and a run without prompts takes the
    /// data root's directory name; either is judged once and a refusal
    /// ends the run. An interactive run asks, offering the directory
    /// name on Enter when it keeps to the name rule, and re-asks a
    /// refused answer like the root question does.
    async fn step_library_name(&self, hint: &LibraryNameHint<'_>) -> Result<String> {
        let console = &*self.console;
        let settled = |name: &str, derived: bool| -> Result<String> {
            judge_library_name(name, derived, hint.registered)?;
            console.line(&format!("      Naming it \"{name}\""));
            Ok(name.to_string())
        };
        if let Some(name) = hint.name {
            return settled(name, false);
        }
        if hint.non_interactive {
            let name = hint
                .suggested
                .ok_or_else(|| WizardError::LibraryNameRequired {
                    root: hint.data_root.to_path_buf(),
                })?;
            return settled(name, true);
        }
        let offered = hint
            .suggested
            .filter(|name| validate_library_name(name).is_ok());
        let question = match offered {
            Some(name) => {
                format!("      Press Enter to name it \"{name}\", or type another name: ")
            }
            None => "      Name the library: ".to_string(),
        };
        let mut attempt = 1;
        loop {
            let answer = self
                .answer_library_name(&question, offered, hint.data_root)
                .and_then(|(name, derived)| settled(&name, derived));
            match answer {
                Ok(name) => return Ok(name),
                Err(e) if attempt >= MAX_STEP_ONE_ATTEMPTS => return Err(e),
                Err(e) => {
                    warn_refusal(console, &e);
                    attempt += 1;
                }
            }
        }
    }

    /// The close of a run that registered the library beside the
    /// binary: what was written, whether it is served, then the
    /// closing hints.
    async fn step_registered(&self, summary: &RegisterSummary) -> Result<()> {
        let console = &*self.console;
        console.line(&format!(
            "      Registered \"{}\" in {}",
            summary.name,
            summary.registry.display()
        ));
        print_mount(console, &summary.name, &summary.mount);
        print_success(console, &summary.data_root, &summary.name, &summary.mount);
        Ok(())
    }

    /// Step 2: report the PDFium search. Warn-only: ingest of EPUB and
    /// TXT works without PDFium; only the PDF adapter needs it. A miss
    /// lists every directory the loader would check; when a pinned
    /// binary exists for this platform, an interactive run offers to
    /// download it on the spot.
    async fn step_pdfium(&self, report: &PdfiumReport) -> Result<PdfiumChoice> {
        let console = &*self.console;
        console.line("[2/5] PDFium native library");
        if let Some(path) = &report.found {
            console.line(&format!("      Found {}", path.display()));
            return Ok(PdfiumChoice::Continue);
        }
        let filename = report.filename;
        console.line(&format!("      WARN: {filename} not found. Searched:"));
        for dir in &report.probed {
            console.line(&format!("            {}", dir.display()));
        }
        if report.installable && !self.non_interactive {
            let answer = console.prompt("      Download the pinned PDFium build now? [Y/n]: ")?;
            if answer.is_empty() || answer.eq_ignore_ascii_case("y") {
                console.line("      Downloading ...");
                return Ok(PdfiumChoice::Install);
            }
        }
        console.line(
            "            Run `bookrack setup pdfium` later. PDF ingest will fail \
             until the library is present; EPUB and TXT still work.",
        );
        Ok(PdfiumChoice::Continue)
    }

    /// Step 2b: report the download outcome. Warn-only either way; a
    /// failed install degrades PDF ingest, nothing else.
    async fn step_pdfium_install(&self, outcome: &PdfiumInstallOutcome) -> Result<()> {
        let console = &*self.console;
        match outcome {
            PdfiumInstallOutcome::Installed(path) => {
                console.line(&format!("      Installed {}", path.display()));
            }
            PdfiumInstallOutcome::Failed(reason) => {
                console.warn(&format!("      WARN: PDFium install failed: {reason}"));
                console.warn(
                    "            Run `bookrack setup pdfium` to retry. \
                     PDF ingest will fail until the library is present; EPUB \
                     and TXT still work.",
                );
            }
        }
        Ok(())
    }

    /// Step 3: report the Ollama probe. Unreachable daemon or a
    /// missing embed model aborts the wizard with a remediation hint.
    async fn step_ollama(&self, step: &OllamaStep<'_>) -> Result<()> {
        let console = &*self.console;
        let url = step.url;
        let embed_model = step.embed_model;
        console.line("[3/5] Ollama daemon");
        console.line(&format!("      Probing {url} ..."));
        match step.backend {
            EmbedBackendState::Ready { models } => {
                console.line(&format!(
                    "      OK ({} model(s) pulled, {embed_model} present)",
                    models.len(),
                ));
                Ok(())
            }
            // The FAIL line is this step's status; the remedy is the
            // error's hint, which the CLI reporter prints once.
            other => {
                let refusal = WizardError::EmbedBackend(other.clone());
                console.warn(&format!("      FAIL: {refusal}"));
                Err(refusal.into())
            }
        }
    }

    /// Step 4: report the smoke outcome. A zero-hit search aborts —
    /// the embed or search pipeline is broken end-to-end.
    async fn step_smoke(&self, outcome: &SmokeOutcome) -> Result<()> {
        let console = &*self.console;
        console.line("[4/5] End-to-end probe");
        match outcome {
            SmokeOutcome::Skipped => {
                console.line("      Skipped (--no-smoke).");
            }
            SmokeOutcome::Ran(report) => {
                console.line("      Ingesting a synthetic fixture through Ollama -> LanceDB ...");
                console.line(&format!(
                    "      Ingested {} chunk(s); querying for marker ...",
                    report.chunks_written,
                ));
                if report.hits == 0 {
                    let marker = report.marker_query;
                    eyre::bail!(
                        "smoke search returned no hits for `{marker}` -- the embed or search pipeline is broken"
                    );
                }
                console.line(&format!(
                    "      OK ({} hit(s) on the marker token)",
                    report.hits
                ));
            }
        }
        Ok(())
    }

    /// Step 5: report what finalize wrote, then the closing hints.
    async fn step_finalize(&self, summary: &FinalizeSummary) -> Result<()> {
        let console = &*self.console;
        console.line("[5/5] Finalizing");
        console.line(&format!(
            "      Created {} (sources, books, logs, audit-rules)",
            summary.data_root.display()
        ));
        console.line(&format!("      Wrote {}", summary.manifest_path.display()));
        console.line(&format!(
            "      Registered \"{}\" in {}",
            summary.name,
            summary.registry.display()
        ));
        print_mount(console, &summary.name, &summary.mount);
        print_success(console, &summary.data_root, &summary.name, &summary.mount);
        Ok(())
    }
}

fn print_intro(console: &dyn Console) {
    console.line("bookrack init: a five-step setup wizard.");
    console.line("");
}

/// Say whether a running daemon serves `library`, and how to bring it
/// in when the daemon did not mount it.
fn print_mount(console: &dyn Console, library: &str, mount: &MountOutcome) {
    match mount {
        MountOutcome::Mounted => {
            console.line("      The running daemon serves it now.");
        }
        MountOutcome::NotRunning => {
            console.line("      The daemon is not running; it serves the library once started.");
        }
        MountOutcome::Failed(reason) => {
            console.warn(&format!(
                "      WARN: the running daemon did not mount it: {reason}"
            ));
            console.warn(&format!(
                "            Run `bookrack libraries mount {library}` to try again."
            ));
        }
    }
}

/// The closing hints. With no daemon running they start from starting
/// one; with one running, from the steps that act on the library.
fn print_success(console: &dyn Console, data_root: &Path, library: &str, mount: &MountOutcome) {
    console.line("");
    console.line("bookrack is ready.");
    console.line("");
    console.line(&format!("Data root: {}", data_root.display()));
    console.line("");
    console.line("Next:");
    let lines = match mount {
        MountOutcome::NotRunning => first_step_lines_for(library),
        MountOutcome::Mounted | MountOutcome::Failed(_) => next_step_lines_for(library),
    };
    for line in lines {
        console.line(&line);
    }
}

/// Print a refused answer the way the CLI reporter would, minus the
/// detail: the summary, then the hint when the refusal is typed. An
/// untyped failure prints as it renders.
fn warn_refusal(console: &dyn Console, err: &eyre::Report) {
    match err.downcast_ref::<WizardError>() {
        Some(refusal) => {
            console.warn(&format!("      {refusal}"));
            if let Some(hint) = refusal.explain().data.hint {
                console.warn(&format!("      hint: {hint}"));
            }
        }
        None => console.warn(&format!("      {err}")),
    }
}

/// Resolve a user-typed path against the current working directory.
/// Relative paths are common in interactive use; the wizard records the
/// absolute form so a later `bookrack` invocation from another
/// directory still finds the same root.
fn absolutise(p: &Path) -> Result<PathBuf> {
    if p.is_absolute() {
        return Ok(p.to_path_buf());
    }
    let cwd = std::env::current_dir().context("read current working directory")?;
    Ok(cwd.join(p))
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    use super::super::PortableLayout;
    use super::*;
    use crate::library_create::CreateRefusal;

    /// Answers the scripted console hands back, and everything the
    /// driver rendered, in order.
    #[derive(Default)]
    struct Script {
        answers: Mutex<VecDeque<String>>,
        captured: Mutex<Vec<String>>,
    }

    impl Script {
        fn with_answers<const N: usize>(answers: [&str; N]) -> Arc<Self> {
            Arc::new(Self {
                answers: Mutex::new(answers.iter().map(|a| a.to_string()).collect()),
                captured: Mutex::new(Vec::new()),
            })
        }

        fn captured(&self) -> Vec<String> {
            self.captured.lock().expect("captured").clone()
        }

        fn answers_left(&self) -> usize {
            self.answers.lock().expect("answers").len()
        }

        /// How many rendered lines contain `needle`. Counting rather
        /// than testing presence is what tells a re-ask from a single
        /// question.
        fn times_rendered(&self, needle: &str) -> usize {
            self.captured()
                .iter()
                .filter(|line| line.contains(needle))
                .count()
        }
    }

    /// A console driven by a [`Script`]. Running out of answers is an
    /// error rather than a block: a driver that re-asks without a bound
    /// then fails the test instead of hanging it.
    struct ScriptedConsole(Arc<Script>);

    impl Console for ScriptedConsole {
        fn line(&self, text: &str) {
            self.0.captured.lock().expect("captured").push(text.into());
        }

        fn warn(&self, text: &str) {
            self.0.captured.lock().expect("captured").push(text.into());
        }

        fn prompt(&self, prompt: &str) -> Result<String> {
            self.0
                .captured
                .lock()
                .expect("captured")
                .push(prompt.into());
            self.0
                .answers
                .lock()
                .expect("answers")
                .pop_front()
                .ok_or_else(|| eyre::eyre!("the script ran out of answers"))
        }
    }

    fn scripted_driver(script: &Arc<Script>) -> CliWizardDriver {
        CliWizardDriver {
            non_interactive: false,
            console: Box::new(ScriptedConsole(Arc::clone(script))),
        }
    }

    /// A hint with neither `--data-dir` nor a portable layout: the
    /// shape of a first run on a host that has no bookrack yet.
    fn interactive_hint(default_root: Option<&str>) -> DataRootHint {
        DataRootHint {
            portable: None,
            default_root: default_root.map(PathBuf::from),
            data_dir: None,
            non_interactive: false,
            registered: Vec::new(),
        }
    }

    #[tokio::test]
    async fn first_question_offers_the_platform_default_on_enter() {
        let script = Script::with_answers([""]);
        let driver = scripted_driver(&script);
        let expected = PathBuf::from("/opt/state/bookrack/library");

        let chosen = driver
            .step_data_root(interactive_hint(Some("/opt/state/bookrack/library")))
            .await
            .expect("pressing Enter takes the offered default");

        assert_eq!(chosen, DataRootChoice::Create(expected.clone()));
        assert_eq!(
            script.times_rendered("/opt/state/bookrack/library"),
            2,
            "the prompt must name the default, and the choice must be \
             echoed: {:?}",
            script.captured()
        );
        // The guard is the oracle for the offer: whatever the driver
        // hands back on Enter has to be a root the wizard would accept.
        judge_new_root(&expected, &[]).expect("the offered default must pass the data-root guard");
    }

    /// A portable layout already holds data; the suggested root holds
    /// nothing. Defaulting past the former would strand it.
    #[tokio::test]
    async fn a_portable_layout_outranks_the_platform_default() {
        let script = Script::with_answers([""]);
        let driver = scripted_driver(&script);
        let portable = PathBuf::from("/media/stick/bookrack/bookrack-data");
        let hint = DataRootHint {
            portable: Some(PortableLayout {
                path: portable.clone(),
                manifest: None,
            }),
            ..interactive_hint(Some("/opt/state/bookrack/library"))
        };

        let chosen = driver.step_data_root(hint).await.expect("Enter");

        assert_eq!(chosen, DataRootChoice::Create(portable));
        assert_eq!(
            script.times_rendered("/opt/state/bookrack/library"),
            0,
            "the suggested root must not be mentioned: {:?}",
            script.captured()
        );
    }

    /// A portable layout that carries a manifest, as step 1 finds a
    /// library already built beside the binary.
    fn portable_library(path: &str, name: &str) -> PortableLayout {
        PortableLayout {
            path: PathBuf::from(path),
            manifest: Some(bookrack_config::new_manifest(
                name,
                bookrack_config::LibraryKind::Prod,
                None,
            )),
        }
    }

    /// A library already built beside the binary is offered for
    /// registration, by the name its manifest carries, and accepting
    /// ends the question: no root is asked for and none is echoed.
    #[tokio::test]
    async fn a_library_beside_the_binary_is_offered_for_registration() {
        let script = Script::with_answers([""]);
        let driver = scripted_driver(&script);
        let hint = DataRootHint {
            portable: Some(portable_library("/media/stick/bookrack-data", "stick")),
            ..interactive_hint(Some("/opt/state/bookrack/library"))
        };

        let chosen = driver.step_data_root(hint).await.expect("Enter accepts");

        assert_eq!(
            chosen,
            DataRootChoice::RegisterPortable(PathBuf::from("/media/stick/bookrack-data"))
        );
        assert_eq!(
            script.times_rendered("\"stick\""),
            1,
            "the offer names the library: {:?}",
            script.captured()
        );
        assert_eq!(
            script.times_rendered("Press Enter to use"),
            0,
            "an accepted registration asks for no root: {:?}",
            script.captured()
        );
        assert_eq!(script.answers_left(), 0);
    }

    /// Declining the registration goes on to the root question, and the
    /// layout that holds a library is not its default: Enter takes the
    /// platform's suggested root instead.
    #[tokio::test]
    async fn a_declined_registration_asks_for_a_root_without_offering_the_library() {
        let script = Script::with_answers(["n", ""]);
        let driver = scripted_driver(&script);
        let hint = DataRootHint {
            portable: Some(portable_library("/media/stick/bookrack-data", "stick")),
            ..interactive_hint(Some("/opt/state/bookrack/library"))
        };

        let chosen = driver.step_data_root(hint).await.expect("Enter");

        assert_eq!(
            chosen,
            DataRootChoice::Create(PathBuf::from("/opt/state/bookrack/library"))
        );
        assert_eq!(
            script.times_rendered("Portable layout detected"),
            0,
            "the declined library must not come back as the default: {:?}",
            script.captured()
        );
    }

    /// A run without prompts has no one to offer the registration to:
    /// `--data-dir` naming the layout is a root like any other, judged
    /// by the same guard.
    #[tokio::test]
    async fn a_non_interactive_run_is_never_offered_the_registration() {
        let script = Script::with_answers([]);
        let driver = CliWizardDriver {
            non_interactive: true,
            console: Box::new(ScriptedConsole(Arc::clone(&script))),
        };
        let layout = tempfile::tempdir().expect("tempdir");
        let hint = DataRootHint {
            portable: Some(PortableLayout {
                path: layout.path().to_path_buf(),
                manifest: portable_library("/unused", "stick").manifest,
            }),
            default_root: None,
            data_dir: Some(layout.path().to_path_buf()),
            non_interactive: true,
            registered: Vec::new(),
        };

        let chosen = driver.step_data_root(hint).await.expect("--data-dir");

        assert_eq!(chosen, DataRootChoice::Create(layout.path().to_path_buf()));
        assert_eq!(
            script.times_rendered("Register it"),
            0,
            "no offer without a prompt: {:?}",
            script.captured()
        );
    }

    /// What a registration run closes with: where the entry went,
    /// whether it is served, and the steps left. A daemon that is
    /// running, whether or not it mounted the library, is not offered
    /// as a step.
    #[tokio::test]
    async fn the_registration_close_says_where_the_entry_went_and_whether_it_is_served() {
        let all = [
            "bookrack run",
            "bookrack ingest --library stick /path/to/book.epub",
            "bookrack search --library stick \"your question\"",
        ];
        for (mount, says, offered) in [
            (MountOutcome::Mounted, "serves it now", &all[1..]),
            (MountOutcome::NotRunning, "once started", &all[..]),
            (
                MountOutcome::Failed("root is locked".to_string()),
                "libraries mount stick",
                &all[1..],
            ),
        ] {
            let script = Script::with_answers([]);
            let driver = scripted_driver(&script);
            driver
                .step_registered(&RegisterSummary {
                    name: "stick".to_string(),
                    data_root: PathBuf::from("/media/stick/bookrack-data"),
                    registry: PathBuf::from("/data/registry.toml"),
                    mount,
                })
                .await
                .expect("the close only reports");
            let captured = script.captured();
            assert!(
                captured
                    .iter()
                    .any(|l| l.contains("Registered \"stick\" in /data/registry.toml")),
                "{captured:?}"
            );
            assert!(captured.iter().any(|l| l.contains(says)), "{captured:?}");
            assert_eq!(offered_commands(&captured), offered, "{captured:?}");
        }
    }

    #[tokio::test]
    async fn a_typed_path_wins_over_the_offered_default() {
        let script = Script::with_answers(["/srv/books"]);
        let driver = scripted_driver(&script);

        let chosen = driver
            .step_data_root(interactive_hint(Some("/opt/state/bookrack/library")))
            .await
            .expect("a typed path");

        assert_eq!(chosen, DataRootChoice::Create(PathBuf::from("/srv/books")));
    }

    /// The only remaining way for an empty answer to fail: a host whose
    /// platform data directory could not be located at all.
    #[tokio::test]
    async fn an_empty_answer_fails_only_when_there_is_nothing_to_default_to() {
        // One answer per attempt: an empty answer is refused the same
        // way each round, and the bound is what ends the question.
        let script = Script::with_answers(["", "", ""]);
        let driver = scripted_driver(&script);

        let err = driver
            .step_data_root(interactive_hint(None))
            .await
            .expect_err("nothing to default to");

        let rendered = format!("{err}");
        assert!(
            rendered.contains("a data root path is required"),
            "unexpected reason: {rendered}"
        );
        assert_eq!(
            script.times_rendered("Press Enter"),
            0,
            "a prompt without a default must not offer one: {:?}",
            script.captured()
        );
    }

    /// A refused answer is re-asked with its way out in view: the
    /// summary says what was wrong, the hint says what to do, and the
    /// evidence between them stays with the reporter.
    #[tokio::test]
    async fn the_first_question_shows_the_hint_of_a_refused_path() {
        let populated = tempfile::tempdir().expect("tempdir");
        std::fs::write(populated.path().join("catalog.db"), b"fake").expect("seed catalog");
        let empty = tempfile::tempdir().expect("tempdir");
        let script = Script::with_answers([
            populated.path().to_str().expect("utf-8"),
            empty.path().to_str().expect("utf-8"),
        ]);
        let driver = scripted_driver(&script);

        let chosen = driver
            .step_data_root(interactive_hint(Some("/opt/state/bookrack/library")))
            .await
            .expect("the second answer is accepted");

        assert_eq!(chosen, DataRootChoice::Create(empty.path().to_path_buf()));
        let captured = script.captured();
        assert!(
            captured.iter().any(|l| l.trim_start().starts_with("hint:")
                && l.contains("bookrack libraries register")),
            "the refusal must carry its hint: {captured:?}"
        );
    }

    /// A refused path is usually a typo. Retyping it beats rerunning
    /// all five steps, which is what a bail from step 1 costs.
    #[tokio::test]
    async fn first_question_re_asks_after_a_refused_path() {
        let script = Script::with_answers([
            "/Applications/Bookrack.app/Contents/Resources/bookrack-data",
            "/srv/books",
        ]);
        let driver = scripted_driver(&script);

        let chosen = driver
            .step_data_root(interactive_hint(Some("/opt/state/bookrack/library")))
            .await
            .expect("the second answer is accepted");

        assert_eq!(chosen, DataRootChoice::Create(PathBuf::from("/srv/books")));
        assert_eq!(
            script.times_rendered("Press Enter to use"),
            2,
            "the question must be asked again: {:?}",
            script.captured()
        );
        assert_eq!(
            script.times_rendered("/Applications/Bookrack.app"),
            1,
            "the refusal must say why before re-asking: {:?}",
            script.captured()
        );
    }

    /// Bounded, so a driver reading a stdin already at end-of-file
    /// stops rather than spins, and the reason the operator is left
    /// with is the one from their last attempt.
    #[tokio::test]
    async fn the_first_question_gives_up_after_a_bounded_number_of_refusals() {
        let script = Script::with_answers([
            "/Applications/First.app/data",
            "/Applications/Second.app/data",
            "/Applications/Third.app/data",
            "/srv/books",
        ]);
        let driver = scripted_driver(&script);

        let err = driver
            .step_data_root(interactive_hint(Some("/opt/state/bookrack/library")))
            .await
            .expect_err("the bound is reached");

        let rendered = format!("{err}");
        assert!(
            rendered.contains("/Applications/Third.app"),
            "the last reason must be the one that stands: {rendered}"
        );
        assert_eq!(
            script.answers_left(),
            1,
            "a fourth answer must never be asked for"
        );
    }

    /// The guard judges the offered default too. Were the suggested
    /// root ever moved beside the running binary, on macOS that lands
    /// inside `Bookrack.app`, and the wizard must refuse it rather than
    /// quietly write a library that the next upgrade deletes.
    #[tokio::test]
    async fn an_offered_default_inside_a_bundle_is_refused_not_used() {
        let script = Script::with_answers(["", "", ""]);
        let driver = scripted_driver(&script);
        let inside = "/Applications/Bookrack.app/Contents/Resources/bookrack-data";

        let err = driver
            .step_data_root(interactive_hint(Some(inside)))
            .await
            .expect_err("a bundled default must be refused");

        let rendered = format!("{err}");
        assert!(
            rendered.contains("/Applications/Bookrack.app"),
            "unexpected reason: {rendered}"
        );
        assert_eq!(
            script.times_rendered("      Using "),
            0,
            "a refused root must not be echoed as chosen: {:?}",
            script.captured()
        );
    }

    /// A registry entry naming `name` at `root`.
    fn registered(name: &str, root: &str) -> LibraryEntry {
        LibraryEntry {
            name: name.to_string(),
            data_dir: PathBuf::from(root),
            kind: bookrack_config::LibraryKind::Prod,
            description: None,
            index_profile: None,
            created_at: None,
            uuid: None,
            mount_at_start: true,
        }
    }

    /// The name question for a library at `root`, with neither `--name`
    /// nor `--non-interactive`.
    fn name_hint<'a>(root: &'a Path, registered: &'a [LibraryEntry]) -> LibraryNameHint<'a> {
        LibraryNameHint {
            data_root: root,
            name: None,
            suggested: root.file_name().and_then(|n| n.to_str()),
            non_interactive: false,
            registered,
        }
    }

    #[tokio::test]
    async fn the_name_question_offers_the_directory_name_on_enter() {
        let script = Script::with_answers([""]);
        let driver = scripted_driver(&script);

        let name = driver
            .step_library_name(&name_hint(Path::new("/srv/shelf"), &[]))
            .await
            .expect("Enter takes the directory name");

        assert_eq!(name, "shelf");
        assert_eq!(
            script.times_rendered("\"shelf\""),
            2,
            "the prompt offers the name and the choice is echoed: {:?}",
            script.captured()
        );
    }

    #[tokio::test]
    async fn a_typed_name_wins_over_the_directory_name() {
        let script = Script::with_answers(["novels"]);
        let driver = scripted_driver(&script);

        let name = driver
            .step_library_name(&name_hint(Path::new("/srv/shelf"), &[]))
            .await
            .expect("a typed name");

        assert_eq!(name, "novels");
    }

    /// A taken name is refused with the entry it collides with, and the
    /// question is asked again rather than the run ended.
    #[tokio::test]
    async fn a_taken_name_is_re_asked_with_its_hint() {
        let script = Script::with_answers(["", "novels"]);
        let driver = scripted_driver(&script);
        let entries = [registered("shelf", "/srv/other")];

        let name = driver
            .step_library_name(&name_hint(Path::new("/srv/shelf"), &entries))
            .await
            .expect("the second answer is free");

        assert_eq!(name, "novels");
        let captured = script.captured();
        assert!(
            captured
                .iter()
                .any(|l| l.contains("the name \"shelf\" already registers another library")),
            "{captured:?}"
        );
        assert!(
            captured
                .iter()
                .any(|l| l.trim_start().starts_with("hint:") && l.contains("--name")),
            "{captured:?}"
        );
        assert_eq!(script.times_rendered("Press Enter to name it"), 2);
    }

    /// A directory name that cannot name a library is not offered: the
    /// question asks for one with no default, and an empty answer is
    /// refused.
    #[tokio::test]
    async fn a_directory_name_that_cannot_name_a_library_is_not_offered() {
        let script = Script::with_answers(["", "shelf"]);
        let driver = scripted_driver(&script);

        let name = driver
            .step_library_name(&name_hint(Path::new("/srv/.shelf"), &[]))
            .await
            .expect("the typed name");

        assert_eq!(name, "shelf");
        assert_eq!(
            script.times_rendered("Press Enter"),
            0,
            "{:?}",
            script.captured()
        );
        assert_eq!(
            script.times_rendered("a library name is required"),
            1,
            "{:?}",
            script.captured()
        );
    }

    /// `--name` and a run without prompts are judged once: a refusal
    /// ends the run, and nothing is asked.
    #[tokio::test]
    async fn a_given_or_unprompted_name_is_judged_once_and_never_asked() {
        let script = Script::with_answers([]);
        let driver = CliWizardDriver {
            non_interactive: true,
            console: Box::new(ScriptedConsole(Arc::clone(&script))),
        };
        let root = Path::new("/srv/shelf");
        let entries = [registered("novels", "/srv/other")];

        let given = LibraryNameHint {
            name: Some("novels"),
            ..name_hint(root, &entries)
        };
        let err = driver.step_library_name(&given).await.expect_err("taken");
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

        let unprompted = LibraryNameHint {
            non_interactive: true,
            ..name_hint(root, &entries)
        };
        let name = driver
            .step_library_name(&unprompted)
            .await
            .expect("the directory name");
        assert_eq!(name, "shelf");

        let slash = LibraryNameHint {
            non_interactive: true,
            ..name_hint(Path::new("/"), &entries)
        };
        let err = driver.step_library_name(&slash).await.expect_err("no name");
        assert!(
            matches!(
                err.downcast_ref::<WizardError>(),
                Some(WizardError::LibraryNameRequired { .. })
            ),
            "{err:#}"
        );
        assert_eq!(script.answers_left(), 0);
        assert_eq!(script.times_rendered("Press Enter"), 0);
    }

    /// A finalize summary with nothing kept and a registry written: the
    /// shape of a clean first run.
    fn finalize_summary() -> FinalizeSummary {
        let root = PathBuf::from("/data/library");
        FinalizeSummary {
            name: String::from("shelf"),
            manifest_path: root.join(bookrack_config::MANIFEST_FILENAME),
            registry: PathBuf::from("/data/registry.toml"),
            data_root: root,
            mount: MountOutcome::NotRunning,
        }
    }

    /// The commands the closing screen offers, in order, with the
    /// `# note` column stripped: everything after the ready line that
    /// starts with the binary name.
    fn offered_commands(captured: &[String]) -> Vec<String> {
        let ready = captured
            .iter()
            .position(|line| line == "bookrack is ready.")
            .expect("the closing screen announces readiness");
        captured[ready + 1..]
            .iter()
            .map(|line| line.trim())
            .filter(|line| line.starts_with("bookrack"))
            .map(|line| {
                line.split("    #")
                    .next()
                    .unwrap_or(line)
                    .trim()
                    .to_string()
            })
            .collect()
    }

    /// The closing screen is the first-run sequence and nothing else,
    /// naming the library the run registered. A suggestion outside it is
    /// one the operator cannot follow from here: a verb the binary lacks,
    /// a library it did not register, or a server that conflicts with
    /// the daemon the sequence starts.
    #[tokio::test]
    async fn the_closing_screen_offers_exactly_the_first_steps() {
        let script = Script::with_answers([]);
        let driver = scripted_driver(&script);

        driver
            .step_finalize(&finalize_summary())
            .await
            .expect("finalize only reports");

        let captured = script.captured();
        assert!(
            captured
                .iter()
                .any(|line| line == "      Registered \"shelf\" in /data/registry.toml"),
            "the screen says where the entry went, under its name: {captured:?}"
        );
        assert_eq!(
            offered_commands(&captured),
            [
                "bookrack run",
                "bookrack ingest --library shelf /path/to/book.epub",
                "bookrack search --library shelf \"your question\"",
            ],
            "closing screen: {captured:?}"
        );
        assert!(
            captured.iter().any(|line| line == "Next:"),
            "the list is introduced as the next steps: {captured:?}"
        );
        let rendered: Vec<&String> = captured
            .iter()
            .filter(|line| line.starts_with("  bookrack "))
            .collect();
        assert_eq!(
            rendered,
            first_step_lines_for("shelf").iter().collect::<Vec<_>>(),
            "the screen renders the shared list, not a copy"
        );
    }

    /// A library a running daemon created and serves closes on the
    /// steps that act on it: the daemon the full sequence opens with is
    /// already running.
    #[tokio::test]
    async fn the_closing_screen_of_a_served_library_starts_from_the_library() {
        let script = Script::with_answers([]);
        let driver = scripted_driver(&script);

        driver
            .step_finalize(&FinalizeSummary {
                mount: MountOutcome::Mounted,
                ..finalize_summary()
            })
            .await
            .expect("finalize only reports");

        let captured = script.captured();
        assert!(
            captured
                .iter()
                .any(|line| line == "      The running daemon serves it now."),
            "{captured:?}"
        );
        assert_eq!(
            offered_commands(&captured),
            [
                "bookrack ingest --library shelf /path/to/book.epub",
                "bookrack search --library shelf \"your question\"",
            ],
            "closing screen: {captured:?}"
        );
        let rendered: Vec<&String> = captured
            .iter()
            .filter(|line| line.starts_with("  bookrack "))
            .collect();
        assert_eq!(
            rendered,
            next_step_lines_for("shelf").iter().collect::<Vec<_>>(),
            "the screen renders the shared list, not a copy"
        );
    }

    /// A PDFium search that found nothing, with every directory the
    /// loader would have checked.
    fn pdfium_missing(installable: bool) -> PdfiumReport {
        PdfiumReport {
            filename: "libpdfium.dylib",
            found: None,
            probed: vec![
                PathBuf::from("/opt/bookrack/bin"),
                PathBuf::from("/opt/bookrack/managed"),
            ],
            installable,
        }
    }

    /// The step has nothing to offer when no pinned binary exists for
    /// the platform: it says where it looked and moves on without a
    /// question.
    #[tokio::test]
    async fn the_pdfium_step_continues_when_nothing_is_installable() {
        let script = Script::with_answers([]);
        let driver = scripted_driver(&script);

        let choice = driver
            .step_pdfium(&pdfium_missing(false))
            .await
            .expect("a missing library is a warning");

        assert_eq!(choice, PdfiumChoice::Continue);
        assert_eq!(
            script.times_rendered("Download the pinned PDFium build"),
            0,
            "no question when nothing can be installed: {:?}",
            script.captured()
        );
        assert_eq!(
            script.times_rendered("/opt/bookrack/managed"),
            1,
            "every probed directory is listed: {:?}",
            script.captured()
        );
    }

    /// Declining the download is a valid answer: the wizard continues
    /// and names the command that installs the library later.
    #[tokio::test]
    async fn the_pdfium_step_continues_when_the_download_is_declined() {
        let script = Script::with_answers(["n"]);
        let driver = scripted_driver(&script);

        let choice = driver
            .step_pdfium(&pdfium_missing(true))
            .await
            .expect("a declined download is a warning");

        assert_eq!(choice, PdfiumChoice::Continue);
        assert_eq!(script.answers_left(), 0, "the question was asked once");
        assert_eq!(
            script.times_rendered("setup pdfium"),
            1,
            "the later remedy is named: {:?}",
            script.captured()
        );
    }

    /// The question reads `[Y/n]`, so pressing enter accepts the
    /// download.
    #[tokio::test]
    async fn an_empty_answer_to_the_download_question_installs() {
        let script = Script::with_answers([""]);
        let driver = scripted_driver(&script);

        let choice = driver
            .step_pdfium(&pdfium_missing(true))
            .await
            .expect("accepting the download is not an error");

        assert_eq!(choice, PdfiumChoice::Install);
    }

    /// `--non-interactive` suppresses the download question: the step
    /// continues without the library and without reading stdin.
    #[tokio::test]
    async fn a_non_interactive_run_continues_without_asking() {
        let script = Script::with_answers([]);
        let driver = CliWizardDriver {
            non_interactive: true,
            console: Box::new(ScriptedConsole(Arc::clone(&script))),
        };

        let choice = driver
            .step_pdfium(&pdfium_missing(true))
            .await
            .expect("a missing library is a warning");

        assert_eq!(choice, PdfiumChoice::Continue);
        assert_eq!(
            script.times_rendered("Download the pinned PDFium build"),
            0,
            "no prompt without a terminal to answer it: {:?}",
            script.captured()
        );
    }

    /// A download that fails is reported with its reason and does not
    /// end the wizard: PDF ingest is what it costs, nothing more.
    #[tokio::test]
    async fn a_failed_install_is_reported_and_does_not_abort() {
        let script = Script::with_answers([]);
        let driver = scripted_driver(&script);

        driver
            .step_pdfium_install(&PdfiumInstallOutcome::Failed(
                "archive checksum mismatch".to_string(),
            ))
            .await
            .expect("a failed install is a warning");

        assert_eq!(
            script.times_rendered("archive checksum mismatch"),
            1,
            "the reason reaches the operator: {:?}",
            script.captured()
        );
        assert_eq!(
            script.times_rendered("setup pdfium"),
            1,
            "the retry command is named: {:?}",
            script.captured()
        );
    }
}
