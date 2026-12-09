// SPDX-License-Identifier: Apache-2.0

//! Effective index-profile assembly and the apply-plan derivation.
//!
//! A library's profile reference can sit in two places — its manifest
//! and its registry entry — and picking between them lives in
//! `bookrack_config` ([`effective_profile_reference`]). This module
//! reads both sources fresh per call, hands them to that chain, and
//! resolves the named profile; every embed-model consumer in this crate
//! goes through it so the `profile > default` chain applies uniformly.
//!
//! The second half of the module is the offline planning layer behind
//! `index-profile apply`: read the built stamps and the persisted ANN
//! configuration per pipeline, compare them against a target profile,
//! and derive the ordered action list that reconciles the difference.
//! The derivation is pure; executing the actions is the CLI
//! orchestrator's job.

use std::path::{Path, PathBuf};

use bookrack_config::advice_record::{advice_record_path, record_seen, seen_keys};
use bookrack_config::{
    Config, DaemonConfig, EmbedConfig, LibraryConfig, effective_profile_reference, list_libraries,
    load_manifest, profile_reference_drift, registry_profile_ref_in, registry_target_path,
};
// The origin and drift types live in `bookrack_config` beside the
// resolution chain; re-exported so `crate::profile::ProfileRefOrigin`
// keeps naming them for this crate's callers.
pub use bookrack_config::{ProfileRefDrift, ProfileRefOrigin};
use bookrack_core::ItemKind;
use bookrack_index_profile::{
    Advice, AnnKind, AnnSpec, IndexProfile, ProfileOrigin, USER_PROFILE_DIR_NAME, advise,
    has_errors, list_profiles, resolve, validate,
};
use bookrack_ops::reads::info::{RootFacts, StoreHealth, probe_corpus_stamps, probe_vectors_meta};
use bookrack_ops::{AnnConfig, IndexStamps, KindStores};
use eyre::{Result, eyre};

use bookrack_ops::input_error::CmdInputError;

/// The profile a library effectively runs under, with the reference that
/// selected it.
#[derive(Debug, Clone)]
pub struct EffectiveProfile {
    /// Which source the reference was read from.
    pub origin: ProfileRefOrigin,
    /// Which source the profile *definition* was read from — a second
    /// axis: `origin` says who named the profile, this says who
    /// defined it. A user file and a built-in of the same name are
    /// otherwise indistinguishable to a caller.
    pub source: ProfileOrigin,
    /// The resolved profile.
    pub profile: IndexProfile,
    /// Sources naming a different profile than the effective one. Empty
    /// in the healthy case; a report, never a reason to refuse.
    pub drift: Vec<ProfileRefDrift>,
}

/// The per-user index-profile directory, beside `registry.toml`. `None`
/// when no config location resolves; built-in profiles still resolve by
/// name against the relative fallback the callers substitute.
pub fn user_profile_dir() -> Option<PathBuf> {
    registry_target_path()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .map(|d| d.join(USER_PROFILE_DIR_NAME))
}

/// The `index_profile` the registry records for the library `cfg`
/// serves: matched by registry name when the selection carried one,
/// otherwise by data root. `None` when no entry matches or none records
/// a profile.
fn registry_profile_ref(cfg: &Config) -> Option<String> {
    // root identity: registry
    let entries = list_libraries().ok().flatten()?;
    registry_profile_ref_in(&entries, cfg.library(), cfg.data_dir())
}

/// The manifest's profile reference, re-read from disk at call time.
///
/// Daemon RPC handlers hold a `Config` captured at bring-up; re-reading
/// keeps a declaration written after bring-up (e.g. by `index-profile
/// apply`, which declares before it acts) visible to every handler
/// without a restart. Offline callers parse a fresh `Config` per
/// process, so for them the snapshot and the file agree anyway.
///
/// A manifest that cannot be read counts as absent: resolution must not
/// fail because a root carries a corrupt or future-versioned identity
/// file, matching how `identify_library` treats one.
fn fresh_manifest_profile_ref(cfg: &Config) -> Option<String> {
    load_manifest(cfg.data_dir())
        .ok()
        .flatten()
        .and_then(|m| m.index_profile)
}

/// Resolve the effective index profile for the library `cfg` serves.
///
/// `Ok(None)` when neither source references a profile — the library
/// then runs on the default embed model. Sources that disagree do not
/// fail: the manifest wins and the registry cache is reported as
/// [`EffectiveProfile::drift`]. Errors when the referenced profile does
/// not resolve.
pub fn effective_index_profile(cfg: &Config) -> Result<Option<EffectiveProfile>> {
    let manifest_ref = fresh_manifest_profile_ref(cfg);
    effective_index_profile_in(cfg, manifest_ref.as_deref())
}

/// [`effective_index_profile`] against an already-read manifest
/// reference, so [`effective_embed_config`] reads the file once per
/// call.
fn effective_index_profile_in(
    cfg: &Config,
    manifest_ref: Option<&str>,
) -> Result<Option<EffectiveProfile>> {
    let registry_ref = registry_profile_ref(cfg);
    let Some((name, origin)) = effective_profile_reference(manifest_ref, registry_ref.as_deref())
    else {
        return Ok(None);
    };
    let drift = profile_reference_drift(manifest_ref, registry_ref.as_deref());

    let dir = user_profile_dir();
    // A name that resolves to nothing is a value outside a closed set,
    // and the set is what the caller needs back. A profile that exists
    // and fails to load is not: reading or parsing a file the operator
    // already wrote has no argument to correct, so it keeps its own
    // reporting.
    let (profile, source) = resolve(dir.as_deref(), &name)
        .map_err(|e| eyre!("index profile '{name}' failed to load: {e}"))?
        .ok_or_else(|| CmdInputError::BadArgument {
            arg: "index_profile",
            value: name.clone(),
            expected: list_profiles(dir.as_deref())
                .into_iter()
                .map(|entry| entry.name)
                .collect::<Vec<_>>()
                .join(", "),
        })?;

    Ok(Some(EffectiveProfile {
        origin,
        source,
        profile,
        drift,
    }))
}

/// The [`EmbedConfig`] for `cfg`'s library: the effective profile's
/// model, or the hardcoded default when no profile is in effect, with
/// the endpoint and pacing `daemon` resolved. Fails when the profile
/// does not resolve, so a handler cannot embed under a configuration
/// the daemon would refuse to start with.
pub fn effective_embed_config(cfg: &Config, daemon: &DaemonConfig) -> Result<EmbedConfig> {
    effective_embed_declaration(cfg, daemon).map(|(embed, _)| embed)
}

/// The embed model `cfg`'s library is built with: the effective
/// profile's, or the hardcoded default when no profile is in effect.
/// Fails when the profile does not resolve.
pub fn effective_embed_model(cfg: &Config) -> Result<String> {
    let manifest_ref = fresh_manifest_profile_ref(cfg);
    let effective = effective_index_profile_in(cfg, manifest_ref.as_deref())?;
    let model = effective.as_ref().map(|e| e.profile.embed.model.as_str());
    Ok(LibraryConfig::resolve(cfg.root_config(), model).embed_model)
}

