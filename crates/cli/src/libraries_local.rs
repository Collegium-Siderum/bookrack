// SPDX-License-Identifier: Apache-2.0

//! `bookrack libraries detect` / `libraries scan` — the read-only,
//! daemon-free surface for asking whether a path is a bookrack data
//! root. Detection itself lives in `bookrack_config::detect`; this
//! module only resolves the CLI's arguments, renders the verdict, and
//! maps it onto an exit code.

use std::path::{Path, PathBuf};

use bookrack_config::{
    AddOptions, AddOutcome, AddReport, ConfigError, ConfigNotice, DetectError, DetectVerdict,
    LIBRARY_NAME_RULE, LibraryEntryFields, LibraryKind, LibraryManifest, LibraryOpError,
    MANIFEST_FILENAME, ManifestIdentitySeed, ROOT_CONFIG_NAME, RepointRefusal, RepointReport,
    RootConfigSetError, ScanOutcome, Signal, add_library, detect_library, find_library,
    load_root_config, mounted_volumes, parse_root_config, read_root_config_text,
    registry_target_path, remove_library, render_manifest_toml, repoint_registered_library,
    scan_for_libraries, set_manifest_index_profile, set_root_config_values, upsert_library_entry,
};
use bookrack_core::shell::quote_arg;
use bookrack_core::{Explain, Problem};
use bookrack_runtime::cmd::libraries::DaemonLibraries;
use bookrack_runtime::identity_check::{OfflineWriteRefusal, refuse_offline_write_to};
use bookrack_session::{RootLock, is_root_lock_conflict};
use eyre::{Context, Report, Result};
use serde::Serialize;

use crate::error::BookrackCliError;
use crate::render::confirm::{ConfirmMode, Confirmation, confirm_destructive};
use crate::render::ctx;

/// Descent depth for a `scan <parent>`: probe the parent's immediate
/// subdirectories.
// setting: cli.scan_parent_depth
pub(crate) const PARENT_SCAN_DEPTH: u8 = 1;

/// Descent depth for `scan --volumes`: each mounted volume and one level
/// within it.
// setting: cli.scan_volumes_depth
pub(crate) const VOLUMES_SCAN_DEPTH: u8 = 2;

/// A detect verdict paired with the path it describes, for `--json`. The
/// verdict flattens in, contributing its `verdict` tag and payload.
#[derive(Serialize)]
struct DetectRecord<'a> {
    path: String,
    #[serde(flatten)]
    verdict: &'a DetectVerdict,
}

/// `libraries detect <path>`: probe one path, render the verdict, and
/// exit 0 for confirmed/probable, 1 for not-a-library/unreadable, 2 for
/// a bad path argument.
pub fn detect(path: PathBuf) -> Result<()> {
    let verdict = detect_library(&path).map_err(|e: DetectError| {
        Report::new(BookrackCliError::LocalUserError {
            message: e.to_string(),
        })
    })?;

    if ctx().is_json() {
        let record = DetectRecord {
            path: path.display().to_string(),
            verdict: &verdict,
        };
        println!(
            "{}",
            serde_json::to_string(&record).expect("detect record serializes")
        );
    } else if !ctx().is_quiet() {
        print_verdict_human(&path, &verdict);
    }

    match verdict {
        DetectVerdict::Confirmed(_) | DetectVerdict::Probable { .. } => Ok(()),
        DetectVerdict::NotALibrary { .. } | DetectVerdict::Unreadable { .. } => {
            Err(Report::new(BookrackCliError::DetectNegative(path)))
        }
    }
}

/// `libraries scan [parent] [--volumes] [--register]`: walk the chosen
/// roots, list the data roots found, and always exit 0 — a scan that
/// finds nothing still completed. Argument exclusivity is enforced by
/// clap; this function trusts exactly one of `parent`/`volumes` to be
/// set. With `--register`, every confirmed root is added; probable roots
/// are listed but never auto-registered.
pub fn scan(
    parent: Option<PathBuf>,
    volumes: bool,
    register: bool,
    kind: Option<LibraryKind>,
) -> Result<()> {
    let (roots, depth) = if volumes {
        (mounted_volumes(), VOLUMES_SCAN_DEPTH)
    } else {
        // clap's ArgGroup guarantees a parent when `--volumes` is off.
        // The parent is made absolute once so every root found under
        // it, and so every entry `--register` writes, is absolute too.
        let parent = parent.expect("clap requires a parent without --volumes");
        let parent = std::path::absolute(&parent)
            .with_context(|| format!("resolve {}", parent.display()))?;
        (vec![parent], PARENT_SCAN_DEPTH)
    };
    let outcome = scan_for_libraries(&roots, depth);

    if register {
        return scan_register(&outcome, kind);
    }

    if ctx().is_json() {
        print_scan_json(&outcome);
    } else if !ctx().is_quiet() {
        print_scan_human(&outcome);
    }
    Ok(())
}

