//! Dialect metadata: display names and identifier comparison policies.
//!
//! Duplicate-name detection has to match what the underlying engine would
//! actually accept, so each dialect carries the identifier comparison policy
//! its (default) collation implies, and each schema can record a more precise
//! per-scope policy (SQL Server collations, quoted Postgres identifiers).

use std::borrow::Cow;

use serde::{Deserialize, Serialize};

/// The database engines Diagram Studio models.
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Dialect {
    /// Microsoft SQL Server.
    SqlServer,
    /// PostgreSQL.
    Postgres,
    /// MySQL.
    MySql,
    /// MariaDB.
    MariaDb,
    /// SQLite (D1 rides on it).
    Sqlite,
    /// CockroachDB.
    CockroachDb,
    /// ClickHouse.
    ClickHouse,
}

impl Dialect {
    /// Every dialect, in declaration order — for import/export pickers and tests.
    pub const ALL: [Dialect; 7] = [
        Dialect::SqlServer,
        Dialect::Postgres,
        Dialect::MySql,
        Dialect::MariaDb,
        Dialect::Sqlite,
        Dialect::CockroachDb,
        Dialect::ClickHouse,
    ];

    /// Human-facing product name, for UI labels and reports.
    #[must_use]
    pub const fn display_name(&self) -> &'static str {
        match self {
            Dialect::SqlServer => "SQL Server",
            Dialect::Postgres => "PostgreSQL",
            Dialect::MySql => "MySQL",
            Dialect::MariaDb => "MariaDB",
            Dialect::Sqlite => "SQLite",
            Dialect::CockroachDb => "CockroachDB",
            Dialect::ClickHouse => "ClickHouse",
        }
    }

    /// How identifiers compare in this dialect's default collation.
    ///
    /// The mapping reflects the common engine defaults, not every possible
    /// server configuration: SQL Server's default collations are
    /// case-insensitive, MySQL/MariaDB/SQLite fold ASCII case, and Postgres,
    /// CockroachDB and ClickHouse compare identifiers exactly (quoted
    /// identifiers keep their case in the catalog).
    #[must_use]
    pub const fn identifier_policy(&self) -> IdentifierPolicy {
        match self {
            Dialect::SqlServer => IdentifierPolicy::CaseInsensitive,
            Dialect::Postgres | Dialect::CockroachDb | Dialect::ClickHouse => {
                IdentifierPolicy::CaseSensitive
            }
            Dialect::MySql | Dialect::MariaDb | Dialect::Sqlite => {
                IdentifierPolicy::CaseInsensitiveAscii
            }
        }
    }

    /// True when `base_name` (lowercase, without type arguments) is a builtin
    /// type of this dialect. Used by validation to warn about columns whose
    /// type is neither builtin nor a declared custom type — those would break
    /// deterministic DDL emission.
    #[must_use]
    pub fn is_known_builtin_type(&self, base_name: &str) -> bool {
        let trimmed = base_name.trim();
        if trimmed.is_empty() || trimmed.len() > 32 || !trimmed.is_ascii() {
            return false;
        }
        let mut buf = [0_u8; 32];
        for (dst, src) in buf.iter_mut().zip(trimmed.bytes()) {
            *dst = src.to_ascii_lowercase();
        }
        let lowered =
            std::str::from_utf8(&buf[..trimmed.len()]).expect("ASCII bytes are valid UTF-8");
        self.builtin_types().binary_search(&lowered).is_ok()
    }

    fn builtin_types(&self) -> &'static [&'static str] {
        match self {
            Dialect::SqlServer => &[
                "bigint",
                "binary",
                "bit",
                "char",
                "date",
                "datetime",
                "datetime2",
                "datetimeoffset",
                "decimal",
                "float",
                "geography",
                "geometry",
                "hierarchyid",
                "image",
                "int",
                "json",
                "money",
                "nchar",
                "ntext",
                "numeric",
                "nvarchar",
                "real",
                "rowversion",
                "smalldatetime",
                "smallint",
                "smallmoney",
                "sql_variant",
                "sysname",
                "text",
                "time",
                "tinyint",
                "uniqueidentifier",
                "varbinary",
                "varchar",
                "xml",
            ],
            Dialect::Postgres | Dialect::CockroachDb => &[
                "bigint",
                "bigserial",
                "bit",
                "bit varying",
                "bool",
                "boolean",
                "box",
                "bpchar",
                "bytea",
                "char",
                "character",
                "character varying",
                "cidr",
                "circle",
                "date",
                "decimal",
                "double precision",
                "inet",
                "int",
                "int2",
                "int4",
                "int8",
                "integer",
                "interval",
                "json",
                "jsonb",
                "line",
                "lseg",
                "macaddr",
                "macaddr8",
                "money",
                "numeric",
                "path",
                "pg_lsn",
                "point",
                "polygon",
                "real",
                "serial",
                "smallint",
                "smallserial",
                "text",
                "time",
                "timestamp",
                "timestamptz",
                "timetz",
                "tsquery",
                "tsvector",
                "uuid",
                "varbit",
                "varchar",
                "xml",
            ],
            Dialect::MySql | Dialect::MariaDb => &[
                "bigint",
                "binary",
                "bit",
                "blob",
                "bool",
                "boolean",
                "char",
                "date",
                "datetime",
                "dec",
                "decimal",
                "double",
                "double precision",
                "enum",
                "fixed",
                "float",
                "geometry",
                "geometrycollection",
                "int",
                "integer",
                "json",
                "linestring",
                "longblob",
                "longtext",
                "mediumblob",
                "mediumint",
                "mediumtext",
                "multilinestring",
                "multipoint",
                "multipolygon",
                "numeric",
                "point",
                "polygon",
                "real",
                "set",
                "smallint",
                "text",
                "time",
                "timestamp",
                "tinyblob",
                "tinyint",
                "tinytext",
                "varbinary",
                "varchar",
                "year",
            ],
            Dialect::Sqlite => &[
                "blob", "boolean", "date", "datetime", "int", "integer", "numeric", "real", "text",
            ],
            Dialect::ClickHouse => &[
                "array",
                "bool",
                "date",
                "date32",
                "datetime",
                "datetime64",
                "decimal",
                "enum16",
                "enum8",
                "fixedstring",
                "float32",
                "float64",
                "int128",
                "int16",
                "int256",
                "int32",
                "int64",
                "int8",
                "interval",
                "ipv4",
                "ipv6",
                "lowcardinality",
                "map",
                "nothing",
                "nullable",
                "string",
                "tuple",
                "uint128",
                "uint16",
                "uint256",
                "uint32",
                "uint64",
                "uint8",
                "uuid",
            ],
        }
    }
}

