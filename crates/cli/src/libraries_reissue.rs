// SPDX-License-Identifier: Apache-2.0

//! `bookrack libraries reissue <name>`: write a registered library's
//! identity manifest back from what the registry caches, when the root
//! still holds the library's data and has lost the manifest.
//!
//! Every field the registry caches is taken from it: the uuid, so the
//! library keeps the identity the registry and every record keyed by it
//! know; the kind, the description, the creation time, and the index
//! profile reference. A uuid the registry does not cache is minted, and
//! that is asked first. A creation time it does not cache is the first
//! intake's. A profile reference it does not cache is read off the
//! stored vectors: none when they are stamped with the model a library
//! with no profile embeds with, else the one profile defined on this
//! host that matches them, and a refusal naming `--index-profile`
//! otherwise.
//!
//! A root that carries its manifest is refused, with one exception: a
//! manifest that names no profile is given the one `--index-profile`
//! names, when the stored vectors match it. That repairs a lost
//! reference and nothing more; changing a profile is `index-profile
//! apply`'s.
//!
//! Runs with no daemon in between, under the root's lock. A library a
//! running daemon serves is refused before the root is touched.

use std::path::Path;

use bookrack_config::{
    Config, LibraryEntry, LibraryEntryFields, LibraryManifest, MANIFEST_FILENAME,
    ManifestIdentitySeed, find_library, library_data_marker, load_manifest, new_manifest,
    render_manifest_toml, set_manifest_index_profile, upsert_library_entry, write_manifest,
};
use bookrack_core::Problem;
use bookrack_ops::reads::info::{RootFacts, read_root_facts};
use bookrack_runtime::cmd::libraries::DaemonLibraries;
use bookrack_runtime::profile::{
    ProfileInference, infer_profile_reference, refuse_bad_profile_reference, resolve_named_profile,
    sides_profile_misfits,
};
use bookrack_session::{RootLock, is_root_lock_conflict};
use eyre::{Report, Result};

use crate::error::BookrackCliError;
use crate::libraries_local::{Registered, config_error, registry_path};
use crate::render::confirm::{ConfirmMode, confirm_destructive};
use crate::render::ctx;

/// What `libraries reissue` was asked to do.
#[derive(Debug, Clone)]
pub struct ReissueRequest {
    /// The registry name of the library.
    pub name: String,
    /// The index profile to record, when the operator names it.
    pub index_profile: Option<String>,
    /// Answer the question asked before a new identity is minted.
    pub yes: bool,
}

/// Where each field of a reissued manifest came from, for the report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Source {
    Registry,
    Minted,
    FirstIntake,
    Vectors,
    DefaultModel,
    Given,
    Unknown,
}

impl Source {
    fn as_str(self) -> &'static str {
        match self {
            Source::Registry => "from the registry",
            Source::Minted => "new identity: the registry cached none",
            Source::FirstIntake => "from the first intake",
            Source::Vectors => "matched to the stored vectors",
            Source::DefaultModel => "the stored vectors are the default model's",
            Source::Given => "as given",
            Source::Unknown => "not known",
        }
    }
}

/// `libraries reissue <name> [--index-profile <p>] [--yes]`. `daemon` is
/// what a running daemon said it serves, or `None` when no daemon
/// answered. Returns the library to say the mount for, as `add` does.
pub async fn reissue(
    request: ReissueRequest,
    daemon: Option<&DaemonLibraries>,
) -> Result<Option<Registered>> {
    let registry_path = registry_path()?;
    let name = request.name.as_str();
    // root identity: gated; this verb writes the identity, under the root lock below
    let entry = find_library(&registry_path, name)
        .map_err(config_error)?
        .ok_or_else(|| {
            Report::new(BookrackCliError::LocalUserError {
                message: format!("no library named '{name}' in the registry"),
            })
        })?;
    let root = entry.data_dir.clone();
    if daemon.is_some_and(|daemon| daemon.serves(name)) {
        return Err(refused(
            Problem::new(format!(
                "cannot reissue library \"{name}\": the running daemon serves it"
            ))
            .detail("The daemon holds its data root until the library is unmounted.")
            .hint(format!(
                "Run `bookrack libraries unmount {name}`, then `bookrack libraries reissue \
                 {name}`."
            )),
        ));
    }
    // Judged before anything is written to the root, the lock file
    // included: a manifest that settles the call, a root with nothing
    // to give a manifest to, one that cannot take one.
    let manifest = load_manifest(&root).map_err(|e| {
        refused(
            Problem::new(format!(
                "cannot reissue library \"{name}\": its identity manifest cannot be read"
            ))
            .detail(format!("{e}."))
            .hint("Move the file aside if it is not a bookrack manifest, then reissue."),
        )
    })?;
    let profile_back = match &manifest {
        Some(manifest) => Some(profile_to_name_back(&entry, manifest, &request)?),
        None => {
            if library_data_marker(&root).is_none() {
                return Err(refused(
                    Problem::new(format!(
                        "cannot reissue library \"{name}\": its data root holds no library data"
                    ))
                    .detail(format!(
                        "Neither catalog.db nor papers_catalog.db is at {}. An empty mount \
                         point whose volume is not connected looks exactly like this.",
                        root.display()
                    ))
                    .hint("Reconnect the volume that holds it."),
                ));
            }
            None
        }
    };
    if !bookrack_obs::probe_writable(&root) {
        return Err(refused(
            Problem::new(format!(
                "cannot reissue library \"{name}\": its data root is read-only"
            ))
            .detail(format!(
                "{} cannot be written, so no {MANIFEST_FILENAME} can be put there; the identity \
                 check lets the library through unverified.",
                root.display()
            ))
            .hint(format!(
                "Reissue it on a host that can write the volume; `bookrack doctor --library \
                 {name}` reports it as unverified meanwhile."
            )),
        ));
    }
    let _lock =
        RootLock::acquire(&root, std::process::id(), "libraries reissue").map_err(|err| {
            if is_root_lock_conflict(&err) {
                refused(
                    Problem::new(format!(
                        "cannot reissue library \"{name}\": another process holds its data root"
                    ))
                    .detail(format!("{err:#}"))
                    .hint(
                        "Stop whatever is using it — a daemon serving it, or an offline command.",
                    ),
                )
            } else {
                err
            }
        })?;
    let facts = read_root_facts(&Config::new(root.clone())).await?;

    match profile_back {
        Some(profile) => name_profile_back(&registry_path, &entry, &profile, &facts).map(Some),
        None => write_back(&registry_path, &entry, &request, &facts),
    }
}

