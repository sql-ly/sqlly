//! Policies: what is set, at which level, where the effective value comes
//! from, and the command that changes it with the way back.
//!
//! A policy that could not be read is [`State::Unreadable`] everywhere. It
//! is never folded into "not set": that is how a script would replace a
//! value nobody saw.

mod change;
mod form;
pub(crate) mod script;
mod span;
mod validate;

pub(crate) use change::parse_time;
pub use change::{
    Body, Change, Consequence, Refused, SortKey, Verb, consequences, parse_row_order, way_back,
};
pub use form::{Control, Field, FormProblem, Values, build, fields, initial};
pub use script::{ScriptWords, WayBack, read_note};
pub use span::Span;
pub use validate::{Problem, validate};

use serde_json::Value;
use sqlly_core::CellValue;

use crate::RawTable;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Level {
    Cluster,
    Database,
    Table,
    MaterializedView,
    ExternalTable,
    Column,
}

/// One place a policy can be set.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Scope {
    Cluster,
    Database(String),
    Table(String),
    MaterializedView(String),
    ExternalTable(String),
    Column { table: String, column: String },
}

impl Scope {
    pub fn level(&self) -> Level {
        match self {
            Self::Cluster => Level::Cluster,
            Self::Database(_) => Level::Database,
            Self::Table(_) => Level::Table,
            Self::MaterializedView(_) => Level::MaterializedView,
            Self::ExternalTable(_) => Level::ExternalTable,
            Self::Column { .. } => Level::Column,
        }
    }

    /// The scope as a command names it, every name quoted.
    pub fn reference(&self) -> String {
        use script::name;
        match self {
            Self::Cluster => "cluster".to_string(),
            Self::Database(n) => format!("database {}", name(n)),
            Self::Table(n) => format!("table {}", name(n)),
            Self::MaterializedView(n) => format!("materialized-view {}", name(n)),
            Self::ExternalTable(n) => format!("external table {}", name(n)),
            Self::Column { table, column } => format!("column {}.{}", name(table), name(column)),
        }
    }

    /// The name a person knows it by. Empty for the cluster.
    pub fn display_name(&self) -> String {
        match self {
            Self::Cluster => String::new(),
            Self::Database(n)
            | Self::Table(n)
            | Self::MaterializedView(n)
            | Self::ExternalTable(n) => n.clone(),
            Self::Column { table, column } => format!("{table}.{column}"),
        }
    }
}

/// Which commands the documentation gives a policy at one level.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Caps {
    pub alter: bool,
    pub merge: bool,
    pub delete: bool,
}

const fn caps(alter: bool, merge: bool, delete: bool) -> Caps {
    Caps {
        alter,
        merge,
        delete,
    }
}
const ALL: Caps = caps(true, true, true);
const NO_MERGE: Caps = caps(true, false, true);
const NO_DELETE: Caps = caps(true, true, false);
const ALTER_ONLY: Caps = caps(true, false, false);
const READ_ONLY: Caps = caps(false, false, false);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PolicyKind {
    Retention,
    Caching,
    IngestionBatching,
    StreamingIngestion,
    Update,
    RowLevelSecurity,
    RestrictedViewAccess,
    Partitioning,
    RowOrder,
    Merge,
    Sharding,
    Encoding,
    ExtentTagsRetention,
    AutoDelete,
    IngestionTime,
    ManagedIdentity,
    QueryAcceleration,
    Mirroring,
    Callout,
    Capacity,
    RequestClassification,
    Sandbox,
    QueryWeakConsistency,
}

impl PolicyKind {
    pub const ALL: [Self; 23] = [
        Self::Retention,
        Self::Caching,
        Self::IngestionBatching,
        Self::StreamingIngestion,
        Self::Update,
        Self::RowLevelSecurity,
        Self::RestrictedViewAccess,
        Self::Partitioning,
        Self::RowOrder,
        Self::Merge,
        Self::Sharding,
        Self::Encoding,
        Self::ExtentTagsRetention,
        Self::AutoDelete,
        Self::IngestionTime,
        Self::ManagedIdentity,
        Self::QueryAcceleration,
        Self::Mirroring,
        Self::Callout,
        Self::Capacity,
        Self::RequestClassification,
        Self::Sandbox,
        Self::QueryWeakConsistency,
    ];