/// The embed dimension the effective index profile declares. Carries the
/// whole profile: a refusal quotes its name, and its hint re-validates
/// the profile at the dimension the backend produces.
#[derive(Debug, Clone)]
pub struct EmbedDeclaration {
    /// The effective profile.
    pub profile: IndexProfile,
}

impl EmbedDeclaration {
    /// The declaring profile's name.
    pub fn name(&self) -> &str {
        &self.profile.name
    }

    /// The declared `embed.dim`.
    pub fn dim(&self) -> u32 {
        self.profile.embed.dim
    }
}

/// [`effective_embed_config`] together with the profile that declared
/// it, `None` when no profile is in effect and the model is the
/// built-in default. Reads the manifest once for both.
pub fn effective_embed_declaration(
    cfg: &Config,
    daemon: &DaemonConfig,
) -> Result<(EmbedConfig, Option<EmbedDeclaration>)> {
    let manifest_ref = fresh_manifest_profile_ref(cfg);
    let effective = effective_index_profile_in(cfg, manifest_ref.as_deref())?;
    let model = effective.as_ref().map(|e| e.profile.embed.model.as_str());
    let library = LibraryConfig::resolve(cfg.root_config(), model);
    let embed = daemon.embed_config(&library.embed_model);
    let declaration = effective.map(|e| EmbedDeclaration { profile: e.profile });
    Ok((embed, declaration))
}

/// Whether a source names a profile for the library `cfg` serves: its
/// manifest, read fresh, or its registry entry's cached copy.
pub fn names_a_profile(cfg: &Config) -> bool {
    let manifest_ref = fresh_manifest_profile_ref(cfg);
    let registry_ref = registry_profile_ref(cfg);
    effective_profile_reference(manifest_ref.as_deref(), registry_ref.as_deref()).is_some()
}

/// Each side of `facts` holding vectors with both an embed-model and a
/// width stamp, as `(side, embed_model, vector_dim)`. A side whose
/// store is empty, or whose corpus is unstamped, says nothing about the
/// profile its vectors were built under.
pub fn built_embeddings(facts: &RootFacts) -> Vec<(&'static str, String, String)> {
    [
        (Pipeline::Books, &facts.books),
        (Pipeline::Papers, &facts.papers),
    ]
    .into_iter()
    .filter(|(_, side)| side.has_vectors)
    .filter_map(|(pipeline, side)| {
        Some((
            pipeline.as_str(),
            side.stamps.embed_model.clone()?,
            side.stamps.vector_dim.clone()?,
        ))
    })
    .collect()
}

/// Whether the library `cfg` serves has lost the reference to the
/// profile its vectors were built under: no source names one
/// ([`names_a_profile`]), and a side holding vectors is stamped with
/// another model or width than a library with no profile embeds at —
/// the default model, at `probed_dim`, the width the backend produces.
/// Returns the sides that disagree, `None` when the library has not
/// lost a reference.
///
/// The chunk and normalize stamps take no part: they are this build's
/// constants, not a profile's, and a library behind on them has a
/// stamp to refresh, not a profile to name.
pub fn lost_profile_reference(
    cfg: &Config,
    facts: &RootFacts,
    probed_dim: u32,
) -> Option<Vec<(&'static str, String, String)>> {
    if names_a_profile(cfg) {
        return None;
    }
    let default_model = LibraryConfig::resolve(cfg.root_config(), None).embed_model;
    sides_built_otherwise(facts, &default_model, probed_dim)
}

/// The sides of `facts` whose vectors are stamped with another model
/// than `model` or another width than `dim`, `None` when none is.
fn sides_built_otherwise(
    facts: &RootFacts,
    model: &str,
    dim: u32,
) -> Option<Vec<(&'static str, String, String)>> {
    let dim = dim.to_string();
    let differ: Vec<_> = built_embeddings(facts)
        .into_iter()
        .filter(|(_, built_model, built_dim)| built_model != model || *built_dim != dim)
        .collect();
    (!differ.is_empty()).then_some(differ)
}

/// The profiles defined on this host — user files over built-ins —
/// whose embed model and width match the vectors on every side of
/// `facts` that holds them, sorted. When more than one matches, those
/// whose ANN knob also matches what every side persisted are kept, if
/// any is. Empty when no side holds stamped vectors.
pub fn profiles_matching(facts: &RootFacts) -> Vec<String> {
    let dir = user_profile_dir();
    let defined = list_profiles(dir.as_deref())
        .into_iter()
        .filter_map(|entry| resolve(dir.as_deref(), &entry.name).ok().flatten())
        .map(|(profile, _)| profile);
    pick_profiles(defined, facts)
}

/// [`profiles_matching`] over the profiles `defined`.
fn pick_profiles(
    defined: impl IntoIterator<Item = IndexProfile>,
    facts: &RootFacts,
) -> Vec<String> {
    let built = built_embeddings(facts);
    if built.is_empty() {
        return Vec::new();
    }
    let matching: Vec<IndexProfile> = defined
        .into_iter()
        .filter(|profile| sides_profile_misfits(profile, facts).is_empty())
        .collect();
    let persisted: Vec<&AnnConfig> = [&facts.books, &facts.papers]
        .into_iter()
        .filter(|side| side.has_vectors)
        .filter_map(|side| side.ann.as_ref())
        .collect();
    let narrowed: Vec<&IndexProfile> = matching
        .iter()
        .filter(|profile| {
            persisted
                .iter()
                .all(|ann| ann_matches_profile(ann, &profile.ann))
        })
        .collect();
    let mut names: Vec<String> = if matching.len() > 1 && !narrowed.is_empty() {
        narrowed
            .iter()
            .map(|profile| profile.name.clone())
            .collect()
    } else {
        matching
            .iter()
            .map(|profile| profile.name.clone())
            .collect()
    };
    names.sort();
    names
}

/// What the stores of a library with no profile reference say it
/// should name, for a manifest written back without one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProfileInference {
    /// No reference: no side holds stamped vectors, or every side's are
    /// stamped with the model a library with no profile embeds with.
    /// Such a library ran with no reference, and keeps running so.
    NoReference,
    /// Exactly one profile defined on this host matches the vectors.
    Matched(String),
    /// The vectors are stamped with another model, and the profiles
    /// that match them are not exactly one: the candidates, sorted,
    /// possibly none.
    Undecided(Vec<String>),
}

/// Infer the profile reference the library under `cfg`'s root ran
/// with from what `facts` records: see [`ProfileInference`].
pub fn infer_profile_reference(cfg: &Config, facts: &RootFacts) -> ProfileInference {
    let default_model = LibraryConfig::resolve(cfg.root_config(), None).embed_model;
    let built = built_embeddings(facts);
    if built.iter().all(|(_, model, _)| *model == default_model) {
        return ProfileInference::NoReference;
    }
    match profiles_matching(facts).as_slice() {
        [only] => ProfileInference::Matched(only.clone()),
        candidates => ProfileInference::Undecided(candidates.to_vec()),
    }
}

/// The sides of `facts` whose vectors `profile` does not describe: an
/// embed model or width other than the profile declares. Empty when
/// the profile fits every side that holds stamped vectors.
pub fn sides_profile_misfits(
    profile: &IndexProfile,
    facts: &RootFacts,
) -> Vec<(&'static str, String, String)> {
    built_embeddings(facts)
        .into_iter()
        .filter(|(_, model, dim)| {
            profile.embed.model != *model || profile.embed.dim.to_string() != *dim
        })
        .collect()
}

