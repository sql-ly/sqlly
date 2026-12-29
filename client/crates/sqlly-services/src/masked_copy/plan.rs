//! The plan file: what to copy and how each column is masked.
//!
//! TOML with sorted keys, so a review shows only what changed. It names
//! tables, columns and conditions, never connections or the secret.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use sqlly_core::{DisplayMessage, StudioResult};

use super::engine::CopyEngine;
use super::mask::{MaskKey, Masker, Misfit, Shape};
use super::messages::{failure, message};
use super::schema::{Column, DatabaseSchema, Relationship, Table, TableId};

pub const PLAN_VERSION: u32 = 1;
pub const DEFAULT_MAX_ROWS: u64 = 1_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MaskKind {
    Undecided,
    Keep,
    /// The same rule as the column this one refers to.
    Follow,
    Null,
    Constant,
    Pick,
    FullName,
    FirstName,
    LastName,
    Email,
    Phone,
    Address,
    City,
    Company,
    Format,
    Hash,
    DateShift,
    Filler,
    Redact,
    Json,
}

impl MaskKind {
    pub const ALL: [Self; 20] = [
        Self::Undecided,
        Self::Keep,
        Self::Follow,
        Self::Null,
        Self::Constant,
        Self::Pick,
        Self::FullName,
        Self::FirstName,
        Self::LastName,
        Self::Email,
        Self::Phone,
        Self::Address,
        Self::City,
        Self::Company,
        Self::Format,
        Self::Hash,
        Self::DateShift,
        Self::Filler,
        Self::Redact,
        Self::Json,
    ];