/// Register every confirmed root a scan found, skipping probable ones
/// with a warning. A per-root registration failure (a name or uuid
/// clash) is reported and counted, never aborting the sweep. Always
/// exits 0: recovering what it can is the point.
fn scan_register(outcome: &ScanOutcome, kind: Option<LibraryKind>) -> Result<()> {
    let registry_path = registry_path()?;
    let mut registered = 0usize;
    let mut probable_skipped = 0usize;
    let mut clashed = 0usize;
    for (path, verdict) in &outcome.found {
        match verdict {
            DetectVerdict::Confirmed(_) => {
                // Confirmed roots carry a manifest, so `add_library`
                // never prompts; identity is recovered from it verbatim.
                match add_library(
                    &registry_path,
                    None,
                    path,
                    kind.clone(),
                    None,
                    AddOptions::default(),
                    |_manifest| Ok(true),
                ) {
                    Ok(AddOutcome::Registered(report)) => {
                        registered += 1;
                        if !ctx().is_quiet() {
                            println!("registered '{}' -> {}", report.key, path.display());
                        }
                    }
                    Ok(AddOutcome::KeyTaken { key, .. }) => {
                        clashed += 1;
                        eprintln!(
                            "warning: {} skipped: name '{key}' already registered; \
                             add it manually under an alias",
                            path.display()
                        );
                    }
                    Ok(AddOutcome::RootRegistered { existing_key, .. }) => {
                        clashed += 1;
                        eprintln!(
                            "warning: {} skipped: already registered as '{existing_key}'",
                            path.display()
                        );
                    }
                    Ok(AddOutcome::UuidClash { existing_key, .. }) => {
                        clashed += 1;
                        eprintln!(
                            "warning: {} skipped: identity already registered as \
                             '{existing_key}'",
                            path.display()
                        );
                    }
                    Ok(AddOutcome::Aborted) => {}
                    Err(err) => {
                        clashed += 1;
                        eprintln!("warning: {} skipped: {err}", path.display());
                    }
                }
            }
            DetectVerdict::Probable { .. } => {
                probable_skipped += 1;
                if !ctx().is_quiet() {
                    eprintln!(
                        "warning: {} is probable but has no manifest; register it with \
                         'bookrack libraries add <name> {}'",
                        path.display(),
                        path.display()
                    );
                }
            }
            // scan_for_libraries only ever collects confirmed/probable.
            DetectVerdict::Unreadable { .. } | DetectVerdict::NotALibrary { .. } => {}
        }
    }
    if !ctx().is_quiet() {
        println!(
            "{registered} registered, {probable_skipped} probable skipped, \
             {clashed} clash(es), {} unreadable",
            outcome.skipped
        );
    }
    Ok(())
}

/// Which registry verb an [`add`] runs as. The commands a refusal
/// names take that verb's form: `add` names a library positionally,
/// `register` with `--name`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddVerb {
    /// `libraries add <name> <path>`.
    Add,
    /// `libraries register <path> [--name <alias>]`.
    Register,
}

impl AddVerb {
    fn as_str(self) -> &'static str {
        match self {
            Self::Add => "add",
            Self::Register => "register",
        }
    }
}

/// One `libraries add` or `libraries register` invocation.
#[derive(Debug)]
pub struct AddRequest {
    /// The verb it runs as.
    pub verb: AddVerb,
    /// `add`'s name, or `register --name`; `None` derives it from the
    /// root's manifest or directory name.
    pub key: Option<String>,
    /// The data root, as typed.
    pub path: PathBuf,
    /// `--kind`.
    pub kind: Option<LibraryKind>,
    /// `--description`.
    pub description: Option<String>,
    /// `--new-uuid`.
    pub new_uuid: bool,
    /// `add --repoint`: move the entry `key` to `path` rather than
    /// register a new one.
    pub repoint: bool,
    /// The entry's `mount_at_start` to record, `None` to keep what it
    /// records.
    pub mount_at_start: Option<bool>,
    /// `--yes`.
    pub yes: bool,
}

/// What an [`add`] left registered, for the daemon step that follows
/// it.
#[derive(Debug)]
pub struct Registered {
    /// The entry's name.
    pub name: String,
    /// Whether a daemon started with no library named mounts it.
    pub mount_at_start: bool,
}

/// `libraries add <name> <path>` and `libraries register <path>`: register
/// an existing data root, writing an identity manifest first when the
/// root has none; with `add --repoint`, move the entry `<name>` to the
/// root instead. Returns what was registered, or `None` when the
/// operator declined.
///
/// `daemon` is what a running daemon said it serves, or `None` when no
/// daemon answered: a move of a library it serves is refused, since
/// the daemon keeps holding the root the entry recorded.
pub fn add(request: AddRequest, daemon: Option<&DaemonLibraries>) -> Result<Option<Registered>> {
    let registry_path = registry_path()?;
    let path = std::path::absolute(&request.path).map_err(|e| {
        Report::new(BookrackCliError::LocalUserError {
            message: format!("cannot resolve {}: {e}", request.path.display()),
        })
    })?;
    if request.repoint {
        let name = request
            .key
            .as_deref()
            .expect("clap gives --repoint only with add's name");
        return repoint(&registry_path, name, &path, request.mount_at_start, daemon).map(Some);
    }
    let yes = request.yes;
    let confirm = |manifest: &LibraryManifest| -> std::io::Result<bool> {
        if !yes {
            eprintln!(
                "{} has no identity manifest; the following will be written:\n{}",
                path.display(),
                render_manifest_toml(manifest)
            );
        }
        confirm_destructive(
            "Write this manifest and register the library?",
            ConfirmMode::Soft,
            yes,
        )?
        .into_io_result()
    };
    let outcome = add_library(
        &registry_path,
        request.key.as_deref(),
        &path,
        request.kind.clone(),
        request.description.clone(),
        AddOptions {
            new_uuid: request.new_uuid,
            mount_at_start: request.mount_at_start,
        },
        confirm,
    )
    .map_err(op_error)?;

    match outcome {
        AddOutcome::Registered(report) => {
            render_add_report(&report);
            Ok(Some(Registered {
                name: report.key,
                mount_at_start: report.mount_at_start,
            }))
        }
        AddOutcome::Aborted => {
            eprintln!("aborted; no changes written");
            Ok(None)
        }
        AddOutcome::KeyTaken { key, existing_path } => {
            Err(key_taken(&request, &path, &key, &existing_path))
        }
        AddOutcome::RootRegistered {
            existing_key,
            existing_path,
        } => Err(root_registered(&path, &existing_key, &existing_path)),
        AddOutcome::UuidClash {
            uuid,
            existing_key,
            existing_path,
        } => resolve_uuid_clash(
            &registry_path,
            &request,
            &path,
            &UuidClash {
                uuid,
                existing_key,
                existing_path,
            },
            daemon,
        ),
    }
}