/// The profile `name` resolves to — a user file over a built-in — or
/// `None` when it does not resolve or fails to load.
pub fn resolve_named_profile(name: &str) -> Option<IndexProfile> {
    let dir = user_profile_dir();
    resolve(dir.as_deref(), name)
        .ok()
        .flatten()
        .map(|(profile, _)| profile)
}

/// The registry's remarks on `profile` that the library at `data_dir`
/// has not been shown. A write that points the library at `profile`
/// prints these; `None` — dropping the reference — has none. A library
/// with no manifest has no identity to record against, so everything is
/// pending.
pub fn pending_advice(data_dir: &Path, profile: Option<&IndexProfile>) -> Vec<Advice> {
    pending_advice_in(advice_record_path().as_deref(), data_dir, profile)
}

/// [`pending_advice`] against an explicit record location.
fn pending_advice_in(
    record: Option<&Path>,
    data_dir: &Path,
    profile: Option<&IndexProfile>,
) -> Vec<Advice> {
    let Some(profile) = profile else {
        return Vec::new();
    };
    let all = advise(profile);
    let Some((record, uuid)) = advice_record_target(record, data_dir) else {
        return all;
    };
    let seen = seen_keys(&record, &uuid);
    all.into_iter()
        .filter(|a| !seen.contains(&a.key()))
        .collect()
}

/// Record that the library at `data_dir` has been shown the remarks on
/// `profile`, replacing what it was shown before; `None` clears the
/// record. Called once a write has printed its remarks and committed.
/// A failure only warns: the write itself stands, and the cost is one
/// remark printed again.
pub fn acknowledge_advice(data_dir: &Path, profile: Option<&IndexProfile>) {
    acknowledge_advice_in(advice_record_path().as_deref(), data_dir, profile);
}

/// [`acknowledge_advice`] against an explicit record location.
fn acknowledge_advice_in(record: Option<&Path>, data_dir: &Path, profile: Option<&IndexProfile>) {
    let Some((record, uuid)) = advice_record_target(record, data_dir) else {
        return;
    };
    let keys = profile
        .map(|p| advise(p).iter().map(Advice::key).collect())
        .unwrap_or_default();
    if let Err(e) = record_seen(&record, &uuid, &keys) {
        eprintln!(
            "warning: could not record the notes shown for this library in {}: {e}",
            record.display()
        );
    }
}

/// The record file and the library's manifest uuid, when both exist.
fn advice_record_target(record: Option<&Path>, data_dir: &Path) -> Option<(PathBuf, String)> {
    let record = record?.to_path_buf();
    let manifest = load_manifest(data_dir).ok().flatten()?;
    Some((record, manifest.uuid))
}

/// Write gate for an `index_profile` reference: the name must resolve
/// and pass static validation. Returns the human-readable refusal when
/// it does not; the caller maps it to its user-error exit path. Stamp
/// consistency is deliberately not checked — reconciling a valid
/// profile against a built index is `index-profile apply`'s job.
pub fn refuse_bad_profile_reference(name: &str) -> Option<String> {
    let dir = user_profile_dir();
    match resolve(dir.as_deref(), name) {
        Err(e) => Some(format!("index profile '{name}' failed to load: {e}")),
        Ok(None) => Some(format!(
            "index profile '{name}' is not defined; \
             `bookrack index-profile list` shows the available names"
        )),
        Ok(Some((profile, _))) => has_errors(&validate(&profile)).then(|| {
            format!(
                "index profile '{name}' has validation errors; \
                 run `bookrack index-profile validate {name}`"
            )
        }),
    }
}

/// One of the two indexed pipelines a library can carry. The same
/// profile governs both; each pipeline keeps its own corpus database,
/// LanceDB directory, and stamp record, so plans derive per pipeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pipeline {
    /// The book pipeline: `corpus.db` and `lancedb/`.
    Books,
    /// The paper pipeline: `papers_corpus.db` and `lancedb_papers/`.
    Papers,
}

impl Pipeline {
    /// Both pipelines, in rendering order.
    pub const ALL: [Pipeline; 2] = [Pipeline::Books, Pipeline::Papers];

    /// Stable label for section headers and JSON.
    pub fn as_str(self) -> &'static str {
        match self {
            Pipeline::Books => "books",
            Pipeline::Papers => "papers",
        }
    }

    /// The item kind the pipeline indexes.
    pub fn kind(self) -> ItemKind {
        match self {
            Pipeline::Books => ItemKind::Book,
            Pipeline::Papers => ItemKind::Paper,
        }
    }

    /// The pipeline's stores under the data root `data_dir`.
    pub fn stores(self, data_dir: &Path) -> KindStores {
        KindStores::from_config(&Config::new(data_dir.to_path_buf()), self.kind())
            .expect("an indexed pipeline's kind has stores of its own")
    }

    /// The pipeline's corpus database under `data_dir`.
    pub fn corpus_db(self, data_dir: &Path) -> PathBuf {
        self.stores(data_dir).corpus_db
    }

    /// The pipeline's LanceDB directory under `data_dir`.
    pub fn lancedb_dir(self, data_dir: &Path) -> PathBuf {
        self.stores(data_dir).lancedb_dir
    }

    /// The stamps this binary would record for the pipeline after a
    /// clean build under `model`/`dim`. Both pipelines chunk and
    /// normalize under the same versions, so the answer is one.
    pub fn target_stamps(self, model: &str, dim: u32) -> IndexStamps {
        bookrack_ops::pipeline::common::stamps::current_index_stamps(model, dim)
    }
}

/// The four index stamps as recorded in a corpus database, each `None`
/// when its key is unset. Distinguishes "stamped with a different
/// value" (a real divergence) from "not stamped at all" (metadata
/// drift a `stamps reconcile` repairs).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BuiltStamps {
    /// `index_meta` `embed_model`.
    pub embed_model: Option<String>,
    /// `index_meta` `vector_dim`.
    pub vector_dim: Option<u32>,
    /// `index_meta` `chunk_version`.
    pub chunk_version: Option<u32>,
    /// `index_meta` `normalize_version`.
    pub normalize_version: Option<u32>,
}

impl BuiltStamps {
    /// `true` when no stamp key is set at all.
    pub fn is_unstamped(&self) -> bool {
        self.embed_model.is_none()
            && self.vector_dim.is_none()
            && self.chunk_version.is_none()
            && self.normalize_version.is_none()
    }

    /// `true` when every stamp key is set.
    pub fn is_fully_stamped(&self) -> bool {
        self.embed_model.is_some()
            && self.vector_dim.is_some()
            && self.chunk_version.is_some()
            && self.normalize_version.is_some()
    }

    /// The `(embed_model, vector_dim)` pair when both are stamped — the
    /// two-field view callers that predate the four-stamp record use.
    pub fn embed_pair(&self) -> Option<(String, u32)> {
        Some((self.embed_model.clone()?, self.vector_dim?))
    }
}

