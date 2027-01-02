//! SQL DDL codec: parse dialect DDL into canonical `sqlly-diagram-model`
//! types via [`sqlparser`], and emit dialect DDL from the model.
//!
//! Owned by the io-codecs wave; foundation owns `lib.rs`, `container.rs`,
//! `json.rs` and `svg.rs` — do not edit those.
//!
//! # Contract (`CONTRACTS.md` → `sqlly-diagram-io`)
//!
//! - Parse DDL per dialect with **line/col diagnostics on every rejection**;
//!   unsupported constructs are reported explicitly, never dropped silently.
//! - Emit a **deterministic same-dialect baseline** from the normalized model
//!   (the exact ordering rules live on [`emit_ddl`]).
//! - **No SQL is ever executed**: both directions are pure text ⇄ model
//!   conversions with no engine, connection or process involved.
//! - Import records **source attribution** (qualified names + a metadata
//!   fingerprint) so the caller can build `SourceIdentity` per Spec §4.
//!
//! # Module layout
//!
//! The public API lives here; the parser and the emitters are submodules.
//! `dbml` re-uses the type-normalization helpers from this module because
//! DBML field types are SQL type spellings.

#[path = "sql/emit.rs"]
mod emit;
#[path = "sql/parse.rs"]
mod parse;
#[path = "sql/shape.rs"]
mod shape;

pub use self::emit::{ConversionItem, ConversionReport, DdlEmission, emit_ddl};
pub use self::parse::{
    DEFAULT_MAX_DDL_BYTES, DEFAULT_MAX_RECURSION_DEPTH, DdlImport, DdlMergeResult, OpaqueStatement,
    import_ddl, import_ddl_with_limit, merge_ddl_into, merge_ddl_into_with_ids, read_type,
};
pub use self::shape::{
    ColumnShape, ConstraintShape, EntityShape, IndexShape, RelationshipShape, Shape, TypeShape,
    shape,
};

/// How severe a codec diagnostic is. `Info` covers statements that were
/// deliberately ignored (DML, transactions); `Warning` covers data that was
/// degraded or dropped; `Error` covers rejections.
///
/// The model's own `Severity` (validation) has no `Info`, so the codecs carry
/// their own enum and callers map it when merging into validation output.
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub enum DiagnosticSeverity {
    /// Statement deliberately ignored (DML, admin, transactions).
    Info,
    /// Data was degraded, approximated or dropped; the import/export is still
    /// structurally valid.
    Warning,
    /// The construct was rejected and is not represented in the model.
    Error,
}

impl DiagnosticSeverity {
    /// The model-validation severity equivalent; `Info` maps to `Warning`
    /// because validation has no informational level.
    #[must_use]
    pub const fn model_severity(self) -> sqlly_diagram_model::validation::Severity {
        use sqlly_diagram_model::validation::Severity;
        match self {
            Self::Info | Self::Warning => Severity::Warning,
            Self::Error => Severity::Error,
        }
    }
}

/// One codec finding: severity, stable machine-readable code (snake_case,
/// matching the model's `codes` style), a human message, and the source
/// position it refers to (1-based; `(0, 0)` when there is no position).
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct DdlDiagnostic {
    /// How severe the finding is.
    pub severity: DiagnosticSeverity,
    /// Stable machine-readable code (e.g. `"ddl_parse_error"`).
    pub code: &'static str,
    /// Human-readable explanation, safe to show in the UI.
    pub message: String,
    /// 1-based line in the source text, `0` when unknown.
    pub line: u32,
    /// 1-based column in the source text, `0` when unknown.
    pub column: u32,
}

impl DdlDiagnostic {
    pub(crate) fn new(
        severity: DiagnosticSeverity,
        code: &'static str,
        message: impl Into<String>,
        line: u32,
        column: u32,
    ) -> Self {
        Self {
            severity,
            code,
            message: message.into(),
            line,
            column,
        }
    }
}