    /// Whether the original value is gone from the column afterwards.
    pub fn hides(self) -> bool {
        !matches!(self, Self::Undecided | Self::Keep | Self::Follow)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(from = "RuleText", into = "RuleText")]
pub struct ColumnRule {
    pub mask: MaskKind,
    pub value: Option<String>,
    pub values: Vec<String>,
    pub days: Option<u32>,
    pub by: Option<String>,
    /// Values matching one of these (`*` and `?`) are copied unmasked.
    pub keep: Vec<String>,
    /// SQLly's own guess that the column can stay as it is. It goes when a
    /// person has looked at it; until then every check and run names it.
    pub suggested: bool,
    /// JSON field names somebody approved: they are copied as they are.
    pub fields: Vec<String>,
    /// Mask every JSON field name that is not approved, not only the ones
    /// that look personal.
    pub mask_fields: bool,
}

impl ColumnRule {
    pub fn new(mask: MaskKind) -> Self {
        Self {
            mask,
            value: None,
            values: Vec::new(),
            days: None,
            by: None,
            keep: Vec::new(),
            suggested: false,
            fields: Vec::new(),
            mask_fields: false,
        }
    }
}

/// `email = "keep"`, or a table when the rule has settings.
#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum RuleText {
    Short(MaskKind),
    Full(RuleFields),
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RuleFields {
    mask: MaskKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    value: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    values: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    days: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    by: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    keep: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    suggested: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    fields: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    mask_fields: bool,
}

impl From<RuleText> for ColumnRule {
    fn from(text: RuleText) -> Self {
        match text {
            RuleText::Short(mask) => Self::new(mask),
            RuleText::Full(fields) => Self {
                mask: fields.mask,
                value: fields.value,
                values: fields.values,
                days: fields.days,
                by: fields.by,
                keep: fields.keep,
                suggested: fields.suggested,
                fields: fields.fields,
                mask_fields: fields.mask_fields,
            },
        }
    }
}

impl From<ColumnRule> for RuleText {
    fn from(rule: ColumnRule) -> Self {
        if rule == ColumnRule::new(rule.mask) {
            return Self::Short(rule.mask);
        }
        Self::Full(RuleFields {
            mask: rule.mask,
            value: rule.value,
            values: rule.values,
            days: rule.days,
            by: rule.by,
            keep: rule.keep,
            suggested: rule.suggested,
            fields: rule.fields,
            mask_fields: rule.mask_fields,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RowMode {
    /// Rows chosen by the condition, percentage and limit.
    Start,
    /// Only rows reached through relationships.
    #[default]
    Related,
    All,
    None,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TablePlan {
    #[serde(default)]
    pub rows: RowMode,
    #[serde(default, rename = "where", skip_serializing_if = "Option::is_none")]
    pub condition: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub percent: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub columns: BTreeMap<String, ColumnRule>,
}

impl TablePlan {
    /// The condition and order as written in the plan, for an error message.
    pub(super) fn written(&self) -> Option<String> {
        let whole = match (&self.condition, &self.order) {
            (Some(condition), Some(order)) => format!("{condition} ORDER BY {order}"),
            (condition, order) => condition.clone().or_else(|| order.clone())?,
        };
        Some(shortened(&whole))
    }
}

/// A relationship the database does not declare.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeclaredRelationship {
    pub child: String,
    pub child_columns: Vec<String>,
    pub parent: String,
    pub parent_columns: Vec<String>,
    /// The child rows it applies to, for a column that points at different
    /// tables depending on another one.
    #[serde(default, rename = "where", skip_serializing_if = "Option::is_none")]
    pub condition: Option<String>,
}

fn yes() -> bool {
    true
}

fn default_max_rows() -> u64 {
    DEFAULT_MAX_ROWS
}

/// A definition with personal text in it, or a constraint left out for that,
/// that somebody agreed to. Only the definition as it was then: `text` is a
/// keyed hash, because a plain one would let people guess a short value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AcceptedPoint {
    pub object: String,
    pub part: String,
    pub text: String,
}

impl AcceptedPoint {
    pub(super) fn new(key: &MaskKey, object: String, part: String, sql: &str) -> Self {
        // MySQL's counter moves with every new row.
        static COUNTER: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r" AUTO_INCREMENT=\d+").expect("built-in pattern"));
        let text = key.fingerprint(&[&object, &part, &COUNTER.replace_all(sql, "")]);
        Self { object, part, text }
    }

    /// What to add at the end of a plan file.
    pub fn plan_text(&self) -> String {
        #[derive(Serialize)]
        struct Lines<'a> {
            accepted: [&'a AcceptedPoint; 1],
        }
        toml_edit::ser::to_string_pretty(&Lines { accepted: [self] }).unwrap_or_default()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CopyPlan {
    pub version: u32,
    pub engine: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_check: Option<String>,
    #[serde(default = "yes")]
    pub follow_children: bool,
    #[serde(default = "default_max_rows")]
    pub max_rows: u64,
    /// Relationships not followed in either direction, by
    /// [`Relationship::key`].
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub ignore_relationships: BTreeSet<String>,
    /// Relationships followed to the parent only.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub parents_only: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub relationships: Vec<DeclaredRelationship>,
    #[serde(default)]
    pub tables: BTreeMap<String, TablePlan>,
    /// Points of a result that somebody looked at and agreed to.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub accepted: Vec<AcceptedPoint>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    /// Stops the run.
    Block,
    Warning,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Problem {
    pub severity: Severity,
    pub table: Option<String>,
    pub column: Option<String>,
    pub message: DisplayMessage,
}

impl CopyPlan {
    pub fn new(engine: CopyEngine) -> Self {
        Self {
            version: PLAN_VERSION,
            engine: engine.plan_name().to_string(),
            secret_check: None,
            follow_children: true,
            max_rows: DEFAULT_MAX_ROWS,
            ignore_relationships: BTreeSet::new(),
            parents_only: BTreeSet::new(),
            relationships: Vec::new(),
            tables: BTreeMap::new(),
            accepted: Vec::new(),
        }
    }

    pub fn from_toml(text: &str) -> StudioResult<Self> {
        toml_edit::de::from_str(text)
            .map_err(|error| failure("errors.plan_unreadable", &[("detail", &error.to_string())]))
    }

    pub fn to_toml(&self) -> StudioResult<String> {
        let body = toml_edit::ser::to_string_pretty(self).map_err(|error| {
            failure("errors.plan_unwritable", &[("detail", &error.to_string())])
        })?;
        Ok(format!(
            "# SQLly masked copy plan. Holds no passwords and no masking secret.\n{body}"
        ))
    }

    pub fn load(path: &Path) -> StudioResult<Self> {
        let text = std::fs::read_to_string(path).map_err(|error| {
            failure("errors.plan_unreadable", &[("detail", &error.to_string())])
        })?;
        Self::from_toml(&text.replace("\r\n", "\n"))
    }

    /// Writes next to the file first, so a failure keeps the old one.
    pub fn save(&self, path: &Path) -> StudioResult<()> {
        let text = self.to_toml()?;
        let folder = match path.parent() {
            Some(folder) if !folder.as_os_str().is_empty() => folder,
            _ => Path::new("."),
        };
        let written = tempfile::NamedTempFile::new_in(folder).and_then(|file| {
            std::fs::write(file.path(), text)?;
            file.persist(path).map_err(|error| error.error)?;
            Ok(())
        });
        written
            .map_err(|error| failure("errors.plan_unwritable", &[("detail", &error.to_string())]))
    }

    pub fn table(&self, id: &TableId) -> Option<&TablePlan> {
        self.tables.get(&id.to_string())
    }

    pub fn row_mode(&self, id: &TableId) -> RowMode {
        self.table(id).map_or(RowMode::None, |table| table.rows)
    }

    /// The database's relationships and the declared ones, without those the
    /// plan ignores or whose tables are left out.
    pub fn followed(&self, schema: &DatabaseSchema) -> Vec<Relationship> {
        self.all_relationships(schema)
            .into_iter()
            .filter(|relationship| {
                !self.ignore_relationships.contains(&relationship.key())
                    && self.row_mode(&relationship.child) != RowMode::None
                    && self.row_mode(&relationship.parent) != RowMode::None
            })
            .collect()
    }

    pub fn all_relationships(&self, schema: &DatabaseSchema) -> Vec<Relationship> {
        let mut all = schema.relationships.clone();
        for declared in &self.relationships {
            let (Some(child), Some(parent)) = (
                schema.table_named(&declared.child),
                schema.table_named(&declared.parent),
            ) else {
                continue;
            };
            all.push(Relationship {
                name: String::new(),
                child: child.id.clone(),
                child_columns: declared.child_columns.clone(),
                parent: parent.id.clone(),
                parent_columns: declared.parent_columns.clone(),
                enforced: false,
                condition: declared.condition.clone(),
                deferrable: false,
                deferred: false,
                enabled: true,
                trusted: true,
                restrict: false,
            });
        }
        all
    }

    /// Everything that is wrong or worth knowing, blocking problems first.
    pub fn check(&self, schema: &DatabaseSchema, key: Option<&MaskKey>) -> Vec<Problem> {
        let mut problems = Problems::default();
        if self.version > PLAN_VERSION {
            problems.block(None, None, message("problems.version", &[]));
        }
        if self.engine != schema.engine.plan_name() {
            problems.block(
                None,
                None,
                message(
                    "problems.engine_mismatch",
                    &[
                        ("plan_engine", &self.engine),
                        ("source_engine", schema.engine.plan_name()),
                    ],
                ),
            );
        }
        if let (Some(expected), Some(key)) = (&self.secret_check, key)
            && *expected != key.check_value()
        {
            problems.warn(None, None, message("problems.secret_differs", &[]));
        }
        if !self
            .tables
            .values()
            .any(|table| matches!(table.rows, RowMode::Start | RowMode::All))
        {
            problems.block(None, None, message("problems.no_start", &[]));
        }
        for name in self.tables.keys() {
            if schema.table_named(name).is_none() {
                problems.block(
                    Some(name),
                    None,
                    message("problems.unknown_table", &[("table_name", name)]),
                );
            }
        }
        for hidden in self.hidden(schema, None) {
            problems.block(None, None, hidden);
        }
        for unsure in self.unsure(schema) {
            problems.warn(None, None, unsure);
        }
        self.check_relationships(schema, &mut problems);
        let groups = Groups::new(self, schema);
        for table in schema.tables.values() {
            let name = table.id.to_string();
            if table.inherited && self.row_mode(&table.id) != RowMode::None {
                problems.block(
                    Some(&name),
                    None,
                    message("problems.inherited", &[("table_name", &name)]),
                );
            }
            match self.tables.get(&name) {
                None => problems.block(
                    Some(&name),
                    None,
                    message("problems.unplanned_table", &[("table_name", &name)]),
                ),
                Some(plan) if plan.rows != RowMode::None => {
                    self.check_table(schema, table, plan, &groups, &mut problems);
                }
                Some(_) => {}
            }
        }
        let mut found = problems.0;
        found.sort_by_key(|problem| problem.severity);
        found
    }

    fn check_relationships(&self, schema: &DatabaseSchema, problems: &mut Problems) {
        let mut unknown = |name: &str| {
            problems.block(
                None,
                None,
                message(
                    "problems.relationship_unknown",
                    &[("relationship_name", name)],
                ),
            );
        };
        for declared in &self.relationships {
            let sides = [
                (&declared.child, &declared.child_columns),
                (&declared.parent, &declared.parent_columns),
            ];
            let valid = declared.child_columns.len() == declared.parent_columns.len()
                && !declared.child_columns.is_empty()
                && sides.iter().all(|(table, columns)| {
                    schema.table_named(table).is_some_and(|table| {
                        columns.iter().all(|name| table.column(name).is_some())
                    })
                });
            if !valid {
                unknown(&format!(
                    "{}({}) -> {}({})",
                    declared.child,
                    declared.child_columns.join(","),
                    declared.parent,
                    declared.parent_columns.join(",")
                ));
            }
        }
        let all = self.all_relationships(schema);
        let known: BTreeSet<String> = all.iter().map(Relationship::key).collect();
        for name in self.ignore_relationships.iter().chain(&self.parents_only) {
            if !known.contains(name) {
                unknown(name);
            }
        }
        for declared in &self.relationships {
            if let Some(condition) = &declared.condition
                && let Some(key) = expression_problem(schema.engine, "WHERE", condition)
            {
                problems.block(
                    Some(&declared.child),
                    None,
                    message(key, &[("table_name", &declared.child)]),
                );
            }
            if let Some(condition) = &declared.condition {
                problems.own_functions(schema, &declared.child, condition);
            }
        }
        let followed: BTreeSet<String> = self
            .followed(schema)
            .iter()
            .map(Relationship::key)
            .collect();
        for relationship in &all {
            if !relationship.enforced
                || self.row_mode(&relationship.child) == RowMode::None
                || followed.contains(&relationship.key())
                || nullable_columns(schema, relationship).next().is_some()
            {
                continue;
            }
            problems.block(
                Some(&relationship.child.to_string()),
                None,
                message(
                    "problems.relationship_needed",
                    &[("relationship_name", &relationship.key())],
                ),
            );
        }
    }

    /// What the server keeps from this login although the plan copies it, in
    /// `only` or in every table.
    pub(super) fn hidden(
        &self,
        schema: &DatabaseSchema,
        only: Option<&TableId>,
    ) -> Vec<DisplayMessage> {
        let tables: Vec<&Table> = schema
            .tables
            .values()
            .filter(|table| self.row_mode(&table.id) != RowMode::None)
            .filter(|table| only.is_none_or(|id| *id == table.id))
            .collect();
        let rows: Vec<String> = tables
            .iter()
            .filter(|table| table.rows_hidden)
            .map(|table| table.id.to_string())
            .collect();
        let values: Vec<String> = tables
            .iter()
            .flat_map(|table| {
                table
                    .columns
                    .iter()
                    .filter(move |column| column.value_hidden && self.reads(schema, table, column))
                    .map(move |column| format!("{}.{}", table.id, column.name))
            })
            .collect();
        let mut out = Vec::new();
        if !rows.is_empty() {
            out.push(message(
                "problems.rows_hidden",
                &[("table_names", &rows.join(", "))],
            ));
        }
        if !values.is_empty() {
            out.push(message(
                "problems.values_hidden",
                &[("column_names", &values.join(", "))],
            ));
        }
        out
    }

    /// Whether the copy needs the column's own value: to write or mask it, or
    /// to find rows with it.
    fn reads(&self, schema: &DatabaseSchema, table: &Table, column: &Column) -> bool {
        let name = &column.name;
        let replaced = self
            .rule(&table.id, name)
            .is_some_and(|rule| matches!(rule.mask, MaskKind::Null | MaskKind::Constant));
        let finds_rows = table.key.contains(name)
            || schema
                .relationships
                .iter()
                .chain(&self.followed(schema))
                .any(|link| {
                    (link.child == table.id && link.child_columns.contains(name))
                        || (link.parent == table.id && link.parent_columns.contains(name))
                });
        let shifts = self.table(&table.id).is_some_and(|planned| {
            planned
                .columns
                .values()
                .any(|rule| rule.by.as_ref() == Some(name))
        });
        finds_rows || shifts || (!column.server_managed && !replaced)
    }

    /// What the copy may lack without anybody noticing.
    fn unsure(&self, schema: &DatabaseSchema) -> Vec<DisplayMessage> {
        let mut out = Vec::new();
        for table in schema.tables.values() {
            if self.row_mode(&table.id) == RowMode::None {
                continue;
            }
            let name = table.id.to_string();
            if table.row_policy.is_some() {
                out.push(message("problems.row_policy", &[("table_name", &name)]));
            }
            if table.versioned {
                out.push(message("problems.row_history", &[("table_name", &name)]));
            }
        }
        if schema.unknowns.hiding {
            out.push(message("problems.hiding_unknown", &[]));
        }
        if schema.unknowns.display_masks {
            out.push(message("problems.display_masks_unread", &[]));
        }
        out
    }

    fn check_table(
        &self,
        schema: &DatabaseSchema,
        table: &Table,
        plan: &TablePlan,
        groups: &Groups,
        problems: &mut Problems,
    ) {
        let name = table.id.to_string();
        let mut block = |key: &str| {
            problems.block(Some(&name), None, message(key, &[("table_name", &name)]));
        };
        for (clause, text) in [("WHERE", &plan.condition), ("ORDER BY", &plan.order)] {
            if let Some(key) = text
                .as_ref()
                .and_then(|text| expression_problem(schema.engine, clause, text))
            {
                block(key);
            }
        }
        for text in [&plan.condition, &plan.order].into_iter().flatten() {
            problems.own_functions(schema, &name, text);
        }
        let mut block = |key: &str| {
            problems.block(Some(&name), None, message(key, &[("table_name", &name)]));
        };
        if plan.rows != RowMode::Start
            && (plan.percent.is_some() || plan.limit.is_some() || plan.order.is_some())
        {
            block("problems.start_only");
        }
        if plan
            .percent
            .is_some_and(|percent| !(percent > 0.0 && percent <= 100.0))
        {
            block("problems.percent_range");
        }
        if table.key.is_empty() {
            problems.warn(
                Some(&name),
                None,
                message("problems.no_row_key", &[("table_name", &name)]),
            );
        }
        for column in plan.columns.keys() {
            if table.column(column).is_none() {
                problems.column(
                    Severity::Block,
                    "problems.unknown_column",
                    &name,
                    column,
                    &[],
                );
            }
        }
        for column in table.copied_columns() {
            self.check_column(schema, table, column, groups, problems);
        }
        let guessed: Vec<&str> = table
            .copied_columns()
            .map(|column| column.name.as_str())
            .filter(|column| {
                self.rule(&table.id, column)
                    .is_some_and(|rule| rule.suggested)
            })
            .collect();
        if !guessed.is_empty() {
            problems.warn(
                Some(&name),
                None,
                message(
                    "problems.not_reviewed",
                    &[("table_name", &name), ("column_names", &guessed.join(", "))],
                ),
            );
        }
    }

    fn check_column(
        &self,
        schema: &DatabaseSchema,
        table: &Table,
        column: &Column,
        groups: &Groups,
        problems: &mut Problems,
    ) {
        let name = table.id.to_string();
        let kind: &[(&'static str, &str)] = &[("type_name", &column.sql_type)];
        if !schema.engine.can_read(column) {
            problems.column(
                Severity::Block,
                "problems.unreadable",
                &name,
                &column.name,
                kind,
            );
            return;
        }
        let Some(rule) = self.rule(&table.id, &column.name) else {
            problems.column(
                Severity::Block,
                "problems.unplanned_column",
                &name,
                &column.name,
                &[],
            );
            return;
        };
        let place = (table.id.clone(), column.name.clone());
        let leader = groups.leader(&place);
        let effective = match rule.mask {
            MaskKind::Undecided => {
                problems.column(
                    Severity::Block,
                    "problems.undecided_column",
                    &name,
                    &column.name,
                    &[],
                );
                return;
            }
            // The parent's own rule is checked at the parent.
            MaskKind::Follow if leader == &place => {
                problems.column(
                    Severity::Block,
                    "problems.follow_nothing",
                    &name,
                    &column.name,
                    &[],
                );
                return;
            }
            MaskKind::Follow => match groups.rule(self, &place) {
                Some(rule) => rule,
                None => {
                    let parent = format!("{}.{}", leader.0, leader.1);
                    problems.column(
                        Severity::Block,
                        "problems.follow_undecided",
                        &name,
                        &column.name,
                        &[("parent_name", &parent)],
                    );
                    return;
                }
            },
            _ => rule,
        };
        let effective = match effective.mask {
            MaskKind::Null => {
                // SQL Server allows one NULL in a unique index.
                let once = schema.engine == CopyEngine::SqlServer
                    && table
                        .unique_keys
                        .iter()
                        .any(|key| !key.partial && key.columns == [column.name.as_str()]);
                if once {
                    problems.column(
                        Severity::Block,
                        "problems.mask_unique",
                        &name,
                        &column.name,
                        &[],
                    );
                }
                if !column.nullable {
                    problems.column(
                        Severity::Block,
                        "problems.mask_not_null",
                        &name,
                        &column.name,
                        &[],
                    );
                }
                return;
            }
            _ if rule.mask != MaskKind::Follow
                && leader != &place
                && groups.rule(self, &place) != Some(rule) =>
            {
                let parent = format!("{}.{}", leader.0, leader.1);
                problems.column(
                    Severity::Block,
                    "problems.follow_differs",
                    &name,
                    &column.name,
                    &[("parent_name", &parent)],
                );
                return;
            }
            _ => effective,
        };
        // A computed column is not read, so it cannot set the offset either.
        if let Some(link) = &effective.by
            && !table.copied_columns().any(|column| column.name == *link)
        {
            problems.column(
                Severity::Block,
                "problems.shift_by_missing",
                &name,
                &column.name,
                &[("link_name", link)],
            );
        }
        if let Err(misfit) = Masker::new(effective, groups.shape(schema, &place)) {
            let key = match misfit {
                Misfit::Type => "problems.mask_type",
                Misfit::Length => "problems.mask_length",
                Misfit::Unique => "problems.mask_unique",
                Misfit::Value => "problems.mask_value",
            };
            let extra = matches!(misfit, Misfit::Type | Misfit::Value);
            problems.column(
                Severity::Block,
                key,
                &name,
                &column.name,
                if extra { kind } else { &[] },
            );
            return;
        }
        if effective.mask == MaskKind::Json && effective.fields.is_empty() && !effective.mask_fields
        {
            problems.column(
                Severity::Warning,
                "problems.fields_unapproved",
                &name,
                &column.name,
                &[],
            );
        }
        if effective.mask == MaskKind::Keep
            && (column.display_masked || super::suggest::name_kind(&column.name).is_some())
        {
            problems.column(
                Severity::Warning,
                if column.display_masked {
                    "problems.display_masked"
                } else {
                    "problems.looks_sensitive"
                },
                &name,
                &column.name,
                &[],
            );
        }
        if effective.mask.hides()
            && column.checked
            && !matches!(effective.mask, MaskKind::Pick | MaskKind::Constant)
        {
            problems.column(
                Severity::Warning,
                "problems.mask_check",
                &name,
                &column.name,
                &[],
            );
        }
    }

    pub fn rule(&self, table: &TableId, column: &str) -> Option<&ColumnRule> {
        self.table(table)?.columns.get(column)
    }
}

/// The child columns that may be set to NULL when their parent is not copied.
pub(super) fn nullable_columns<'a>(
    schema: &'a DatabaseSchema,
    relationship: &'a Relationship,
) -> impl Iterator<Item = &'a str> {
    let child = schema.tables.get(&relationship.child);
    relationship
        .child_columns
        .iter()
        .filter(move |name| {
            child
                .and_then(|table| table.column(name))
                .is_some_and(|column| column.nullable && !column.server_managed)
        })
        .map(String::as_str)
}

#[derive(Default)]
struct Problems(Vec<Problem>);

impl Problems {
    fn add(
        &mut self,
        severity: Severity,
        table: Option<&str>,
        column: Option<&str>,
        message: DisplayMessage,
    ) {
        self.0.push(Problem {
            severity,
            table: table.map(str::to_string),
            column: column.map(str::to_string),
            message,
        });
    }

    fn block(&mut self, table: Option<&str>, column: Option<&str>, message: DisplayMessage) {
        self.add(Severity::Block, table, column, message);
    }

    /// Mentions the functions of this database that a condition or an order
    /// calls. A read-only transaction stops most writes they could make, but
    /// not those over another connection, and SQL Server has no such mode.
    fn own_functions(&mut self, schema: &DatabaseSchema, table: &str, text: &str) {
        let called: Vec<String> = called_names(schema.engine, text)
            .into_iter()
            .filter(|name| schema.functions.contains(name))
            .collect();
        if !called.is_empty() {
            self.warn(
                Some(table),
                None,
                message(
                    "problems.condition_function",
                    &[
                        ("table_name", table),
                        ("function_names", &called.join(", ")),
                    ],
                ),
            );
        }
    }

    fn warn(&mut self, table: Option<&str>, column: Option<&str>, message: DisplayMessage) {
        self.add(Severity::Warning, table, column, message);
    }

    fn column(
        &mut self,
        severity: Severity,
        key: &str,
        table: &str,
        column: &str,
        extra: &[(&'static str, &str)],
    ) {
        let mut args = vec![("table_name", table), ("column_name", column)];
        args.extend_from_slice(extra);
        self.add(severity, Some(table), Some(column), message(key, &args));
    }
}

type Place = (TableId, String);

/// Columns joined by relationships. They hold the same values, so they take
/// one rule: that of the leader, the column nothing else is above.
pub struct Groups {
    leaders: BTreeMap<Place, Place>,
}

impl Groups {
    pub fn new(plan: &CopyPlan, schema: &DatabaseSchema) -> Self {
        let mut links: Vec<(Place, Place)> = Vec::new();
        for relationship in plan.all_relationships(schema) {
            for (child, parent) in relationship
                .child_columns
                .iter()
                .zip(&relationship.parent_columns)
            {
                links.push((
                    (relationship.child.clone(), child.clone()),
                    (relationship.parent.clone(), parent.clone()),
                ));
            }
        }
        let mut above: BTreeMap<&Place, BTreeSet<&Place>> = BTreeMap::new();
        let mut around: BTreeMap<&Place, BTreeSet<&Place>> = BTreeMap::new();
        for (child, parent) in &links {
            if child != parent {
                above.entry(child).or_default().insert(parent);
                around.entry(child).or_default().insert(parent);
                around.entry(parent).or_default().insert(child);
            }
        }
        let mut leaders = BTreeMap::new();
        for start in around.keys() {
            if leaders.contains_key(*start) {
                continue;
            }
            let mut group = BTreeSet::from([*start]);
            let mut waiting = vec![*start];
            while let Some(place) = waiting.pop() {
                for next in &around[place] {
                    if group.insert(next) {
                        waiting.push(next);
                    }
                }
            }
            // In a cycle every column has one above it: the first stands in.
            let leader = group
                .iter()
                .find(|place| !above.contains_key(**place))
                .or_else(|| group.iter().next())
                .map(|place| (*place).clone())
                .unwrap_or_else(|| (*start).clone());
            for place in group {
                leaders.insert(place.clone(), leader.clone());
            }
        }
        Self { leaders }
    }

    pub fn leader<'a>(&'a self, place: &'a Place) -> &'a Place {
        self.leaders.get(place).unwrap_or(place)
    }

    /// The rule that applies at `place`. When the leader's table is not
    /// copied, the first member with a rule of its own decides.
    pub fn rule<'p>(&self, plan: &'p CopyPlan, place: &Place) -> Option<&'p ColumnRule> {
        let own = |place: &Place| {
            plan.rule(&place.0, &place.1)
                .filter(|rule| !matches!(rule.mask, MaskKind::Follow | MaskKind::Undecided))
        };
        let leader = self.leader(place);
        own(leader).or_else(|| {
            self.leaders
                .iter()
                .filter(|(_, other)| *other == leader)
                .find_map(|(member, _)| own(member).filter(|rule| rule.mask != MaskKind::Null))
        })
    }

    /// The tightest shape over the group, so one result fits every member.
    pub fn shape(&self, schema: &DatabaseSchema, place: &Place) -> Shape {
        let shape_at = |place: &Place| {
            schema
                .tables
                .get(&place.0)
                .and_then(|table| table.column(&place.1))
                .map(Shape::of)
        };
        let leader = self.leader(place);
        let own = shape_at(place).unwrap_or(Shape {
            class: super::schema::TypeClass::Other,
            max_chars: None,
            max_integer: None,
            unique: false,
            case_sensitive: false,
            pads: false,
        });
        self.leaders
            .iter()
            .filter(|(_, other)| *other == leader)
            .filter_map(|(member, _)| shape_at(member))
            .fold(own, |shape, other| shape.and(&other))
    }
}

/// The start of a condition, enough to recognise it in an error.
pub(super) fn shortened(text: &str) -> String {
    match text.char_indices().nth(200) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_string(),
    }
}

/// Why a condition or an order cannot run on the source. Besides its form,
/// what it calls counts: a read-only transaction does not take back
/// `dblink_exec`, and SQL Server has none.
fn expression_problem(engine: CopyEngine, clause: &str, text: &str) -> Option<&'static str> {
    use sqlly_intel::query::safety::{classify_select_only_for, read_only_violation};
    if !is_single_expression(text) {
        return Some("problems.condition_invalid");
    }
    if takes_locks(text) {
        return Some("problems.condition_locks");
    }
    let sql = format!("SELECT 1 FROM t {clause} {text}");
    let kind = engine.database_type();
    let reads = classify_select_only_for(kind, &sql).select_only
        && read_only_violation(kind, &sql).is_none();
    (!reads).then_some("problems.condition_writes")
}

/// Whether a query inside the expression, or a clause after it, asks for
/// locks. The run holds its transaction until the end, so they would stay.
/// A column may have the name of a hint, so only the places where SQL Server
/// takes hints count: after `WITH`, after a table in `FROM`, and in `OPTION`.
fn takes_locks(text: &str) -> bool {
    const LOCKS: &[&str] = &[
        "tablock",
        "tablockx",
        "xlock",
        "updlock",
        "holdlock",
        "serializable",
        "repeatableread",
        "paglock",
        "rowlock",
        "readcommittedlock",
    ];
    const HINTS: &[&str] = &[
        "nolock",
        "readuncommitted",
        "readcommitted",
        "readpast",
        "nowait",
        "snapshot",
        "noexpand",
        "index",
        "forceseek",
        "forcescan",
        "fastfirstrow",
        "keepidentity",
        "keepdefaults",
        "ignore_constraints",
        "ignore_triggers",
        "spatial_window_max_cells",
    ];
    #[derive(Clone, Copy, Default)]
    struct Level {
        select: bool,
        from: bool,
    }
    let parts = parts(text);
    let hint = |part: Option<&Lexed>| matches!(part, Some(Lexed::Word(word)) if LOCKS.contains(&word.as_str()) || HINTS.contains(&word.as_str()));
    let lock = |part: &Lexed| matches!(part, Lexed::Word(word) if LOCKS.contains(&word.as_str()));
    // The end of the group that opens at `open`.
    let end = |open: usize| {
        let mut depth = 0;
        parts[open..]
            .iter()
            .position(|part| {
                match part {
                    Lexed::Sign('(') => depth += 1,
                    Lexed::Sign(')') => depth -= 1,
                    _ => {}
                }
                depth == 0
            })
            .map_or(parts.len(), |at| open + at)
    };
    let hinted = |open: usize| {
        let mut depth = 0;
        (open..end(open)).any(|at| {
            match &parts[at] {
                Lexed::Sign('(') => depth += 1,
                Lexed::Sign(')') => depth -= 1,
                _ => {}
            }
            // `xlock int` in `OPENJSON(…) WITH (…)` is a column.
            depth == 1
                && lock(&parts[at])
                && (matches!(parts.get(at + 1), Some(Lexed::Sign(',' | ')')))
                    || hint(parts.get(at + 1)))
                && (matches!(
                    at.checked_sub(1).map(|at| &parts[at]),
                    Some(Lexed::Sign('(' | ',' | ')'))
                ) || hint(at.checked_sub(1).map(|at| &parts[at])))
        })
    };
    let word = |at: usize| match parts.get(at) {
        Some(Lexed::Word(word)) => word.as_str(),
        _ => "",
    };
    // An order stands in the outer query itself.
    let mut levels = vec![Level {
        select: true,
        from: false,
    }];
    for (at, part) in parts.iter().enumerate() {
        let Some(level) = levels.last_mut() else {
            return false;
        };
        match part {
            Lexed::Sign('(') => {
                let before = at.checked_sub(1).map_or("", word);
                if (before == "with" || level.from && before != "values") && hinted(at)
                    || before == "option" && parts[at..end(at)].iter().any(lock)
                {
                    return true;
                }
                // `FROM (a (XLOCK) JOIN b ON …)`: brackets around tables.
                let tables = match at.checked_sub(1).map(|at| &parts[at]) {
                    Some(Lexed::Word(word)) => {
                        matches!(word.as_str(), "from" | "join" | "apply")
                    }
                    Some(Lexed::Sign(sign)) => matches!(sign, '(' | ','),
                    _ => false,
                };
                let from = level.from && tables;
                levels.push(Level {
                    select: false,
                    from,
                });
            }
            Lexed::Sign(')') => {
                levels.pop();
            }
            Lexed::Word(name) => match name.as_str() {
                "select" => {
                    *level = Level {
                        select: true,
                        from: false,
                    };
                }
                "from" | "join" | "apply" => level.from = true,
                "where" | "group" | "having" | "order" | "on" | "union" | "except"
                | "intersect" => level.from = false,
                "for" if level.select => {
                    let clause = [word(at + 1), word(at + 2), word(at + 3)];
                    if matches!(
                        clause,
                        ["update" | "share", ..] | ["key", "share", _] | ["no", "key", "update"]
                    ) {
                        return true;
                    }
                }
                "lock"
                    if level.select
                        && [word(at + 1), word(at + 2), word(at + 3)]
                            == ["in", "share", "mode"] =>
                {
                    return true;
                }
                _ => {}
            },
            _ => {}
        }
    }
    false
}

/// A piece of an expression that has no comments.
#[derive(Debug, PartialEq)]
enum Lexed {
    /// Unquoted, in lower case.
    Word(String),
    Quoted,
    Sign(char),
}

fn parts(text: &str) -> Vec<Lexed> {
    let mut out = Vec::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\'' | '"' | '`' | '[' => {
                let close = if c == '[' { ']' } else { c };
                while let Some(inner) = chars.next() {
                    if inner == close && chars.next_if_eq(&close).is_none() {
                        break;
                    }
                }
                out.push(Lexed::Quoted);
            }
            c if c.is_alphanumeric() || c == '_' => {
                let mut word = String::from(c);
                while let Some(next) =
                    chars.next_if(|c| c.is_alphanumeric() || matches!(c, '_' | '$' | '@'))
                {
                    word.push(next);
                }
                out.push(Lexed::Word(word.to_lowercase()));
            }
            c if c.is_whitespace() => {}
            c => out.push(Lexed::Sign(c)),
        }
    }
    out
}

/// The lowercase names an expression calls, each once. PostgreSQL also calls a
/// function written like a column, `customer.score`, so a name after a dot
/// counts there.
fn called_names(engine: CopyEngine, text: &str) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    let mut chars = text.chars().peekable();
    let mut after_dot = false;
    while let Some(c) = chars.next() {
        let mut name = String::new();
        match c {
            '\'' | '"' | '`' | '[' => {
                let close = if c == '[' { ']' } else { c };
                while let Some(inner) = chars.next() {
                    if inner == close {
                        if chars.peek() != Some(&close) {
                            break;
                        }
                        chars.next();
                    }
                    name.push(inner);
                }
                if c == '\'' {
                    name.clear();
                }
            }
            c if c.is_alphanumeric() || c == '_' => {
                name.push(c);
                while let Some(next) =
                    chars.next_if(|c| c.is_alphanumeric() || matches!(c, '_' | '$' | '@'))
                {
                    name.push(next);
                }
            }
            '.' => {
                after_dot = true;
                continue;
            }
            c if c.is_whitespace() => continue,
            _ => {}
        }
        while chars.next_if(|c| c.is_whitespace()).is_some() {}
        let called = chars.peek() == Some(&'(') || (after_dot && engine == CopyEngine::Postgres);
        if called && !name.is_empty() {
            found.insert(name.to_lowercase());
        }
        after_dot = false;
    }
    found
}

