// SPDX-License-Identifier: Apache-2.0

//! One table of the library's methods, read by both transports.
//!
//! A [`MethodSpec`] declares everything a transport needs to serve a
//! method without a table of its own: the wire names it answers to on
//! the control plane and over MCP, what it does to the gated stores
//! ([`Access`]), which caller-named host paths it reads or writes
//! ([`HostLocation`]), how a library selection reaches it
//! ([`Selection`]), the JSON Schema of its parameters on each surface,
//! and the shape of its answer ([`Output`]). [`LIBRARY_METHODS`] lists
//! the methods that act on one library; the host's own methods — the
//! daemon, the queue, the session — are listed by the host.
//!
//! [`dispatch::dispatch`] runs a method from the table. The body of
//! every method is written once there, and both transports reach it:
//! what differs between them is the envelope, the error codes, and the
//! caller the audit records, never the work.

pub mod dispatch;
pub mod params;
mod table;

pub use table::LIBRARY_METHODS;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use schemars::JsonSchema;
use schemars::generate::SchemaSettings;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// A params type that carries a library selection.
///
/// The impl is what makes a [`Selection::Routed`] row checkable: the
/// table names the params type, the impl names the key and reads the
/// field behind it, so a method filed as routed whose params have no
/// such field does not compile.
pub trait RoutedParams {
    /// The params key that names the library.
    const LIBRARY_KEY: &'static str;

    /// The library this call names. Always `Some` for a method that
    /// acts on one library, whose params require it; `None` only for a
    /// host method whose library is optional and that the caller left
    /// unnamed.
    fn library(&self) -> Option<&str>;
}

/// What a table-driven library write locks. Each kind names a
/// [`crate::write_session::Region`] without the item it addresses; the
/// dispatcher fills that in from the call's params.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegionKind {
    /// One item's curated record.
    Curation,
    /// The entries of one reference book.
    Reference,
}

impl RegionKind {
    /// Whether `region` is a region of this kind.
    pub const fn matches_region(self, region: &crate::write_session::Region) -> bool {
        use crate::write_session::Region;
        matches!(
            (self, region),
            (RegionKind::Curation, Region::Curation { .. })
                | (RegionKind::Reference, Region::Reference { .. })
        )
    }
}

/// The coarse read/write class of an entry on the storage axis, as
/// `daemon.methods` reports it. Tables whose entries open no library
/// write session — the MCP session tools — declare it directly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccessKind {
    /// Leaves the gated stores and the daemon's persistent state as
    /// they were. Bookkeeping rows and artifacts may still be written;
    /// see [`Access::Read`].
    Read,
    /// Writes the gated stores, the persistent queue, the served set of
    /// libraries, or the daemon's lifecycle.
    Write,
}

impl AccessKind {
    /// The token `daemon.methods` reports for this class.
    pub const fn as_wire_str(self) -> &'static str {
        match self {
            AccessKind::Read => "read",
            AccessKind::Write => "write",
        }
    }
}

/// What a library method does to the gated stores: the library's
/// SQLite databases and vector tables, reached only through their
/// doors.
///
/// This is the method-level axis. It is distinct from
/// `bookrack_dbkit::Access`, which says how one SQLite file is opened
/// (read-only, bookkeeping only, or writable): a method declared
/// [`Access::Read`] still opens the bookkeeping door to record its call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    /// Opens no write session and opens the gated stores read-only, so
    /// it runs beside a write in flight. It may still append
    /// bookkeeping rows through the bookkeeping door (`mcp_tool_calls`
    /// on every call, `retrieval_calls` on a search), and write
    /// artifacts under tool-managed directories or at a path declared
    /// on the method's host-location axis ([`MethodSpec::locations`]).
    /// It makes no promise about the host file system: the locations
    /// do.
    Read,
    /// Writes the gated stores through a write session over `region`.
    Write {
        /// What the session locks.
        region: RegionKind,
    },
}

impl Access {
    /// The coarse class of this declaration.
    pub const fn kind(self) -> AccessKind {
        match self {
            Access::Read => AccessKind::Read,
            Access::Write { .. } => AccessKind::Write,
        }
    }

    /// The token `daemon.methods` reports for this declaration.
    pub const fn as_wire_str(self) -> &'static str {
        self.kind().as_wire_str()
    }
}

/// The JSON Schema `format` a [`HostPath`] field carries, by which a
/// params schema says which of its keys name a host path.
pub const HOST_PATH_SCHEMA_FORMAT: &str = "host-path";

/// A host file-system path the caller names in a method's params: a
/// file to read, a directory to walk, a place to write.
///
/// A params field that names such a path is a `HostPath`,
/// `Option<HostPath>`, or `Vec<HostPath>`, never a bare `PathBuf`. Its
/// JSON Schema carries `format: "host-path"`, and a [`LocatedParams`]
/// impl declares each such key with the direction the method uses it
/// in, so a client and the method table can both tell which params are
/// paths without a list of their own.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct HostPath(pub PathBuf);

