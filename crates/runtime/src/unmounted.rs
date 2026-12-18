// SPDX-License-Identifier: Apache-2.0

//! Registered libraries a daemon does not serve, and why; and the two
//! starts a daemon refuses.
//!
//! A library is recorded as an [`UnmountedLibrary`] with its reason when
//! a start leaves it out or fails to mount it, when an operator unmounts
//! it, and when a runtime mount of it fails. No library fails a start: a
//! daemon whose every library failed comes up serving none, each one on
//! the record with its reason. A start is refused only when it cannot be
//! honoured at all — the registry it mounts from cannot be read, or
//! `--library` names a library that registry does not carry
//! ([`StartRefusal`]). The wording here reaches operators through
//! `status`, queue rows, and `bookrack run`'s refusal, so it is built
//! from `format!` and `String::from` alone, and an error reaches it
//! flattened by `error_chain`.

use std::fmt;
use std::path::{Path, PathBuf};

use bookrack_config::ConfigError;
use bookrack_core::{Explain, Problem, error_chain};
use bookrack_ops::registry::UnmountedLibrary;

use crate::queue::{JobFailure, QueueJob};

/// A start the daemon refuses before it mounts anything: the registry
/// it mounts from cannot be read, or `--library` names a library the
/// registry does not carry.
#[derive(Debug)]
pub struct StartRefusal {
    /// The three-part diagnostic for the refusal.
    pub problem: Problem,
}

impl StartRefusal {
    /// The registry at `path` is there but could not be read or parsed.
    /// The detail is the error's own chain, which names the file: a
    /// parser's report may run over several lines, and is kept whole.
    pub(crate) fn unreadable_registry(err: &ConfigError) -> StartRefusal {
        StartRefusal {
            problem: Problem::new("cannot start: the library registry cannot be read")
                .detail(String::from(error_chain(err).trim_end()))
                .hint(String::from(
                    "Fix the file, or point BOOKRACK_REGISTRY at another registry.",
                )),
        }
    }

    /// `--library name` names no entry of the registry, which lists
    /// `available` — or does not exist, when `registry` is `None`.
    pub(crate) fn unknown_library(
        name: &str,
        registry: Option<&Path>,
        available: &[String],
    ) -> StartRefusal {
        let detail = match (registry, available.is_empty()) {
            (Some(path), false) => format!(
                "The registry at '{}' carries {}.",
                path.display(),
                available.join(", ")
            ),
            (Some(path), true) => {
                format!("The registry at '{}' carries no library.", path.display())
            }
            (None, _) => String::from("No registry exists to carry it."),
        };
        StartRefusal {
            problem: Problem::new(format!(
                "cannot start: no library named {name:?} in the registry"
            ))
            .detail(detail)
            .hint(String::from(
                "Register the library with `bookrack libraries register <path>`, or start \
                 the daemon without --library to mount every library whose mount_at_start \
                 is on.",
            )),
        }
    }
}

impl fmt::Display for StartRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.problem.summary)
    }
}

impl std::error::Error for StartRefusal {}

impl Explain for StartRefusal {
    fn explain(&self) -> Problem {
        self.problem.clone()
    }
}

/// Whether what a reason's hint names leaves the library in place for
/// a retry to follow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Repair {
    /// The hint repairs the library where it is: mounting it is the
    /// step after.
    InPlace,
    /// The hint replaces the library: once it is followed there is
    /// nothing of this library left to mount or to retry against.
    Replacement,
}

/// `reason` with the mount as the last sentence of its hint: the retry
/// a serving daemon offers once the repair is made. A reason without a
/// hint is returned as it was: it names no repair for a retry to follow.
/// So is one whose hint is a [`Repair::Replacement`].
///
/// The reasons themselves name the repair and no retry; the retry is
/// added once, here, by [`Skips::push`] for a start and by the control
/// plane's mapping of a runtime mount refusal.
pub(crate) fn close_with_mount(name: &str, mut reason: Problem, repair: Repair) -> Problem {
    if repair == Repair::Replacement {
        return reason;
    }
    if let Some(hint) = reason.data.hint.take() {
        reason.data.hint = Some(format!(
            "{hint} Then run `bookrack libraries mount {name}`."
        ));
    }
    reason
}