/// Whether a condition is one plain expression. The source session is
/// read-only where the engine offers that, but SQL Server does not, and plan
/// files are shared, so anything that could end the statement or start
/// another is refused.
pub fn is_single_expression(text: &str) -> bool {
    const STATEMENTS: &[&str] = &[
        "insert",
        "update",
        "delete",
        "merge",
        "drop",
        "alter",
        "create",
        "truncate",
        "exec",
        "execute",
        "grant",
        "revoke",
        "into",
        "openrowset",
        "openquery",
        "opendatasource",
        "go",
        "call",
        "copy",
        "attach",
        "pragma",
        "waitfor",
        "shutdown",
        "union",
        "set",
        "declare",
    ];
    let mut depth = 0i32;
    let mut word = String::new();
    let mut chars = text.chars().peekable();
    let mut any = false;
    while let Some(c) = chars.next() {
        if c.is_alphanumeric() || c == '_' {
            word.push(c.to_ascii_lowercase());
            any = true;
            continue;
        }
        if STATEMENTS.contains(&word.as_str()) {
            return false;
        }
        word.clear();
        match c {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth < 0 {
                    return false;
                }
            }
            ';' | '\0' | '#' | '\\' => return false,
            '-' if chars.peek() == Some(&'-') => return false,
            '/' if chars.peek() == Some(&'*') => return false,
            '\'' | '"' | '`' | '[' => {
                let close = if c == '[' { ']' } else { c };
                let mut closed = false;
                while let Some(inner) = chars.next() {
                    // MySQL reads a backslash as an escape and the others do
                    // not, so where a string ends would be ambiguous.
                    if inner == '\\' {
                        return false;
                    }
                    if inner == close {
                        if chars.peek() == Some(&close) {
                            chars.next();
                        } else {
                            closed = true;
                            break;
                        }
                    }
                }
                if !closed {
                    return false;
                }
                any = true;
            }
            // Dollar quoting would hide the rest of the text.
            '$' if chars.peek() == Some(&'$') => return false,
            _ => {}
        }
    }
    any && depth == 0 && !STATEMENTS.contains(&word.as_str())
}