impl HostPath {
    /// The path as sent.
    pub fn as_path(&self) -> &Path {
        &self.0
    }

    /// The path as sent, owned.
    pub fn into_path_buf(self) -> PathBuf {
        self.0
    }
}

impl std::ops::Deref for HostPath {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.0
    }
}

impl AsRef<Path> for HostPath {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

impl From<PathBuf> for HostPath {
    fn from(path: PathBuf) -> Self {
        HostPath(path)
    }
}

impl JsonSchema for HostPath {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("HostPath")
    }

    fn inline_schema() -> bool {
        true
    }

    fn json_schema(_generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({
            "type": "string",
            "format": HOST_PATH_SCHEMA_FORMAT,
        })
    }
}

/// A params field type that carries host paths: [`HostPath`],
/// `Option<HostPath>`, or `Vec<HostPath>`. [`located_params!`] binds
/// each declared key to a field of one of these types, so a key naming
/// any other field does not compile.
pub trait HostPathField {}

impl HostPathField for HostPath {}
impl HostPathField for Option<HostPath> {}
impl HostPathField for Vec<HostPath> {}

/// What a method does at a host path the caller names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LocationAccess {
    /// Reads the file, or walks the directory, at the path.
    Read,
    /// Creates or writes a file or directory at the path.
    Write,
}

/// One params key through which a caller names host paths: a single
/// path string, or an array of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct HostLocation {
    /// The top-level params key.
    pub key: &'static str,
    /// What the method does at the paths the key names.
    pub access: LocationAccess,
}

/// A params type that carries host paths.
///
/// Implemented by [`located_params!`], which declares each key and
/// binds it to a [`HostPathField`] of the type, as [`RoutedParams`]
/// binds a selection key to its field. A method row reads its
/// [`MethodSpec::locations`] from here, so the declaration is written
/// once, beside the type.
pub trait LocatedParams: JsonSchema {
    /// Every host-path key the params carry.
    const LOCATIONS: &'static [HostLocation];

    /// Names each declared field at its [`HostPathField`] type, so the
    /// impl compiles only when every key is such a field. Never called.
    fn assert_location_fields(&self);
}

/// Implement [`LocatedParams`] for a params type, declaring each
/// host-path field with `read` or `write`:
///
/// ```ignore
/// located_params!(DryrunParams { path: read, out: write });
/// ```
///
/// Invoked in the module that owns the type, so the fields need not be
/// public.
#[macro_export]
macro_rules! located_params {
    (@access read) => {
        $crate::methods::LocationAccess::Read
    };
    (@access write) => {
        $crate::methods::LocationAccess::Write
    };
    ($t:ty { $( $field:ident : $access:ident ),+ $(,)? }) => {
        impl $crate::methods::LocatedParams for $t {
            const LOCATIONS: &'static [$crate::methods::HostLocation] = &[
                $(
                    $crate::methods::HostLocation {
                        key: stringify!($field),
                        access: $crate::located_params!(@access $access),
                    },
                )+
            ];

            fn assert_location_fields(&self) {
                $(
                    let _: &dyn $crate::methods::HostPathField = &self.$field;
                )+
            }
        }
    };
}

/// The top-level keys of the object schema `schema` whose values are
/// host paths: a property carrying `format: "host-path"` itself, on
/// its array `items`, or on a branch of its `anyOf` / `oneOf`.
pub fn host_path_keys_in_schema(schema: &Map<String, Value>) -> BTreeSet<String> {
    fn names_a_path(value: &Value) -> bool {
        let Some(object) = value.as_object() else {
            return false;
        };
        object.get("format").and_then(Value::as_str) == Some(HOST_PATH_SCHEMA_FORMAT)
            || object.get("items").is_some_and(names_a_path)
            || ["anyOf", "oneOf"].iter().any(|branches| {
                object
                    .get(*branches)
                    .and_then(Value::as_array)
                    .is_some_and(|branches| branches.iter().any(names_a_path))
            })
    }
    schema
        .get("properties")
        .and_then(Value::as_object)
        .map(|properties| {
            properties
                .iter()
                .filter(|(_, property)| names_a_path(property))
                .map(|(key, _)| key.clone())
                .collect()
        })
        .unwrap_or_default()
}

/// How an explicit library selection reaches a method.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Selection {
    /// The method acts on one library, named under `control_key` on
    /// the control plane and under `mcp_key` over MCP. A call naming
    /// none is refused before the method runs.
    Routed {
        /// The control plane's params key for the library.
        control_key: &'static str,
        /// MCP's params key for the library.
        mcp_key: &'static str,
    },
    /// The method describes the process, not a library; a selection is
    /// meaningless but harmless.
    Process,
    /// The method answers about every library at once, so a selection
    /// cannot be honoured and is refused.
    Unrouted,
}

