//! The plan file. It names connections and never describes them: no address,
//! login or password is in it.

use serde::{Deserialize, Serialize};
use sqlly_core::{ConnectionKind, DatabaseType, DisplayMessage};

use super::say;
use crate::datacompare::proof::plan::{Endpoint, TableName};
use crate::datacompare::proof::rules::Tolerances;
use crate::transfer::plan::{NameCasing, apply_casing};

pub const SYNC_PLAN_VERSION: u32 = 1;

/// The name a query's rows go by where a table name is expected.
pub const QUERY_NAME: &str = "query";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// Add and change rows; rows only the target has are kept.
    #[default]
    Merge,
    /// As merge, and remove rows only the target has.
    Mirror,
    /// Empty the target table, then copy every row.
    Replace,
}

impl Mode {
    pub const ALL: [Self; 3] = [Self::Merge, Self::Mirror, Self::Replace];

    pub fn removes_rows(self) -> bool {
        self != Self::Merge
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Commit {
    /// Everything in one transaction.
    #[default]
    Whole,
    /// One transaction per table, for copies too large for one.
    PerTable,
}

/// How the names of new tables and columns are written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Casing {
    #[default]
    AsIs,
    Lower,
    Upper,
}

impl Casing {
    /// How names are usually written on a server.
    pub fn usual(db: DatabaseType) -> Self {
        match db.connection_kind() {
            ConnectionKind::PostgresWire => Self::Lower,
            ConnectionKind::OracleNet => Self::Upper,
            _ => Self::AsIs,
        }
    }