/// A root whose uuid the registry already caches, as
/// [`AddOutcome::UuidClash`] reports it.
struct UuidClash {
    uuid: String,
    existing_key: String,
    existing_path: PathBuf,
}

/// The refusal for a name the registry gives to another root: the
/// command that registers the root under another name, in the form of
/// the verb that was run.
fn key_taken(request: &AddRequest, path: &Path, key: &str, existing_path: &Path) -> Report {
    let path = quote_arg(&path.to_string_lossy()).into_owned();
    let new_uuid = if request.new_uuid { " --new-uuid" } else { "" };
    let command = match request.verb {
        AddVerb::Add => format!("bookrack libraries add <another-name> {path}{new_uuid}"),
        AddVerb::Register => {
            format!("bookrack libraries register {path} --name <alias>{new_uuid}")
        }
    };
    Report::new(BookrackCliError::InputRefused {
        problem: Problem::new(format!(
            "the name {key:?} already registers another library"
        ))
        .detail(format!(
            "The registry records {key:?} at {}.",
            existing_path.display()
        ))
        .hint(format!("Register it under another name with `{command}`.")),
    })
}

/// The refusal for a root another entry registers: it is that library,
/// so the refusal names it, and offers neither a move nor a copy —
/// re-minting its uuid would take the identity that entry caches away
/// from it.
fn root_registered(path: &Path, existing_key: &str, existing_path: &Path) -> Report {
    let name = quote_arg(existing_key);
    Report::new(BookrackCliError::InputRefused {
        problem: Problem::new(format!(
            "{} is already registered as {existing_key:?}",
            path.display()
        ))
        .detail(format!(
            "The registry records {existing_key:?} at {}.",
            existing_path.display()
        ))
        .hint(format!(
            "Name it with `--library {name}`; to register it under another name, run \
             `bookrack libraries remove {name}` first."
        )),
    })
}

/// The command that registers `path` as a copy with an identity of its
/// own, in the form of the verb that was run. A name the clash already
/// holds is left for the operator to pick.
fn copy_command(request: &AddRequest, path: &str, existing_key: &str) -> String {
    let free_key = request.key.as_deref().filter(|key| *key != existing_key);
    match (request.verb, free_key) {
        (AddVerb::Add, Some(key)) => {
            format!(
                "bookrack libraries add {} {path} --new-uuid",
                quote_arg(key)
            )
        }
        (AddVerb::Add, None) => format!("bookrack libraries add <another-name> {path} --new-uuid"),
        (AddVerb::Register, Some(key)) => format!(
            "bookrack libraries register {path} --new-uuid --name {}",
            quote_arg(key)
        ),
        (AddVerb::Register, None) => {
            format!("bookrack libraries register {path} --new-uuid --name <alias>")
        }
    }
}

/// Break a uuid clash: offer to move the existing entry to the new
/// path. `--yes` is no answer here — the two resolutions are not more
/// and less cautious versions of one action, they register different
/// things — so the operator is always asked, and a stdin that carries
/// no answer names both commands instead of picking one. A move runs as
/// `add <name> <path> --repoint` does.
fn resolve_uuid_clash(
    registry_path: &Path,
    request: &AddRequest,
    path: &Path,
    clash: &UuidClash,
    daemon: Option<&DaemonLibraries>,
) -> Result<Option<Registered>> {
    let UuidClash {
        uuid,
        existing_key,
        existing_path,
    } = clash;
    let shown = quote_arg(&path.to_string_lossy()).into_owned();
    let move_command = format!(
        "bookrack libraries add {} {shown} --repoint",
        quote_arg(existing_key)
    );
    let copy_command = copy_command(request, &shown, existing_key);
    eprintln!(
        "uuid {uuid} is already registered as {existing_key:?} at {}.",
        existing_path.display()
    );
    eprintln!("  move: {move_command}");
    eprintln!("  copy: {copy_command}");
    let move_it = confirm_destructive(
        "Enter 'move' to repoint the existing entry, anything else to abort:",
        ConfirmMode::Hard { token: "move" },
        false,
    )
    .map_err(|e| eyre::eyre!("read clash resolution: {e}"))?
    .agreed_or_refuse(
        &format!(
            "libraries {}: uuid {uuid} is already registered as {existing_key:?}",
            request.verb.as_str()
        ),
        &format!(
            "to move it (same library, new path): {move_command}; to register a copy (new \
             identity): {copy_command}"
        ),
    )?;
    if move_it {
        repoint(
            registry_path,
            existing_key,
            path,
            request.mount_at_start,
            daemon,
        )
        .map(Some)
    } else {
        Err(Report::new(BookrackCliError::LocalUserError {
            message: format!("not registered; to register a copy: {copy_command}"),
        }))
    }
}

