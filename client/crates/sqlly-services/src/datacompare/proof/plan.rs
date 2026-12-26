//! The plan file: which tables and columns are compared, and how strictly.

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use super::doubt::Acceptance;
use super::rules::{CompareAs, Tolerances};

pub const PLAN_VERSION: u32 = 1;

/// One side of the comparison. The connection is named, never described: a
/// plan file holds no address, login or password.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Endpoint {
    /// Saved connection name or id.
    pub connection: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    /// Schemas to read; empty means every user schema.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub schemas: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TableName {
    #[serde(default)]
    pub schema: String,
    pub table: String,
}

impl std::fmt::Display for TableName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.schema.is_empty() {
            f.write_str(&self.table)
        } else {
            write!(f, "{}.{}", self.schema, self.table)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ColumnPair {
    pub source: String,
    pub target: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compare_as: Option<CompareAs>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TablePair {
    pub source: TableName,
    pub target: TableName,
    pub columns: Vec<ColumnPair>,
    /// Source names of the key columns. Empty: rows are compared whole.
    #[serde(default)]
    pub key: Vec<String>,
    /// Columns left out on purpose, by side. They keep the table from being
    /// reported as matched.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped_source_columns: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped_target_columns: Vec<String>,
    /// Overrides the plan's tolerances for this table.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tolerances: Option<Tolerances>,
}

/// Why a table has no partner or was left out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LeftOutReason {
    /// Left out by the person who wrote the plan.
    Excluded,
    /// No table on the other side has this name in any spelling.
    NoPartner,
    /// More than one table on the other side could be the partner.
    Ambiguous,
    /// A materialized view: made from other tables, so nothing of its own is
    /// lost with it.
    Derived,
    /// Holds rows, but not as an ordinary table this check can read: an
    /// object table, a foreign table, a table with a history.
    NotPlain,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LeftOut {
    pub table: TableName,
    pub reason: LeftOutReason,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Limits {
    /// Tables compared at the same time.
    pub parallel_tables: usize,
    /// Rows read per second from each side of each table; 0 is unlimited.
    pub rows_per_second: u64,
    /// About how many rows one key range holds.
    pub rows_per_range: u64,
    /// Row marks held in memory per side before they go to a temporary file.
    pub rows_in_memory: usize,
    /// Differences kept as examples per table. All are counted.
    pub examples: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            parallel_tables: 2,
            rows_per_second: 0,
            rows_per_range: 250_000,
            rows_in_memory: 1_000_000,
            examples: 100,
        }
    }
}

/// Most tables a run may compare at once.
pub const MAX_PARALLEL_TABLES: usize = 16;

fn yes() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    pub version: u32,
    #[serde(default)]
    pub name: String,
    pub source: Endpoint,
    pub target: Endpoint,
    #[serde(default)]
    pub tolerances: Tolerances,
    #[serde(default)]
    pub limits: Limits,
    /// Compare keys, constraints, indexes and sequence positions.
    #[serde(default = "yes")]
    pub structure: bool,
    /// Let a server compute checksums once it has proven it does so exactly.
    #[serde(default = "yes")]
    pub server_checksums: bool,
    /// Put example values in the report. Off leaves only counts and columns.
    #[serde(default = "yes")]
    pub values_in_report: bool,
    /// What the author accepts not to know. Each fits the connection as it was
    /// opened then, so it cannot travel to another by accident.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub accepted_unknowns: Vec<Acceptance>,
    pub tables: Vec<TablePair>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub source_left_out: Vec<LeftOut>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub target_left_out: Vec<LeftOut>,
}

/// A mistake in a plan, worded for the person editing it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanError {
    Version(u32),
    NoTables,
    NoColumns(TableName),
    TableTwice(TableName),
    ColumnTwice { table: TableName, column: String },
    KeyNotMapped { table: TableName, column: String },
    TimeZone(String),
    Json(String),
}

impl std::fmt::Display for PlanError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message())
    }
}

impl std::error::Error for PlanError {}

impl Plan {
    pub fn from_json(text: &str) -> Result<Self, PlanError> {
        let plan: Self =
            serde_json::from_str(text).map_err(|error| PlanError::Json(error.to_string()))?;
        plan.validate()?;
        Ok(plan)
    }

    pub fn to_json(&self) -> String {
        let mut text = serde_json::to_string_pretty(self).expect("plans serialize");
        text.push('\n');
        text
    }

    pub fn tolerances_for<'a>(&'a self, table: &'a TablePair) -> &'a Tolerances {
        table.tolerances.as_ref().unwrap_or(&self.tolerances)
    }

    pub fn accepts(&self, one: &Acceptance) -> bool {
        self.accepted_unknowns.contains(one)
    }