#[cfg(test)]
mod tests {
    use super::super::schema::TypeClass;
    use super::*;

    #[test]
    fn a_hidden_value_only_matters_when_it_is_read() {
        let mut table = Table {
            id: TableId::new("", "t"),
            columns: ["id", "email", "day"]
                .map(|name| Column::new(name, "varchar", TypeClass::Text))
                .to_vec(),
            key: vec!["id".into()],
            ..Table::default()
        };
        table.columns[1].value_hidden = true;
        let mut schema = DatabaseSchema {
            engine: CopyEngine::SqlServer,
            tables: BTreeMap::from([(table.id.clone(), table)]),
            relationships: Vec::new(),
            functions: BTreeSet::new(),
            unknowns: Default::default(),
            login: Default::default(),
        };
        let id = TableId::new("", "t");
        let hidden = |schema: &DatabaseSchema, email: ColumnRule, day: ColumnRule| {
            let mut plan = CopyPlan::new(CopyEngine::SqlServer);
            let planned = plan.tables.entry("t".into()).or_default();
            planned.rows = RowMode::All;
            planned.columns.insert("email".into(), email);
            planned.columns.insert("day".into(), day);
            plan.hidden(schema, None).len()
        };
        let rule = ColumnRule::new;
        assert_eq!(
            hidden(&schema, rule(MaskKind::Email), rule(MaskKind::Keep)),
            1
        );
        assert_eq!(
            hidden(&schema, rule(MaskKind::Keep), rule(MaskKind::Keep)),
            1
        );
        assert_eq!(
            hidden(&schema, rule(MaskKind::Null), rule(MaskKind::Keep)),
            0
        );
        assert_eq!(
            hidden(&schema, rule(MaskKind::Constant), rule(MaskKind::Keep)),
            0
        );
        // The other column's shift depends on it.
        let mut shift = rule(MaskKind::DateShift);
        shift.by = Some("email".into());
        assert_eq!(hidden(&schema, rule(MaskKind::Null), shift), 1);
        // It is what finds the rows.
        schema.tables.get_mut(&id).expect("t").key = vec!["email".into()];
        assert_eq!(
            hidden(&schema, rule(MaskKind::Null), rule(MaskKind::Keep)),
            1
        );
    }

