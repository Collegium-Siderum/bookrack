// SPDX-License-Identifier: Apache-2.0

//! The first commands after `bookrack init`, held once so every surface
//! that offers them prints the same list. The root `--help` trailer
//! renders [`FIRST_STEPS`] through [`first_step_lines`] with an example
//! library name, and the setup wizard's closing screen through
//! [`first_step_lines_for`] with the name it registered, or through
//! [`next_step_lines_for`] when a running daemon already serves it;
//! none carries a copy of its own.

/// The library name the shared rendering puts on a step that acts on
/// one: a placeholder an operator reads as "your library", spelled as a
/// name the registry accepts.
pub const EXAMPLE_LIBRARY: &str = "mylib";

/// One step of the first run: the subcommand, whether it names the
/// library it acts on, what follows it, and a note on where it runs.
/// An empty note renders as none.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FirstStep {
    /// The subcommand after `bookrack `.
    pub command: &'static str,
    /// Whether the step acts on one library, so its invocation carries
    /// `--library <name>` right after the subcommand.
    pub names_library: bool,
    /// What follows the subcommand and the library, or nothing.
    pub args: &'static str,
    pub note: &'static str,
}

impl FirstStep {
    /// The invocation after `bookrack `, naming `library` when the step
    /// acts on one.
    pub fn invocation_for(&self, library: &str) -> String {
        let mut out = String::from(self.command);
        if self.names_library {
            out.push_str(" --library ");
            out.push_str(library);
        }
        if !self.args.is_empty() {
            out.push(' ');
            out.push_str(self.args);
        }
        out
    }

    /// The invocation with [`EXAMPLE_LIBRARY`] as the library.
    pub fn invocation(&self) -> String {
        self.invocation_for(EXAMPLE_LIBRARY)
    }
}

/// The first three commands after `bookrack init`, in the order they
/// have to run: a daemon, a book, a search. Every invocation parses
/// against the binary (a test in `crates/cli` holds them to that), and
/// a surface that offers them renders this list rather than a copy.
pub const FIRST_STEPS: &[FirstStep] = &[
    FirstStep {
        command: "run",
        names_library: false,
        args: "",
        note: "terminal 1: the daemon",
    },
    FirstStep {
        command: "ingest",
        names_library: true,
        args: "/path/to/book.epub",
        note: "terminal 2",
    },
    FirstStep {
        command: "search",
        names_library: true,
        args: "\"your question\"",
        note: "",
    },
];

/// The steps as indented lines with [`EXAMPLE_LIBRARY`] as the library;
/// see [`first_step_lines_for`].
pub fn first_step_lines() -> Vec<String> {
    first_step_lines_for(EXAMPLE_LIBRARY)
}

/// The steps as indented lines naming `library`, `bookrack <invocation>`
/// padded so the notes line up as `# <note>`. A step without a note ends
/// at its invocation, with no padding after it.
pub fn first_step_lines_for(library: &str) -> Vec<String> {
    let invocations: Vec<String> = FIRST_STEPS
        .iter()
        .map(|step| step.invocation_for(library))
        .collect();
    let width = FIRST_STEPS
        .iter()
        .zip(&invocations)
        .filter(|(step, _)| !step.note.is_empty())
        .map(|(_, invocation)| invocation.chars().count())
        .max()
        .unwrap_or(0);
    FIRST_STEPS
        .iter()
        .zip(&invocations)
        .map(|(step, invocation)| {
            let command = format!("bookrack {invocation}");
            if step.note.is_empty() {
                format!("  {command}")
            } else {
                let pad = width - invocation.chars().count();
                format!("  {command}{:pad$}    # {}", "", step.note)
            }
        })
        .collect()
}

/// The steps left once a running daemon serves `library`: the ones that
/// act on it, as indented `bookrack <invocation>` lines. The step that
/// starts the daemon is left out, and so are the notes, which place the
/// steps beside the daemon's terminal.
pub fn next_step_lines_for(library: &str) -> Vec<String> {
    FIRST_STEPS
        .iter()
        .filter(|step| step.names_library)
        .map(|step| format!("  bookrack {}", step.invocation_for(library)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// With the daemon running, what is left is every step that acts on
    /// the library, in order, with no note.
    #[test]
    fn the_steps_left_once_served_are_the_library_steps_without_notes() {
        let lines = next_step_lines_for("papers-2026");
        assert_eq!(
            lines,
            [
                "  bookrack ingest --library papers-2026 /path/to/book.epub",
                "  bookrack search --library papers-2026 \"your question\"",
            ]
        );
        let library_steps = FIRST_STEPS.iter().filter(|step| step.names_library);
        assert_eq!(lines.len(), library_steps.count());
    }

    #[test]
    fn lines_render_every_step_once_in_order() {
        let lines = first_step_lines();
        assert_eq!(lines.len(), FIRST_STEPS.len());
        for (line, step) in lines.iter().zip(FIRST_STEPS) {
            assert!(
                line.starts_with(&format!("  bookrack {}", step.invocation())),
                "{line:?} does not open with its step {:?}",
                step.invocation()
            );
        }
    }

    /// A step that acts on one library names it right after the
    /// subcommand, with the name it is rendered for; the daemon step
    /// names none.
    #[test]
    fn a_library_level_step_names_the_library_it_is_rendered_for() {
        let lines = first_step_lines_for("papers-2026");
        assert!(lines[0].starts_with("  bookrack run "), "{lines:?}");
        assert!(!lines[0].contains("--library"), "{lines:?}");
        assert!(
            lines[1].starts_with("  bookrack ingest --library papers-2026 /path/to/book.epub"),
            "{lines:?}"
        );
        assert_eq!(
            lines[2],
            "  bookrack search --library papers-2026 \"your question\""
        );
        for (step, line) in FIRST_STEPS.iter().zip(first_step_lines()) {
            assert_eq!(
                step.names_library,
                line.contains(&format!("--library {EXAMPLE_LIBRARY}")),
                "{line:?}"
            );
        }
    }

    #[test]
    fn notes_line_up_and_a_missing_note_leaves_no_trace() {
        let lines = first_step_lines();
        let hash_columns: Vec<usize> = lines
            .iter()
            .filter_map(|line| line.find("    # "))
            .collect();
        assert!(
            hash_columns.len() >= 2,
            "need two noted steps to check alignment"
        );
        assert!(
            hash_columns.windows(2).all(|pair| pair[0] == pair[1]),
            "notes start at different columns: {lines:?}"
        );
        for (line, step) in lines.iter().zip(FIRST_STEPS) {
            if step.note.is_empty() {
                assert!(!line.contains('#'), "{line:?} carries a marker for no note");
                assert_eq!(line, line.trim_end(), "{line:?} has trailing padding");
            }
        }
    }
}