    pub fn apply(self, name: &str) -> String {
        let casing = match self {
            Self::AsIs => NameCasing::AsIs,
            Self::Lower => NameCasing::Lower,
            Self::Upper => NameCasing::Upper,
        };
        apply_casing(name, casing)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "use", rename_all = "snake_case", deny_unknown_fields)]
pub enum Mask {
    /// Always empty.
    Null,
    /// The same text or number in every row.
    Fixed { value: String },
    /// A scrambled text. Equal values stay equal within one run.
    Hash,
    /// The real value, although a masking rule covers the column.
    Real,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ColumnMask {
    /// Source column.
    pub column: String,
    pub mask: Mask,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SyncTable {
    pub source: TableName,
    pub target: TableName,
    #[serde(default)]
    pub mode: Mode,
    /// Make the table when the target does not have it.
    #[serde(default)]
    pub create: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub masks: Vec<ColumnMask>,
    /// Source columns that are not copied.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub leave_out: Vec<String>,
}

impl SyncTable {
    pub fn mask(&self, column: &str) -> Option<&Mask> {
        self.masks
            .iter()
            .find(|m| m.column == column)
            .map(|m| &m.mask)
    }

    /// Set a column's mask, or take it back.
    pub fn set_mask(&mut self, column: &str, mask: Option<Mask>) {
        self.masks.retain(|m| m.column != column);
        if let Some(mask) = mask {
            self.masks.push(ColumnMask {
                column: column.to_string(),
                mask,
            });
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SyncPlan {
    pub version: u32,
    #[serde(default)]
    pub name: String,
    pub source: Endpoint,
    pub target: Endpoint,
    /// What the two connections led to when the plan was made, as digests.
    /// The plan is refused when a saved connection leads elsewhere now.
    pub source_key: String,
    pub target_key: String,
    /// Rows come from this SELECT instead of from tables.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
    pub tables: Vec<SyncTable>,
    #[serde(default)]
    pub casing: Casing,
    #[serde(default)]
    pub commit: Commit,
    /// Hold off everyone else who writes to the target while the run lasts.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub lock_target: bool,
    #[serde(default)]
    pub tolerances: Tolerances,
    /// The person says the two connections are different databases, where the
    /// servers do not tell.
    #[serde(default)]
    pub different_databases: bool,
}

impl SyncPlan {
    pub fn from_json(text: &str) -> Result<Self, DisplayMessage> {
        let plan: Self = serde_json::from_str(text).map_err(|error| {
            say(
                "services.sync.plan_unreadable",
                "This is not a sync plan: {reason}",
                &[("reason", &error.to_string())],
            )
        })?;
        plan.validate()?;
        Ok(plan)
    }

    pub fn to_json(&self) -> String {
        let mut text = serde_json::to_string_pretty(self).expect("plans serialize");
        text.push('\n');
        text
    }

    pub fn removes_rows(&self) -> bool {
        self.tables.iter().any(|t| t.mode.removes_rows())
    }

    pub fn validate(&self) -> Result<(), DisplayMessage> {
        if self.version != SYNC_PLAN_VERSION {
            return Err(say(
                "services.sync.plan_version",
                "This plan is version {found}; this SQLly reads version {known}.",
                &[
                    ("found", &self.version.to_string()),
                    ("known", &SYNC_PLAN_VERSION.to_string()),
                ],
            ));
        }
        if self.tables.is_empty() || (self.query.is_some() && self.tables.len() != 1) {
            return Err(say(
                "services.sync.plan_no_tables",
                "Choose at least one table, or exactly one target table for a query.",
                &[],
            ));
        }
        for (at, table) in self.tables.iter().enumerate() {
            let again = self.tables[..at]
                .iter()
                .any(|t| t.source == table.source || t.target == table.target);
            if again {
                return Err(say(
                    "services.sync.plan_table_twice",
                    "{table_name} is in the plan twice.",
                    &[("table_name", &table.target.to_string())],
                ));
            }
        }
        if let Some(zone) = &self.tolerances.assume_time_zone
            && zone.parse::<chrono_tz::Tz>().is_err()
        {
            return Err(say(
                "services.sync.plan_time_zone",
                "{zone} is not a known time zone name.",
                &[("zone", zone)],
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    pub fn table(name: &str) -> SyncTable {
        let name = TableName {
            schema: String::new(),
            table: name.into(),
        };
        SyncTable {
            source: name.clone(),
            target: name,
            mode: Mode::Merge,
            create: false,
            masks: vec![],
            leave_out: vec![],
        }
    }

    pub fn plan(tables: Vec<SyncTable>) -> SyncPlan {
        let end = |connection: &str| Endpoint {
            connection: connection.into(),
            database: None,
            schemas: vec![],
        };
        SyncPlan {
            version: SYNC_PLAN_VERSION,
            name: "nightly".into(),
            source: end("a"),
            target: end("b"),
            source_key: String::new(),
            target_key: String::new(),
            query: None,
            tables,
            casing: Casing::AsIs,
            commit: Commit::Whole,
            lock_target: false,
            tolerances: Tolerances::default(),
            different_databases: false,
        }
    }

    #[test]
    fn plans_survive_a_round_trip() {
        let mut one = table("orders");
        one.set_mask(
            "email",
            Some(Mask::Fixed {
                value: "x@example.com".into(),
            }),
        );
        let plan = plan(vec![one]);
        assert_eq!(SyncPlan::from_json(&plan.to_json()).unwrap(), plan);
    }

    #[test]
    fn the_lock_is_kept_and_off_in_older_plans() {
        let mut plan = plan(vec![table("orders")]);
        assert!(!plan.to_json().contains("lock_target"));
        assert!(!SyncPlan::from_json(&plan.to_json()).unwrap().lock_target);
        plan.lock_target = true;
        assert!(SyncPlan::from_json(&plan.to_json()).unwrap().lock_target);
    }

    #[test]
    fn a_plan_with_a_mistake_is_refused() {
        let twice = plan(vec![table("a"), table("a")]);
        let empty = plan(vec![]);
        let mut newer = plan(vec![table("a")]);
        newer.version += 1;
        let mut query = plan(vec![table("a"), table("b")]);
        query.query = Some("SELECT 1".into());
        for bad in [twice, empty, newer, query] {
            assert!(SyncPlan::from_json(&bad.to_json()).is_err());
        }
        assert!(SyncPlan::from_json("{\"password\": 1}").is_err());
    }
}
