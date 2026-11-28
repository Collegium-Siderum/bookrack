// SPDX-License-Identifier: Apache-2.0

//! The library registry: a TOML file mapping library names to data roots.
//!
//! Each library is an independent data root — its own intake store,
//! databases, and vector store. The registry gives those roots short
//! names, and a caller selects one with `--library <name>`: a root is
//! reached through its registry entry, never by its path. The file
//! lives at the platform-default path `bookrack init` writes, unless the
//! `BOOKRACK_REGISTRY` environment variable overrides it.
//!
//! An entry is read in one of two forms, and both parse in every
//! version of bookrack: a bare string is the legacy format and stays
//! readable permanently; a table carries the metadata a plain path
//! cannot (kind, description, index profile, timestamps, uuid). A bare
//! string is exactly equivalent to a table that sets only `data_dir`
//! and leaves `kind` at its default. The write side emits only the
//! table form: any write rewrites the whole file, upgrading legacy
//! string entries in place.
//!
//! ```toml
//! [libraries.prod]
//! data_dir = "/abs/path/to/prod-root"
//! kind     = "prod"
//!
//! # Legacy form, still accepted:
//! # test = "/abs/path/to/test-root"
//! ```

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// A parsed registry: named libraries, and the retired `default` key
/// when the file still carries one.
#[derive(Debug, Clone, Deserialize)]
pub struct Registry {
    /// The `default = "<name>"` an older build wrote. It selects
    /// nothing: it is read so the registry's readers can report it.
    #[serde(default)]
    pub default: Option<String>,
    /// Named libraries, each mapping to an absolute data root in one of
    /// the two supported entry forms.
    #[serde(default)]
    pub libraries: HashMap<String, RawRegistryEntry>,
}

/// One registry entry as written on disk, in either supported form.
///
/// Deserialized untagged: a string value always matches
/// [`RawRegistryEntry::Path`], a table value always matches
/// [`RawRegistryEntry::Table`]. There is no ambiguity between the two
/// arms because a TOML string and a TOML table are distinct value
/// types.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum RawRegistryEntry {
    /// Legacy bare-path entry, equivalent to a table that sets only
    /// `data_dir` and leaves every other field at its default. This
    /// arm is permanent: a registry written by any past version stays
    /// readable, even though no current code path writes the form.
    Path(PathBuf),
    /// Metadata-bearing entry.
    Table(RegistryEntryTable),
}

/// The table form of a registry entry: a data root plus the metadata
/// the registry caches for it. Every field but `data_dir` is optional,
/// so an entry can be filled in incrementally as later commands learn
/// more about the library.
#[derive(Debug, Clone, Deserialize)]
pub struct RegistryEntryTable {
    /// Absolute data root the name maps to.
    pub data_dir: PathBuf,
    /// Library kind; defaults to [`LibraryKind::Prod`] when absent.
    #[serde(default)]
    pub kind: LibraryKind,
    /// Free-form description, when the operator set one.
    #[serde(default)]
    pub description: Option<String>,
    /// Index-profile name the library is built under. Stored here from
    /// this format onward; validated against the root config later.
    #[serde(default)]
    pub index_profile: Option<String>,
    /// RFC 3339 creation timestamp, cached from the data root's
    /// identity manifest.
    #[serde(default)]
    pub created_at: Option<String>,
    /// Stable library uuid, cached from the identity manifest.
    #[serde(default)]
    pub uuid: Option<String>,
    /// Whether a daemon mounts the library when it starts. Absent means
    /// it does: only `false` is ever written.
    #[serde(default = "mounts_at_start")]
    pub mount_at_start: bool,
}

/// The value of an entry's `mount_at_start` when the key is absent.
fn mounts_at_start() -> bool {
    true
}

/// What a library is for. Advisory today; carried so tooling can
/// distinguish a production library from a throwaway test or scratch
/// root.
///
/// The registry and the manifest are shared by every build that opens
/// the library, so a token this build does not know is kept as
/// [`LibraryKind::Other`] and written back unchanged.
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(from = "String", into = "String")]
pub enum LibraryKind {
    /// A primary, long-lived library.
    #[default]
    Prod,
    /// A library used for testing or evaluation.
    Test,
    /// A disposable scratch library.
    Scratch,
    /// A kind another build wrote, carried as its token.
    Other(String),
}

impl LibraryKind {
    /// The wire token, for writing the value back into a registry table
    /// or a manifest.
    pub fn as_str(&self) -> &str {
        match self {
            LibraryKind::Prod => "prod",
            LibraryKind::Test => "test",
            LibraryKind::Scratch => "scratch",
            LibraryKind::Other(token) => token,
        }
    }
}