/// Move the entry `name` to `path`, as `add --repoint` and the move
/// branch of a uuid clash both do. A library the running daemon serves
/// is refused before anything is judged or written.
fn repoint(
    registry_path: &Path,
    name: &str,
    path: &Path,
    mount_at_start: Option<bool>,
    daemon: Option<&DaemonLibraries>,
) -> Result<Registered> {
    if daemon.is_some_and(|daemon| daemon.serves(name)) {
        let name_arg = quote_arg(name);
        return Err(Report::new(BookrackCliError::InputRefused {
            problem: Problem::new(format!(
                "cannot repoint library {name:?}: the running daemon serves it"
            ))
            .detail("The daemon holds the root the entry records until the library is unmounted.")
            .hint(format!(
                "Run `bookrack libraries unmount {name_arg}`, then `bookrack libraries add \
                 {name_arg} {} --repoint`.",
                quote_arg(&path.to_string_lossy())
            )),
        }));
    }
    let report =
        repoint_registered_library(registry_path, name, path, mount_at_start).map_err(op_error)?;
    render_repoint_report(&report);
    Ok(Registered {
        name: report.name,
        mount_at_start: report.mount_at_start,
    })
}

/// `libraries remove <name> [--purge]`: forget a registry entry, and with
/// `--purge` delete its data root behind a detect gate and a typed
/// confirmation. `daemon` is what a running daemon said it serves, or
/// `None` when no daemon answered.
pub fn remove(
    name: String,
    purge: bool,
    yes: bool,
    daemon: Option<&DaemonLibraries>,
) -> Result<()> {
    let registry_path = registry_path()?;

    if purge {
        // Read the entry before removing it: the detect gate refuses to
        // delete a path that no longer looks like a data root, so an
        // entry pointing at the wrong directory cannot delete it.
        // root identity: gated; refuse_offline_write_to below, before the root lock
        let entry = find_library(&registry_path, &name)
            .map_err(config_error)?
            .ok_or_else(|| {
                Report::new(BookrackCliError::LocalUserError {
                    message: format!("no library named '{name}' in the registry"),
                })
            })?;
        // The identity check comes first: the lock file is created
        // inside the root, so a root that is not this library's must
        // be refused before it is touched at all.
        refuse_offline_write_to(&entry).map_err(root_identity_refused)?;
        // Take the data root's exclusive lock before the detect gate
        // and the confirmation: a root in use is refused before the
        // operator types the name, and the lock closes the window in
        // which a daemon could attach while the prompt is open.
        let lock = RootLock::acquire(
            &entry.data_dir,
            std::process::id(),
            "libraries remove --purge",
        )
        .map_err(|err| {
            if is_root_lock_conflict(&err) {
                Report::new(BookrackCliError::LocalUserError {
                    message: format!(
                        "refusing to purge {}: {err}; stop the daemon serving it first",
                        entry.data_dir.display()
                    ),
                })
            } else {
                err
            }
        })?;
        gate_purge_target(&entry.data_dir)?;
        let prompt = format!(
            "This deletes {} for good. Type the library name '{name}' to confirm:",
            entry.data_dir.display()
        );
        if !confirm_destructive(&prompt, ConfirmMode::Hard { token: &name }, yes)
            .map_err(|e| eyre::eyre!("read purge confirmation: {e}"))?
            .agreed_or_refuse(
                &format!("libraries remove '{name}' --purge"),
                "re-run with --yes to purge without a prompt",
            )?
        {
            eprintln!("aborted; nothing removed");
            return Ok(());
        }
        remove_library(&registry_path, &name).map_err(config_error)?;
        // Release before the delete: the lock file sits inside the tree
        // about to go, and Windows refuses to remove a file with an open
        // handle. The registry entry is already gone by now, so nothing
        // routes a new writer here through a library name.
        drop(lock);
        std::fs::remove_dir_all(&entry.data_dir)
            .map_err(|e| eyre::eyre!("purge {}: {e}", entry.data_dir.display()))?;
        if !ctx().is_quiet() {
            println!("removed '{name}' and purged {}", entry.data_dir.display());
        }
        return Ok(());
    }

    let report = remove_library(&registry_path, &name).map_err(config_error)?;
    if !ctx().is_quiet() {
        println!(
            "removed '{name}'; data at {} kept",
            report.data_dir.display()
        );
        // The entry is gone from the file; a daemon that mounted the
        // library earlier still holds its root.
        if daemon.is_some_and(|daemon| daemon.serves(&name)) {
            println!(
                "  a running daemon keeps serving it until 'bookrack libraries unmount {name}'"
            );
        }
    }
    Ok(())
}