/// One registered library a start did not mount: the record the
/// registry keeps, what kind of repair its hint names, and whether the
/// start left it out on purpose rather than failing to mount it.
pub(crate) struct Skip {
    pub(crate) library: UnmountedLibrary,
    pub(crate) repair: Repair,
    pub(crate) left_out: bool,
}

/// The libraries one start did not mount, in the order it met them.
#[derive(Default)]
pub(crate) struct Skips(Vec<Skip>);

impl Skips {
    /// Record that the start failed to mount `name`, registered at
    /// `data_dir`, for `reason`, whose hint names a repair of kind
    /// `repair` and no retry; the record closes the hint with the mount.
    pub(crate) fn push(
        &mut self,
        name: &str,
        data_dir: impl Into<PathBuf>,
        reason: Problem,
        repair: Repair,
    ) {
        self.0.push(Skip {
            library: UnmountedLibrary::new(name, data_dir, close_with_mount(name, reason, repair)),
            repair,
            left_out: false,
        });
    }

    /// Record that the start left `name`, registered at `data_dir`, out
    /// for `reason`, which already names the mount: there is nothing to
    /// repair first.
    pub(crate) fn leave_out(&mut self, name: &str, data_dir: impl Into<PathBuf>, reason: Problem) {
        self.0.push(Skip {
            library: UnmountedLibrary::new(name, data_dir, reason),
            repair: Repair::InPlace,
            left_out: true,
        });
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = &Skip> {
        self.0.iter()
    }

    /// Each record with what a queued job against its library is failed
    /// with, in skip order.
    pub(crate) fn queue_failures(&self) -> impl Iterator<Item = QueueFailure<'_>> {
        self.0.iter().map(|skip| QueueFailure {
            library: &skip.library,
            repair: skip.repair,
        })
    }
}

/// What a queued job against a library the start did not mount is
/// failed with.
pub(crate) struct QueueFailure<'a> {
    library: &'a UnmountedLibrary,
    repair: Repair,
}

impl QueueFailure<'_> {
    /// The library the start did not mount.
    pub(crate) fn library(&self) -> &UnmountedLibrary {
        self.library
    }

    /// The failure written onto `job`: [`queue_failure_message`] and
    /// [`queue_failure_problem`].
    pub(crate) fn on(&self, job: &QueueJob) -> JobFailure {
        JobFailure {
            message: queue_failure_message(self.library),
            problem: Some(queue_failure_problem(self.library, self.repair, job)),
            code: None,
        }
    }
}

/// The hint of a library there is nothing to repair before mounting.
fn mount_hint(name: &str) -> String {
    format!("Run `bookrack libraries mount {name}`.")
}

/// The reason a library an operator unmounted is not served: nothing
/// to repair, so the hint is the mount alone.
pub(crate) fn unmounted_by_operator(name: &str) -> Problem {
    Problem::new("unmounted by the operator").hint(mount_hint(name))
}

/// The reason a registered library is not served by a start named with
/// `--library selected`, which mounts that library alone.
pub(crate) fn mounted_only(name: &str, selected: &str) -> Problem {
    Problem::new(format!("this start mounted only {selected:?}")).hint(mount_hint(name))
}

/// The reason a registered library whose `mount_at_start` is off is not
/// served by a start named with no library.
pub(crate) fn mount_at_start_off(name: &str) -> Problem {
    Problem::new(format!("mount_at_start is off for {name:?}")).hint(mount_hint(name))
}

/// The reason a library whose registry entry does not resolve is not
/// served. A missing data root — the usual case, a volume that is not
/// connected — gets the two ways back; anything else carries the
/// resolution error's own chain.
pub(crate) fn resolve_problem(name: &str, err: &ConfigError) -> Problem {
    match err {
        ConfigError::DataDirNotFound(root) => Problem::new(format!(
            "cannot serve library {name:?}: its data root is not an existing directory"
        ))
        .detail(format!(
            "The registry places {name:?} at '{}', which is not a directory.",
            root.display()
        ))
        .hint(format!(
            "Reconnect the volume that holds it, or point the library at its new location \
             with `bookrack libraries add {name} <path> --repoint`."
        )),
        other => Problem::from_error_chain(other),
    }
}

/// The error written onto a queued job whose library was not served at
/// bring-up: the fact alone, which a failure listing groups rows by.
/// The repair is [`queue_failure_problem`]'s hint.
pub(crate) fn queue_failure_message(library: &UnmountedLibrary) -> String {
    format!(
        "library {:?} was not mounted at bring-up: {}",
        library.name(),
        library.reason().summary
    )
}