/// How identifiers compare within a dialect scope.
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IdentifierPolicy {
    /// Exact byte-for-byte comparison. Postgres, CockroachDB and ClickHouse:
    /// quoted identifiers keep their case, and catalog lookups are exact.
    CaseSensitive,
    /// Case-insensitive with full Unicode lowercasing; accents still
    /// distinguish names (`…_CI_AS` collations, SQL Server defaults).
    CaseInsensitive,
    /// Case-insensitive for ASCII only, the MySQL/MariaDB/SQLite folding
    /// rule. Non-ASCII case pairs compare as different names.
    CaseInsensitiveAscii,
}

impl IdentifierPolicy {
    /// True when `a` and `b` name the same object under this policy.
    #[must_use]
    pub fn matches(&self, a: &str, b: &str) -> bool {
        match self {
            IdentifierPolicy::CaseSensitive => a == b,
            IdentifierPolicy::CaseInsensitive => {
                if a.is_ascii() && b.is_ascii() {
                    a.eq_ignore_ascii_case(b)
                } else {
                    a.to_lowercase() == b.to_lowercase()
                }
            }
            IdentifierPolicy::CaseInsensitiveAscii => a.eq_ignore_ascii_case(b),
        }
    }

    /// The canonical folded form of a name under this policy — the key that
    /// duplicate detection groups by.
    #[must_use]
    pub fn fold(&self, name: &str) -> String {
        match self {
            IdentifierPolicy::CaseSensitive => name.to_owned(),
            IdentifierPolicy::CaseInsensitive => name.to_lowercase(),
            IdentifierPolicy::CaseInsensitiveAscii => name.to_ascii_lowercase(),
        }
    }