/// `libraries config <name> [KEY=VALUE ...] [--unset KEY]`: resolve the
/// library's data root from the registry, then read or edit its
/// `config.toml`. With no sets and no unsets, print the file; otherwise
/// apply the edits in place, preserving comments.
///
/// `index_profile` is the exception: it is a data contract, not a
/// per-machine preference, so it is written to the library manifest and
/// only cached in the registry entry. Setting or unsetting it here goes
/// down the same path `index-profile apply` uses.
pub fn config(name: String, sets: Vec<(String, String)>, unset: Vec<String>) -> Result<()> {
    let registry_path = registry_path()?;
    // root identity: gated; an edit passes refuse_offline_write_to below, a print only reads
    let entry = find_library(&registry_path, &name)
        .map_err(config_error)?
        .ok_or_else(|| {
            Report::new(BookrackCliError::LocalUserError {
                message: format!("no library named '{name}' in the registry"),
            })
        })?;
    let data_dir = entry.data_dir.clone();

    if sets.is_empty() && unset.is_empty() {
        return print_root_config(&name, &data_dir);
    }

    // Every edit writes into the root, and a missing root would be
    // created by the first one: judge the root's identity before any.
    refuse_offline_write_to(&entry).map_err(root_identity_refused)?;

    // An `index_profile` reference must resolve and pass static
    // validation before it is written; stamp consistency is not checked
    // here (that is `index-profile apply`'s job).
    for (key, value) in &sets {
        if key == "index_profile"
            && let Some(refusal) = bookrack_runtime::profile::refuse_bad_profile_reference(value)
        {
            return Err(Report::new(BookrackCliError::LocalUserError {
                message: refusal,
            }));
        }
    }

    // `index_profile` is not a config.toml field any more: the manifest
    // holds it. Route it out of the config.toml write and through the
    // same truth-write-then-refresh-caches path `index-profile apply`
    // takes, so both verbs leave one story on disk.
    let profile_set = sets
        .iter()
        .find(|(key, _)| key == "index_profile")
        .map(|(_, value)| value.clone());
    let profile_unset = unset.iter().any(|key| key == "index_profile");

    // The registry's remarks on the profile being set, computed before
    // the write mints a manifest: a root with none has been shown
    // nothing. Printed, and recorded as shown, only for a human reader.
    let show_advice = !ctx().is_json() && !ctx().is_quiet();
    let advised_profile = profile_set
        .as_deref()
        .and_then(bookrack_runtime::profile::resolve_named_profile);
    let pending_advice = match (&advised_profile, show_advice) {
        (Some(profile), true) => {
            bookrack_runtime::profile::pending_advice(&data_dir, Some(profile))
        }
        _ => Vec::new(),
    };
    let file_sets: Vec<(String, String)> = sets
        .iter()
        .filter(|(key, _)| key != "index_profile")
        .cloned()
        .collect();
    // Setting the profile also sweeps a superseded config.toml
    // declaration: it sits above the registry cache in the resolution
    // chain, so leaving it would shadow the cache forever and keep the
    // drift report permanently non-empty.
    let mut file_unset = unset.clone();
    if profile_set.is_some() && !profile_unset && root_config_exists(&data_dir) {
        file_unset.push("index_profile".to_string());
    }

    set_root_config_values(&data_dir, &file_sets, &file_unset).map_err(root_config_set_error)?;

    let mut profile_written = None;
    if profile_set.is_some() || profile_unset {
        let seed = ManifestIdentitySeed {
            name: &name,
            kind: &entry.kind,
            description: entry.description.as_deref(),
            registered_uuid: entry.uuid.as_deref(),
        };
        set_manifest_index_profile(&data_dir, profile_set.as_deref(), seed).map_err(|e| {
            Report::new(BookrackCliError::LocalUserError {
                message: format!("write index_profile into the library manifest: {e}"),
            })
        })?;
        profile_written = Some(profile_set.clone());
    }

    // Refresh the registry's cached copy after either direction, so the
    // entry does not keep advertising a reference the manifest no longer
    // agrees with. A stale copy is only ever drift now — `doctor` reports
    // it and `libraries scan` repairs it — never a second truth.
    let registry_refreshed = match &profile_written {
        Some(value) if value.as_deref() != entry.index_profile.as_deref() => {
            let fields = LibraryEntryFields {
                data_dir: data_dir.clone(),
                kind: entry.kind.clone(),
                description: entry.description.clone(),
                index_profile: value.clone(),
                created_at: entry.created_at.clone(),
                uuid: entry.uuid.clone(),
                mount_at_start: None,
            };
            upsert_library_entry(&registry_path, &name, &fields).map_err(config_error)?;
            true
        }
        _ => false,
    };

    render_config_write(&name, &data_dir, &sets, &unset, registry_refreshed);
    if profile_unset {
        bookrack_runtime::profile::acknowledge_advice(&data_dir, None);
    } else if let Some(profile) = advised_profile.as_ref().filter(|_| show_advice) {
        for advice in &pending_advice {
            println!(
                "{}",
                bookrack_runtime::cmd::index_profile::advice_line(advice)
            );
        }
        bookrack_runtime::profile::acknowledge_advice(&data_dir, Some(profile));
    }
    Ok(())
}

/// Whether the root has a `config.toml` at all.
///
/// Guards the sweep of a superseded `index_profile` declaration: an
/// unset against a root with no file would materialise one. Deliberately
/// a file-existence test rather than a parse — a file carrying a key
/// this binary does not know still needs its stale declaration swept.
pub fn root_config_exists(data_dir: &Path) -> bool {
    data_dir.join(ROOT_CONFIG_NAME).exists()
}

/// Dump a library's `config.toml`: the parsed [`RootConfig`] for `--json`
/// with a `notices` array beside its keys, the raw file text (comments
/// and all) for a human reader.
fn print_root_config(name: &str, data_dir: &Path) -> Result<()> {
    if ctx().is_json() {
        let loaded = load_root_config(data_dir).map_err(config_error)?;
        let mut out = serde_json::to_value(&loaded.config).expect("root config serializes");
        out["notices"] = serde_json::to_value(&loaded.notices).expect("notices serialize");
        println!("{out}");
        return Ok(());
    }
    if ctx().is_quiet() {
        return Ok(());
    }
    let text = read_root_config_text(data_dir).map_err(config_error)?;
    if text.trim().is_empty() {
        println!(
            "'{name}' has no config.toml at {}",
            data_dir.join(bookrack_config::ROOT_CONFIG_NAME).display()
        );
    } else {
        print!("{text}");
        // The dump is the text as written, so a line that resolves to
        // nothing looks like any other; say which ones do not.
        for note in config_notice_notes(&text) {
            eprintln!("{note}");
        }
    }
    Ok(())
}

