//! What is known about the schema before a statement runs: a baseline, and
//! the migrations that come first.

use std::collections::{HashMap, HashSet};

use super::engine::Family;
use super::statement::{Action, Column, ConstraintKind, Name, Statement};
use super::types::{has_character_set, without_character_set};
use crate::drift::baseline::Baseline;

#[derive(Clone, Debug, Default)]
struct Known {
    /// As written, with the character set and collation when they are known.
    data_type: String,
    /// `None` when it cannot be told.
    nullable: Option<bool>,
    identity: bool,
    /// A migration named the character set or the collation.
    names_set: bool,
}

#[derive(Clone, Debug, Default)]
pub struct Table {
    schema: Option<String>,
    /// By lower-case name.
    columns: HashMap<String, Known>,
    /// What a MySQL column gets that names no character set, if known.
    default_collation: Option<String>,
    /// Conditions of checks known to hold for every row.
    valid_checks: Vec<String>,
    /// Checks added without looking at the rows, by lower-case name.
    pending_checks: HashMap<String, String>,
    /// Constraints this transaction added with NOT VALID, in lower case.
    unchecked_now: HashSet<String>,
    /// Created by the migration being read, so nobody uses it yet.
    new: bool,
}

impl Table {
    /// The type `column` has now, if known.
    pub fn type_of(&self, column: &str) -> Option<&str> {
        self.columns
            .get(&column.to_ascii_lowercase())
            .map(|c| c.data_type.as_str())
            .filter(|t| !t.is_empty())
    }

    /// The type `column` gives, with the table's default collation where it
    /// names none and that is known.
    pub fn type_after(&self, column: &Column) -> String {
        let full = column.full_type();
        match &self.default_collation {
            Some(collation)
                if !full.is_empty()
                    && !column.names_set()
                    && has_character_set(Family::MySql, &full) =>
            {
                format!("{full} COLLATE {collation}")
            }
            _ => full,
        }
    }

    /// Whether a migration gave `column` a character set or collation by name
    /// and a definition without one gives it a default nobody knows here.
    pub fn may_lose_named_set(&self, column: &str) -> bool {
        self.default_collation.is_none()
            && self
                .columns
                .get(&column.to_ascii_lowercase())
                .is_some_and(|c| c.names_set)
    }

    /// Whether `column` is known to hold no NULL.
    pub fn is_not_null(&self, column: &str) -> bool {
        self.columns
            .get(&column.to_ascii_lowercase())
            .is_some_and(|c| c.nullable == Some(false))
    }

    pub fn is_identity(&self, column: &str) -> bool {
        self.columns
            .get(&column.to_ascii_lowercase())
            .is_some_and(|c| c.identity)
    }

    /// Whether a check that holds already proves `column` has no NULL.
    pub fn proves_not_null(&self, column: &str) -> bool {
        let column = column.to_ascii_uppercase();
        let plain = format!("{column} IS NOT NULL");
        let quoted = format!("\"{column}\" IS NOT NULL");
        self.valid_checks.iter().any(|check| {
            let check = check.trim_matches(['(', ')', ' ']);
            check == plain || check == quoted
        })
    }

    /// Whether `constraint` was added with NOT VALID in the transaction that
    /// is still open.
    pub fn added_unchecked(&self, constraint: &str) -> bool {
        self.unchecked_now
            .contains(&constraint.to_ascii_lowercase())
    }

    fn set(&mut self, column: &Column) {
        let known = Known {
            data_type: self.type_after(column),
            nullable: (!column.data_type.is_empty())
                .then_some(!column.not_null && !column.primary_key),
            identity: column.identity,
            names_set: column.names_set(),
        };
        self.columns.insert(column.name.to_ascii_lowercase(), known);
    }
}

#[derive(Clone, Debug, Default)]
pub struct Model {
    tables: HashMap<String, Vec<Table>>,
}

impl Model {
    pub fn from_baseline(baseline: &Baseline) -> Self {
        let mut model = Self::default();
        for object in baseline.objects.iter().filter(|o| o.kind == "TABLE") {
            model
                .tables
                .entry(object.name.to_ascii_lowercase())
                .or_default()
                .push(Table {
                    schema: Some(object.schema.to_ascii_lowercase()).filter(|s| !s.is_empty()),
                    columns: object
                        .columns
                        .iter()
                        .map(|c| {
                            let known = Known {
                                data_type: c.data_type.clone(),
                                nullable: Some(c.nullable),
                                identity: c.extra.to_ascii_lowercase().contains("auto_increment"),
                                names_set: false,
                            };
                            (c.name.to_ascii_lowercase(), known)
                        })
                        .collect(),
                    default_collation: Some(object.default_collation.clone())
                        .filter(|c| !c.is_empty()),
                    ..Table::default()
                });
        }
        model
    }