/// The index stamps recorded in the corpus database at `corpus_db`.
/// `Ok(None)` means the database file does not exist (no index has
/// been built); `Err` carries the open failure's cause chain,
/// flattened, when the file exists but cannot be opened — corruption,
/// a newer schema, or a lock — so callers can tell "unbuilt" from
/// "unreadable" instead of collapsing both into a skipped check. A
/// database that opens but carries no stamps returns an unstamped
/// record, not `Ok(None)`.
pub fn built_stamps(corpus_db: &Path) -> Result<Option<BuiltStamps>, String> {
    match probe_corpus_stamps(corpus_db) {
        StoreHealth::Absent => Ok(None),
        StoreHealth::Healthy(stamps) => Ok(Some(BuiltStamps {
            embed_model: stamps.embed_model,
            vector_dim: stamps.vector_dim.and_then(|v| v.parse().ok()),
            chunk_version: stamps.chunk_version.and_then(|v| v.parse().ok()),
            normalize_version: stamps.normalize_version.and_then(|v| v.parse().ok()),
        })),
        StoreHealth::Unreadable(e) => Err(bookrack_core::error_chain(&e)),
    }
}

/// Field-level differences between the stamps a clean build would
/// record (`target`) and the stamps actually recorded (`built`). Empty
/// means consistent. A key that is stamped with another value reports
/// the divergence; a key that is missing entirely reports the gap.
pub fn profile_stamp_findings(target: &IndexStamps, built: &BuiltStamps) -> Vec<String> {
    let mut findings = Vec::new();
    match built.embed_model.as_deref() {
        Some(model) if model != target.embed_model => findings.push(format!(
            "embed.model: profile declares '{}' but the built index is stamped '{model}'",
            target.embed_model
        )),
        Some(_) => {}
        None => findings.push("embed.model: the built index has no embed_model stamp".to_string()),
    }
    match built.vector_dim {
        Some(dim) if dim != target.vector_dim => findings.push(format!(
            "embed.dim: profile declares {} but the built index is stamped {dim}",
            target.vector_dim
        )),
        Some(_) => {}
        None => findings.push("embed.dim: the built index has no vector_dim stamp".to_string()),
    }
    match built.chunk_version {
        Some(v) if v != target.chunk_version => findings.push(format!(
            "chunk_version: this binary chunks at version {} but the built index \
             is stamped {v}",
            target.chunk_version
        )),
        Some(_) => {}
        None => {
            findings.push("chunk_version: the built index has no chunk_version stamp".to_string())
        }
    }
    match built.normalize_version {
        Some(v) if v != target.normalize_version => findings.push(format!(
            "normalize_version: this binary normalizes at version {} but the built \
             index is stamped {v}",
            target.normalize_version
        )),
        Some(_) => {}
        None => findings
            .push("normalize_version: the built index has no normalize_version stamp".to_string()),
    }
    findings
}

/// Everything the plan derivation reads from one pipeline's on-disk
/// state. Assembled by [`read_pipeline_state`]; kept as plain data so
/// the derivation itself stays pure and table-testable.
#[derive(Debug, Clone, Default)]
pub struct PipelineState {
    /// The recorded stamps, or `None` when the corpus database is
    /// missing.
    pub built: Option<BuiltStamps>,
    /// The persisted ANN configuration from `vectors_meta.json`, or
    /// `None` when no meta file exists (a fresh or legacy store).
    pub ann: Option<AnnConfig>,
    /// Whether the pipeline's LanceDB chunks table exists on disk.
    pub has_chunks: bool,
}

/// Read one pipeline's [`PipelineState`] from disk. Offline and
/// read-only. A malformed `vectors_meta.json` is an error rather than a
/// silent "no ANN": deriving a rebuild over a store this binary cannot
/// interpret would guess where the operator must decide. An existing
/// corpus database that cannot be opened is an error for the same
/// reason, rather than a silent "unbuilt".
pub fn read_pipeline_state(data_dir: &Path, pipeline: Pipeline) -> Result<PipelineState> {
    let lancedb_dir = pipeline.lancedb_dir(data_dir);
    let ann = match probe_vectors_meta(&lancedb_dir) {
        StoreHealth::Absent | StoreHealth::Healthy(None) => None,
        StoreHealth::Healthy(Some(meta)) => Some(AnnConfig::from_meta(&meta).map_err(|e| {
            eyre!(
                "{} vectors_meta.json is not readable by this binary: {e}",
                pipeline.as_str()
            )
        })?),
        StoreHealth::Unreadable(e) => {
            return Err(eyre!(
                "{} vectors_meta.json failed to load: {e}",
                pipeline.as_str()
            ));
        }
    };
    Ok(PipelineState {
        built: built_stamps(&pipeline.corpus_db(data_dir)).map_err(|reason| {
            eyre!(
                "{} corpus database cannot be opened: {reason}",
                pipeline.as_str()
            )
        })?,
        ann,
        // The chunks table materializes as a `chunks.lance` directory;
        // checking for it avoids opening the store just to probe
        // existence.
        has_chunks: lancedb_dir.join("chunks.lance").is_dir(),
    })
}

/// One reconciliation step `index-profile apply` can execute. Ordering
/// within a plan follows the declaration order of this enum: re-embed
/// before rebuilding the ANN index, stamp reconciliation last.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlannedAction {
    /// Drop the chunks table and re-chunk + re-embed from the corpus
    /// node tree (`vectors reset`). Destructive: the old vectors are
    /// unrecoverable.
    Reset,
    /// Re-derive chunks in place and re-embed them with the target
    /// model (`vectors reembed`).
    Reembed,
    /// Rebuild the ANN index with the profile's ANN parameters
    /// (`vectors rebuild`). Non-destructive.
    Rebuild,
    /// Drop the ANN index so search runs as an exhaustive scan
    /// (`vectors drop`), for a profile that declares `brute-force`.
    /// Non-destructive; a rebuild re-creates the index.
    DropIndex,
    /// Rewrite the four index stamps from a live embedder probe
    /// (`stamps reconcile`). Non-destructive; repairs metadata drift.
    ReconcileStamps,
}

impl PlannedAction {
    /// Stable label for plan rendering.
    pub fn as_str(self) -> &'static str {
        match self {
            PlannedAction::Reset => "reset",
            PlannedAction::Reembed => "reembed",
            PlannedAction::Rebuild => "rebuild",
            PlannedAction::DropIndex => "drop-index",
            PlannedAction::ReconcileStamps => "reconcile-stamps",
        }
    }

    /// `true` for actions that discard data irrecoverably.
    pub fn is_destructive(self) -> bool {
        matches!(self, PlannedAction::Reset)
    }
}

/// What one pipeline needs to reach the target profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PipelinePlan {
    /// The pipeline is not in use: its corpus database is absent, or
    /// nothing is stamped and no chunks exist. No action derives —
    /// running one would fail against the empty store.
    Empty,
    /// Stamps and ANN configuration already match the target.
    Consistent,
    /// The ordered actions that reconcile the pipeline.
    Run(Vec<PlannedAction>),
}