    /// Allocation-free fold when `name` is already in canonical folded form.
    #[must_use]
    pub fn fold_cow<'a>(&self, name: &'a str) -> Cow<'a, str> {
        match self {
            IdentifierPolicy::CaseSensitive => Cow::Borrowed(name),
            IdentifierPolicy::CaseInsensitive => {
                if name
                    .bytes()
                    .all(|b| b.is_ascii() && !b.is_ascii_uppercase())
                {
                    Cow::Borrowed(name)
                } else {
                    Cow::Owned(name.to_lowercase())
                }
            }
            IdentifierPolicy::CaseInsensitiveAscii => {
                if name.bytes().all(|b| !b.is_ascii_uppercase()) {
                    Cow::Borrowed(name)
                } else {
                    Cow::Owned(name.to_ascii_lowercase())
                }
            }
        }
    }

    /// True when case differences alone do not separate names.
    #[must_use]
    pub const fn is_case_insensitive(&self) -> bool {
        !matches!(self, IdentifierPolicy::CaseSensitive)
    }
}

/// The identifier comparison policy recorded per schema scope.
///
/// A schema carries this so mixed-collation servers (SQL Server databases
/// with per-catalog collations) can scope name comparison precisely without
/// changing the dialect default.
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NameComparison {
    /// Exact comparison (`…_CS_AS` collations, quoted Postgres names).
    CaseSensitive,
    /// Case-insensitive, accent-sensitive (`…_CI_AS`).
    CaseInsensitive,
    /// Case- and accent-insensitive (`…_CI_AI`): `café` and `cafe` collide.
    CaseInsensitiveAccentInsensitive,
}

impl NameComparison {
    /// The dialect's default policy expressed as a per-scope comparison. The
    /// ASCII-only folding rules widen to full Unicode case-insensitivity —
    /// strictly fewer false "distinct" verdicts, never a missed duplicate.
    #[must_use]
    pub const fn from_dialect(dialect: Dialect) -> Self {
        match dialect.identifier_policy() {
            IdentifierPolicy::CaseSensitive => NameComparison::CaseSensitive,
            IdentifierPolicy::CaseInsensitive | IdentifierPolicy::CaseInsensitiveAscii => {
                NameComparison::CaseInsensitive
            }
        }
    }

    /// True when `a` and `b` name the same object under this scope's policy.
    #[must_use]
    pub fn matches(&self, a: &str, b: &str) -> bool {
        match self {
            NameComparison::CaseSensitive => a == b,
            NameComparison::CaseInsensitive => {
                if a.is_ascii() && b.is_ascii() {
                    a.eq_ignore_ascii_case(b)
                } else {
                    a.to_lowercase() == b.to_lowercase()
                }
            }
            NameComparison::CaseInsensitiveAccentInsensitive => {
                if a.is_ascii() && b.is_ascii() {
                    a.eq_ignore_ascii_case(b)
                } else {
                    fold_accent_insensitive(a) == fold_accent_insensitive(b)
                }
            }
        }
    }

    /// The canonical folded form of a name under this policy.
    #[must_use]
    pub fn fold(&self, name: &str) -> String {
        match self {
            NameComparison::CaseSensitive => name.to_owned(),
            NameComparison::CaseInsensitive => name.to_lowercase(),
            NameComparison::CaseInsensitiveAccentInsensitive => fold_accent_insensitive(name),
        }
    }

