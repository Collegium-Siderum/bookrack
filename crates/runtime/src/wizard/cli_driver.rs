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

use bookrack_cli_grammar::first_step_lines_for;
use bookrack_core::Explain;
use eyre::{Context, Result};

use super::runner::validate_unused_or_force;
use super::{
    DataRootChoice, DataRootHint, FinalizeSummary, MountOutcome, OllamaStep, PdfiumChoice,
    PdfiumInstallOutcome, PdfiumReport, RegisterSummary, SmokeOutcome, WizardDriver, WizardError,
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

/// How many times step 1 asks before it gives up. A refused path is
/// usually a typo, and retyping it beats rerunning the whole wizard;
/// an unbounded loop would spin against a stdin already at end of file.
// setting: internal -- how many tries one prompt allows, not a value to tune
const MAX_DATA_ROOT_ATTEMPTS: usize = 3;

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
        force: bool,
    ) -> Result<PathBuf> {
        let typed = self.console.prompt(question)?;
        let chosen = if typed.is_empty() {
            offered.cloned().ok_or(WizardError::NoDefaultDataRoot)?
        } else {
            PathBuf::from(typed)
        };
        let abs = absolutise(&chosen)?;
        validate_unused_or_force(&abs, force)?;
        Ok(abs)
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
            validate_unused_or_force(&abs, hint.force)?;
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
            match self.answer_data_root(&question, offered, hint.force) {
                Ok(abs) => {
                    console.line(&format!("      Using {}", abs.display()));
                    return Ok(DataRootChoice::Create(abs));
                }
                // The last reason stands as the failure: re-asking is a
                // convenience, and running out of tries must not reword
                // what was wrong with the final answer.
                Err(e) if attempt >= MAX_DATA_ROOT_ATTEMPTS => return Err(e),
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
        match &summary.mount {
            MountOutcome::Mounted => {
                console.line("      The running daemon serves it now.");
            }
            MountOutcome::NotRunning => {
                console
                    .line("      The daemon is not running; it serves the library once started.");
            }
            MountOutcome::Failed(reason) => {
                console.warn(&format!(
                    "      WARN: the running daemon did not mount it: {reason}"
                ));
                console.warn(&format!(
                    "            Run `bookrack libraries mount {}` to try again.",
                    summary.name
                ));
            }
        }
        print_success(console, &summary.data_root, &summary.name);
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
        if summary.manifest_kept {
            console.line(&format!(
                "      Kept existing {}",
                summary.manifest_path.display()
            ));
        } else {
            console.line(&format!("      Wrote {}", summary.manifest_path.display()));
        }
        match &summary.registry {
            Some(path) => {
                console.line(&format!(
                    "      Wrote {} (library \"{}\")",
                    path.display(),
                    summary.name
                ));
            }
            None => {
                console.warn(&format!(
                    "      WARN: could not locate the platform config directory, so the \
                     library is not registered. Set BOOKRACK_REGISTRY to a registry file, \
                     then run `bookrack libraries register {}`.",
                    summary.data_root.display(),
                ));
            }
        }
        print_success(console, &summary.data_root, &summary.name);
        Ok(())
    }
}

fn print_intro(console: &dyn Console) {
    console.line("bookrack init: a five-step setup wizard.");
    console.line("");
}

fn print_success(console: &dyn Console, data_root: &Path, library: &str) {
    console.line("");
    console.line("bookrack is ready.");
    console.line("");
    console.line(&format!("Data root: {}", data_root.display()));
    console.line("");
    console.line("Next:");
    for line in first_step_lines_for(library) {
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
            force: false,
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
        validate_unused_or_force(&expected, false)
            .expect("the offered default must pass the data-root guard");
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
            force: false,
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
    /// whether it is served, and the first steps.
    #[tokio::test]
    async fn the_registration_close_says_where_the_entry_went_and_whether_it_is_served() {
        for (mount, says) in [
            (MountOutcome::Mounted, "serves it now"),
            (MountOutcome::NotRunning, "once started"),
            (
                MountOutcome::Failed("root is locked".to_string()),
                "libraries mount stick",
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
            assert_eq!(
                offered_commands(&captured),
                [
                    "bookrack run",
                    "bookrack ingest --library stick /path/to/book.epub",
                    "bookrack search --library stick \"your question\"",
                ],
                "{captured:?}"
            );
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
            captured
                .iter()
                .any(|l| l.trim_start().starts_with("hint:") && l.contains("--force")),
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

    /// A finalize summary with nothing kept and a registry written: the
    /// shape of a clean first run.
    fn finalize_summary() -> FinalizeSummary {
        let root = PathBuf::from("/data/library");
        FinalizeSummary {
            name: String::from("default"),
            manifest_path: root.join("bookrack.toml"),
            manifest_kept: false,
            registry: Some(PathBuf::from("/data/registry.toml")),
            data_root: root,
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
        assert_eq!(
            offered_commands(&captured),
            [
                "bookrack run",
                "bookrack ingest --library default /path/to/book.epub",
                "bookrack search --library default \"your question\"",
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
            first_step_lines_for("default").iter().collect::<Vec<_>>(),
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