    /// The word the commands use. Stable, never translated.
    pub fn keyword(self) -> &'static str {
        match self {
            Self::Retention => "retention",
            Self::Caching => "caching",
            Self::IngestionBatching => "ingestionbatching",
            Self::StreamingIngestion => "streamingingestion",
            Self::Update => "update",
            Self::RowLevelSecurity => "row_level_security",
            Self::RestrictedViewAccess => "restricted_view_access",
            Self::Partitioning => "partitioning",
            Self::RowOrder => "roworder",
            Self::Merge => "merge",
            Self::Sharding => "sharding",
            Self::Encoding => "encoding",
            Self::ExtentTagsRetention => "extent_tags_retention",
            Self::AutoDelete => "auto_delete",
            Self::IngestionTime => "ingestiontime",
            Self::ManagedIdentity => "managed_identity",
            Self::QueryAcceleration => "query_acceleration",
            Self::Mirroring => "mirroring",
            Self::Callout => "callout",
            Self::Capacity => "capacity",
            Self::RequestClassification => "request_classification",
            Self::Sandbox => "sandbox",
            Self::QueryWeakConsistency => "query_weak_consistency",
        }
    }

    /// What can be done with this policy at `level`; `None` where the
    /// documentation gives it no meaning.
    pub fn caps(self, level: Level) -> Option<Caps> {
        use Level as L;
        Some(match (self, level) {
            (Self::Retention, L::Database | L::Table | L::MaterializedView) => ALL,
            (Self::Caching, L::Cluster) => ALTER_ONLY,
            (Self::Caching, L::Database | L::Table | L::MaterializedView) => NO_MERGE,
            (Self::IngestionBatching | Self::StreamingIngestion, L::Database | L::Table) => ALL,
            (Self::Update, L::Table) => ALL,
            // `.alter-merge … roworder` exists, but the documentation does not
            // say how it combines sort keys.
            (Self::RowOrder, L::Table) => NO_MERGE,
            (Self::RowLevelSecurity, L::Table | L::MaterializedView) => NO_MERGE,
            (Self::RestrictedViewAccess | Self::AutoDelete | Self::IngestionTime, L::Table) => {
                NO_MERGE
            }
            (Self::Partitioning, L::Table | L::MaterializedView) => ALL,
            (Self::Merge, L::Database | L::Table | L::MaterializedView) => ALL,
            (Self::Sharding, L::Database | L::Table) => ALL,
            (Self::Encoding, L::Column) => ALTER_ONLY,
            (Self::Encoding, L::Database | L::Table) => READ_ONLY,
            (Self::ExtentTagsRetention, L::Database | L::Table) => NO_MERGE,
            (Self::ManagedIdentity, L::Cluster | L::Database) => ALL,
            (Self::QueryAcceleration, L::ExternalTable) => ALL,
            (Self::Mirroring, L::Table) => READ_ONLY,
            (Self::Callout | Self::RequestClassification, L::Cluster) => ALL,
            (Self::Capacity | Self::QueryWeakConsistency, L::Cluster) => NO_DELETE,
            (Self::Sandbox, L::Cluster) => NO_MERGE,
            _ => return None,
        })
    }

    pub fn at(level: Level) -> impl Iterator<Item = Self> {
        Self::ALL
            .into_iter()
            .filter(move |kind| kind.caps(level).is_some())
    }

    /// Both levels apply at once, instead of the nearer one winning.
    pub fn is_additive(self) -> bool {
        self == Self::ManagedIdentity
    }

    /// Where a value not set at `scope` comes from, nearest first. Empty
    /// where the documentation names no parent.
    pub fn parents(self, scope: &Scope, database: &str) -> Vec<Scope> {
        let database = Scope::Database(database.to_string());
        match (self, scope) {
            (Self::Caching, Scope::Table(_) | Scope::MaterializedView(_)) => {
                vec![database, Scope::Cluster]
            }
            (Self::Caching | Self::ManagedIdentity, Scope::Database(_)) => vec![Scope::Cluster],
            (Self::Retention, Scope::Table(_) | Scope::MaterializedView(_)) => vec![database],
            (
                Self::IngestionBatching
                | Self::StreamingIngestion
                | Self::Merge
                | Self::Sharding
                | Self::Encoding
                | Self::ExtentTagsRetention,
                Scope::Table(_),
            ) => vec![database],
            (Self::Encoding, Scope::Column { table, .. }) => {
                vec![Scope::Table(table.clone()), database]
            }
            _ => Vec::new(),
        }
    }

    pub fn show_command(self, scope: &Scope) -> String {
        format!(".show {} policy {}", scope.reference(), self.keyword())
    }

    /// The same policy on every table, to find the ones that override it.
    pub fn show_all_tables_command(self) -> Option<String> {
        self.caps(Level::Table)?;
        Some(format!(".show table * policy {}", self.keyword()))
    }

    pub fn docs_url(self) -> String {
        let page = match self {
            Self::Retention => "retention-policy",
            Self::Caching => "cache-policy",
            Self::IngestionBatching => "batching-policy",
            Self::StreamingIngestion => "streaming-ingestion-policy",
            Self::Update => "update-policy",
            Self::RowLevelSecurity => "row-level-security-policy",
            Self::RestrictedViewAccess => "restricted-view-access-policy",
            Self::Partitioning => "partitioning-policy",
            Self::RowOrder => "row-order-policy",
            Self::Merge => "merge-policy",
            Self::Sharding => "sharding-policy",
            Self::Encoding => "encoding-policy",
            Self::ExtentTagsRetention => "extent-tags-retention-policy",
            Self::AutoDelete => "auto-delete-policy",
            Self::IngestionTime => "ingestion-time-policy",
            Self::ManagedIdentity => "managed-identity-policy",
            Self::QueryAcceleration => "query-acceleration-policy",
            Self::Mirroring => "mirroring-policy",
            Self::Callout => "callout-policy",
            Self::Capacity => "capacity-policy",
            Self::RequestClassification => "request-classification-policy",
            Self::Sandbox => "sandbox-policy",
            Self::QueryWeakConsistency => "query-weak-consistency-policy",
        };
        format!("https://learn.microsoft.com/kusto/management/{page}")
    }
}