impl From<String> for LibraryKind {
    fn from(token: String) -> LibraryKind {
        match token.as_str() {
            "prod" => LibraryKind::Prod,
            "test" => LibraryKind::Test,
            "scratch" => LibraryKind::Scratch,
            _ => LibraryKind::Other(token),
        }
    }
}

impl From<LibraryKind> for String {
    fn from(kind: LibraryKind) -> String {
        kind.as_str().to_string()
    }
}

impl RawRegistryEntry {
    /// The data root, regardless of entry form.
    pub fn data_dir(&self) -> &Path {
        match self {
            RawRegistryEntry::Path(p) => p,
            RawRegistryEntry::Table(t) => &t.data_dir,
        }
    }

    /// The library kind. A legacy bare-path entry reports the default
    /// [`LibraryKind::Prod`].
    pub fn kind(&self) -> LibraryKind {
        match self {
            RawRegistryEntry::Path(_) => LibraryKind::default(),
            RawRegistryEntry::Table(t) => t.kind.clone(),
        }
    }

    /// The description, if the table form carries one.
    pub fn description(&self) -> Option<&str> {
        match self {
            RawRegistryEntry::Path(_) => None,
            RawRegistryEntry::Table(t) => t.description.as_deref(),
        }
    }

    /// The index-profile name, if the table form carries one.
    pub fn index_profile(&self) -> Option<&str> {
        match self {
            RawRegistryEntry::Path(_) => None,
            RawRegistryEntry::Table(t) => t.index_profile.as_deref(),
        }
    }

    /// The cached creation timestamp, if the table form carries one.
    pub fn created_at(&self) -> Option<&str> {
        match self {
            RawRegistryEntry::Path(_) => None,
            RawRegistryEntry::Table(t) => t.created_at.as_deref(),
        }
    }

    /// The cached library uuid, if the table form carries one.
    pub fn uuid(&self) -> Option<&str> {
        match self {
            RawRegistryEntry::Path(_) => None,
            RawRegistryEntry::Table(t) => t.uuid.as_deref(),
        }
    }

    /// Whether a daemon mounts the library when it starts. A legacy
    /// bare-path entry, and a table without the key, say it does.
    pub fn mount_at_start(&self) -> bool {
        match self {
            RawRegistryEntry::Path(_) => true,
            RawRegistryEntry::Table(t) => t.mount_at_start,
        }
    }
}

/// Parse a registry from TOML text. Pure: takes the text, touches no
/// filesystem, so the registry shape can be tested without temp files.
pub fn parse_registry(text: &str) -> Result<Registry, toml::de::Error> {
    toml::from_str(text)
}

/// What a library name is made of, for a detail line to state.
pub const LIBRARY_NAME_RULE: &str =
    "a letter or a digit, followed by letters, digits, `-`, `_`, and `.`";

/// Why a string cannot name a library. `Display` reads after the name:
/// `cannot name a library "x": <reason>`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LibraryNameError {
    /// The name is the empty string.
    #[error("the name is empty")]
    Empty,
    /// The first character is neither a letter nor a digit.
    #[error("it starts with {0:?}")]
    BadStart(char),
    /// A later character is none of a letter, a digit, `-`, `_`, `.`.
    #[error("it contains {0:?}")]
    BadChar(char),
}