/// The manifest `entry` names a library by, written back with each
/// field's source; `None` when the operator declined. The manifest is
/// previewed and the question asked before a new identity is minted;
/// restoring a cached one asks nothing.
fn write_back(
    registry_path: &Path,
    entry: &LibraryEntry,
    request: &ReissueRequest,
    facts: &RootFacts,
) -> Result<Option<Registered>> {
    let name = entry.name.as_str();
    let (index_profile, profile_source) = profile_to_record(entry, request, facts)?;
    let mut manifest = new_manifest(name, entry.kind.clone(), entry.description.clone());
    let uuid_source = match &entry.uuid {
        Some(uuid) => {
            manifest.uuid = uuid.clone();
            Source::Registry
        }
        None => Source::Minted,
    };
    let created_source = match (&entry.created_at, &facts.first_intake_at) {
        (Some(at), _) => {
            manifest.created_at = Some(at.clone());
            Source::Registry
        }
        (None, Some(at)) => {
            manifest.created_at = Some(at.clone());
            Source::FirstIntake
        }
        (None, None) => {
            manifest.created_at = None;
            Source::Unknown
        }
    };
    manifest.index_profile = index_profile;
    if uuid_source == Source::Minted {
        if !request.yes {
            eprintln!(
                "the registry caches no uuid for \"{name}\"; the following will be written to \
                 {}:\n{}",
                entry.data_dir.display(),
                render_manifest_toml(&manifest)
            );
        }
        let agreed = confirm_destructive(
            "Write this manifest under a new identity?",
            ConfirmMode::Soft,
            request.yes,
        )
        .map_err(|e| eyre::eyre!("read reissue confirmation: {e}"))?
        .agreed_or_refuse(
            &format!("libraries reissue {name}"),
            "re-run with --yes to write the manifest under a new identity without a prompt",
        )?;
        if !agreed {
            eprintln!("aborted; nothing written");
            return Ok(None);
        }
    }
    write_manifest(&entry.data_dir, &manifest)?;
    upsert_library_entry(
        registry_path,
        name,
        &LibraryEntryFields {
            data_dir: entry.data_dir.clone(),
            kind: entry.kind.clone(),
            description: entry.description.clone(),
            index_profile: manifest.index_profile.clone(),
            created_at: manifest.created_at.clone(),
            uuid: Some(manifest.uuid.clone()),
            mount_at_start: None,
        },
    )
    .map_err(config_error)?;
    if !ctx().is_quiet() {
        println!(
            "reissued '{name}': wrote {}",
            entry.data_dir.join(MANIFEST_FILENAME).display()
        );
        println!("  uuid {} ({})", manifest.uuid, uuid_source.as_str());
        println!(
            "  created_at {} ({})",
            manifest.created_at.as_deref().unwrap_or("-"),
            created_source.as_str()
        );
        match &manifest.index_profile {
            Some(profile) => println!("  index_profile {profile} ({})", profile_source.as_str()),
            None => println!("  index_profile none ({})", profile_source.as_str()),
        }
    }
    Ok(Some(Registered {
        name: name.to_string(),
        mount_at_start: entry.mount_at_start,
    }))
}