/// A policy value as the cluster returned it.
#[derive(Clone, Debug, PartialEq)]
pub struct Stored {
    pub text: String,
    /// `None` when the text is not JSON.
    pub json: Option<Value>,
}

impl Stored {
    pub fn new(text: impl Into<String>) -> Self {
        let text = text.into();
        Self {
            json: serde_json::from_str(&text).ok(),
            text,
        }
    }

    /// Indented JSON, or the text as it came.
    pub fn pretty(&self) -> String {
        self.json
            .as_ref()
            .and_then(|json| serde_json::to_string_pretty(json).ok())
            .unwrap_or_else(|| self.text.clone())
    }

    pub(crate) fn field(&self, name: &str) -> Option<&Value> {
        field(self.json.as_ref()?, name)
    }

    /// A time span the policy carries under `name`.
    pub fn period(&self, name: &str) -> Option<Span> {
        span_value(self.field(name)?)
    }

    /// `true`, or an object saying `IsEnabled`.
    pub fn enabled(&self) -> Option<bool> {
        match self.json.as_ref()? {
            Value::Bool(b) => Some(*b),
            json => field(json, "IsEnabled")?.as_bool(),
        }
    }

    /// The query of a row level security policy.
    pub fn row_security_query(&self) -> Option<&str> {
        self.field("Query")?.as_str()
    }

    pub(crate) fn array(&self) -> Option<&Vec<Value>> {
        self.json.as_ref()?.as_array()
    }
}

/// A property by name, without case: the service reads JSON that way.
pub(crate) fn field<'a>(json: &'a Value, name: &str) -> Option<&'a Value> {
    json.as_object()?
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value)
}

/// A span written as text, or as an object carrying it under `Value`.
pub(crate) fn span_value(json: &Value) -> Option<Span> {
    match json {
        Value::String(text) => Span::parse(text),
        Value::Object(_) => Span::parse(field(json, "Value")?.as_str()?),
        _ => None,
    }
}

/// Why a value is not known.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Unreadable {
    Denied(String),
    Unsupported(String),
    Failed(String),
    /// The command answered, but not with one policy row.
    NotUnderstood,
    /// Only part of the answer arrived.
    Truncated,
}