/// The problem written onto `job`: the skip's record, its hint
/// followed by the retry to run once the library is mounted. A record
/// without a hint gets the mount and the retry as the whole hint; one
/// whose hint is a [`Repair::Replacement`] is written as it is.
///
/// The retry is a state retry for an ingest, and names the job for a
/// maintenance job, which a state retry leaves where it is.
fn queue_failure_problem(library: &UnmountedLibrary, repair: Repair, job: &QueueJob) -> Problem {
    let mut problem = library.reason().clone();
    if repair == Repair::Replacement {
        return problem;
    }
    let retry = if job.op.is_maintenance() {
        format!("`bookrack queue retry --job {}`", job.id)
    } else {
        String::from("`bookrack queue retry`")
    };
    problem.data.hint = Some(match problem.data.hint.take() {
        Some(hint) => format!("{hint} Once it is mounted, run {retry}."),
        None => format!(
            "Run `bookrack libraries mount {}`, then {retry}.",
            library.name()
        ),
    });
    problem
}

#[cfg(test)]
mod tests {
    use super::*;
    use bookrack_core::ItemKind;
    use bookrack_core::queue::{IngestJob, JobOp, JobState, Priority};

    /// A pending job running `op` against beta.
    fn queued(op: JobOp) -> QueueJob {
        QueueJob {
            id: String::from("0f000000-0000-7000-8000-000000000001"),
            library: String::from("beta"),
            kind: ItemKind::Book,
            priority: Priority::Normal,
            op,
            state: JobState::Pending,
            queued_at: chrono::DateTime::from_timestamp(1_700_000_000, 0).expect("timestamp"),
            started_at: None,
            finished_at: None,
            error: None,
            problem: None,
            error_code: None,
            merged_into: None,
            result: None,
        }
    }

    fn ingest() -> QueueJob {
        queued(JobOp::Ingest(IngestJob::file("/disk/inbox/book.epub")))
    }

    fn skipped(name: &str, summary: &str, hint: Option<&str>, retryable: bool) -> UnmountedLibrary {
        let mut problem = Problem::new(String::from(summary)).retryable(retryable);
        if let Some(hint) = hint {
            problem = problem.hint(String::from(hint));
        }
        UnmountedLibrary::new(name, format!("/disk/library/{name}"), problem)
    }

    /// A failed library's record closes its hint with the mount; a
    /// reason without a hint is left without one, and a library left out
    /// keeps its reason as given.
    #[test]
    fn a_failure_is_closed_with_the_mount_and_a_library_left_out_is_not() {
        let mut skips = Skips::default();
        skips.push(
            "alpha",
            "/disk/library/alpha",
            Problem::new("no manifest").hint("Reconnect it."),
            Repair::InPlace,
        );
        skips.push(
            "beta",
            "/disk/library/beta",
            Problem::new("beta failed: disk on fire"),
            Repair::InPlace,
        );
        skips.leave_out("gamma", "/disk/library/gamma", mount_at_start_off("gamma"));
        let records: Vec<(Option<String>, bool)> = skips
            .iter()
            .map(|skip| (skip.library.reason().data.hint.clone(), skip.left_out))
            .collect();
        assert_eq!(
            records,
            [
                (
                    Some(String::from(
                        "Reconnect it. Then run `bookrack libraries mount alpha`."
                    )),
                    false
                ),
                (None, false),
                (
                    Some(String::from("Run `bookrack libraries mount gamma`.")),
                    true
                ),
            ]
        );
        let alpha = &skips.iter().next().expect("alpha's record").library;
        assert_eq!(alpha.data_dir(), Path::new("/disk/library/alpha"));
    }

    /// The retry is the hint's last sentence; the rest of the reason is
    /// left as it was.
    #[test]
    fn closing_appends_the_mount_to_a_hint_and_leaves_none_alone() {
        let reason = Problem::new("cannot lock the root")
            .detail("Held by pid 7.")
            .hint("Stop the other daemon.")
            .retryable(true);
        let closed = close_with_mount("beta", reason.clone(), Repair::InPlace);
        assert_eq!(closed.summary, reason.summary);
        assert_eq!(closed.data.detail, reason.data.detail);
        assert!(closed.data.retryable);
        assert_eq!(
            closed.data.hint.as_deref(),
            Some("Stop the other daemon. Then run `bookrack libraries mount beta`.")
        );

        let bare = Problem::new("beta failed: disk on fire");
        assert_eq!(
            close_with_mount("beta", bare.clone(), Repair::InPlace),
            bare
        );
        assert_eq!(
            close_with_mount("beta", reason.clone(), Repair::Replacement),
            reason,
            "a hint that replaces the library is followed by no retry"
        );
    }