/// Derive one pipeline's plan from the target profile and the on-disk
/// state. Pure. `target` carries the stamps a clean build under the
/// profile would record ([`Pipeline::target_stamps`]).
///
/// Rules, most destructive first, each later rule applying only when no
/// earlier one fired:
///
/// 1. A stamped embed model or vector dimension that differs from the
///    profile derives a [`PlannedAction::Reset`]. The reset re-chunks
///    and re-embeds everything — absorbing any re-embed or reconcile —
///    but it also removes `vectors_meta.json` with the chunks table, and
///    a book re-embed that finds no meta builds the cold-start index.
///    The ANN state after a reset is therefore never the declared one,
///    and a follow-up action realizes it: a [`PlannedAction::Rebuild`]
///    for a profile that declares an index, a
///    [`PlannedAction::DropIndex`] for a `brute-force` profile (a no-op
///    over a store with no index, which still records the scan state).
/// 2. A stamped chunk or normalize version that differs from this
///    binary derives a [`PlannedAction::Reembed`].
/// 3. The declared ANN state is realized: an index-declaring profile
///    derives a [`PlannedAction::Rebuild`] when the persisted
///    configuration differs or is absent; a `brute-force` profile
///    derives a [`PlannedAction::DropIndex`] when an index is
///    persisted (an absent configuration already is the scan state).
/// 4. Stamp keys that are missing while every present one matches
///    derive a [`PlannedAction::ReconcileStamps`], unless a re-embed is
///    already planned (it rewrites the stamps itself).
pub fn derive_pipeline_plan(
    profile: &IndexProfile,
    target: &IndexStamps,
    state: &PipelineState,
) -> PipelinePlan {
    let Some(built) = &state.built else {
        return PipelinePlan::Empty;
    };
    if built.is_unstamped() && !state.has_chunks {
        return PipelinePlan::Empty;
    }

    let model_diverges = built
        .embed_model
        .as_deref()
        .is_some_and(|m| m != target.embed_model);
    let dim_diverges = built.vector_dim.is_some_and(|d| d != target.vector_dim);
    if model_diverges || dim_diverges {
        let realize_ann = if profile.ann.kind == AnnKind::BruteForce {
            PlannedAction::DropIndex
        } else {
            PlannedAction::Rebuild
        };
        return PipelinePlan::Run(vec![PlannedAction::Reset, realize_ann]);
    }

    let mut actions = Vec::new();
    let chunks_stale = built
        .chunk_version
        .is_some_and(|v| v != target.chunk_version)
        || built
            .normalize_version
            .is_some_and(|v| v != target.normalize_version);
    if chunks_stale {
        actions.push(PlannedAction::Reembed);
    }
    if state.has_chunks
        && let Some(action) = ann_action(state.ann.as_ref(), &profile.ann)
    {
        actions.push(action);
    }
    if !built.is_fully_stamped() && !actions.contains(&PlannedAction::Reembed) {
        actions.push(PlannedAction::ReconcileStamps);
    }

    if actions.is_empty() {
        PipelinePlan::Consistent
    } else {
        PipelinePlan::Run(actions)
    }
}

/// The action (if any) that brings the persisted ANN state to what the
/// profile declares. `current` is the decoded `vectors_meta.json`;
/// `None` means no index was ever built, i.e. the exhaustive-scan
/// state.
fn ann_action(current: Option<&AnnConfig>, spec: &AnnSpec) -> Option<PlannedAction> {
    let declares_scan = spec.kind == AnnKind::BruteForce;
    match current {
        None => (!declares_scan).then_some(PlannedAction::Rebuild),
        Some(cur) if declares_scan => {
            // Parameters are meaningless for a scan; only the kind
            // decides whether an index must be dropped.
            (cur.kind.as_str() != AnnKind::BruteForce.as_str()).then_some(PlannedAction::DropIndex)
        }
        Some(cur) => (!ann_matches_profile(cur, spec)).then_some(PlannedAction::Rebuild),
    }
}

/// Whether a persisted ANN configuration already realizes a profile's
/// ANN knob: same kind and the same six parameters, query-time ones
/// included (they persist in `vectors_meta.json` as defaults).
pub fn ann_matches_profile(current: &AnnConfig, spec: &AnnSpec) -> bool {
    current.kind.as_str() == spec.kind.as_str()
        && current.num_partitions == spec.num_partitions
        && current.num_sub_vectors == spec.num_sub_vectors
        && current.num_bits == spec.num_bits
        && current.nprobes == spec.nprobes
        && current.refine_factor == spec.refine_factor
}

#[cfg(test)]
mod tests {
    use super::*;
    use bookrack_core::Explain;
    use bookrack_index_profile::PROFILE_QWEN3_06B_DEFAULT;