/// One `note:` line per key of the raw `config.toml` text that this
/// build does not resolve, sorted by key. A text that does not parse
/// yields none.
fn config_notice_notes(text: &str) -> Vec<String> {
    let Ok(loaded) = parse_root_config(text) else {
        return Vec::new();
    };
    loaded
        .notices
        .iter()
        .map(|notice| match notice {
            ConfigNotice::Retired { key, help, .. } => {
                format!("note: `{key}` is retired and resolves to nothing; {help}")
            }
            ConfigNotice::Unknown { key } => {
                format!("note: `{key}` is not a key this build reads and is ignored")
            }
        })
        .collect()
}

/// Report a successful edit: the keys set and unset, plus the advisory
/// notes an operator needs — a set env var shadows the file, and the
/// change only reaches a running daemon on restart. `registry_refreshed`
/// marks an `index_profile` write that also refreshed the registry
/// entry's cached copy.
fn render_config_write(
    name: &str,
    data_dir: &Path,
    sets: &[(String, String)],
    unset: &[String],
    registry_refreshed: bool,
) {
    if ctx().is_json() {
        let value = serde_json::json!({
            "ok": true,
            "name": name,
            "data_dir": data_dir.display().to_string(),
            "set": sets.iter().cloned().collect::<std::collections::BTreeMap<_, _>>(),
            "unset": unset,
            "registry_refreshed": registry_refreshed,
        });
        println!("{value}");
    } else if !ctx().is_quiet() {
        for (key, value) in sets {
            if key == "index_profile" {
                println!("set {key} = {value:?} (library manifest)");
            } else {
                println!("set {key} = {value:?}");
            }
        }
        for key in unset {
            if key == "index_profile" {
                println!("unset {key} (library manifest)");
            } else {
                println!("unset {key}");
            }
        }
    }

    if ctx().is_quiet() {
        return;
    }
    if sets.iter().any(|(key, _)| key == "index_profile") {
        eprintln!(
            "note: run 'bookrack index-profile current' to compare the profile against the \
             built index"
        );
    }
    if unset.iter().any(|key| key == "index_profile") {
        eprintln!(
            "note: a running daemon keeps serving the old profile (and any supervised \
             reranker) until it restarts"
        );
    }
    // Narrowed to what a restart is actually still for. Which
    // libraries a daemon serves, and which one is the default, are
    // changed while it runs; a root's own `config.toml` is read when
    // that library is opened, so a change to it lands on the next
    // open — which a restart forces, and so does unmounting and
    // mounting the one library.
    eprintln!(
        "note: the daemon reads this file when it opens the library, so a change applies on \
         the next open — restart it, or re-open just this library with 'bookrack libraries \
         unmount <name>' then 'bookrack libraries mount <name>'"
    );
}

/// Map a [`RootConfigSetError`] to the right exit code: an operator-input
/// fault (unknown key, invalid value, hand-corrupted file) is a user
/// error (exit 2); an I/O failure keeps the generic internal-error path.
fn root_config_set_error(err: RootConfigSetError) -> Report {
    match &err {
        RootConfigSetError::UnknownKey { .. }
        | RootConfigSetError::InvalidValue { .. }
        | RootConfigSetError::Malformed { .. } => Report::new(BookrackCliError::LocalUserError {
            message: err.to_string(),
        }),
        RootConfigSetError::Io(_) | RootConfigSetError::Write { .. } => Report::new(err),
    }
}

/// The detect gate for `remove --purge`: the target must look like a
/// data root before its bytes are deleted, so an entry that points at
/// an unrelated directory cannot destroy it. `Confirmed` — a readable
/// manifest — passes on its own. `Probable` rests on two filenames
/// alone, which `touch catalog.db corpus.db` satisfies, so it must
/// also show a real SQLite store behind at least one of the names.
/// The header probe deliberately stops short of a schema-validating
/// open: a root whose schema is older or newer than this binary is
/// still a data root the operator may purge. `Unreadable` refuses
/// with the reason rather than blending into "not a library".
fn gate_purge_target(data_dir: &Path) -> Result<()> {
    let refuse = |message: String| Report::new(BookrackCliError::LocalUserError { message });
    match detect_library(data_dir) {
        Ok(DetectVerdict::Confirmed(_)) => Ok(()),
        Ok(DetectVerdict::Probable { .. }) => {
            if ["catalog.db", "corpus.db"]
                .iter()
                .any(|name| has_sqlite_header(&data_dir.join(name)))
            {
                Ok(())
            } else {
                Err(refuse(format!(
                    "refusing to purge {}: catalog.db / corpus.db are present but neither \
                     is a SQLite database",
                    data_dir.display()
                )))
            }
        }
        Ok(DetectVerdict::Unreadable { reason }) => Err(refuse(format!(
            "refusing to purge {}: the root cannot be assessed: {reason}",
            data_dir.display()
        ))),
        _ => Err(refuse(format!(
            "refusing to purge {}: it is not a confirmed or probable data root",
            data_dir.display()
        ))),
    }
}

/// Whether the file begins with the SQLite format-3 magic bytes. An
/// empty, truncated, or non-SQLite file does not match.
fn has_sqlite_header(path: &Path) -> bool {
    use std::io::Read as _;
    const MAGIC: &[u8; 16] = b"SQLite format 3\0";
    let mut buf = [0u8; 16];
    match std::fs::File::open(path) {
        Ok(mut file) => file.read_exact(&mut buf).is_ok() && &buf == MAGIC,
        Err(_) => false,
    }
}

