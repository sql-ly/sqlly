//! What KQL IntelliSense knows about the connected database: its tables,
//! materialized views and stored functions with their columns and types, an
//! optional size hint per table (for the missing-time-filter lint), and the
//! dynamic-column paths a sample of rows revealed. Names and types only:
//! never row data, so a schema can ride along in a feedback report.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use sqlly_lang::kql::dialect::KqlDialect;

/// A KQL scalar type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum KqlType {
    String,
    Long,
    Int,
    Real,
    Decimal,
    Bool,
    DateTime,
    TimeSpan,
    Guid,
    Dynamic,
    #[default]
    Unknown,
}

impl KqlType {
    /// Parses a type name as Kusto writes it (`string`, `System.String`,
    /// `datetime`, `double`, `typeof(long)`); anything else is `Unknown`.
    pub fn parse(text: &str) -> KqlType {
        let t = text.trim();
        let t = t
            .strip_prefix("typeof(")
            .and_then(|r| r.strip_suffix(')'))
            .unwrap_or(t);
        let t = t.strip_prefix("System.").unwrap_or(t);
        match t.to_ascii_lowercase().as_str() {
            "string" => KqlType::String,
            "long" | "int64" => KqlType::Long,
            "int" | "int32" => KqlType::Int,
            "real" | "double" | "float" => KqlType::Real,
            "decimal" | "sqldecimal" | "data.sqltypes.sqldecimal" => KqlType::Decimal,
            "bool" | "boolean" | "sbyte" => KqlType::Bool,
            "datetime" | "date" => KqlType::DateTime,
            "timespan" | "time" => KqlType::TimeSpan,
            "guid" | "uniqueid" => KqlType::Guid,
            "dynamic" | "object" => KqlType::Dynamic,
            _ => KqlType::Unknown,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            KqlType::String => "string",
            KqlType::Long => "long",
            KqlType::Int => "int",
            KqlType::Real => "real",
            KqlType::Decimal => "decimal",
            KqlType::Bool => "bool",
            KqlType::DateTime => "datetime",
            KqlType::TimeSpan => "timespan",
            KqlType::Guid => "guid",
            KqlType::Dynamic => "dynamic",
            KqlType::Unknown => "",
        }
    }

    pub fn is_numeric(self) -> bool {
        matches!(
            self,
            KqlType::Long | KqlType::Int | KqlType::Real | KqlType::Decimal
        )
    }

    /// Whether a value of `self` fits a parameter documented as `expected`
    /// (`string`, `real`, `any`, …). Unknown on either side fits.
    pub fn fits(self, expected: &str) -> bool {
        let want = KqlType::parse(expected);
        if self == KqlType::Unknown || want == KqlType::Unknown {
            return true;
        }
        self == want || (self.is_numeric() && want.is_numeric())
    }
}

/// One column of a table, view or function result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KqlColumn {
    pub name: String,
    #[serde(rename = "type", default)]
    pub ty: KqlType,
}

impl KqlColumn {
    pub fn new(name: impl Into<String>, ty: KqlType) -> Self {
        Self {
            name: name.into(),
            ty,
        }
    }
}

/// What kind of tabular entity a schema entry is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum KqlEntityKind {
    #[default]
    Table,
    MaterializedView,
    /// A stored function; its columns are its tabular result when known.
    Function,
    ExternalTable,
}

impl KqlEntityKind {
    pub fn label(self) -> &'static str {
        match self {
            KqlEntityKind::Table => "table",
            KqlEntityKind::MaterializedView => "materialized view",
            KqlEntityKind::Function => "function",
            KqlEntityKind::ExternalTable => "external table",
        }
    }
}

/// A table, materialized view or stored function.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct KqlTable {
    pub name: String,
    #[serde(default)]
    pub kind: KqlEntityKind,
    #[serde(default)]
    pub columns: Vec<KqlColumn>,
    /// The table's documented purpose, when the database stores one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// The table's `TotalRowCount` from the cluster's table details, read
    /// once with the data model (never while typing). Drives the
    /// missing-time-filter lint, which stays quiet while it is unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub row_count: Option<u64>,
    /// A stored function's parameter list as written (`(start:datetime)`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parameters: Option<String>,
}

impl KqlTable {
    pub fn new(name: impl Into<String>, columns: Vec<KqlColumn>) -> Self {
        Self {
            name: name.into(),
            columns,
            ..Self::default()
        }
    }

    pub fn column(&self, name: &str) -> Option<&KqlColumn> {
        self.columns.iter().find(|c| c.name == name)
    }