    #[test]
    fn damaged_display_masks_are_mentioned() {
        let mut schema = schema();
        let plan = CopyPlan::new(schema.engine);
        let told = |schema: &DatabaseSchema| {
            plan.check(schema, None).iter().any(|problem| {
                problem.severity == Severity::Warning
                    && problem.message.key()
                        == Some("services.masked_copy.problems.display_masks_unread")
            })
        };
        assert!(!told(&schema));
        schema.unknowns.display_masks = true;
        assert!(told(&schema));
    }

    fn schema() -> DatabaseSchema {
        let id = |name: &str| TableId::new("public", name);
        let column = |name: &str, sql_type: &str, class, nullable, unique| {
            let mut column = Column::new(name, sql_type, class);
            column.nullable = nullable;
            column.unique = unique;
            column
        };
        let customers = Table {
            id: id("customers"),
            columns: vec![
                column("id", "integer", TypeClass::Integer, false, true),
                column("email", "text", TypeClass::Text, false, true),
            ],
            key: vec!["id".into()],
            ..Table::default()
        };
        let orders = Table {
            id: id("orders"),
            columns: vec![
                column("id", "integer", TypeClass::Integer, false, true),
                column("customer_id", "integer", TypeClass::Integer, false, false),
                column("note", "text", TypeClass::Text, true, false),
            ],
            key: vec!["id".into()],
            ..Table::default()
        };
        DatabaseSchema {
            engine: CopyEngine::Postgres,
            functions: Default::default(),
            unknowns: Default::default(),
            login: Default::default(),
            tables: [customers, orders]
                .into_iter()
                .map(|table| (table.id.clone(), table))
                .collect(),
            relationships: vec![Relationship {
                name: "orders_customer".into(),
                child: id("orders"),
                child_columns: vec!["customer_id".into()],
                parent: id("customers"),
                parent_columns: vec!["id".into()],
                enforced: true,
                condition: None,
                deferrable: false,
                deferred: false,
                enabled: true,
                trusted: true,
                restrict: false,
            }],
        }
    }