    /// Allocation-free fold when `name` is already in canonical folded form.
    #[must_use]
    pub fn fold_cow<'a>(&self, name: &'a str) -> Cow<'a, str> {
        match self {
            NameComparison::CaseSensitive => Cow::Borrowed(name),
            NameComparison::CaseInsensitive => {
                if name
                    .bytes()
                    .all(|b| b.is_ascii() && !b.is_ascii_uppercase())
                {
                    Cow::Borrowed(name)
                } else {
                    Cow::Owned(name.to_lowercase())
                }
            }
            NameComparison::CaseInsensitiveAccentInsensitive => {
                if name
                    .bytes()
                    .all(|b| b.is_ascii() && !b.is_ascii_uppercase())
                {
                    Cow::Borrowed(name)
                } else {
                    Cow::Owned(fold_accent_insensitive(name))
                }
            }
        }
    }
}

/// Case- and accent-insensitive folding: NFD-decompose, drop combining marks,
/// then lowercase. Covers the combining diacritical ranges that matter for
/// Latin, Cyrillic, Greek, Hebrew and Arabic identifiers; a full general-
/// category table would buy fidelity no shipping engine collation depends on
/// for diagram names.
fn fold_accent_insensitive(name: &str) -> String {
    if name.is_ascii() {
        return name.to_ascii_lowercase();
    }
    use unicode_normalization::UnicodeNormalization;
    name.nfd()
        .filter(|c| !is_combining_mark(*c))
        .collect::<String>()
        .to_lowercase()
}