    /// The first datetime column with a conventional time name, else the
    /// first datetime column.
    pub fn time_column(&self) -> Option<&KqlColumn> {
        const NAMES: &[&str] = &[
            "TimeGenerated",
            "Timestamp",
            "timestamp",
            "EventTime",
            "Time",
        ];
        let datetime = || self.columns.iter().filter(|c| c.ty == KqlType::DateTime);
        datetime()
            .find(|c| NAMES.contains(&c.name.as_str()))
            .or_else(|| datetime().next())
    }
}

/// Paths seen inside a dynamic column (`Properties.user.id`), from a bounded
/// sample of rows. Keys are the path from the column root.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct DynamicPaths {
    /// Every sampled path below the column, dot-separated, with the type the
    /// sample showed for its leaf (`Unknown` for objects and mixed types).
    pub paths: Vec<(String, KqlType)>,
}

impl DynamicPaths {
    /// The immediate children of `parent` ("" for the root), each once, in
    /// sample order.
    pub fn children(&self, parent: &str) -> Vec<(String, KqlType)> {
        let mut seen = Vec::<(String, KqlType)>::new();
        for (path, ty) in &self.paths {
            let rest = if parent.is_empty() {
                Some(path.as_str())
            } else {
                path.strip_prefix(parent).and_then(|r| r.strip_prefix('.'))
            };
            let Some(rest) = rest else { continue };
            let (head, leaf) = match rest.split_once('.') {
                Some((head, _)) => (head, false),
                None => (rest, true),
            };
            if head.is_empty() || seen.iter().any(|(n, _)| n == head) {
                continue;
            }
            seen.push((head.to_string(), if leaf { *ty } else { KqlType::Dynamic }));
        }
        seen
    }
}

/// The database in scope plus what the explorer and samples know about it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct KqlSchema {
    /// The database the tab queries.
    #[serde(default)]
    pub database: String,
    /// The service the tab queries: what it does not run is flagged by the
    /// lint and ranked last by completion.
    #[serde(default)]
    pub dialect: KqlDialect,
    #[serde(default)]
    pub tables: Vec<KqlTable>,
    /// Sampled dynamic paths, keyed `Table.Column`.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub dynamic_paths: HashMap<String, DynamicPaths>,
    /// Derived lookup state; never serialized and ignored by equality.
    #[serde(skip)]
    derived: Derived,
}

/// What a schema caches about itself: an identity for analysis caches and
/// the by-name table index (a lint pass looks up every identifier, and a
/// database can hold thousands of tables).
#[derive(Debug, Clone)]
struct Derived {
    stamp: u64,
    names: std::sync::OnceLock<NameIndex>,
}

#[derive(Debug, Clone, Default)]
struct NameIndex {
    /// How many tables the index was built over.
    tables: usize,
    exact: HashMap<String, usize>,
    /// ASCII-lower-cased name to the first table with it.
    folded: HashMap<String, usize>,
}

fn next_stamp() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

impl Default for Derived {
    fn default() -> Self {
        Derived {
            stamp: next_stamp(),
            names: std::sync::OnceLock::new(),
        }
    }
}

impl PartialEq for Derived {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for Derived {}

impl KqlSchema {
    pub fn new(database: impl Into<String>, tables: Vec<KqlTable>) -> Self {
        Self {
            database: database.into(),
            dialect: KqlDialect::default(),
            tables,
            dynamic_paths: HashMap::new(),
            derived: Derived::default(),
        }
    }

    /// The same schema, for a query that runs on `dialect`.
    pub fn with_dialect(mut self, dialect: KqlDialect) -> Self {
        self.dialect = dialect;
        self
    }

    /// Identifies this schema's content for caches keyed on it: unique per
    /// constructed (or deserialized) schema, shared by its clones, and
    /// renewed when sampled paths are recorded. The table and path counts
    /// are folded in so a schema whose public lists were edited in place
    /// does not keep its old identity.
    pub fn stamp(&self) -> u64 {
        self.derived
            .stamp
            .wrapping_mul(0x9E37_79B9_7F4A_7C15)
            .wrapping_add((self.tables.len() as u64) << 20)
            .wrapping_add(self.dynamic_paths.len() as u64)
    }

    fn names(&self) -> &NameIndex {
        self.derived.names.get_or_init(|| {
            let mut index = NameIndex {
                tables: self.tables.len(),
                ..NameIndex::default()
            };
            for (i, t) in self.tables.iter().enumerate() {
                index.exact.entry(t.name.clone()).or_insert(i);
                index.folded.entry(t.name.to_ascii_lowercase()).or_insert(i);
            }
            index
        })
    }

    pub fn is_empty(&self) -> bool {
        self.tables.is_empty()
    }