    fn plan() -> CopyPlan {
        CopyPlan::from_toml(
            r#"
version = 1
engine = "postgresql"

[tables."public.customers"]
rows = "start"
where = "id < 10"

[tables."public.customers".columns]
id = "format"
email = { mask = "email", keep = ["*@ours.com"] }

[tables."public.orders".columns]
id = "keep"
customer_id = "follow"
note = "filler"
"#,
        )
        .expect("plan")
    }

    fn blocks(plan: &CopyPlan) -> Vec<String> {
        plan.check(&schema(), None)
            .into_iter()
            .filter(|problem| problem.severity == Severity::Block)
            .map(|problem| {
                problem
                    .message
                    .key()
                    .and_then(|key| key.rsplit('.').next())
                    .unwrap_or_default()
                    .to_string()
            })
            .collect()
    }

    #[test]
    fn a_complete_plan_passes_and_survives_saving() {
        let plan = plan();
        assert_eq!(blocks(&plan), Vec::<String>::new());
        let text = plan.to_toml().expect("text");
        assert_eq!(CopyPlan::from_toml(&text).expect("again"), plan);
        assert_eq!(
            text,
            CopyPlan::from_toml(&text)
                .and_then(|plan| plan.to_toml())
                .expect("stable")
        );
        assert!(text.contains("id = \"format\""), "{text}");
    }