    /// Accept what is given, or take it back.
    pub fn set_accepted(&mut self, those: &[Acceptance], on: bool) {
        self.accepted_unknowns.retain(|one| !those.contains(one));
        if on {
            self.accepted_unknowns.extend_from_slice(those);
        }
    }

    pub fn validate(&self) -> Result<(), PlanError> {
        if self.version != PLAN_VERSION {
            return Err(PlanError::Version(self.version));
        }
        if self.tables.is_empty() {
            return Err(PlanError::NoTables);
        }
        for tolerances in std::iter::once(&self.tolerances)
            .chain(self.tables.iter().filter_map(|t| t.tolerances.as_ref()))
        {
            if let Some(zone) = &tolerances.assume_time_zone
                && zone.parse::<chrono_tz::Tz>().is_err()
            {
                return Err(PlanError::TimeZone(zone.clone()));
            }
        }
        let mut sources = std::collections::HashSet::new();
        for table in &self.tables {
            if !sources.insert(&table.source) {
                return Err(PlanError::TableTwice(table.source.clone()));
            }
            if table.columns.is_empty() {
                return Err(PlanError::NoColumns(table.source.clone()));
            }
            let mut source = std::collections::HashSet::new();
            let mut target = std::collections::HashSet::new();
            for pair in &table.columns {
                for (seen, name) in [(&mut source, &pair.source), (&mut target, &pair.target)] {
                    if !seen.insert(name.as_str()) {
                        return Err(PlanError::ColumnTwice {
                            table: table.source.clone(),
                            column: name.clone(),
                        });
                    }
                }
            }
            if let Some(column) = table.key.iter().find(|k| !source.contains(k.as_str())) {
                return Err(PlanError::KeyNotMapped {
                    table: table.source.clone(),
                    column: column.clone(),
                });
            }
        }
        Ok(())
    }

    /// Identifies everything that decides the result, so an interrupted run
    /// is only resumed with the plan it started with. Speed limits may change.
    pub fn fingerprint(&self) -> String {
        let mut plan = self.clone();
        plan.name.clear();
        plan.limits = Limits {
            rows_per_range: self.limits.rows_per_range,
            examples: self.limits.examples,
            ..Limits::default()
        };
        super::canon::hex(&Sha256::digest(plan.to_json().as_bytes()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan() -> Plan {
        let name = |table: &str| TableName {
            schema: "s".into(),
            table: table.into(),
        };
        Plan {
            version: PLAN_VERSION,
            name: "move".into(),
            source: Endpoint {
                connection: "old".into(),
                database: None,
                schemas: vec![],
            },
            target: Endpoint {
                connection: "new".into(),
                database: Some("app".into()),
                schemas: vec!["public".into()],
            },
            tolerances: Tolerances::default(),
            limits: Limits::default(),
            structure: true,
            server_checksums: true,
            values_in_report: true,
            accepted_unknowns: vec![],
            tables: vec![TablePair {
                source: name("ORDERS"),
                target: name("orders"),
                columns: vec![ColumnPair {
                    source: "ID".into(),
                    target: "id".into(),
                    compare_as: None,
                }],
                key: vec!["ID".into()],
                skipped_source_columns: vec![],
                skipped_target_columns: vec![],
                tolerances: None,
            }],
            source_left_out: vec![],
            target_left_out: vec![],
        }
    }

    #[test]
    fn plans_survive_a_round_trip() {
        let plan = plan();
        assert_eq!(Plan::from_json(&plan.to_json()).unwrap(), plan);
    }

    #[test]
    fn mistakes_are_named() {
        let mut p = plan();
        p.tables[0].key = vec!["id".into()];
        assert!(matches!(p.validate(), Err(PlanError::KeyNotMapped { .. })));
        let mut p = plan();
        p.tolerances.assume_time_zone = Some("Paris".into());
        assert_eq!(p.validate(), Err(PlanError::TimeZone("Paris".into())));
        let mut p = plan();
        p.tables.push(p.tables[0].clone());
        assert!(matches!(p.validate(), Err(PlanError::TableTwice(_))));
        // A misspelled setting must not be read as "strict was meant".
        let text = plan().to_json().replace("\"structure\"", "\"structur\"");
        assert!(matches!(Plan::from_json(&text), Err(PlanError::Json(_))));
    }

    #[test]
    fn the_fingerprint_follows_what_decides_the_result() {
        let a = plan();
        let mut b = plan();
        b.limits.rows_per_second = 10;
        b.name = "other".into();
        assert_eq!(a.fingerprint(), b.fingerprint());
        b.tolerances.empty_text_is_null = true;
        assert_ne!(a.fingerprint(), b.fingerprint());
        let mut b = plan();
        b.accepted_unknowns = vec![Acceptance {
            about: super::super::doubt::DoubtAbout::Redaction,
            connection: "k".into(),
        }];
        assert_ne!(a.fingerprint(), b.fingerprint());
    }
}
