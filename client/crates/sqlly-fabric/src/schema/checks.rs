//! Checks for keys a warehouse declares but does not enforce: duplicate and
//! NULL key values, and rows that point at a missing parent.
//!
//! <https://learn.microsoft.com/fabric/data-warehouse/table-constraints>

use serde::{Deserialize, Serialize};

use super::catalog::{Catalog, CatalogPart, ForeignKey, Key, Table};
use super::token::{quote, quote_pair};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CheckKind {
    /// Key values that occur more than once.
    DuplicateKey,
    /// Rows with a NULL in a primary key column.
    NullInKey,
    /// Rows whose foreign key has no parent row.
    OrphanedRows,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Check {
    pub kind: CheckKind,
    /// `schema.table`.
    pub table: String,
    pub key: String,
    pub columns: Vec<String>,
    /// Counts the bad rows: one row, one number.
    pub count_sql: String,
    /// Lists some of the bad rows, for a query tab.
    pub rows_sql: String,
}

/// Why a table or key is not checked.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum NotChecked {
    NoKeyDeclared,
    /// The referenced table is not in this warehouse.
    ParentMissing,
    /// The keys themselves, or the columns of this one, could not be read.
    KeysNotRead,
    ForeignKeysNotRead,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Skipped {
    pub table: String,
    pub key: String,
    pub why: NotChecked,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckPlan {
    pub checks: Vec<Check>,
    pub skipped: Vec<Skipped>,
}

impl CheckPlan {
    /// How many checks are missing although a key is, or may be, declared. A
    /// table without keys has nothing to check, so it does not count.
    pub fn could_not_run(&self) -> usize {
        self.skipped
            .iter()
            .filter(|s| s.why != NotChecked::NoKeyDeclared)
            .count()
    }
}

/// The outcome of one check.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Outcome {
    Waiting,
    Passed,
    /// This many bad rows (or repeated key values).
    Found(i64),
    Failed(String),
}

/// Reads the answer of a `count_sql`. No number is a failure, not a pass.
pub fn outcome(result: Result<Option<String>, String>) -> Outcome {
    match result {
        Err(e) => Outcome::Failed(e),
        Ok(cell) => match cell.as_deref().map(str::trim).map(str::parse::<i64>) {
            Some(Ok(0)) => Outcome::Passed,
            Some(Ok(n)) => Outcome::Found(n),
            _ => Outcome::Failed("no count returned".into()),
        },
    }
}

fn duplicate_check(t: &Table, k: &Key) -> Check {
    let name = quote_pair(&t.schema, &t.name);
    let columns: Vec<String> = k.columns.iter().map(|c| quote(c)).collect();
    let list = columns.join(", ");
    let groups = format!(
        "SELECT {list}, COUNT_BIG(*) AS copies\nFROM {name}\nGROUP BY {list}\nHAVING COUNT_BIG(*) > 1"
    );
    Check {
        kind: CheckKind::DuplicateKey,
        table: t.full_name(),
        key: k.name.clone(),
        columns: k.columns.clone(),
        count_sql: format!("SELECT COUNT_BIG(*) AS found FROM (\n{groups}\n) AS d;"),
        rows_sql: format!(
            "{}\nORDER BY copies DESC;",
            groups.replacen("SELECT ", "SELECT TOP (1000) ", 1)
        ),
    }
}

fn null_check(t: &Table, k: &Key) -> Option<Check> {
    let nullable: Vec<String> = k
        .columns
        .iter()
        .filter(|c| t.column(c).is_none_or(|c| c.nullable))
        .cloned()
        .collect();
    if nullable.is_empty() {
        return None;
    }
    let name = quote_pair(&t.schema, &t.name);
    let test: Vec<String> = nullable
        .iter()
        .map(|c| format!("{} IS NULL", quote(c)))
        .collect();
    let test = test.join(" OR ");
    Some(Check {
        kind: CheckKind::NullInKey,
        table: t.full_name(),
        key: k.name.clone(),
        columns: nullable,
        count_sql: format!("SELECT COUNT_BIG(*) AS found FROM {name} WHERE {test};"),
        rows_sql: format!("SELECT TOP (1000) * FROM {name} WHERE {test};"),
    })
}

fn orphan_check(t: &Table, f: &ForeignKey) -> Check {
    let child = quote_pair(&t.schema, &t.name);
    let parent = quote_pair(&f.ref_schema, &f.ref_table);
    let pairs: Vec<String> = f
        .columns
        .iter()
        .zip(&f.ref_columns)
        .map(|(c, p)| format!("p.{} = c.{}", quote(p), quote(c)))
        .collect();
    // A row with a NULL in the key refers to nothing, as in SQL Server.
    let present: Vec<String> = f
        .columns
        .iter()
        .map(|c| format!("c.{} IS NOT NULL", quote(c)))
        .collect();
    let body = format!(
        "FROM {child} AS c\nWHERE {}\nAND NOT EXISTS (SELECT 1 FROM {parent} AS p WHERE {})",
        present.join(" AND "),
        pairs.join(" AND ")
    );
    Check {
        kind: CheckKind::OrphanedRows,
        table: t.full_name(),
        key: f.name.clone(),
        columns: f.columns.clone(),
        count_sql: format!("SELECT COUNT_BIG(*) AS found\n{body};"),
        rows_sql: format!("SELECT TOP (1000) c.*\n{body};"),
    }
}

/// The foreign key with the parent columns it refers to: a script may leave
/// them out and mean the parent's primary key.
fn with_parent_columns(catalog: &Catalog, f: &ForeignKey) -> Option<ForeignKey> {
    let parent = catalog.table(&f.ref_schema, &f.ref_table)?;
    let mut f = f.clone();
    if f.ref_columns.is_empty() {
        f.ref_columns = parent.primary_key.as_ref()?.columns.clone();
    }
    (f.columns.len() == f.ref_columns.len() && f.is_known()).then_some(f)
}

/// What can be checked from the declared keys, and what cannot.
pub fn plan(catalog: &Catalog) -> CheckPlan {
    let mut out = CheckPlan::default();
    let keys_read = !catalog.is_unread(CatalogPart::Keys);
    let foreign_read = !catalog.is_unread(CatalogPart::ForeignKeys);
    for t in &catalog.tables {
        let mut skip = |key: &str, why| {
            out.skipped.push(Skipped {
                table: t.full_name(),
                key: key.to_string(),
                why,
            });
        };
        if !keys_read {
            skip("", NotChecked::KeysNotRead);
        } else if t.primary_key.is_none() && t.uniques.is_empty() {
            skip("", NotChecked::NoKeyDeclared);
        }
        if !foreign_read {
            skip("", NotChecked::ForeignKeysNotRead);
        }
        for k in t.primary_key.iter().chain(&t.uniques) {
            if !k.is_known() {
                skip(&k.name, NotChecked::KeysNotRead);
            }
        }
        let mut foreign = Vec::new();
        for f in &t.foreign_keys {
            if !f.is_known() {
                skip(&f.name, NotChecked::ForeignKeysNotRead);
            } else if let Some(f) = with_parent_columns(catalog, f) {
                foreign.push(f);
            } else {
                skip(&f.name, NotChecked::ParentMissing);
            }
        }
        for k in t.primary_key.iter().chain(&t.uniques) {
            if k.is_known() {
                out.checks.push(duplicate_check(t, k));
            }
        }
        let primary = t.primary_key.iter().filter(|k| k.is_known());
        out.checks.extend(primary.filter_map(|k| null_check(t, k)));
        out.checks
            .extend(foreign.iter().map(|f| orphan_check(t, f)));
    }
    out
}

/// All checks as one script for a query tab.
pub fn script(plan: &CheckPlan) -> String {
    let mut out = String::from("-- Each query counts bad rows. 0 means the check passed.\n");
    for c in &plan.checks {
        out.push_str(&format!(
            "-- {:?}: {} ({})\n{}\n\n",
            c.kind,
            super::token::comment(&c.table),
            super::token::comment(&c.columns.join(", ")),
            c.count_sql
        ));
    }
    for s in &plan.skipped {
        out.push_str(&format!(
            "-- NOT CHECKED: {} {} ({:?})\n",
            super::token::comment(&s.table),
            super::token::comment(&s.key),
            s.why
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::super::parse::parse_script;
    use super::*;

    const SQL: &str =
        "CREATE TABLE a (x int, y int); CREATE TABLE b (x int NOT NULL); CREATE TABLE c (z int);
        ALTER TABLE a ADD CONSTRAINT PK_a PRIMARY KEY NONCLUSTERED (x) NOT ENFORCED;
        ALTER TABLE b ADD CONSTRAINT UQ_b UNIQUE NONCLUSTERED (x) NOT ENFORCED;
        ALTER TABLE b ADD CONSTRAINT FK_a FOREIGN KEY (x) REFERENCES a (x) NOT ENFORCED;
        ALTER TABLE b ADD CONSTRAINT FK_z FOREIGN KEY (x) REFERENCES gone (x) NOT ENFORCED;";

    #[test]
    fn declared_keys_are_checked_and_the_rest_is_listed() {
        let p = plan(&parse_script(SQL).catalog);
        let kinds: Vec<CheckKind> = p.checks.iter().map(|c| c.kind).collect();
        assert_eq!(
            kinds,
            [
                CheckKind::DuplicateKey,
                CheckKind::NullInKey,
                CheckKind::DuplicateKey,
                CheckKind::OrphanedRows
            ]
        );
        let skipped: Vec<(&str, NotChecked)> = p
            .skipped
            .iter()
            .map(|s| (s.table.as_str(), s.why))
            .collect();
        assert_eq!(
            skipped,
            [
                ("dbo.b", NotChecked::ParentMissing),
                ("dbo.c", NotChecked::NoKeyDeclared)
            ]
        );
    }

    #[test]
    fn unread_keys_are_not_no_keys() {
        let mut c = parse_script("CREATE TABLE a (x int)").catalog;
        c.apply(CatalogPart::Keys, Err("denied".into()));
        assert_eq!(plan(&c).skipped[0].why, NotChecked::KeysNotRead);
    }

    #[test]
    fn a_key_without_columns_is_listed_as_not_checked() {
        let mut c = parse_script(SQL).catalog;
        c.tables[0].primary_key.as_mut().unwrap().columns.clear();
        c.tables[1].foreign_keys[0].columns = vec![String::new()];
        let p = plan(&c);
        let why: Vec<(&str, NotChecked)> =
            p.skipped.iter().map(|s| (s.key.as_str(), s.why)).collect();
        assert!(why.contains(&("PK_a", NotChecked::KeysNotRead)), "{why:?}");
        assert!(
            why.contains(&("FK_a", NotChecked::ForeignKeysNotRead)),
            "{why:?}"
        );
        assert_eq!(p.could_not_run(), 3, "FK_z has no parent");
        assert!(script(&p).contains("-- NOT CHECKED: dbo.a PK_a"));
    }

    #[test]
    fn a_foreign_key_without_parent_columns_uses_the_primary_key() {
        let c = parse_script(
            "CREATE TABLE a (id int PRIMARY KEY); CREATE TABLE b (a_id int REFERENCES a);",
        )
        .catalog;
        let p = plan(&c);
        let orphan = p.checks.iter().find(|c| c.kind == CheckKind::OrphanedRows);
        assert!(orphan.unwrap().count_sql.contains("p.[id] = c.[a_id]"));
    }

    #[test]
    fn only_a_zero_passes() {
        assert_eq!(outcome(Ok(Some("0".into()))), Outcome::Passed);
        assert_eq!(outcome(Ok(Some("3".into()))), Outcome::Found(3));
        assert!(matches!(outcome(Ok(None)), Outcome::Failed(_)));
        assert!(matches!(outcome(Err("x".into())), Outcome::Failed(_)));
    }

    #[test]
    fn checks_only_read() {
        for c in plan(&parse_script(SQL).catalog).checks {
            assert!(c.count_sql.starts_with("SELECT") && c.rows_sql.starts_with("SELECT"));
        }
    }
}