/// Generates stable, replayable identifiers for imports.
///
/// Import adapters mint fresh IDs for every entity, column, constraint, index
/// and relationship they build (`Diagram Studio` Spec §4: "UUIDs generated on
/// the client or import adapter and validated by the engine"). Supplying the
/// source through this trait keeps both policies available:
///
/// - [`RandomIds`]: fresh v4 UUIDs, the production default.
/// - [`SeededIds`]: deterministic v5 UUIDs from a namespace, so tests and
///   golden fixtures are reproducible.
pub trait IdSource {
    /// The next identifier.
    fn next_id(&mut self) -> uuid::Uuid;
}

/// Mint fresh random v4 UUIDs (production default).
#[derive(Copy, Clone, Debug, Default)]
pub struct RandomIds;

impl IdSource for RandomIds {
    fn next_id(&mut self) -> uuid::Uuid {
        uuid::Uuid::new_v4()
    }
}

/// Mint deterministic v5 UUIDs (`namespace` + a 64-bit counter), for tests
/// and golden fixtures. The same seed produces the same ID sequence.
#[derive(Copy, Clone, Debug)]
pub struct SeededIds {
    namespace: uuid::Uuid,
    counter: u64,
}

impl SeededIds {
    /// A deterministic generator under `namespace`, starting at counter 0.
    #[must_use]
    pub fn new(namespace: uuid::Uuid) -> Self {
        Self {
            namespace,
            counter: 0,
        }
    }
}

impl IdSource for SeededIds {
    fn next_id(&mut self) -> uuid::Uuid {
        let id = uuid::Uuid::new_v5(&self.namespace, &self.counter.to_le_bytes());
        self.counter = self.counter.saturating_add(1);
        id
    }
}

/// The normalized shape of a column type: the canonical SQLLY type name plus
/// the dimensional parameters the model carries ([`sqlly_diagram_model::Column`]).
///
/// `name` is the information-schema-style spelling the model documents
/// (e.g. `"character varying"`). Types outside the canonical set keep their
/// lowercase base name as `name` and rely on `raw` for exact vendor spelling.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct NormalizedTypeSpec {
    /// Canonical SQLLY type name (e.g. `"character varying"`).
    pub name: String,
    /// The vendor type string (e.g. `"NVARCHAR(50)"`).
    pub raw: String,
    /// Length for length-bounded types (`varchar(n)`, `char(n)`).
    pub length: Option<u32>,
    /// `true` for T-SQL `VARCHAR(MAX)` / `NVARCHAR(MAX)` forms.
    pub max_length: bool,
    /// Precision for exact numeric types.
    pub precision: Option<u32>,
    /// Scale for exact numeric types (may be negative on some engines).
    pub scale: Option<i32>,
}

/// Maps a lowercase type base name to the canonical SQLLY name, or `None`
/// when the name is outside the canonical set (the caller then keeps the
/// lowercase base name as the normalized name).
///
/// Shared with the DBML codec: DBML field types are SQL type spellings.
#[must_use]
pub fn canonical_type_name(base: &str) -> Option<&'static str> {
    // Kept as a flat match on lowercase input — bounded and readable.
    match base {
        "bool" | "boolean" => Some("boolean"),
        "smallint" | "int2" | "tinyint" | "utinyint" => Some("smallint"),
        "int" | "int4" | "integer" | "mediumint" => Some("integer"),
        "bigint" | "int8" | "bigserial" => Some("bigint"),
        "real" | "float4" => Some("real"),
        "double precision" | "double" | "float8" | "float" => Some("double precision"),
        "numeric" | "decimal" | "dec" => Some("numeric"),
        "money" | "smallmoney" => Some("money"),
        "char" | "character" => Some("character"),
        "varchar" | "character varying" => Some("character varying"),
        "nvarchar" | "nvarchar varying" => Some("nvarchar"),
        "text"
        | "clob"
        | "character large object"
        | "char large object"
        | "mediumtext"
        | "longtext"
        | "tinytext"
        | "ntext" => Some("text"),
        "bytea" | "binary" | "binary large object" => Some("bytea"),
        "varbinary" => Some("varbinary"),
        "blob" | "tinyblob" | "mediumblob" | "longblob" | "bytes" => Some("blob"),
        "date" => Some("date"),
        "time" => Some("time"),
        "timetz" | "time with time zone" => Some("time with time zone"),
        "timestamp" | "datetime" | "datetime2" | "smalldatetime" => Some("timestamp"),
        "timestamptz" | "timestamp with time zone" => Some("timestamp with time zone"),
        "interval" => Some("interval"),
        "uuid" | "uniqueidentifier" => Some("uuid"),
        "json" => Some("json"),
        "jsonb" => Some("jsonb"),
        "xml" => Some("xml"),
        "inet" | "ip address" => Some("inet"),
        "cidr" => Some("cidr"),
        "macaddr" => Some("macaddr"),
        "bit" | "bit varying" | "boolean bit" => Some("bit"),
        "geometry" => Some("geometry"),
        "geography" => Some("geography"),
        _ => None,
    }
}