/// The profile reference a manifest written back records, and where it
/// came from: the one `--index-profile` names, checked against the
/// stored vectors; else the registry's cached copy; else what the
/// vectors say ([`infer_profile_reference`]).
fn profile_to_record(
    entry: &LibraryEntry,
    request: &ReissueRequest,
    facts: &RootFacts,
) -> Result<(Option<String>, Source)> {
    let name = entry.name.as_str();
    if let Some(profile) = &request.index_profile {
        check_given_profile(name, profile, facts)?;
        return Ok((Some(profile.clone()), Source::Given));
    }
    if let Some(profile) = &entry.index_profile {
        return Ok((Some(profile.clone()), Source::Registry));
    }
    let cfg = Config::new(entry.data_dir.clone());
    match infer_profile_reference(&cfg, facts) {
        ProfileInference::NoReference => Ok((None, Source::DefaultModel)),
        ProfileInference::Matched(profile) => Ok((Some(profile), Source::Vectors)),
        ProfileInference::Undecided(candidates) => {
            let matching = match candidates.as_slice() {
                [] => "no profile defined on this host matches them".to_string(),
                several => format!("{} match them", several.join(", ")),
            };
            Err(refused(
                Problem::new(format!(
                    "cannot reissue library \"{name}\": the index profile its vectors were built \
                     under is not known"
                ))
                .detail(format!(
                    "The registry caches no index profile for \"{name}\", and its vectors are \
                     stamped with another model than a library with no profile embeds with; \
                     {matching}."
                ))
                .hint(format!(
                    "Name it with `bookrack libraries reissue {name} --index-profile <name>`."
                )),
            ))
        }
    }
}

/// Refuse `profile` unless it resolves, passes validation, and
/// describes the model and width the stored vectors are stamped with.
fn check_given_profile(name: &str, profile: &str, facts: &RootFacts) -> Result<()> {
    if let Some(refusal) = refuse_bad_profile_reference(profile) {
        return Err(Report::new(BookrackCliError::LocalUserError {
            message: refusal,
        }));
    }
    let Some(resolved) = resolve_named_profile(profile) else {
        return Err(Report::new(BookrackCliError::LocalUserError {
            message: format!("index profile '{profile}' does not resolve"),
        }));
    };
    let misfits = sides_profile_misfits(&resolved, facts);
    if misfits.is_empty() {
        return Ok(());
    }
    let sides: Vec<String> = misfits
        .iter()
        .map(|(side, model, dim)| format!("its {side} vectors are stamped {model} at width {dim}"))
        .collect();
    Err(refused(
        Problem::new(format!(
            "cannot reissue library \"{name}\" under the index profile \"{profile}\": its \
             vectors were built under another"
        ))
        .detail(format!(
            "\"{profile}\" declares {} at width {}, and {}.",
            resolved.embed.model,
            resolved.embed.dim,
            sides.join(", and ")
        ))
        .hint("Name the profile the vectors were built under."),
    ))
}

/// The profile `--index-profile` names back on a root that carries
/// its manifest: refused unless the manifest names none and the flag
/// names one.
fn profile_to_name_back(
    entry: &LibraryEntry,
    manifest: &LibraryManifest,
    request: &ReissueRequest,
) -> Result<String> {
    let name = entry.name.as_str();
    let carries = || {
        Problem::new(format!(
            "cannot reissue library \"{name}\": its data root carries an identity manifest"
        ))
        .detail(format!(
            "The manifest at {} records uuid {}.",
            entry.data_dir.join(MANIFEST_FILENAME).display(),
            manifest.uuid
        ))
    };
    match (&request.index_profile, &manifest.index_profile) {
        (Some(profile), None) => Ok(profile.clone()),
        (None, None) => Err(refused(carries().hint(format!(
            "Nothing needs reissuing. To name the index profile its vectors were built under, \
             run `bookrack libraries reissue {name} --index-profile <name>`."
        )))),
        (_, Some(current)) => Err(refused(carries().hint(format!(
            "Its index profile is \"{current}\"; `bookrack index-profile apply` changes it."
        )))),
    }
}

/// Write `profile` into the manifest of a root that carries one naming
/// none, once the stored vectors are shown to match it, and cache it on
/// the entry.
fn name_profile_back(
    registry_path: &Path,
    entry: &LibraryEntry,
    profile: &str,
    facts: &RootFacts,
) -> Result<Registered> {
    let name = entry.name.as_str();
    check_given_profile(name, profile, facts)?;
    let seed = ManifestIdentitySeed {
        name,
        kind: &entry.kind,
        description: entry.description.as_deref(),
        registered_uuid: entry.uuid.as_deref(),
    };
    set_manifest_index_profile(&entry.data_dir, Some(profile), seed).map_err(|e| {
        Report::new(BookrackCliError::LocalUserError {
            message: format!("write index_profile into the library manifest: {e}"),
        })
    })?;
    upsert_library_entry(
        registry_path,
        name,
        &LibraryEntryFields {
            data_dir: entry.data_dir.clone(),
            kind: entry.kind.clone(),
            description: entry.description.clone(),
            index_profile: Some(profile.to_string()),
            created_at: entry.created_at.clone(),
            uuid: entry.uuid.clone(),
            mount_at_start: None,
        },
    )
    .map_err(config_error)?;
    if !ctx().is_quiet() {
        println!(
            "reissued '{name}': index_profile {profile} written to {}",
            entry.data_dir.join(MANIFEST_FILENAME).display()
        );
    }
    Ok(Registered {
        name: name.to_string(),
        mount_at_start: entry.mount_at_start,
    })
}

fn refused(problem: Problem) -> Report {
    Report::new(BookrackCliError::InputRefused { problem })
}