    /// A skip whose hint replaces the library keeps that hint as it is
    /// on the record and on a queued job.
    #[test]
    fn a_replacement_is_followed_by_no_retry_anywhere() {
        let hint = "Remove the library.";
        let mut skips = Skips::default();
        skips.push(
            "alpha",
            "/disk/library/alpha",
            Problem::new("holds retired rows").hint(hint),
            Repair::Replacement,
        );
        skips.push(
            "beta",
            "/disk/library/beta",
            Problem::new("root locked").hint("Stop the other daemon."),
            Repair::InPlace,
        );
        let on_jobs: Vec<Option<String>> = skips
            .queue_failures()
            .map(|failure| failure.on(&ingest()).problem.and_then(|p| p.data.hint))
            .collect();
        assert_eq!(on_jobs[0].as_deref(), Some(hint));
        assert!(
            on_jobs[1]
                .as_deref()
                .is_some_and(|hint| hint.ends_with("run `bookrack queue retry`.")),
            "{on_jobs:?}"
        );
        let record = skips
            .iter()
            .map(|skip| &skip.library)
            .next()
            .expect("alpha's record");
        assert_eq!(record.reason().data.hint.as_deref(), Some(hint));
    }

    /// A library a start left out is named in its reason by why, and its
    /// hint, on the record and on a queued job, is the mount.
    #[test]
    fn a_library_left_out_reads_why_and_points_at_the_mount() {
        assert_eq!(
            mounted_only("alpha", "beta").summary,
            "this start mounted only \"beta\""
        );
        assert_eq!(
            mount_at_start_off("alpha").summary,
            "mount_at_start is off for \"alpha\""
        );
        let mut skips = Skips::default();
        skips.leave_out(
            "alpha",
            "/disk/library/alpha",
            mounted_only("alpha", "beta"),
        );
        let failure = skips.queue_failures().next().expect("alpha's row");
        let record = failure.library();
        let problem = failure.on(&ingest()).problem.expect("a problem");
        assert_eq!(
            record.reason().data.hint.as_deref(),
            Some("Run `bookrack libraries mount alpha`.")
        );
        assert_eq!(
            problem.data.hint.as_deref(),
            Some(
                "Run `bookrack libraries mount alpha`. Once it is mounted, run `bookrack queue retry`."
            )
        );
    }

    /// The two refusals state what cannot be done, name the file and
    /// what it carries, and say what to do.
    #[test]
    fn a_start_refusal_names_the_registry_and_the_way_on() {
        let path = Path::new("/disk/config/registry.toml");
        let unknown = StartRefusal::unknown_library(
            "ghost",
            Some(path),
            &[String::from("alpha"), String::from("beta")],
        )
        .explain();
        assert_eq!(
            unknown.summary,
            "cannot start: no library named \"ghost\" in the registry"
        );
        assert_eq!(
            unknown.data.detail.as_deref(),
            Some("The registry at '/disk/config/registry.toml' carries alpha, beta.")
        );
        assert!(
            unknown
                .data
                .hint
                .as_deref()
                .is_some_and(|hint| hint.contains("bookrack libraries register")),
            "{unknown:?}"
        );
        assert!(!unknown.data.retryable);
        let nowhere = StartRefusal::unknown_library("ghost", None, &[]).explain();
        assert_eq!(
            nowhere.data.detail.as_deref(),
            Some("No registry exists to carry it.")
        );

        let err = ConfigError::RegistryUnreadable {
            path: path.to_path_buf(),
            source: std::io::Error::other("permission denied"),
        };
        let unreadable = StartRefusal::unreadable_registry(&err).explain();
        assert_eq!(
            unreadable.summary,
            "cannot start: the library registry cannot be read"
        );
        let detail = unreadable.data.detail.expect("detail");
        assert!(detail.contains("/disk/config/registry.toml"), "{detail}");
        assert!(detail.contains("permission denied"), "{detail}");
        assert!(
            unreadable
                .data
                .hint
                .is_some_and(|hint| hint.contains("BOOKRACK_REGISTRY"))
        );
    }