    /// A library pointed at a profile nobody defined is a value
    /// outside a closed set: the caller edits the reference, and the
    /// set is what tells them what to edit it to. Reported as a fault,
    /// the operator gets neither.
    #[test]
    fn an_undefined_profile_reference_is_refused_with_the_defined_names() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cfg = Config::new(dir.path().to_path_buf());
        let err = effective_index_profile_in(&cfg, Some("no-such-profile"))
            .expect_err("an undefined profile reference cannot resolve");
        let refusal = err
            .root_cause()
            .downcast_ref::<CmdInputError>()
            .expect("an undefined name is caller input");
        assert!(
            matches!(refusal, CmdInputError::BadArgument { .. }),
            "{err:#}"
        );
        let problem = refusal.explain();
        assert!(problem.summary.contains("no-such-profile"), "{problem:?}");
        let detail = problem.data.detail.expect("detail names the defined set");
        assert!(
            detail.contains(PROFILE_QWEN3_06B_DEFAULT),
            "the built-ins are always defined: {detail}"
        );
    }

    /// A profile naming an embed model and a cross-encoder model the
    /// registry does not list.
    fn unlisted_profile(reranker: &str) -> IndexProfile {
        let mut profile =
            IndexProfile::from_named(bookrack_index_profile::PROFILE_QWEN3_06B_DEFAULT)
                .expect("the built-in resolves");
        profile.embed.model = "synthetic-embed:unlisted".to_string();
        profile.embed.dim = 8;
        profile.reranker = bookrack_index_profile::RerankerSpec {
            kind: bookrack_index_profile::RerankerKind::CrossEncoder,
            backend: Some("llama-server".to_string()),
            model: Some(reranker.to_string()),
            top_k_in: Some(50),
            top_k_out: Some(10),
        };
        profile
    }

    fn declared_root() -> tempfile::TempDir {
        let root = tempfile::tempdir().expect("tempdir");
        bookrack_config::set_manifest_index_profile(
            root.path(),
            Some("p"),
            bookrack_config::ManifestIdentitySeed {
                name: "lib",
                kind: &bookrack_config::LibraryKind::Test,
                description: None,
                registered_uuid: None,
            },
        )
        .expect("write a manifest");
        root
    }

    fn record_in(dir: &tempfile::TempDir) -> PathBuf {
        dir.path()
            .join(bookrack_config::advice_record::ADVICE_RECORD_FILENAME)
    }

    #[test]
    fn advice_is_pending_until_acknowledged_and_again_when_it_changes() {
        let records = tempfile::tempdir().expect("tempdir");
        let record = record_in(&records);
        let root = declared_root();
        let first = unlisted_profile("synthetic-reranker:a");

        let pending = pending_advice_in(Some(&record), root.path(), Some(&first));
        assert_eq!(pending.len(), 2, "{pending:?}");
        acknowledge_advice_in(Some(&record), root.path(), Some(&first));
        assert!(pending_advice_in(Some(&record), root.path(), Some(&first)).is_empty());

        // The same profile with another reranker: only that remark.
        let second = unlisted_profile("synthetic-reranker:b");
        assert_eq!(
            pending_advice_in(Some(&record), root.path(), Some(&second)),
            vec![Advice::UnlistedReranker {
                model: "synthetic-reranker:b".to_string()
            }]
        );

        // Dropping the reference clears what was shown.
        acknowledge_advice_in(Some(&record), root.path(), None);
        assert_eq!(
            pending_advice_in(Some(&record), root.path(), Some(&first)).len(),
            2
        );
        assert!(pending_advice_in(Some(&record), root.path(), None).is_empty());
    }

    #[test]
    fn a_root_without_a_manifest_has_been_shown_nothing_and_records_nothing() {
        let records = tempfile::tempdir().expect("tempdir");
        let record = record_in(&records);
        let root = tempfile::tempdir().expect("tempdir");
        let profile = unlisted_profile("synthetic-reranker:a");
        acknowledge_advice_in(Some(&record), root.path(), Some(&profile));
        assert!(!record.exists(), "no identity to record against");
        assert_eq!(
            pending_advice_in(Some(&record), root.path(), Some(&profile)).len(),
            2
        );
        // No record location at all: everything stays pending.
        let declared = declared_root();
        acknowledge_advice_in(None, declared.path(), Some(&profile));
        assert_eq!(
            pending_advice_in(None, declared.path(), Some(&profile)).len(),
            2
        );
    }

    #[test]
    fn built_stamps_distinguishes_missing_from_unreadable() {
        let dir = tempfile::tempdir().expect("tempdir");

        // Missing file: no index has been built.
        assert!(matches!(
            built_stamps(&dir.path().join("corpus.db")),
            Ok(None)
        ));

        // Existing file that is not a readable corpus database: an
        // error with a reason, not a silent "unbuilt".
        let garbage = dir.path().join("garbage.db");
        std::fs::write(&garbage, b"not a database").expect("write garbage");
        let reason = built_stamps(&garbage).expect_err("a garbage file is unreadable");
        // The corpus error is a wrapper variant; SQLite's own message is
        // its source and only survives if the chain was flattened.
        assert!(
            reason.contains("file is not a database"),
            "the reason did not carry SQLite's reason: {reason}"
        );

        // Freshly created corpus: opens, carries an unstamped record.
        let real = dir.path().join("real.db");
        drop(bookrack_corpus::Corpus::open_for_write(&real).expect("create corpus"));
        let stamps = built_stamps(&real)
            .expect("readable corpus")
            .expect("stamp record");
        assert!(stamps.is_unstamped());
    }

    fn profile() -> IndexProfile {
        IndexProfile::from_named(PROFILE_QWEN3_06B_DEFAULT).expect("built-in")
    }

    /// A side holding vectors stamped with `model` at `dim`, or an
    /// empty one carrying those stamps when `has_vectors` is off.
    fn side(model: &str, dim: u32, has_vectors: bool) -> bookrack_ops::reads::info::StoreFacts {
        bookrack_ops::reads::info::StoreFacts {
            stamps: bookrack_ops::dto::info::CorpusStamps {
                embed_model: Some(model.to_string()),
                vector_dim: Some(dim.to_string()),
                chunk_version: Some("1".to_string()),
                normalize_version: Some("1".to_string()),
                schema_version_on_disk: None,
            },
            has_vectors,
            ann: None,
        }
    }

    fn facts(
        books: bookrack_ops::reads::info::StoreFacts,
        papers: bookrack_ops::reads::info::StoreFacts,
    ) -> RootFacts {
        RootFacts {
            books,
            papers,
            first_intake_at: None,
        }
    }

    fn empty() -> bookrack_ops::reads::info::StoreFacts {
        bookrack_ops::reads::info::StoreFacts::default()
    }

    /// A side counts against a library with no profile when its vectors
    /// carry another model or another width; an empty side and the
    /// chunk and normalize stamps do not count.
    #[test]
    fn a_side_built_otherwise_holds_vectors_of_another_model_or_width() {
        const MODEL: &str = "default-model";
        let sides = |f: &RootFacts| {
            sides_built_otherwise(f, MODEL, 8).map(|differ| {
                differ
                    .into_iter()
                    .map(|(side, _, _)| side)
                    .collect::<Vec<_>>()
            })
        };
        assert_eq!(sides(&facts(side(MODEL, 8, true), empty())), None);
        assert_eq!(
            sides(&facts(side(MODEL, 16, true), empty())),
            Some(vec!["books"]),
            "a width other than the backend's"
        );
        assert_eq!(
            sides(&facts(side("other", 8, true), empty())),
            Some(vec!["books"])
        );
        assert_eq!(
            sides(&facts(empty(), side("other", 8, true))),
            Some(vec!["papers"])
        );
        assert_eq!(
            sides(&facts(side(MODEL, 8, true), side("other", 8, false))),
            None,
            "an empty side's stamps describe no vectors"
        );
        let mut behind = side(MODEL, 8, true);
        behind.stamps.chunk_version = Some("0".to_string());
        assert_eq!(
            sides(&facts(behind, empty())),
            None,
            "a chunk stamp is this build's, not a profile's"
        );
    }

    /// Profiles are picked by model and width on every side holding
    /// vectors; the ANN knob narrows several down, and is ignored when
    /// it would leave none.
    #[test]
    fn profiles_are_picked_by_model_and_width_then_narrowed_by_ann() {
        let named = |name: &str, model: &str, kind: AnnKind| {
            let mut p = profile();
            p.name = name.to_string();
            p.embed.model = model.to_string();
            p.embed.dim = 8;
            p.ann.kind = kind;
            p
        };
        let defined = || {
            vec![
                named("flat", "m", AnnKind::BruteForce),
                named("pq", "m", AnnKind::IvfPq),
                named("other", "m2", AnnKind::BruteForce),
            ]
        };
        let books = side("m", 8, true);
        assert_eq!(
            pick_profiles(defined(), &facts(books.clone(), empty())),
            ["flat", "pq"]
        );

        let pq = defined()
            .into_iter()
            .find(|p| p.name == "pq")
            .expect("pq is defined");
        let mut narrowed = books.clone();
        narrowed.ann = Some(AnnConfig {
            kind: bookrack_vectors::AnnKind::IvfPq,
            num_partitions: pq.ann.num_partitions,
            num_sub_vectors: pq.ann.num_sub_vectors,
            num_bits: pq.ann.num_bits,
            nprobes: pq.ann.nprobes,
            refine_factor: pq.ann.refine_factor,
        });
        assert_eq!(pick_profiles(defined(), &facts(narrowed, empty())), ["pq"]);

        let mut unmatched = books.clone();
        unmatched.ann = Some(AnnConfig {
            kind: bookrack_vectors::AnnKind::IvfSq,
            num_partitions: 3,
            num_sub_vectors: None,
            num_bits: None,
            nprobes: 3,
            refine_factor: None,
        });
        assert_eq!(
            pick_profiles(defined(), &facts(unmatched, empty())),
            ["flat", "pq"],
            "an ANN knob no candidate matches narrows nothing"
        );

        assert!(
            pick_profiles(defined(), &facts(books, side("m2", 8, true))).is_empty(),
            "no profile describes both sides"
        );
        assert!(pick_profiles(defined(), &facts(empty(), empty())).is_empty());
    }

    fn target(profile: &IndexProfile) -> IndexStamps {
        Pipeline::Books.target_stamps(&profile.embed.model, profile.embed.dim)
    }

    fn stamped(target: &IndexStamps) -> BuiltStamps {
        BuiltStamps {
            embed_model: Some(target.embed_model.clone()),
            vector_dim: Some(target.vector_dim),
            chunk_version: Some(target.chunk_version),
            normalize_version: Some(target.normalize_version),
        }
    }

    fn matching_ann(profile: &IndexProfile) -> AnnConfig {
        AnnConfig {
            kind: profile.ann.kind.as_str().parse().expect("kind round-trips"),
            num_partitions: profile.ann.num_partitions,
            num_sub_vectors: profile.ann.num_sub_vectors,
            num_bits: profile.ann.num_bits,
            nprobes: profile.ann.nprobes,
            refine_factor: profile.ann.refine_factor,
        }
    }

    fn consistent_state(profile: &IndexProfile, target: &IndexStamps) -> PipelineState {
        PipelineState {
            built: Some(stamped(target)),
            ann: Some(matching_ann(profile)),
            has_chunks: true,
        }
    }

    #[test]
    fn stamp_findings_report_each_divergent_or_missing_field() {
        let profile = profile();
        let target = target(&profile);

        assert!(profile_stamp_findings(&target, &stamped(&target)).is_empty());

        let mut wrong_model = stamped(&target);
        wrong_model.embed_model = Some("other-model".to_string());
        let findings = profile_stamp_findings(&target, &wrong_model);
        assert_eq!(findings.len(), 1);
        assert!(findings[0].contains("embed.model"));

        let mut wrong_both = wrong_model.clone();
        wrong_both.vector_dim = Some(target.vector_dim + 1);
        assert_eq!(profile_stamp_findings(&target, &wrong_both).len(), 2);

        let mut missing = stamped(&target);
        missing.chunk_version = None;
        let findings = profile_stamp_findings(&target, &missing);
        assert_eq!(findings.len(), 1);
        assert!(findings[0].contains("no chunk_version stamp"));

        let mut stale = stamped(&target);
        stale.normalize_version = Some(target.normalize_version + 1);
        let findings = profile_stamp_findings(&target, &stale);
        assert_eq!(findings.len(), 1);
        assert!(findings[0].contains("normalize_version"));
    }

    #[test]
    fn derivation_covers_every_action_class() {
        let profile = profile();
        let target = target(&profile);
        let consistent = consistent_state(&profile, &target);

        // Missing corpus database: the pipeline is not in use.
        let missing_corpus = PipelineState {
            built: None,
            ..consistent.clone()
        };
        assert_eq!(
            derive_pipeline_plan(&profile, &target, &missing_corpus),
            PipelinePlan::Empty
        );

        // Unstamped and chunkless: also not in use.
        let bare = PipelineState {
            built: Some(BuiltStamps::default()),
            ann: None,
            has_chunks: false,
        };
        assert_eq!(
            derive_pipeline_plan(&profile, &target, &bare),
            PipelinePlan::Empty
        );

        // Everything matching: nothing to do.
        assert_eq!(
            derive_pipeline_plan(&profile, &target, &consistent),
            PipelinePlan::Consistent
        );

        // A different stamped model: destructive reset. The reset
        // removes the ANN meta with the chunks table, so realizing the
        // profile's declared index takes the follow-up rebuild.
        let mut other_model = consistent.clone();
        other_model.built.as_mut().expect("stamps").embed_model = Some("other".to_string());
        assert_eq!(
            derive_pipeline_plan(&profile, &target, &other_model),
            PipelinePlan::Run(vec![PlannedAction::Reset, PlannedAction::Rebuild])
        );

        // A different stamped dimension: same plan.
        let mut other_dim = consistent.clone();
        other_dim.built.as_mut().expect("stamps").vector_dim = Some(target.vector_dim + 1);
        assert_eq!(
            derive_pipeline_plan(&profile, &target, &other_dim),
            PipelinePlan::Run(vec![PlannedAction::Reset, PlannedAction::Rebuild])
        );

        // Model change combined with an ANN change: no separate rebuild
        // beyond the one the reset already entails.
        let mut mixed = other_model.clone();
        mixed.ann.as_mut().expect("ann").num_partitions += 1;
        assert_eq!(
            derive_pipeline_plan(&profile, &target, &mixed),
            PipelinePlan::Run(vec![PlannedAction::Reset, PlannedAction::Rebuild])
        );

        // A model change under a brute-force profile: the reset's
        // re-embed finds no ANN meta and builds the cold-start index,
        // so the drop that realizes the declared scan follows it.
        let mut scan_profile = profile.clone();
        scan_profile.ann.kind = AnnKind::BruteForce;
        assert_eq!(
            derive_pipeline_plan(&scan_profile, &target, &other_model),
            PipelinePlan::Run(vec![PlannedAction::Reset, PlannedAction::DropIndex])
        );

        // A brute-force profile over a built index: drop it; over a
        // store with no index meta: already the declared state.
        assert_eq!(
            derive_pipeline_plan(&scan_profile, &target, &consistent),
            PipelinePlan::Run(vec![PlannedAction::DropIndex])
        );
        let mut no_index = consistent.clone();
        no_index.ann = None;
        assert_eq!(
            derive_pipeline_plan(&scan_profile, &target, &no_index),
            PipelinePlan::Consistent
        );

        // A stale chunk version under the same model: re-embed.
        let mut stale_chunks = consistent.clone();
        stale_chunks.built.as_mut().expect("stamps").chunk_version = Some(target.chunk_version + 1);
        assert_eq!(
            derive_pipeline_plan(&profile, &target, &stale_chunks),
            PipelinePlan::Run(vec![PlannedAction::Reembed])
        );

        // A stale normalize version: same class.
        let mut stale_norm = consistent.clone();
        stale_norm.built.as_mut().expect("stamps").normalize_version =
            Some(target.normalize_version + 1);
        assert_eq!(
            derive_pipeline_plan(&profile, &target, &stale_norm),
            PipelinePlan::Run(vec![PlannedAction::Reembed])
        );

        // Only the ANN parameters diverge: a rebuild with the profile's
        // parameters, nothing destructive.
        let mut ann_diverges = consistent.clone();
        ann_diverges.ann.as_mut().expect("ann").nprobes += 1;
        assert_eq!(
            derive_pipeline_plan(&profile, &target, &ann_diverges),
            PipelinePlan::Run(vec![PlannedAction::Rebuild])
        );

        // Chunks exist but no vectors_meta.json was ever written: the
        // declared ANN state is unrealized, so a rebuild establishes it.
        let mut no_meta = consistent.clone();
        no_meta.ann = None;
        assert_eq!(
            derive_pipeline_plan(&profile, &target, &no_meta),
            PipelinePlan::Run(vec![PlannedAction::Rebuild])
        );

        // Stale chunks and a divergent ANN combine, re-embed first.
        let mut both = stale_chunks.clone();
        both.ann.as_mut().expect("ann").nprobes += 1;
        assert_eq!(
            derive_pipeline_plan(&profile, &target, &both),
            PipelinePlan::Run(vec![PlannedAction::Reembed, PlannedAction::Rebuild])
        );

        // A missing stamp key while everything present matches:
        // metadata drift, repaired by a reconcile.
        let mut drift = consistent.clone();
        drift.built.as_mut().expect("stamps").vector_dim = None;
        assert_eq!(
            derive_pipeline_plan(&profile, &target, &drift),
            PipelinePlan::Run(vec![PlannedAction::ReconcileStamps])
        );

        // Drift alongside a planned re-embed: the re-embed rewrites the
        // stamps itself, so no separate reconcile derives.
        let mut drift_and_stale = stale_chunks.clone();
        drift_and_stale.built.as_mut().expect("stamps").vector_dim = None;
        assert_eq!(
            derive_pipeline_plan(&profile, &target, &drift_and_stale),
            PipelinePlan::Run(vec![PlannedAction::Reembed])
        );
    }

    /// The field a vector-store refusal names, under the profile's
    /// field names.
    fn refused_field(err: &bookrack_vectors::VectorsError) -> &'static str {
        use bookrack_vectors::VectorsError;
        match err {
            VectorsError::InvalidAnnConfig { field, .. } => field,
            VectorsError::MissingPqParam(param) => param,
            VectorsError::IvfPqQuantizationTooCoarse { .. } => "num_sub_vectors",
            other => panic!("not a static ANN refusal: {other:?}"),
        }
    }

    /// One row of the ANN parity table: a profile's dimension and ANN
    /// knob, set by chained overrides so each row reads on one line.
    #[derive(Clone, Copy)]
    struct AnnRow {
        kind: bookrack_index_profile::AnnKind,
        dim: u32,
        partitions: u32,
        nsv: Option<u32>,
        bits: Option<u32>,
        probes: u32,
        refine: Option<u32>,
    }

    impl AnnRow {
        fn new(kind: bookrack_index_profile::AnnKind, dim: u32) -> AnnRow {
            AnnRow {
                kind,
                dim,
                partitions: 1,
                nsv: None,
                bits: None,
                probes: 1,
                refine: None,
            }
        }
        fn partitions(self, partitions: u32) -> AnnRow {
            AnnRow { partitions, ..self }
        }
        fn nsv(self, nsv: u32) -> AnnRow {
            AnnRow {
                nsv: Some(nsv),
                ..self
            }
        }
        fn bits(self, bits: u32) -> AnnRow {
            AnnRow {
                bits: Some(bits),
                ..self
            }
        }
        fn probes(self, probes: u32) -> AnnRow {
            AnnRow { probes, ..self }
        }
        fn refine(self, refine: u32) -> AnnRow {
            AnnRow {
                refine: Some(refine),
                ..self
            }
        }
        fn profile(self) -> IndexProfile {
            let mut p = profile();
            p.embed.model = "synthetic-embed:parity".to_string();
            p.embed.dim = self.dim;
            p.ann = bookrack_index_profile::AnnSpec {
                kind: self.kind,
                num_partitions: self.partitions,
                num_sub_vectors: self.nsv,
                num_bits: self.bits,
                nprobes: self.probes,
                refine_factor: self.refine,
            };
            p
        }
    }

    /// Profile validation and the vector store hold the same static ANN
    /// rules, written once in each crate. Every row states its own
    /// expectation, so a rule both sides forget fails here instead of
    /// agreeing quietly.
    #[test]
    fn profile_validation_and_the_store_refuse_the_same_ann_settings() {
        use bookrack_index_profile::AnnKind::{BruteForce, IvfFlat, IvfHnswPq, IvfHnswSq, IvfPq};

        let flat = AnnRow::new(IvfFlat, 4);
        // 24 divides by the odd 3 within the coarseness bound.
        let pq = AnnRow::new(IvfPq, 24).nsv(3);
        let rows: [(&str, AnnRow, Option<&'static str>); 19] = [
            ("flat", flat, None),
            (
                "flat, zero partitions",
                flat.partitions(0),
                Some("num_partitions"),
            ),
            ("flat, zero probes", flat.probes(0), Some("nprobes")),
            ("flat, zero refine", flat.refine(0), Some("refine_factor")),
            ("flat, refine 1", flat.refine(1), None),
            ("flat ignores PQ fields", flat.nsv(3).bits(16), None),
            (
                "pq, no sub-vectors",
                AnnRow::new(IvfPq, 24),
                Some("num_sub_vectors"),
            ),
            ("pq, zero sub-vectors", pq.nsv(0), Some("num_sub_vectors")),
            ("pq, indivisible", pq.nsv(5), Some("num_sub_vectors")),
            ("pq, too coarse", pq.nsv(1), Some("num_sub_vectors")),
            ("pq, width omitted", pq, None),
            ("pq, 8 bits", pq.bits(8), None),
            ("pq, 2 bits", pq.bits(2), Some("num_bits")),
            ("pq, 16 bits", pq.bits(16), Some("num_bits")),
            ("pq, 4 bits, odd", pq.bits(4), Some("num_sub_vectors")),
            ("pq, 4 bits, even", pq.nsv(4).bits(4), None),
            (
                "hnsw-pq, 16 bits",
                AnnRow {
                    kind: IvfHnswPq,
                    ..pq
                }
                .bits(16),
                Some("num_bits"),
            ),
            ("hnsw-sq", AnnRow::new(IvfHnswSq, 24).refine(5), None),
            (
                "scan with zeros",
                AnnRow::new(BruteForce, 4)
                    .partitions(0)
                    .probes(0)
                    .refine(0)
                    .bits(16),
                None,
            ),
        ];

        let mut cases: Vec<(String, IndexProfile, Option<&'static str>)> = rows
            .into_iter()
            .map(|(case, row, refused)| (case.to_string(), row.profile(), refused))
            .collect();
        for name in bookrack_index_profile::ALL_BUILT_IN_NAMES {
            let p = IndexProfile::from_named(name).expect("built-in");
            cases.push((format!("built-in {name}"), p, None));
        }

        for (case, p, refused) in cases {
            let profile_fields: Vec<String> = validate(&p)
                .into_iter()
                .filter(|f| {
                    f.severity == bookrack_index_profile::Severity::Error
                        && f.field_path.starts_with("ann.")
                })
                .map(|f| f.field_path)
                .collect();
            let expected: Vec<String> = refused.map(|f| format!("ann.{f}")).into_iter().collect();
            assert_eq!(profile_fields, expected, "{case}: profile validation");

            let store = matching_ann(&p).validate(p.embed.dim as usize);
            match refused {
                None => assert!(store.is_ok(), "{case}: the store refused {store:?}"),
                Some(field) => {
                    let err = store.expect_err(&case);
                    assert_eq!(refused_field(&err), field, "{case}: {err:?}");
                }
            }
        }
    }
}