    /// The table `name` means. `None` when it is not known, or when two
    /// schemas have one and the name does not say which.
    pub fn table(&self, name: &Name) -> Option<&Table> {
        let found = self.tables.get(&name.last().to_ascii_lowercase())?;
        let at = Self::index(found, name)?;
        found.get(at)
    }

    /// Whether the migration being read made `name`. `orders` made in `tmp`
    /// says nothing about `app.orders`, nor a temporary `orders` about
    /// `public.orders`, so the schemas have to be the same.
    pub fn is_new(&self, name: &Name) -> bool {
        let schema = name.schema().map(str::to_ascii_lowercase);
        self.table(name).is_some_and(|table| {
            let default = matches!(table.schema.as_deref(), Some("public" | "dbo"));
            table.new && (table.schema == schema || default && schema.is_none())
        })
    }

    fn index(tables: &[Table], name: &Name) -> Option<usize> {
        let schema = name.schema().map(str::to_ascii_lowercase);
        let mut matching = tables.iter().enumerate().filter(|(_, table)| {
            schema.is_none() || table.schema.is_none() || table.schema == schema
        });
        let (at, _) = matching.next()?;
        matching.next().is_none().then_some(at)
    }

    fn table_mut(&mut self, name: &Name) -> &mut Table {
        let tables = self
            .tables
            .entry(name.last().to_ascii_lowercase())
            .or_default();
        let at = Self::index(tables, name).unwrap_or_else(|| {
            tables.push(Table {
                schema: name.schema().map(str::to_ascii_lowercase),
                ..Table::default()
            });
            tables.len() - 1
        });
        &mut tables[at]
    }

    /// The next migration begins: its predecessors' tables are in use.
    pub fn next_migration(&mut self) {
        for table in self.tables.values_mut().flatten() {
            table.new = false;
        }
        self.transaction_ends();
    }

    fn transaction_ends(&mut self) {
        for table in self.tables.values_mut().flatten() {
            table.unchecked_now.clear();
        }
    }

    pub fn apply(&mut self, statement: &Statement) {
        match statement {
            Statement::Begin | Statement::End => self.transaction_ends(),
            Statement::CreateTable { table, columns, .. } => {
                // `IF NOT EXISTS` on a known table changes nothing.
                if self.table(table).is_some() {
                    return;
                }
                let created = self.table_mut(table);
                created.new = true;
                for column in columns {
                    created.set(column);
                }
            }
            Statement::DropTable(names) => {
                for name in names {
                    if let Some(found) = self.tables.get_mut(&name.last().to_ascii_lowercase())
                        && let Some(at) = Self::index(found, name)
                    {
                        found.remove(at);
                    }
                }
            }
            Statement::RenameTable(name) => {
                // The new name is not kept; what is said about it is
                // "not known", never something false.
                self.tables.remove(&name.last().to_ascii_lowercase());
            }
            Statement::AlterTable { table, actions, .. } => {
                let changed = self.table_mut(table);
                let mut renamed = false;
                for action in actions {
                    renamed |= *action == Action::RenameTable;
                    apply_action(changed, action);
                }
                if renamed {
                    self.tables.remove(&table.last().to_ascii_lowercase());
                }
            }
            _ => {}
        }
    }
}

fn apply_action(table: &mut Table, action: &Action) {
    if let Action::AddConstraint {
        name,
        not_valid: true,
        ..
    } = action
    {
        table.unchecked_now.insert(name.to_ascii_lowercase());
    }
    match action {
        Action::AddColumn(column) => table.set(column),
        Action::ChangeColumn { column, name, .. } => {
            let data_type = table.type_after(column);
            let known = table.columns.entry(name.to_ascii_lowercase()).or_default();
            if !data_type.is_empty() {
                known.data_type = data_type;
                known.identity = column.identity;
                known.names_set = column.names_set();
            }
            if column.not_null {
                known.nullable = Some(false);
            } else if known.nullable == Some(false) {
                // MySQL and SQL Server allow NULL again, the others keep it.
                known.nullable = None;
            }
        }
        Action::SetNotNull(name) => {
            if let Some(known) = table.columns.get_mut(&name.to_ascii_lowercase()) {
                known.nullable = Some(false);
            }
        }
        // Its columns become NOT NULL, and they are not kept.
        Action::AddConstraint {
            kind: ConstraintKind::PrimaryKey,
            ..
        } => {
            for known in table.columns.values_mut() {
                known.nullable = known.nullable.filter(|nullable| !nullable);
            }
        }
        Action::ConvertCharset => {
            table.default_collation = None;
            for known in table.columns.values_mut() {
                known.data_type = without_character_set(&known.data_type).to_string();
                known.names_set = false;
            }
        }
        // `DEFAULT CHARACTER SET` is one of these.
        Action::Unknown(_) => table.default_collation = None,
        Action::DropColumn(name) | Action::RenameColumn(name) => {
            table.columns.remove(&name.to_ascii_lowercase());
        }
        Action::AddConstraint {
            name,
            kind: ConstraintKind::Check(condition),
            not_valid,
            ..
        } => {
            if *not_valid {
                table
                    .pending_checks
                    .insert(name.to_ascii_lowercase(), condition.clone());
            } else {
                table.valid_checks.push(condition.clone());
            }
        }
        Action::ValidateConstraint(name) => {
            if let Some(condition) = table.pending_checks.remove(&name.to_ascii_lowercase()) {
                table.valid_checks.push(condition);
            }
        }
        _ => {}
    }
}