    /// A table, view or function by name: exact first, then ignoring case
    /// (KQL names are case-sensitive; the lint says so when only case differs).
    pub fn table(&self, name: &str) -> Option<&KqlTable> {
        let index = self.names();
        if index.tables != self.tables.len() {
            // `tables` is public: if it was edited after the index was
            // built, the index no longer describes it.
            return self.table_by_scan(name);
        }
        if let Some(found) = index.exact.get(name).and_then(|&i| self.tables.get(i)) {
            return (found.name == name)
                .then_some(found)
                .or_else(|| self.table_by_scan(name));
        }
        if !name.is_ascii() || name.bytes().any(|b| b.is_ascii_uppercase()) {
            let folded = name.to_ascii_lowercase();
            return self.folded_hit(index, &folded, name);
        }
        self.folded_hit(index, name, name)
    }

    fn folded_hit(&self, index: &NameIndex, folded: &str, name: &str) -> Option<&KqlTable> {
        let found = index.folded.get(folded).and_then(|&i| self.tables.get(i))?;
        if found.name.eq_ignore_ascii_case(name) {
            Some(found)
        } else {
            self.table_by_scan(name)
        }
    }

    fn table_by_scan(&self, name: &str) -> Option<&KqlTable> {
        self.tables.iter().find(|t| t.name == name).or_else(|| {
            self.tables
                .iter()
                .find(|t| t.name.eq_ignore_ascii_case(name))
        })
    }

    pub fn dynamic_paths_for(&self, table: &str, column: &str) -> Option<&DynamicPaths> {
        self.dynamic_paths.get(&format!("{table}.{column}"))
    }

    /// Records sampled paths for a dynamic column.
    pub fn set_dynamic_paths(&mut self, table: &str, column: &str, paths: DynamicPaths) {
        self.dynamic_paths
            .insert(format!("{table}.{column}"), paths);
        self.derived.stamp = next_stamp();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn type_names_parse_as_kusto_writes_them() {
        assert_eq!(KqlType::parse("System.String"), KqlType::String);
        assert_eq!(KqlType::parse("System.DateTime"), KqlType::DateTime);
        assert_eq!(KqlType::parse("double"), KqlType::Real);
        assert_eq!(KqlType::parse("typeof(long)"), KqlType::Long);
        assert_eq!(KqlType::parse("System.Object"), KqlType::Dynamic);
        assert_eq!(KqlType::parse("same as x"), KqlType::Unknown);
        assert!(KqlType::Int.fits("real"));
        assert!(!KqlType::String.fits("datetime"));
        assert!(KqlType::String.fits("any"));
    }

    #[test]
    fn tables_are_found_exactly_then_ignoring_case() {
        let schema = KqlSchema::new(
            "db",
            vec![
                KqlTable::new("Events", vec![]),
                KqlTable::new("events", vec![]),
                KqlTable::new("StormEvents", vec![]),
            ],
        );
        assert_eq!(
            schema.table("events").map(|t| t.name.as_str()),
            Some("events")
        );
        assert_eq!(
            schema.table("Events").map(|t| t.name.as_str()),
            Some("Events")
        );
        assert_eq!(
            schema.table("EVENTS").map(|t| t.name.as_str()),
            Some("Events")
        );
        assert_eq!(
            schema.table("stormevents").map(|t| t.name.as_str()),
            Some("StormEvents")
        );
        assert!(schema.table("Nope").is_none());

        // The index never answers for a table list edited after it was built.
        let mut edited = schema.clone();
        edited.tables.push(KqlTable::new("Later", vec![]));
        assert_eq!(
            edited.table("later").map(|t| t.name.as_str()),
            Some("Later")
        );
        edited.tables.clear();
        assert!(edited.table("Events").is_none());
    }

    #[test]
    fn stamps_tell_schemas_apart_and_ignore_equality() {
        let a = KqlSchema::new("db", vec![KqlTable::new("T", vec![])]);
        let b = KqlSchema::new("db", vec![KqlTable::new("T", vec![])]);
        assert_eq!(a, b);
        assert_ne!(a.stamp(), b.stamp());
        assert_eq!(a.stamp(), a.clone().stamp());
        let mut c = a.clone();
        c.set_dynamic_paths("T", "d", DynamicPaths::default());
        assert_ne!(a.stamp(), c.stamp());
    }

    #[test]
    fn dynamic_children_walk_one_level() {
        let paths = DynamicPaths {
            paths: vec![
                ("user.id".into(), KqlType::Long),
                ("user.name".into(), KqlType::String),
                ("region".into(), KqlType::String),
                ("user.tags.0".into(), KqlType::String),
            ],
        };
        let root: Vec<_> = paths.children("").into_iter().map(|(n, _)| n).collect();
        assert_eq!(root, ["user", "region"]);
        let user = paths.children("user");
        assert_eq!(user[0], ("id".to_string(), KqlType::Long));
        assert_eq!(user[2], ("tags".to_string(), KqlType::Dynamic));
    }
}