/// Render a successful registration, plus a read-only warning where it
/// applies.
fn render_add_report(report: &AddReport) {
    if ctx().is_json() {
        let value = serde_json::json!({
            "key": report.key,
            "data_dir": report.data_dir.display().to_string(),
            "uuid": report.uuid,
            "wrote_manifest": report.wrote_manifest,
            "read_only": report.read_only_degraded,
        });
        println!("{value}");
        return;
    }
    if ctx().is_quiet() {
        return;
    }
    if report.read_only_degraded {
        eprintln!("warning: read-only root, manifest not written; entry has no cached uuid");
    }
    let uuid = report
        .uuid
        .as_deref()
        .map(short_uuid)
        .unwrap_or_else(|| "-".to_string());
    println!(
        "registered '{}' -> {} (uuid {uuid})",
        report.key,
        report.data_dir.display()
    );
}

fn render_repoint_report(report: &RepointReport) {
    if ctx().is_json() {
        let value = serde_json::json!({
            "key": report.name,
            "data_dir": report.data_dir.display().to_string(),
            "previous": report.previous.display().to_string(),
            "uuid": report.uuid,
        });
        println!("{value}");
        return;
    }
    if ctx().is_quiet() {
        return;
    }
    println!(
        "moved '{}' -> {} (uuid {})",
        report.name,
        report.data_dir.display(),
        short_uuid(&report.uuid)
    );
}

/// The first segment of a uuid, for a compact display.
fn short_uuid(uuid: &str) -> String {
    uuid.split('-').next().unwrap_or(uuid).to_string()
}

/// Resolve the registry file the offline write verbs edit, the same way
/// the daemon's fork helper does.
pub(crate) fn registry_path() -> Result<PathBuf> {
    registry_target_path().ok_or_else(|| {
        eyre::eyre!(
            "no registry location: set BOOKRACK_REGISTRY=<path> or ensure the platform \
             config directory is available"
        )
    })
}

/// Map a [`LibraryOpError`] to a report with the right exit code: an
/// operator-input fault (bad target, unreadable identity, unknown name)
/// becomes a user error; a registry or manifest I/O failure keeps the
/// generic (internal-error) path.
fn op_error(err: LibraryOpError) -> Report {
    match &err {
        // The manifest confirmation crosses `add_library`'s
        // `io::Result<bool>` bound, so an unanswerable prompt arrives
        // here encoded as an I/O error kind. Recover it rather than
        // letting it fall into the generic internal-error path.
        LibraryOpError::Confirm(io)
            if let Some(reason) = Confirmation::no_answer_reason_from_io(io) =>
        {
            Report::new(BookrackCliError::ConfirmationUnanswerable {
                action: "libraries add".to_string(),
                reason,
                hint: "re-run with --yes to write the identity manifest without a prompt"
                    .to_string(),
            })
        }
        LibraryOpError::InvalidName { derived, .. } => {
            let rule = format!("A library name is {LIBRARY_NAME_RULE}.");
            let (detail, hint) = if *derived {
                (
                    format!("{rule} The name was taken from the root's manifest or its directory."),
                    "Give it a name: `bookrack libraries add <name> <path>`, or `bookrack \
                     libraries register <path> --name <name>`.",
                )
            } else {
                (rule, "Pick another name.")
            };
            Report::new(BookrackCliError::InputRefused {
                problem: Problem::new(err.to_string()).detail(detail).hint(hint),
            })
        }
        LibraryOpError::Repoint(refusal) => Report::new(BookrackCliError::InputRefused {
            problem: repoint_problem(refusal),
        }),
        LibraryOpError::BadTarget(_)
        | LibraryOpError::UnreadableTarget { .. }
        | LibraryOpError::Registry(ConfigError::UnknownLibrary { .. }) => {
            Report::new(BookrackCliError::LocalUserError {
                message: err.to_string(),
            })
        }
        _ => Report::new(err),
    }
}

/// Map a bare [`ConfigError`] the same way: an unknown-library fault is
/// operator input (user-error exit), everything else is generic.
/// An identity refusal as the three-part operator error it is.
/// The three-part form of a [`RepointRefusal`]: the summary names the
/// condition that does not hold, the detail what each side records,
/// the hint the command that fits what the root turns out to be.
fn repoint_problem(refusal: &RepointRefusal) -> Problem {
    let problem = Problem::new(refusal.to_string());
    match refusal {
        RepointRefusal::UnknownLibrary {
            name,
            root,
            available,
        } => {
            let detail = if available.is_empty() {
                "The registry carries no library.".to_string()
            } else {
                format!("The registry carries: {}.", available.join(", "))
            };
            problem.detail(detail).hint(format!(
                "Register the root as a new library with `bookrack libraries add {} {}`.",
                quote_arg(name),
                quote_arg(&root.to_string_lossy())
            ))
        }
        RepointRefusal::NoCachedUuid { name, root } => problem
            .detail(format!(
                "Without a cached uuid, nothing ties {name:?} to the manifest at {}.",
                root.display()
            ))
            .hint(format!(
                "If {} is {name:?}, run `bookrack libraries remove {name_arg}` and then \
                 `bookrack libraries add {name_arg} {root_arg}`.",
                root.display(),
                name_arg = quote_arg(name),
                root_arg = quote_arg(&root.to_string_lossy()),
            )),
        RepointRefusal::NoManifest { name, .. } => problem
            .detail(format!(
                "A library's data root carries {MANIFEST_FILENAME}, which records the uuid \
                 the registry caches for {name:?}."
            ))
            .hint(format!(
                "Point {name:?} at the directory that holds its {MANIFEST_FILENAME}."
            )),
        RepointRefusal::UnreadableManifest { name, reason, .. } => {
            problem.detail(format!("{reason}.")).hint(format!(
                "Repair the manifest, or point {name:?} at the directory that holds its own."
            ))
        }
        RepointRefusal::UuidDiffers {
            name,
            root,
            cached,
            found,
            found_name,
        } => problem
            .detail(format!(
                "The registry caches uuid {cached} for {name:?}; the manifest at {} records \
                 uuid {found} under the name {found_name:?}.",
                root.display()
            ))
            .hint(format!(
                "That root holds another library: register it under a name of its own with \
                 `bookrack libraries add <another-name> {}`.",
                quote_arg(&root.to_string_lossy())
            )),
    }
}