    #[test]
    fn saving_replaces_the_file_whole() {
        let folder = tempfile::tempdir().expect("folder");
        let path = folder.path().join("copy.toml");
        std::fs::write(&path, "old").expect("old");
        plan().save(&path).expect("save");
        assert_eq!(CopyPlan::load(&path).expect("load"), plan());
        assert_eq!(std::fs::read_dir(folder.path()).expect("list").count(), 1);
    }

    #[test]
    fn anything_undecided_or_out_of_date_blocks() {
        let mut changed = plan();
        let orders = changed.tables.get_mut("public.orders").expect("orders");
        orders.columns.remove("note");
        orders
            .columns
            .insert("gone".into(), ColumnRule::new(MaskKind::Keep));
        orders
            .columns
            .insert("id".into(), ColumnRule::new(MaskKind::Undecided));
        let found = blocks(&changed);
        for expected in ["unplanned_column", "unknown_column", "undecided_column"] {
            assert!(found.iter().any(|key| key == expected), "{found:?}");
        }
        let mut missing = plan();
        missing.tables.remove("public.orders");
        assert_eq!(blocks(&missing), ["unplanned_table"]);
    }

    #[test]
    fn a_reference_has_to_follow_its_parent() {
        let mut changed = plan();
        let orders = changed.tables.get_mut("public.orders").expect("orders");
        orders
            .columns
            .insert("customer_id".into(), ColumnRule::new(MaskKind::Keep));
        assert_eq!(blocks(&changed), ["follow_differs"]);
        orders_rule(&mut changed, "note", MaskKind::Follow);
        assert!(blocks(&changed).contains(&"follow_nothing".to_string()));
    }