#[derive(Clone, Debug, PartialEq)]
pub enum State {
    Set(Stored),
    /// The cluster answered that nothing is set here.
    Unset,
    Unreadable(Unreadable),
}

const POLICY: &[&str] = &["Policy", "RowOrderPolicy"];

fn is_built_in(table: &RawTable, row: usize) -> bool {
    table
        .text(row, &["EntityType"])
        .is_some_and(|t| t.to_ascii_lowercase().contains("immutable"))
}

impl State {
    /// The answer to [`PolicyKind::show_command`].
    pub fn from_table(table: &RawTable) -> Self {
        if table.truncated {
            return Self::Unreadable(Unreadable::Truncated);
        }
        // Callout answers also list rows built into the service; those are
        // not the cluster's own policy and cannot be changed.
        let rows: Vec<usize> = (0..table.rows.len())
            .filter(|row| !is_built_in(table, *row))
            .collect();
        let [row] = rows[..] else {
            return Self::Unreadable(Unreadable::NotUnderstood);
        };
        match table.cell(row, POLICY) {
            Some(CellValue::Null) => Self::Unset,
            Some(CellValue::Bytes(_)) | None => Self::Unreadable(Unreadable::NotUnderstood),
            Some(_) => match table.text(row, POLICY) {
                // An empty list is the answer for a list policy nobody set.
                Some(text) if text != "null" && text != "[]" => Self::Set(Stored::new(text)),
                _ => Self::Unset,
            },
        }
    }

    pub fn stored(&self) -> Option<&Stored> {
        match self {
            Self::Set(stored) => Some(stored),
            _ => None,
        }
    }
}

/// The callout rules built into the service, which `.show cluster policy
/// callout` lists beside the cluster's own.
pub fn built_in_callouts(table: &RawTable) -> Vec<Value> {
    (0..table.rows.len())
        .filter(|row| is_built_in(table, *row))
        .filter_map(|row| table.json(row, POLICY))
        .flat_map(|json| match json {
            Value::Array(items) => items,
            other => vec![other],
        })
        .collect()
}

/// One level's answer.
#[derive(Clone, Debug, PartialEq)]
pub struct Reading {
    pub scope: Scope,
    pub state: State,
}

/// What applies at the first scope of a chain.
#[derive(Clone, Debug, PartialEq)]
pub enum Effective<'a> {
    Own(&'a Stored),
    Inherited(&'a Scope, &'a Stored),
    /// Several levels apply together.
    Combined(Vec<(&'a Scope, &'a Stored)>),
    /// Read at every level and set at none.
    ServiceDefault,
    /// This level could not be read, and nothing nearer is set.
    Unknown(&'a Scope, &'a Unreadable),
}