/// The reserved-word floor used by the emitters: an unquoted identifier that
/// spells one of these words would change meaning (or fail) on the target
/// engine, so it is always quoted. This is a deliberately bounded, common
/// core list — the emitters additionally quote everything that does not
/// match the engine's plain-identifier shape, which catches engine-specific
/// keywords without a full keyword table per dialect.
pub(crate) const RESERVED_WORDS: &[&str] = &[
    "all",
    "alter",
    "and",
    "any",
    "array",
    "as",
    "asc",
    "begin",
    "between",
    "by",
    "case",
    "cast",
    "check",
    "column",
    "constraint",
    "create",
    "cross",
    "current_date",
    "current_time",
    "current_timestamp",
    "current_user",
    "default",
    "delete",
    "desc",
    "distinct",
    "drop",
    "else",
    "end",
    "escape",
    "except",
    "exists",
    "external",
    "false",
    "fetch",
    "filter",
    "for",
    "foreign",
    "from",
    "full",
    "group",
    "groups",
    "having",
    "ilike",
    "in",
    "index",
    "inner",
    "insert",
    "intersect",
    "into",
    "is",
    "join",
    "key",
    "left",
    "like",
    "limit",
    "localtime",
    "localtimestamp",
    "materialized",
    "natural",
    "not",
    "null",
    "offset",
    "on",
    "or",
    "order",
    "outer",
    "primary",
    "references",
    "right",
    "select",
    "session_user",
    "set",
    "table",
    "then",
    "to",
    "top",
    "true",
    "union",
    "unique",
    "update",
    "user",
    "using",
    "values",
    "view",
    "when",
    "where",
    "with",
];

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_diagram_model::Dialect;

    #[test]
    fn seeded_ids_are_deterministic_and_unique() {
        let ns = uuid::Uuid::from_u128(7);
        let mut a = SeededIds::new(ns);
        let mut b = SeededIds::new(ns);
        let first: Vec<uuid::Uuid> = (0..4).map(|_| a.next_id()).collect();
        let second: Vec<uuid::Uuid> = (0..4).map(|_| b.next_id()).collect();
        assert_eq!(first, second);
        let mut unique = first.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), 4);
    }

    #[test]
    fn canonical_type_names_cover_the_documented_set() {
        assert_eq!(canonical_type_name("varchar"), Some("character varying"));
        assert_eq!(canonical_type_name("INT"), None, "input must be lowercase");
        assert_eq!(
            canonical_type_name("timestamptz"),
            Some("timestamp with time zone")
        );
        assert_eq!(canonical_type_name("vendor_type"), None);
    }

    #[test]
    fn a_typed_type_reads_like_an_imported_one() {
        let read = |text: &str, dialect| {
            let spec = read_type(text, dialect);
            assert_eq!(spec.raw, text.trim());
            (spec.name, spec.length, spec.precision, spec.scale)
        };
        let plain = |name: &str| (name.to_owned(), None, None, None);
        assert_eq!(read(" bigint ", Dialect::Postgres), plain("bigint"));
        assert_eq!(
            read("varchar(255)", Dialect::MySql),
            ("character varying".to_owned(), Some(255), None, None)
        );
        assert_eq!(
            read("decimal(12, 2)", Dialect::SqlServer),
            ("numeric".to_owned(), None, Some(12), Some(2))
        );
        assert_eq!(
            read("timestamp(3) with time zone", Dialect::Postgres),
            plain("timestamp with time zone")
        );
        assert_eq!(read("Mood", Dialect::Postgres), plain("mood"));
        assert_eq!(read("not a type(", Dialect::Postgres), plain("not a type("));
    }
}