    /// A registry that does not parse is named once, and the parser's
    /// own report — several lines for a TOML error — ends the detail
    /// as it was written, with nothing appended after it.
    #[test]
    fn an_unparsable_registry_is_named_once_and_its_report_kept_whole() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("registry.toml");
        std::fs::write(&path, "[libraries\nthis is not TOML\n").expect("write the registry");
        let err = bookrack_config::list_libraries_with_notices_at_if_present(&path)
            .expect_err("the fixture does not parse");
        let ConfigError::RegistryMalformed { source, .. } = &err else {
            panic!("a parse failure is RegistryMalformed: {err:?}");
        };
        let report = source.to_string(); // error-boundary-check: allow
        let detail = StartRefusal::unreadable_registry(&err)
            .explain()
            .data
            .detail
            .expect("detail");
        assert_eq!(
            detail.matches(&format!("{}", path.display())).count(),
            1,
            "{detail}"
        );
        assert!(
            detail.ends_with(report.trim_end()),
            "the parser's report ends the detail: {detail:?}"
        );
    }

    /// A missing root names the volume and the two registry commands,
    /// and leaves the retry to the caller.
    #[test]
    fn a_missing_root_hints_at_reconnecting_and_registering() {
        let err = ConfigError::DataDirNotFound(std::path::PathBuf::from("/disk/external/beta"));
        let problem = resolve_problem("beta", &err);
        assert!(problem.summary.contains("\"beta\""), "{}", problem.summary);
        assert!(
            problem
                .data
                .detail
                .as_deref()
                .is_some_and(|d| d.contains("/disk/external/beta"))
        );
        let hint = problem.data.hint.expect("hint");
        assert!(hint.contains("Reconnect the volume"), "{hint}");
        assert!(
            hint.ends_with("`bookrack libraries add beta <path> --repoint`."),
            "{hint}"
        );
        assert!(!hint.contains("libraries mount"), "{hint}");
    }

    /// The error a failed row groups by states the fact; the mount and
    /// the retry are the problem's hint, the mount said once.
    #[test]
    fn a_queued_jobs_failure_states_the_fact_and_hints_the_two_commands() {
        let record = skipped(
            "beta",
            "schema too new",
            Some("Upgrade bookrack. Then run `bookrack libraries mount beta`."),
            false,
        );
        let message = queue_failure_message(&record);
        assert_eq!(
            message,
            "library \"beta\" was not mounted at bring-up: schema too new"
        );
        let problem = queue_failure_problem(&record, Repair::InPlace, &ingest());
        assert_eq!(problem.summary, "schema too new");
        assert_eq!(
            problem.data.hint.as_deref(),
            Some(
                "Upgrade bookrack. Then run `bookrack libraries mount beta`. Once it is \
                 mounted, run `bookrack queue retry`."
            )
        );

        let bare = skipped("beta", "beta failed: disk on fire", None, false);
        assert_eq!(
            queue_failure_problem(&bare, Repair::InPlace, &ingest())
                .data
                .hint
                .as_deref(),
            Some("Run `bookrack libraries mount beta`, then `bookrack queue retry`.")
        );
    }

    /// A state retry leaves a maintenance job where it is, so the retry
    /// a maintenance job's failure names is the one by its id.
    #[test]
    fn a_maintenance_jobs_failure_names_the_retry_by_id() {
        let reset = queued(JobOp::VectorsDrop);
        let record = skipped(
            "beta",
            "schema too new",
            Some("Upgrade bookrack. Then run `bookrack libraries mount beta`."),
            false,
        );
        assert_eq!(
            queue_failure_problem(&record, Repair::InPlace, &reset)
                .data
                .hint
                .as_deref(),
            Some(
                "Upgrade bookrack. Then run `bookrack libraries mount beta`. Once it is \
                 mounted, run `bookrack queue retry --job 0f000000-0000-7000-8000-000000000001`."
            )
        );
        let bare = skipped("beta", "beta failed: disk on fire", None, false);
        assert_eq!(
            queue_failure_problem(&bare, Repair::InPlace, &reset)
                .data
                .hint
                .as_deref(),
            Some(
                "Run `bookrack libraries mount beta`, then \
                 `bookrack queue retry --job 0f000000-0000-7000-8000-000000000001`."
            )
        );
    }
}