/// Resolve a chain read nearest first. An empty chain means nothing was
/// asked, so nothing is known: `None`.
pub fn effective<'a>(kind: PolicyKind, chain: &'a [Reading]) -> Option<Effective<'a>> {
    if chain.is_empty() {
        return None;
    }
    if kind.is_additive() {
        let mut set = Vec::new();
        for reading in chain {
            match &reading.state {
                State::Unreadable(why) => return Some(Effective::Unknown(&reading.scope, why)),
                State::Set(stored) => set.push((&reading.scope, stored)),
                State::Unset => {}
            }
        }
        return Some(if set.is_empty() {
            Effective::ServiceDefault
        } else {
            Effective::Combined(set)
        });
    }
    for (index, reading) in chain.iter().enumerate() {
        match &reading.state {
            State::Unreadable(why) => return Some(Effective::Unknown(&reading.scope, why)),
            State::Set(stored) if index == 0 => return Some(Effective::Own(stored)),
            State::Set(stored) => return Some(Effective::Inherited(&reading.scope, stored)),
            State::Unset => {}
        }
    }
    Some(Effective::ServiceDefault)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn set(scope: Scope, text: &str) -> Reading {
        Reading {
            scope,
            state: State::Set(Stored::new(text)),
        }
    }

    pub(crate) fn unset(scope: Scope) -> Reading {
        Reading {
            scope,
            state: State::Unset,
        }
    }

    pub(crate) fn denied(scope: Scope) -> Reading {
        Reading {
            scope,
            state: State::Unreadable(Unreadable::Denied("Forbidden".into())),
        }
    }

    pub(crate) fn table() -> Scope {
        Scope::Table("T".into())
    }

    pub(crate) fn database() -> Scope {
        Scope::Database("D".into())
    }

    #[test]
    fn only_an_explicit_null_or_empty_list_reads_as_not_set() {
        let read = |columns: &[&str], rows: &[&[&str]]| {
            State::from_table(&RawTable::from_text(columns, rows))
        };
        assert_eq!(
            read(&["PolicyName", "Policy"], &[&["R", "null"]]),
            State::Unset
        );
        assert_eq!(
            read(&["PolicyName", "Policy"], &[&["U", "[]"]]),
            State::Unset
        );
        assert!(matches!(
            read(&["Policy"], &[&[r#"{"a":1}"#]]),
            State::Set(Stored { json: Some(_), .. })
        ));
        // No row, no policy column, two rows: the answer was not understood.
        for unclear in [
            read(&["Policy"], &[]),
            read(&["Something"], &[&["null"]]),
            read(&["Policy"], &[&["null"], &["null"]]),
        ] {
            assert_eq!(unclear, State::Unreadable(Unreadable::NotUnderstood));
        }
        let mut cut = RawTable::from_text(&["Policy"], &[&["null"]]);
        cut.truncated = true;
        assert_eq!(
            State::from_table(&cut),
            State::Unreadable(Unreadable::Truncated)
        );
    }

    #[test]
    fn built_in_callouts_are_kept_apart_from_the_clusters_own() {
        let table = RawTable::from_text(
            &["EntityType", "Policy"],
            &[
                &["Cluster immutable policy", r#"[{"CalloutType":"kusto"}]"#],
                &["Cluster", "[]"],
            ],
        );
        assert_eq!(State::from_table(&table), State::Unset);
        assert_eq!(built_in_callouts(&table).len(), 1);
    }

    #[test]
    fn an_unreadable_level_hides_everything_behind_it() {
        let kind = PolicyKind::Caching;
        let own = [set(table(), "{}"), denied(database())];
        assert!(matches!(effective(kind, &own), Some(Effective::Own(_))));
        let blocked = [
            unset(table()),
            denied(database()),
            set(Scope::Cluster, "{}"),
        ];
        assert!(matches!(
            effective(kind, &blocked),
            Some(Effective::Unknown(Scope::Database(_), _))
        ));
        let inherited = [unset(table()), unset(database()), set(Scope::Cluster, "{}")];
        assert!(matches!(
            effective(kind, &inherited),
            Some(Effective::Inherited(Scope::Cluster, _))
        ));
        assert_eq!(
            effective(kind, &[unset(table()), unset(database())]),
            Some(Effective::ServiceDefault)
        );
        assert_eq!(effective(kind, &[]), None);
    }

    #[test]
    fn additive_policies_need_every_level() {
        let kind = PolicyKind::ManagedIdentity;
        let both = [set(database(), "[]"), set(Scope::Cluster, "[]")];
        assert!(matches!(
            effective(kind, &both),
            Some(Effective::Combined(levels)) if levels.len() == 2
        ));
        let half = [set(database(), "[]"), denied(Scope::Cluster)];
        assert!(matches!(
            effective(kind, &half),
            Some(Effective::Unknown(Scope::Cluster, _))
        ));
    }

    #[test]
    fn hostile_names_stay_names() {
        let scope = Scope::Column {
            table: "it's\n.drop table A".into(),
            column: "b\u{2028}\\".into(),
        };
        assert_eq!(
            PolicyKind::Encoding.show_command(&scope),
            r".show column ['it\'s\n.drop table A'].['b\u2028\\'] policy encoding"
        );
    }

    #[test]
    fn every_parent_is_a_level_the_policy_has() {
        for kind in PolicyKind::ALL {
            for scope in [
                Scope::Database("D".into()),
                Scope::Table("T".into()),
                Scope::MaterializedView("V".into()),
                Scope::Column {
                    table: "T".into(),
                    column: "c".into(),
                },
            ] {
                if kind.caps(scope.level()).is_none() {
                    continue;
                }
                for parent in kind.parents(&scope, "D") {
                    assert!(kind.caps(parent.level()).is_some(), "{kind:?} {parent:?}");
                }
            }
        }
    }
}