/// A function returning one JSON Schema object.
pub type SchemaFn = fn() -> Map<String, Value>;

/// The shape of a method's answer, as MCP publishes it.
#[derive(Debug, Clone, Copy)]
pub enum Output {
    /// Always a JSON object: the tool publishes this output schema and
    /// carries the answer as structured content beside its text.
    Structured(SchemaFn),
    /// A JSON object, or `null` when the addressed item does not
    /// exist: no output schema is published, and the answer is
    /// structured content only when it is an object.
    NullableObject,
    /// An array, an array or `null`, or an answer MCP does not carry:
    /// the text content alone.
    TextOnly,
}

/// One method of the table.
#[derive(Debug, Clone, Copy)]
pub struct MethodSpec {
    /// The method's name on the control plane.
    pub name: &'static str,
    /// The tool's name over MCP, or `None` when MCP does not carry the
    /// method.
    pub mcp_name: Option<&'static str>,
    /// What the method does, as an MCP client reads it in the tool
    /// list.
    pub summary: &'static str,
    /// What the method does to the gated stores.
    pub access: Access,
    /// The params keys through which the caller names host paths, and
    /// what the method does at each. Empty for a method that names none.
    pub locations: &'static [HostLocation],
    /// How a library selection reaches it.
    pub selection: Selection,
    /// Whether a host without a queue worker refuses it.
    pub needs_queue: bool,
    /// The schema of its params on the control plane.
    pub input_schema: SchemaFn,
    /// The schema of its params over MCP.
    pub mcp_input_schema: SchemaFn,
    /// The shape of its answer.
    pub output: Output,
}

/// Which transport a call arrived on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Surface {
    /// The daemon's JSON-RPC control socket.
    ControlPlane,
    /// The MCP endpoint.
    Mcp,
}

impl MethodSpec {
    /// The name the method answers to on `surface`. A method MCP does
    /// not carry answers under its control-plane name.
    pub fn wire_name(&self, surface: Surface) -> &'static str {
        match surface {
            Surface::ControlPlane => self.name,
            Surface::Mcp => self.mcp_name.unwrap_or(self.name),
        }
    }
}

/// The method the control plane calls `name`.
pub fn library_method(name: &str) -> Option<&'static MethodSpec> {
    LIBRARY_METHODS.iter().find(|spec| spec.name == name)
}

/// The method MCP calls `name`.
pub fn library_tool(name: &str) -> Option<&'static MethodSpec> {
    LIBRARY_METHODS
        .iter()
        .find(|spec| spec.mcp_name == Some(name))
}

/// The input schema of `T`: the JSON Schema 2020-12 of what `T`
/// deserializes from.
pub fn input_schema<T: JsonSchema>() -> Map<String, Value> {
    root_schema::<T>(SchemaSettings::draft2020_12())
}

/// The output schema of `T`: the JSON Schema 2020-12 of what `T`
/// serializes to.
pub fn output_schema<T: JsonSchema>() -> Map<String, Value> {
    root_schema::<T>(SchemaSettings::draft2020_12().for_serialize())
}

/// The root schema of `T` under `settings`, without the root `title`,
/// which would only name the Rust type, and without the root
/// `description`, which would only repeat the type's doc comment: a
/// method is described by its summary, and its fields one by one.
fn root_schema<T: JsonSchema>(settings: SchemaSettings) -> Map<String, Value> {
    let schema = settings.into_generator().into_root_schema_for::<T>();
    // A derived schema of a struct is always an object; the empty map
    // stands for any other root, which the table's tests refuse.
    let Value::Object(mut object) = schema.to_value() else {
        return Map::new();
    };
    object.remove("title");
    object.remove("description");
    object
}

#[cfg(test)]
mod tests {
    use super::{Access, AccessKind, RegionKind};

    /// Each storage declaration reports the token `daemon.methods`
    /// publishes for it: a read as `read`, a write over any region as
    /// `write`.
    #[test]
    fn each_storage_declaration_reports_its_wire_token() {
        assert_eq!(AccessKind::Read.as_wire_str(), "read");
        assert_eq!(AccessKind::Write.as_wire_str(), "write");
        assert_eq!(Access::Read.as_wire_str(), "read");
        for region in [RegionKind::Curation, RegionKind::Reference] {
            assert_eq!(Access::Write { region }.as_wire_str(), "write");
            assert_eq!(Access::Write { region }.kind(), AccessKind::Write);
        }
        assert_eq!(Access::Read.kind(), AccessKind::Read);
    }
}