/// Judge whether `name` can name a library: [`LIBRARY_NAME_RULE`],
/// where a letter or a digit is any Unicode alphanumeric character.
///
/// Such a name needs no quoting on a command line, cannot be read as a
/// flag, and holds no whitespace or control character, so a command
/// printed with it runs as printed.
pub fn validate_library_name(name: &str) -> Result<(), LibraryNameError> {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return Err(LibraryNameError::Empty);
    };
    if !first.is_alphanumeric() {
        return Err(LibraryNameError::BadStart(first));
    }
    match chars.find(|c| !(c.is_alphanumeric() || matches!(c, '-' | '_' | '.'))) {
        Some(bad) => Err(LibraryNameError::BadChar(bad)),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_library_name_is_a_letter_or_digit_then_letters_digits_and_three_marks() {
        for name in [
            "alpha",
            "7days",
            "my-lib_2.0",
            "A",
            // Letters outside ASCII are letters.
            "\u{3b1}\u{3b2}\u{3b3}",
            "caf\u{e9}-1",
        ] {
            assert_eq!(validate_library_name(name), Ok(()), "{name:?}");
        }
        for (name, refusal) in [
            ("", LibraryNameError::Empty),
            (".shelf", LibraryNameError::BadStart('.')),
            ("-x", LibraryNameError::BadStart('-')),
            ("_x", LibraryNameError::BadStart('_')),
            (" x", LibraryNameError::BadStart(' ')),
            ("my lib", LibraryNameError::BadChar(' ')),
            ("a/b", LibraryNameError::BadChar('/')),
            ("tab\there", LibraryNameError::BadChar('\t')),
            ("x'", LibraryNameError::BadChar('\'')),
            ("trailing ", LibraryNameError::BadChar(' ')),
        ] {
            assert_eq!(validate_library_name(name), Err(refusal), "{name:?}");
        }
    }

    #[test]
    fn a_name_refusal_reads_after_the_name_and_shows_the_character() {
        assert_eq!(LibraryNameError::Empty.to_string(), "the name is empty");
        assert_eq!(
            LibraryNameError::BadStart('.').to_string(),
            "it starts with '.'"
        );
        assert_eq!(
            LibraryNameError::BadChar('\n').to_string(),
            "it contains '\\n'"
        );
    }

    #[test]
    fn parses_the_table_entry_form() {
        let registry = parse_registry(
            "default = \"prod\"\n\
             [libraries.prod]\n\
             data_dir = \"/roots/prod\"\n\
             kind = \"prod\"\n\
             description = \"primary\"\n\
             index_profile = \"qwen3-0.6b-default\"\n\
             created_at = \"2026-06-30T12:00:00Z\"\n\
             uuid = \"01890a5d-0000-7000-8000-000000000000\"\n",
        )
        .expect("table form parses");
        let entry = &registry.libraries["prod"];
        assert_eq!(entry.data_dir(), Path::new("/roots/prod"));
        assert_eq!(entry.kind(), LibraryKind::Prod);
        assert_eq!(entry.description(), Some("primary"));
        assert_eq!(entry.index_profile(), Some("qwen3-0.6b-default"));
        assert_eq!(entry.created_at(), Some("2026-06-30T12:00:00Z"));
        assert_eq!(entry.uuid(), Some("01890a5d-0000-7000-8000-000000000000"));
    }

    // Guards the permanence promise in the module doc: the legacy
    // bare-string form must keep parsing in every future version.
    #[test]
    fn parses_the_legacy_bare_path_form() {
        let registry = parse_registry("[libraries]\nlegacy = \"/roots/legacy\"\n")
            .expect("legacy form parses");
        let entry = &registry.libraries["legacy"];
        // A bare string always lands in the `Path` arm and reports the
        // default kind with no metadata.
        assert!(matches!(entry, RawRegistryEntry::Path(_)));
        assert_eq!(entry.data_dir(), Path::new("/roots/legacy"));
        assert_eq!(entry.kind(), LibraryKind::Prod);
        assert_eq!(entry.description(), None);
        assert_eq!(entry.uuid(), None);
    }

    #[test]
    fn parses_a_file_mixing_both_forms() {
        let registry = parse_registry(
            "default = \"new\"\n\
             [libraries]\n\
             old = \"/roots/old\"\n\
             [libraries.new]\n\
             data_dir = \"/roots/new\"\n\
             kind = \"test\"\n",
        )
        .expect("mixed file parses");
        assert!(matches!(
            registry.libraries["old"],
            RawRegistryEntry::Path(_)
        ));
        assert_eq!(registry.libraries["old"].kind(), LibraryKind::Prod);
        assert!(matches!(
            registry.libraries["new"],
            RawRegistryEntry::Table(_)
        ));
        assert_eq!(registry.libraries["new"].kind(), LibraryKind::Test);
    }

    #[test]
    fn every_kind_token_round_trips_through_serde() {
        for (token, kind) in [
            ("prod", LibraryKind::Prod),
            ("test", LibraryKind::Test),
            ("scratch", LibraryKind::Scratch),
        ] {
            let text = format!("[libraries.x]\ndata_dir = \"/x\"\nkind = \"{token}\"\n");
            let registry = parse_registry(&text).expect("parses");
            assert_eq!(registry.libraries["x"].kind(), kind);
            assert_eq!(kind.as_str(), token);
        }
    }

    #[test]
    fn registry_with_an_unknown_kind_still_loads() {
        let registry = parse_registry("[libraries.x]\ndata_dir = \"/x\"\nkind = \"archive\"\n")
            .expect("a kind another build wrote does not fail the registry");
        assert_eq!(
            registry.libraries["x"].kind(),
            LibraryKind::Other("archive".to_string())
        );
    }

    #[test]
    fn a_known_token_never_becomes_other() {
        for token in ["prod", "test", "scratch"] {
            let kind = LibraryKind::from(token.to_string());
            assert!(!matches!(kind, LibraryKind::Other(_)), "{token}");
        }
    }
}
