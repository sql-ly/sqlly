//! `sqlly-diagram-io`: import/export for SQLLY Diagram Studio.
//!
//! Three interchange surfaces live here (Spec §10/§11):
//!
//! - [`container`] — the native `.sqllydiagram` v1 binary package: a 68-byte
//!   fixed header, an uncompressed JSON manifest and a document payload,
//!   integrity-checked with SHA-256 before anything is built from it.
//! - [`json`] — the readable `.sqllydiagram.json` interchange file: the
//!   canonical model encoding pretty-printed (UTF-8, LF, two-space indent)
//!   on write, strictly validated on read.
//! - [`svg`] — deterministic SVG export from the model's `DiagramLayout`.
//!
//! [`design_text`] is the `.sqllydesign` form with one line per object, for
//! review and merge in Git.
//!
//! [`dbml`] and [`sql`] are the DBML and SQL DDL codecs (owned by the
//! io-codecs wave).
//!
//! # Encoding choices (documented per the interchange contract)
//!
//! The container payload is the **Protobuf wire `Document`**
//! (`sqlly-diagram-protocol::wire::Document`, converted through the
//! protocol crate's total `TryFrom` conversions). Spec §11 names the payload
//! "a deterministic Protobuf document snapshot with stable ordering", so the
//! container wraps exactly that, not a JSON or bincode encoding. The
//! `.sqllydiagram.json` file is the model's canonical serde encoding
//! (`sqlly_diagram_model::canonical`) pretty-printed: the canonical hash is
//! implemented once in the model crate and both surfaces reuse it.
//!
//! SVG edge geometry is drawn from the model's `DiagramLayout` alone (user
//! waypoints, else a documented deterministic elbow) rather than calling
//! `sqlly-diagram-geometry::route`: the shared crate graph fixes io's
//! dependencies at model + protocol, and rendering must not re-run the
//! editor's obstacle-avoiding router behind the user's back.
//!
//! # Boundaries
//!
//! Everything here is in-memory: functions take and return bytes, strings
//! and model values. File IO (atomic temp+rename, IndexedDB transactions)
//! belongs to the app and storage layers, which keeps this crate portable to
//! `wasm32-unknown-unknown`. No GPUI, no database drivers, no server
//! runtimes, no filesystem, no clock, no RNG.
//!
//! PNG export is a later wave: it slots in as a native-only raster adapter
//! module beside [`svg`] (behind a native-only feature, scale 1x/2x/4x per
//! Spec §10) and deliberately ships no code here.

#![forbid(unsafe_code)]

pub mod ai_convert;
pub mod container;
pub mod dbml;
pub mod design_text;
pub mod json;
pub mod migrations;
#[cfg(feature = "png-export")]
pub mod png;
pub mod smart_query;
pub mod sql;
pub mod svg;

pub use ai_convert::{
    AiConversionOptions, AiConversionProposal, AiConversionRequest, AiRedactionOptions,
    AiSchemaPayload, build_ai_conversion_request, validate_ai_conversion_response,
};
pub use container::{Codec, Manifest};
#[cfg(feature = "png-export")]
pub use png::{
    DEFAULT_MAX_PNG_DIMENSION, DEFAULT_MAX_PNG_PIXELS, PngExportOptions, PngScale, export_png,
};
pub use smart_query::{
    MAX_SMART_QUERY_BYTES, SMART_QUERY_FORMAT_VERSION, SmartQueryImportResult,
    import_smart_query_json, import_smart_query_json_with_ids, smart_query_sql,
};
pub use svg::{SvgExportOptions, export_svg};

/// Returns a portable copy of `diagram` with all local connection references
/// stripped (`SourceDescriptor::connection_ref = None`) per Spec §§4, 8, 11.
#[must_use]
pub fn sanitize_portable_diagram(
    diagram: &sqlly_diagram_model::Diagram,
) -> sqlly_diagram_model::Diagram {
    let mut clean = diagram.clone();
    for source in clean.sources.values_mut() {
        source.connection_ref = None;
    }
    clean
}

/// Zero-clone internal variant of [`sanitize_portable_diagram`] that borrows
/// `diagram` directly when no `SourceDescriptor` carries a `connection_ref`.
pub(crate) fn portable_diagram_cow(
    diagram: &sqlly_diagram_model::Diagram,
) -> std::borrow::Cow<'_, sqlly_diagram_model::Diagram> {
    if diagram.sources.values().any(|s| s.connection_ref.is_some()) {
        std::borrow::Cow::Owned(sanitize_portable_diagram(diagram))
    } else {
        std::borrow::Cow::Borrowed(diagram)
    }
}

/// Validates a decoded [`sqlly_diagram_model::Diagram`], failing with
/// [`IoError::ModelValidation`] if any error-severity invariant is violated.
pub(crate) fn validate_decoded_diagram(
    diagram: &sqlly_diagram_model::Diagram,
) -> Result<(), IoError> {
    let errors: Vec<_> = sqlly_diagram_model::validation::validate(diagram)
        .into_iter()
        .filter(|d| d.severity == sqlly_diagram_model::validation::Severity::Error)
        .collect();
    if errors.is_empty() {
        return Ok(());
    }
    let summary = errors
        .iter()
        .take(5)
        .map(|d| format!("[{}] {}", d.code, d.message))
        .collect::<Vec<_>>()
        .join("; ");
    Err(IoError::ModelValidation {
        count: errors.len(),
        summary,
    })
}