    fn orders_rule(plan: &mut CopyPlan, column: &str, mask: MaskKind) {
        plan.tables
            .get_mut("public.orders")
            .expect("orders")
            .columns
            .insert(column.into(), ColumnRule::new(mask));
    }

    #[test]
    fn a_required_reference_cannot_be_left_out() {
        let mut changed = plan();
        changed
            .ignore_relationships
            .insert(schema().relationships[0].key());
        assert_eq!(blocks(&changed), ["relationship_needed"]);
        changed.ignore_relationships = BTreeSet::from(["nonsense".to_string()]);
        assert_eq!(blocks(&changed), ["relationship_unknown"]);
    }

    #[test]
    fn another_secret_is_noticed() {
        let first = MaskKey::new("the first secret, long").expect("key");
        let second = MaskKey::new("the second secret, long").expect("key");
        let mut plan = plan();
        plan.secret_check = Some(first.check_value());
        let warned = |key: &MaskKey| {
            plan.check(&schema(), Some(key))
                .iter()
                .any(|p| p.message.key() == Some("services.masked_copy.problems.secret_differs"))
        };
        assert!(!warned(&first));
        assert!(warned(&second));
    }

    #[test]
    fn unknown_fields_are_errors_not_silence() {
        for text in [
            "version = 1\nengine = \"mysql\"\ntabels = {}\n",
            "version = 1\nengine = \"mysql\"\n[tables.a.columns]\nx = { mask = \"keep\", kep = [] }\n",
            "version = 1\nengine = \"mysql\"\n[tables.a.columns]\nx = \"emial\"\n",
        ] {
            assert!(CopyPlan::from_toml(text).is_err(), "{text}");
        }
    }

    #[test]
    fn a_condition_cannot_call_what_changes_the_source() {
        use CopyEngine::{MySql, Postgres, SqlServer, Sqlite};
        for (engine, text) in [
            (
                Postgres,
                "dblink_exec('host=x', 'DELETE FROM t') IS NOT NULL",
            ),
            (Postgres, "nextval('ids') > 0"),
            (Postgres, "pg_terminate_backend(1)"),
            (MySql, "GET_LOCK('x', 10) = 1"),
            (SqlServer, "id = NEXT VALUE FOR dbo.ids"),
        ] {
            assert_eq!(
                expression_problem(engine, "WHERE", text),
                Some("problems.condition_writes"),
                "{text}"
            );
        }
        for (engine, clause, text) in [
            (
                SqlServer,
                "WHERE",
                "[Order Date] >= DATEADD(month, -3, GETDATE())",
            ),
            (
                SqlServer,
                "WHERE",
                "id IN (SELECT customer_id FROM dbo.vip)",
            ),
            (SqlServer, "ORDER BY", "NEWID()"),
            (SqlServer, "ORDER BY", "created_at DESC, id"),
            (
                Postgres,
                "WHERE",
                "data->>'plan' = 'pro' AND created_at > now()",
            ),
            (Postgres, "ORDER BY", "random()"),
            (MySql, "WHERE", "YEAR(created_at) = 2026 AND name LIKE 'a%'"),
            (
                Sqlite,
                "WHERE",
                "date(created_at) > date('now', '-3 months')",
            ),
        ] {
            assert_eq!(expression_problem(engine, clause, text), None, "{text}");
        }
    }

    #[test]
    fn a_function_of_the_database_is_mentioned() {
        let mut schema = schema();
        schema.functions = ["score".to_string(), "it's odd".to_string()].into();
        let table = schema.tables.keys().next().expect("table").to_string();
        let mentioned = |text: &str| {
            let mut problems = Problems::default();
            problems.own_functions(&schema, &table, text);
            problems.0.len() == 1 && problems.0[0].severity == Severity::Warning
        };
        for text in [
            "Score(id) > 1",
            "sales.score (id) > 1",
            "\"score\"(id) > 1",
            "sales . \"score\" (id) > 1",
            "\"it's odd\"(id) > 1",
            "customers.score > 1",
            "id IN (SELECT score(id) FROM vip)",
        ] {
            assert!(mentioned(text), "{text}");
        }
        for text in ["score > 1", "lower(name) = 'score(id)'", "scores(id) > 1"] {
            assert!(!mentioned(text), "{text}");
        }
        assert_eq!(
            called_names(CopyEngine::SqlServer, "dbo.[score](id) + t.score"),
            ["score".to_string()].into()
        );
    }

    #[test]
    fn conditions_are_one_expression() {
        for good in [
            "created_at > '2024-01-01'",
            "id IN (SELECT customer_id FROM vip)",
            "name = 'it''s; -- fine'",
            "[Order Date] >= DATEADD(month, -3, GETDATE())",
            "updated_at > 1",
        ] {
            assert!(is_single_expression(good), "{good}");
        }
        for bad in [
            "",
            "1=1; DROP TABLE x",
            "1=1) OR (1=1",
            "1=1 -- rest",
            "1=1 /* x",
            "x = 'open",
            "1=1 UNION SELECT 1",
            "EXEC sp_who",
            "x = 'a\\' OR 1=1 --'",
            "x = $$a$$",
        ] {
            assert!(!is_single_expression(bad), "{bad}");
        }
    }
}