/// Views, routines and constraints of the baseline that name `table` (and
/// `column`, when given).
pub fn users_of(baseline: &Baseline, table: &str, column: Option<&str>) -> Vec<String> {
    use crate::mcp::ddl_impact::identifier_mentioned;
    let mut found = HashSet::new();
    for object in &baseline.objects {
        // A table's own definition always names it, and its indexes and
        // constraints go with it.
        if !matches!(
            object.kind.as_str(),
            "VIEW"
                | "MATERIALIZED VIEW"
                | "ROUTINE"
                | "PROCEDURE"
                | "FUNCTION"
                | "TRIGGER"
                | "PACKAGE"
                | "PACKAGE BODY"
        ) {
            continue;
        }
        let text = object.definition.join("\n");
        if identifier_mentioned(&text, table)
            && column.is_none_or(|column| identifier_mentioned(&text, column))
        {
            found.insert(if object.schema.is_empty() {
                object.name.clone()
            } else {
                format!("{}.{}", object.schema, object.name)
            });
        }
    }
    let mut found: Vec<String> = found.into_iter().collect();
    found.sort();
    found
}

#[cfg(test)]
mod tests {
    use super::super::statement::read;
    use super::*;
    use sqlly_lang::sqlmodel::DatabaseType;

    fn replay(sql: &str) -> Model {
        let mut model = Model::default();
        for found in read(DatabaseType::Postgres, sql) {
            model.apply(&found.statement);
        }
        model
    }

    fn name(parts: &[&str]) -> Name {
        Name(parts.iter().map(|p| p.to_string()).collect())
    }

    #[test]
    fn types_follow_the_migrations() {
        let model = replay(
            "CREATE TABLE app.t (id int, a text); ALTER TABLE t ALTER COLUMN a TYPE varchar(9); ALTER TABLE app.t DROP COLUMN id;",
        );
        let table = model.table(&name(&["app", "T"])).unwrap();
        assert_eq!(table.type_of("A"), Some("varchar(9)"));
        assert_eq!(table.type_of("id"), None);
    }

    #[test]
    fn a_name_two_schemas_share_is_not_guessed() {
        let model = replay("CREATE TABLE a.t (x int); CREATE TABLE b.t (x text);");
        assert!(model.table(&name(&["t"])).is_none());
        let b = model.table(&name(&["b", "t"])).unwrap();
        assert_eq!(b.type_of("x"), Some("text"));
    }

    #[test]
    fn a_new_table_is_not_its_namesake_in_another_schema() {
        let is_new = |sql: &str, parts: &[&str]| replay(sql).is_new(&name(parts));
        assert!(!is_new("CREATE TABLE tmp.t (x int);", &["t"]));
        assert!(!is_new("CREATE TEMP TABLE t (x int);", &["public", "t"]));
        assert!(!is_new("CREATE TABLE t (x int);", &["app", "t"]));
        assert!(is_new("CREATE TABLE t (x int);", &["T"]));
        assert!(is_new("CREATE TABLE app.t (x int);", &["app", "t"]));
        assert!(is_new("CREATE TABLE public.t (x int);", &["t"]));
    }

    #[test]
    fn only_a_validated_check_proves_not_null() {
        let add = "ALTER TABLE t ADD CONSTRAINT c CHECK (x IS NOT NULL) NOT VALID;";
        let t = name(&["t"]);
        assert!(!replay(add).table(&t).unwrap().proves_not_null("x"));
        let model = replay(&format!("{add} ALTER TABLE t VALIDATE CONSTRAINT c;"));
        assert!(model.table(&t).unwrap().proves_not_null("x"));
        assert!(!model.table(&t).unwrap().proves_not_null("y"));
    }
}