use thiserror::Error;

/// Every failure the io surfaces can produce.
///
/// Malformed input never panics: every rejection carries enough context
/// (byte offsets, line/column, the offending values) to point at the exact
/// spot in the file. Syntax errors carry line/column from the parser;
/// structural errors name the field or byte range.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum IoError {
    /// The file does not start with the `SQLLYDGM` magic.
    #[error(
        "not a .sqllydiagram container: expected magic \"SQLLYDGM\", found {}",
        found_as_text(found)
    )]
    BadMagic {
        /// The first eight bytes of the file.
        found: [u8; 8],
    },

    /// Fewer bytes than the fixed header.
    #[error("container is {len} bytes; the fixed header alone is {expected}")]
    TruncatedHeader {
        /// Actual file length.
        len: usize,
        /// Required header length.
        expected: usize,
    },

    /// A container major version this build cannot open (compatibility
    /// policy: clear error, not data loss).
    #[error("unsupported container major version {found}; this build reads major {supported}")]
    UnsupportedContainerVersion {
        /// Major version stored in the header.
        found: u16,
        /// Major version this build implements.
        supported: u16,
    },

    /// A container minor version newer than this build's.
    #[error(
        "container minor version {found} is newer than this build's {supported}; upgrade to open this file"
    )]
    NewerContainerMinor {
        /// Minor version stored in the header.
        found: u16,
        /// Minor version this build implements.
        supported: u16,
    },

    /// A codec flag this build does not know; unknown flags are mandatory.
    #[error(
        "unknown container codec flags {flags:#010x}; this build supports 0 (none) and 1 (zstd)"
    )]
    UnknownFlags {
        /// The raw flags word.
        flags: u32,
    },

    /// The zstd codec flag is set but the build was compiled without the
    /// `zstd-compression` feature (the default; zstd does not build for
    /// WASM). Never silently treated as uncompressed.
    #[error(
        "container uses the zstd codec but this build was compiled without the `zstd-compression` feature"
    )]
    ZstdUnavailable,

    /// Manifest length beyond the documented limit, rejected before reading.
    #[error("manifest length {len} exceeds the {max}-byte limit")]
    ManifestTooLarge {
        /// Declared manifest length.
        len: u64,
        /// Maximum accepted manifest length.
        max: usize,
    },

    /// Uncompressed payload length beyond the documented limit, rejected
    /// before any decompression buffer is allocated.
    #[error("declared uncompressed payload length {len} exceeds the {max}-byte limit")]
    PayloadTooLarge {
        /// Declared uncompressed length.
        len: u64,
        /// Maximum accepted payload length.
        max: usize,
    },

    /// File length disagrees with the header's own lengths; the file is
    /// truncated or carries trailing data.
    #[error(
        "file length {file_len} does not match the header ({header} header + {manifest} manifest + {payload} payload)"
    )]
    LengthMismatch {
        /// Actual file length.
        file_len: usize,
        /// Fixed header length.
        header: usize,
        /// Declared manifest length.
        manifest: u64,
        /// Declared stored-payload length.
        payload: u64,
    },

    /// The stored payload is not the length the header declared (possible
    /// for the uncompressed codec or a decompressor that stops early).
    #[error("stored payload is {actual} bytes but the header declares {expected}")]
    PayloadLengthMismatch {
        /// Declared uncompressed length.
        expected: u64,
        /// Actual payload length after decode.
        actual: usize,
    },

    /// SHA-256 of the (decompressed) payload does not match the header.
    #[error(
        "payload hash mismatch: header records {}, payload hashes to {}; the file is corrupt",
        hash_as_text(expected),
        hash_as_text(computed)
    )]
    HashMismatch {
        /// The hash recorded in the header, as lowercase hex.
        expected: [u8; 32],
        /// The hash computed over the payload, as lowercase hex.
        computed: [u8; 32],
    },

    /// The zstd decompressor rejected the payload.
    #[error("payload decompression failed: {message}")]
    Decompression {
        /// Error detail from the codec.
        message: String,
    },

    /// Compression failed on encode.
    #[error("payload compression failed: {message}")]
    Compression {
        /// Error detail from the codec.
        message: String,
    },

    /// The manifest is not valid JSON.
    #[error("manifest is not valid JSON at line {line}, column {column}: {message}")]
    ManifestJson {
        /// 1-based line of the syntax error.
        line: usize,
        /// 1-based column of the syntax error.
        column: usize,
        /// Parser detail.
        message: String,
    },

    /// The manifest names a payload encoding this build does not produce.
    #[error("manifest encoding is `{found}`, this build produces `{expected}`")]
    UnsupportedEncoding {
        /// Encoding named by the manifest.
        found: String,
        /// Encoding this build writes.
        expected: String,
    },

    /// The protobuf payload did not decode.
    #[error("document payload did not decode: {message}")]
    PayloadDecode {
        /// Decoder detail.
        message: String,
    },

    /// The payload decoded but was rejected converting to the model
    /// (unknown enum value, out-of-range coordinate, dangling id, ...).
    #[error("document payload rejected: {message}")]
    PayloadInvalid {
        /// Conversion detail.
        message: String,
    },

    /// Container manifest metadata disagrees with the container header or the
    /// decoded document payload.
    #[error(
        "container manifest `{field}` mismatch: manifest records `{manifest}`, payload/header has `{payload}`"
    )]
    ManifestMismatch {
        /// The disagreeing manifest field.
        field: &'static str,
        /// Value recorded in the manifest.
        manifest: String,
        /// Value decoded from the header or payload.
        payload: String,
    },

    /// A decoded document violated one or more canonical model invariants.
    #[error("decoded diagram failed validation with {count} error(s): {summary}")]
    ModelValidation {
        /// Number of error-severity validation diagnostics.
        count: usize,
        /// Concise summary of the first few validation errors.
        summary: String,
    },

    /// A sequential document migration step failed or was misconfigured.
    #[error("document migration from v{from} to v{to} failed: {message}")]
    MigrationFailed {
        /// Source schema version.
        from: u32,
        /// Target schema version.
        to: u32,
        /// Failure detail.
        message: String,
    },

    /// The interchange JSON is not syntactically valid.
    #[error("interchange JSON syntax error at line {line}, column {column}: {message}")]
    JsonSyntax {
        /// 1-based line of the error.
        line: usize,
        /// 1-based column of the error.
        column: usize,
        /// Parser detail.
        message: String,
    },

    /// The interchange JSON is structurally invalid (wrong type, missing
    /// required field, bad value). `path` is the JSON-ish location.
    #[error("interchange JSON rejected at `{path}`: {message}")]
    JsonSemantic {
        /// Field path, e.g. `format_version` or `entities`.
        path: String,
        /// What is wrong with it.
        message: String,
    },

    /// The document's format version is not this build's.
    #[error("unsupported interchange format version {found}; this build reads version {supported}")]
    UnsupportedFormatVersion {
        /// Version found in the file.
        found: u32,
        /// Version this build writes.
        supported: u32,
    },

    /// The interchange JSON must be a single JSON object; anything else is
    /// rejected before structural checks.
    #[error("interchange JSON must be an object, found {found}")]
    JsonNotAnObject {
        /// Human name of the top-level JSON value that was found.
        found: String,
    },

    /// A top-level field outside the document schema; extensions belong in
    /// the `extensions` bag.
    #[error(
        "unexpected top-level field `{field}` in the interchange JSON; extension data belongs in the `extensions` bag"
    )]
    UnknownTopLevelField {
        /// The unknown field name.
        field: String,
    },

    /// A line of a `.sqllydesign` file is not usable as it stands.
    #[error("line {line}: {message}")]
    DesignText {
        /// 1-based line in the file.
        line: usize,
        /// What is wrong with it.
        message: String,
    },

    /// SVG export: a drawable object has no layout position.
    #[error("SVG export: {kind} `{id}` has no layout position")]
    MissingLayoutPosition {
        /// What kind of object (`entity`, `relationship`).
        kind: &'static str,
        /// The object's id.
        id: String,
    },

    /// SVG export: an entity has no layout size.
    #[error("SVG export: entity `{id}` has no layout size")]
    MissingLayoutSize {
        /// The entity's id.
        id: String,
    },

    /// PNG export: raster dimensions or total pixel budget exceed limits.
    #[error(
        "PNG export size {width}x{height} px ({pixels} pixels) exceeds limits (max side {max_dimension} px, max pixels {max_pixels}); export as SVG for oversized diagrams"
    )]
    ImageTooLarge {
        /// Requested raster width in pixels.
        width: u64,
        /// Requested raster height in pixels.
        height: u64,
        /// Requested total pixels (`width * height`).
        pixels: u64,
        /// Maximum allowed width or height in pixels.
        max_dimension: u32,
        /// Maximum allowed total pixel count.
        max_pixels: u64,
    },

    /// PNG export: SVG rasterization or PNG encoding failed.
    #[error("PNG export failed: {message}")]
    PngRender {
        /// Detail from the rasterizer or encoder.
        message: String,
    },

    /// AI-assisted conversion requires explicit user consent before building an
    /// outbound schema payload (Spec §13).
    #[error("AI-assisted conversion requires explicit user consent")]
    ConsentRequired,
}

/// Renders eight raw bytes as hex for the [`IoError::BadMagic`] message.
fn found_as_text(found: &[u8; 8]) -> String {
    found.iter().map(|b| format!("{b:02x}")).collect()
}

/// Renders a SHA-256 digest as lowercase hex for log/error output.
fn hash_as_text(hash: &[u8; 32]) -> String {
    let mut text = String::with_capacity(64);
    for byte in hash {
        text.push_str(&format!("{byte:02x}"));
    }
    text
}