/// Combining marks stripped by [`fold_accent_insensitive`].
fn is_combining_mark(c: char) -> bool {
    matches!(
        c,
        '\u{0300}'..='\u{036F}'        // combining diacritical marks
            | '\u{0483}'..='\u{0489}'  // Cyrillic
            | '\u{0591}'..='\u{05BD}'  // Hebrew
            | '\u{05BF}' | '\u{05C1}'..='\u{05C2}' | '\u{05C4}'..='\u{05C5}' | '\u{05C7}'
            | '\u{0610}'..='\u{061A}'  // Arabic
            | '\u{064B}'..='\u{065F}' | '\u{0670}' | '\u{06D6}'..='\u{06DC}'
            | '\u{0951}'..='\u{0954}'  // Devanagari vedic tones
            | '\u{1AB0}'..='\u{1AFF}'  // combining diacritical marks extended
            | '\u{1DC0}'..='\u{1DFF}'  // combining diacritical marks supplemental
            | '\u{20D0}'..='\u{20F0}'  // combining marks for symbols
            | '\u{FE20}'..='\u{FE2F}'  // combining half marks
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_names_are_product_names() {
        assert_eq!(Dialect::SqlServer.display_name(), "SQL Server");
        assert_eq!(Dialect::Postgres.display_name(), "PostgreSQL");
        assert_eq!(Dialect::MySql.display_name(), "MySQL");
        assert_eq!(Dialect::MariaDb.display_name(), "MariaDB");
        assert_eq!(Dialect::Sqlite.display_name(), "SQLite");
        assert_eq!(Dialect::CockroachDb.display_name(), "CockroachDB");
        assert_eq!(Dialect::ClickHouse.display_name(), "ClickHouse");
        assert_eq!(Dialect::ALL.len(), 7);
    }

    #[test]
    fn identifier_policies_follow_engine_defaults() {
        assert_eq!(
            Dialect::SqlServer.identifier_policy(),
            IdentifierPolicy::CaseInsensitive
        );
        assert_eq!(
            Dialect::Postgres.identifier_policy(),
            IdentifierPolicy::CaseSensitive
        );
        assert_eq!(
            Dialect::CockroachDb.identifier_policy(),
            IdentifierPolicy::CaseSensitive
        );
        assert_eq!(
            Dialect::ClickHouse.identifier_policy(),
            IdentifierPolicy::CaseSensitive
        );
        assert_eq!(
            Dialect::MySql.identifier_policy(),
            IdentifierPolicy::CaseInsensitiveAscii
        );
        assert_eq!(
            Dialect::MariaDb.identifier_policy(),
            IdentifierPolicy::CaseInsensitiveAscii
        );
        assert_eq!(
            Dialect::Sqlite.identifier_policy(),
            IdentifierPolicy::CaseInsensitiveAscii
        );
    }

    #[test]
    fn policy_matching_reflects_collation_scopes() {
        let cs = IdentifierPolicy::CaseSensitive;
        let ci = IdentifierPolicy::CaseInsensitive;
        let cia = IdentifierPolicy::CaseInsensitiveAscii;
        assert!(ci.matches("Users", "users"));
        assert!(cia.matches("Users", "users"));
        assert!(!cs.matches("Users", "users"));
        // Accents stay significant unless the policy says otherwise.
        assert!(!ci.matches("café", "cafe"));
        assert!(!cs.matches("café", "cafe"));
        assert!(
            !cia.matches("CAFÉ", "café"),
            "ASCII folding never equates non-ASCII pairs"
        );
    }

    #[test]
    fn name_comparison_matching() {
        let cs = NameComparison::CaseSensitive;
        let ci = NameComparison::CaseInsensitive;
        let cai = NameComparison::CaseInsensitiveAccentInsensitive;
        assert!(!cs.matches("Orders", "orders"));
        assert!(ci.matches("Orders", "orders"));
        assert!(
            !ci.matches("café", "cafe"),
            "CI_AS still distinguishes accents"
        );
        assert!(cai.matches("café", "cafe"));
        assert!(cai.matches("CAFÉ", "cafe"));
        assert_eq!(
            NameComparison::from_dialect(Dialect::SqlServer),
            NameComparison::CaseInsensitive
        );
        assert_eq!(
            NameComparison::from_dialect(Dialect::Postgres),
            NameComparison::CaseSensitive
        );
    }

    #[test]
    fn builtin_type_detection() {
        assert!(Dialect::Postgres.is_known_builtin_type("integer"));
        assert!(Dialect::Postgres.is_known_builtin_type("INT"));
        assert!(Dialect::Postgres.is_known_builtin_type("character varying"));
        assert!(Dialect::MySql.is_known_builtin_type("TinyInt"));
        assert!(Dialect::SqlServer.is_known_builtin_type("NVARCHAR"));
        assert!(Dialect::Sqlite.is_known_builtin_type("text"));
        assert!(Dialect::ClickHouse.is_known_builtin_type("UInt64"));
        assert!(!Dialect::Postgres.is_known_builtin_type("mood"));
        assert!(!Dialect::SqlServer.is_known_builtin_type("serial"));
        assert!(!Dialect::Postgres.is_known_builtin_type(""));
    }

    #[test]
    fn builtin_types_are_strictly_sorted_and_within_stack_buf() {
        for dialect in Dialect::ALL {
            let types = dialect.builtin_types();
            assert!(
                types.windows(2).all(|w| w[0] < w[1]),
                "builtin_types for {dialect:?} must be strictly ASCII-sorted"
            );
            for &ty in types {
                assert!(
                    ty.len() <= 32 && ty.is_ascii(),
                    "builtin type {ty:?} in {dialect:?} exceeds 32-byte ASCII stack buffer"
                );
                assert!(dialect.is_known_builtin_type(ty));
                assert!(dialect.is_known_builtin_type(&ty.to_ascii_uppercase()));
            }
        }
    }

    #[test]
    fn dialects_serialize_snake_case() {
        let json = serde_json::to_string(&Dialect::SqlServer).expect("serialize");
        assert_eq!(json, r#""sql_server""#);
        let json = serde_json::to_string(&Dialect::ClickHouse).expect("serialize");
        assert_eq!(json, r#""click_house""#);
        let back: Dialect = serde_json::from_str(r#""cockroach_db""#).expect("deserialize");
        assert_eq!(back, Dialect::CockroachDb);
    }
}