fn root_identity_refused(refusal: OfflineWriteRefusal) -> Report {
    Report::new(BookrackCliError::RootIdentityRefused {
        problem: refusal.explain(),
    })
}

pub(crate) fn config_error(err: ConfigError) -> Report {
    match &err {
        ConfigError::UnknownLibrary { .. } => Report::new(BookrackCliError::LocalUserError {
            message: err.to_string(),
        }),
        _ => Report::new(err),
    }
}

/// Render one detect verdict as a human-readable line, with an indented
/// detail line for the identity (confirmed) or the signals found.
fn print_verdict_human(path: &std::path::Path, verdict: &DetectVerdict) {
    let display = path.display();
    match verdict {
        DetectVerdict::Confirmed(m) => {
            println!("confirmed: {display}");
            println!("  name={} kind={} uuid={}", m.name, m.kind.as_str(), m.uuid);
        }
        DetectVerdict::Probable { signals } => {
            println!("probable: {display}");
            println!("  signals: {}", render_signals(signals));
        }
        DetectVerdict::Unreadable { reason } => {
            println!("unreadable: {display}");
            println!("  {reason}");
        }
        DetectVerdict::NotALibrary { signals } => {
            println!("not a library: {display}");
            if !signals.is_empty() {
                println!("  signals: {}", render_signals(signals));
            }
        }
    }
}

/// Join a signal list into a comma-separated list of on-disk names.
fn render_signals(signals: &[Signal]) -> String {
    signals
        .iter()
        .map(|s| s.filename())
        .collect::<Vec<_>>()
        .join(", ")
}

/// Render a scan outcome as a table of found roots plus a summary line
/// that always reports how many entries were skipped.
fn print_scan_human(outcome: &ScanOutcome) {
    for (path, verdict) in &outcome.found {
        let (tag, name) = match verdict {
            DetectVerdict::Confirmed(m) => ("confirmed", m.name.as_str()),
            DetectVerdict::Probable { .. } => ("probable", "-"),
            // scan_for_libraries only ever collects confirmed/probable.
            _ => ("?", "-"),
        };
        println!("{tag:<9}  {name:<20}  {}", path.display());
    }
    println!(
        "{} librar{} found, {} skipped",
        outcome.found.len(),
        if outcome.found.len() == 1 { "y" } else { "ies" },
        outcome.skipped
    );
}

/// Render a scan outcome as a JSON object: an array of `{path, verdict,
/// ...}` records and the skipped count.
fn print_scan_json(outcome: &ScanOutcome) {
    let found: Vec<DetectRecord> = outcome
        .found
        .iter()
        .map(|(path, verdict)| DetectRecord {
            path: path.display().to_string(),
            verdict,
        })
        .collect();
    let value = serde_json::json!({
        "found": found,
        "skipped": outcome.skipped,
    });
    println!(
        "{}",
        serde_json::to_string(&value).expect("scan serializes")
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn purge_gate_refuses_touched_empty_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("catalog.db"), b"").expect("touch catalog");
        std::fs::write(dir.path().join("corpus.db"), b"").expect("touch corpus");

        let err = gate_purge_target(dir.path()).expect_err("two empty files must not authorise");
        assert!(
            err.to_string().contains("neither is a SQLite database"),
            "unexpected refusal: {err}"
        );
    }

    #[test]
    fn purge_gate_accepts_a_probable_root_with_a_real_store() {
        let dir = tempfile::tempdir().expect("tempdir");
        drop(
            bookrack_catalog::Catalog::open_for_write_unbacked(&dir.path().join("catalog.db"))
                .expect("seed"),
        );
        std::fs::write(dir.path().join("corpus.db"), b"").expect("touch corpus");

        gate_purge_target(dir.path()).expect("a real store behind the name authorises");
    }

    #[test]
    fn config_notice_notes_name_each_key_the_file_declares_and_nothing_else() {
        let notes = config_notice_notes("  mcp_addr = \"127.0.0.1:9999\"\n\n[search]\ntop_k = 9\n");
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(notes[0].contains("`mcp_addr` is retired"), "{notes:?}");
        // The way out travels with the note.
        assert!(notes[0].contains("BOOKRACK_MCP_ADDR"), "{notes:?}");

        // A file with no ignored key gets no note, and a commented-out
        // line is not a declaration.
        assert!(config_notice_notes("[search]\ntop_k = 9\n").is_empty());
        assert!(config_notice_notes("# mcp_addr = \"127.0.0.1:9999\"\n").is_empty());

        // A key that merely starts with a retired name is its own,
        // unknown key.
        let longer = config_notice_notes("mcp_addr_extra = \"x\"\n");
        assert_eq!(longer.len(), 1, "{longer:?}");
        assert!(
            longer[0].contains("`mcp_addr_extra` is not a key"),
            "{longer:?}"
        );

        // Two retired lines in one file are both named, so a single dump
        // tells the operator everything to delete.
        let both = config_notice_notes("mcp_addr = \"127.0.0.1:1\"\nlog_directive = \"debug\"\n");
        assert_eq!(both.len(), 2, "{both:?}");

        // A text that does not parse has no keys to name.
        assert!(config_notice_notes("mcp_addr = \n").is_empty());
    }
}
