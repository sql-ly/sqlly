//! Differences between two warehouses and what applying each one does to the
//! target. The rules are the published `ALTER TABLE` rules of a warehouse:
//! a change outside them needs a rebuilt table, which is never called safe.
//!
//! <https://learn.microsoft.com/sql/t-sql/statements/alter-table-transact-sql?view=fabric>
//! <https://learn.microsoft.com/fabric/data-warehouse/deployment-configurations>

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::catalog::{
    Catalog, CatalogPart, Column, ForeignKey, Module, ModuleKind, SqlType, Table,
};
use super::depends::{dependencies, module_order};
use super::script::{
    add_foreign_key, add_key, column_list, common_collation, create_table, gap_comments,
    key_statements, module_script, module_text, typed,
};
use super::token::{comment, literal, quote, quote_pair, tokens};

/// What applying a change does, worst first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Effect {
    /// Rows or values in the target are gone.
    LosesData,
    /// The table is copied to a new one: its history, statistics and
    /// identity state are not kept.
    RebuildsTable,
    /// Something that uses the object can stop working.
    CanBreakCallers,
    /// Changes only the description of the data.
    ChangesDefinition,
    /// Adds something; nothing that exists changes.
    AddsOnly,
}

/// What Git sync and deployment pipelines do with the change under their
/// default options.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum GitSync {
    Applies,
    /// `BlockOnPossibleDataLoss` stops the deployment.
    BlockedByDataLoss,
    /// `AllowTableRecreation` is off, so the deployment fails.
    BlockedByRebuild,
    /// `DropObjectsNotInSource` is off: the object stays, and the deployment
    /// still reports success.
    LeavesObject,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum What {
    TableMissing,
    TableExtra,
    ColumnAdded,
    ColumnRemoved,
    TypeWidened,
    TypeChanged,
    NullabilityChanged,
    IdentityChanged,
    CollationChanged,
    ClusteringChanged,
    KeyAdded,
    KeyRemoved,
    ModuleMissing,
    ModuleExtra,
    ModuleChanged,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Change {
    /// `schema.name` of the table or module.
    pub object: String,
    /// Column or key, when the change is about one.
    pub part: String,
    pub what: What,
    pub source: String,
    pub target: String,
    pub effect: Effect,
    pub git: GitSync,
    /// Run these on the target. Empty when the table's rebuild covers it.
    pub statements: Vec<String>,
}

/// Whether `ALTER COLUMN` can change `from` to `to` in place. Only the
/// documented widenings; everything else is a rebuild.
pub fn widens(from: &SqlType, to: &SqlType) -> bool {
    let (p, s) = (
        i32::from(to.precision.unwrap_or(18)),
        i32::from(to.scale.unwrap_or(0)),
    );
    let grows = |digits: i32| {
        let k1 = p - digits;
        k1 >= s && s >= 0
    };
    let longer = || match (from.length, to.length) {
        (Some(a), Some(b)) => a > 0 && b > a,
        _ => false,
    };
    match (from.name.as_str(), to.name.as_str()) {
        ("smallint", "int" | "bigint") | ("int", "bigint") => true,
        ("smallint" | "int", "float") | ("real", "float") => to.precision.is_none_or(|p| p > 24),
        ("smallint" | "int", "decimal" | "numeric") => grows(10),
        ("decimal" | "numeric", "decimal" | "numeric") => {
            let from_p = i32::from(from.precision.unwrap_or(18));
            let from_s = i32::from(from.scale.unwrap_or(0));
            let (k1, k2) = (p - from_p, s - from_s);
            k1 >= k2 && k2 >= 0
        }
        ("datetime2", "datetime2") => to.scale > from.scale,
        ("char" | "varchar", "varchar" | "char") | ("varbinary", "varbinary") => longer(),
        _ => false,
    }
}

/// Whether a conversion can drop part of a value.
fn can_lose_values(from: &SqlType, to: &SqlType) -> bool {
    let whole = |t: &SqlType| match t.name.as_str() {
        "bit" => Some(1),
        "smallint" => Some(5),
        "int" => Some(10),
        "bigint" => Some(19),
        _ => None,
    };
    match (whole(from), whole(to)) {
        (Some(a), Some(b)) => b < a,
        _ if from.name == to.name && from.is_max() => !to.is_max(),
        _ if from.name == to.name && to.is_max() => false,
        _ => !widens(from, to),
    }
}

/// The same type under its different spellings.
fn canonical(ty: &SqlType) -> SqlType {
    let mut ty = ty.clone();
    match ty.name.as_str() {
        "numeric" | "dec" => ty.name = "decimal".into(),
        "integer" => ty.name = "int".into(),
        "float" => {
            if ty.precision.is_some_and(|p| p <= 24) {
                ty.name = "real".into();
            }
            ty.precision = None;
        }
        "char" | "varchar" | "varbinary" if ty.length.is_none() => ty.length = Some(1),
        // Left out, it means 7 in SQL Server; a warehouse refuses that. It
        // must not look narrower than a precision that is given.
        "datetime2" | "time" if ty.scale.is_none() => ty.scale = Some(7),
        _ => {}
    }
    if ty.name == "decimal" {
        ty.precision = ty.precision.or(Some(18));
        ty.scale = ty.scale.or(Some(0));
    }
    ty
}

/// Whether names that differ only in letter case are the same object. The
/// collation of the target decides; the default one of a warehouse keeps
/// `Sale` and `sale` apart.
#[derive(Clone, Copy)]
struct Names {
    case_sensitive: bool,
}

impl Names {
    fn of(source: &Catalog, target: &Catalog) -> Self {
        let collation = common_collation(target).or_else(|| common_collation(source));
        Self {
            case_sensitive: !collation.is_some_and(|c| c.to_ascii_uppercase().contains("_CI_")),
        }
    }

    fn same(self, a: &str, b: &str) -> bool {
        a == b || (!self.case_sensitive && a.eq_ignore_ascii_case(b))
    }

    fn same_list(self, a: &[String], b: &[String]) -> bool {
        a.len() == b.len() && a.iter().zip(b).all(|(a, b)| self.same(a, b))
    }

    fn table<'a>(self, catalog: &'a Catalog, schema: &str, name: &str) -> Option<&'a Table> {
        catalog
            .table(schema, name)
            .filter(|t| self.same(&t.schema, schema) && self.same(&t.name, name))
    }

    fn column<'a>(self, table: &'a Table, name: &str) -> Option<&'a Column> {
        table.column(name).filter(|c| self.same(&c.name, name))
    }
}

/// Everything a table comparison needs beside the two tables.
#[derive(Clone, Copy)]
struct Sides<'a> {
    source: &'a Catalog,
    target: &'a Catalog,
    names: Names,
    /// The target's own collation; empty when it is not known, so a column's
    /// collation is then always written out.
    own: &'a str,
}

impl Sides<'_> {
    fn read(&self, part: CatalogPart) -> bool {
        !self.source.is_unread(part) && !self.target.is_unread(part)
    }
}

/// Words whose letter case never matters. A word missing here is only
/// reported as a difference too many.
const KEYWORDS: &[&str] = &[
    "add",
    "all",
    "alter",
    "and",
    "any",
    "apply",
    "as",
    "asc",
    "avg",
    "begin",
    "between",
    "bigint",
    "bit",
    "break",
    "by",
    "case",
    "cast",
    "catch",
    "char",
    "coalesce",
    "commit",
    "concat",
    "continue",
    "convert",
    "count",
    "count_big",
    "create",
    "cross",
    "current_timestamp",
    "date",
    "dateadd",
    "datediff",
    "datetime2",
    "day",
    "decimal",
    "declare",
    "delete",
    "dense_rank",
    "desc",
    "distinct",
    "drop",
    "else",
    "end",
    "except",
    "exec",
    "execute",
    "exists",
    "fetch",
    "first_value",
    "float",
    "following",
    "for",
    "from",
    "full",
    "function",
    "getdate",
    "go",
    "group",
    "having",
    "if",
    "iif",
    "in",
    "inner",
    "insert",
    "int",
    "intersect",
    "into",
    "is",
    "isnull",
    "join",
    "lag",
    "last_value",
    "lead",
    "left",
    "len",
    "like",
    "lower",
    "ltrim",
    "max",
    "merge",
    "min",
    "month",
    "next",
    "nocount",
    "not",
    "null",
    "nullif",
    "numeric",
    "off",
    "offset",
    "on",
    "only",
    "option",
    "or",
    "order",
    "outer",
    "output",
    "over",
    "partition",
    "preceding",
    "print",
    "proc",
    "procedure",
    "range",
    "rank",
    "real",
    "replace",
    "return",
    "returns",
    "right",
    "rollback",
    "round",
    "row",
    "row_number",
    "rows",
    "rtrim",
    "schemabinding",
    "select",
    "set",
    "smallint",
    "string_agg",
    "substring",
    "sum",
    "sysutcdatetime",
    "table",
    "then",
    "throw",
    "time",
    "top",
    "tran",
    "transaction",
    "trim",
    "truncate",
    "try",
    "try_cast",
    "unbounded",
    "union",
    "uniqueidentifier",
    "update",
    "upper",
    "using",
    "values",
    "varbinary",
    "varchar",
    "view",
    "when",
    "where",
    "while",
    "with",
    "year",
];

fn describe(column: &Column) -> String {
    format!(
        "{}{} {}",
        column.ty.render(),
        if column.identity { " IDENTITY" } else { "" },
        if column.nullable { "NULL" } else { "NOT NULL" }
    )
}

/// A definition without the differences that change nothing: comments,
/// spacing, letter case of keywords (of names too, where the warehouse does
/// not tell them apart) and `CREATE OR ALTER`.
fn normal(definition: &str, names: Names) -> Vec<String> {
    let mut words: Vec<String> = tokens(definition)
        .into_iter()
        .map(|t| match t.kind {
            super::token::Kind::Word | super::token::Kind::Quoted => {
                let lower = t.text.to_lowercase();
                let keyword =
                    t.kind == super::token::Kind::Word && KEYWORDS.contains(&lower.as_str());
                if keyword || !names.case_sensitive {
                    lower
                } else {
                    t.text
                }
            }
            super::token::Kind::Str => format!("'{}'", t.text),
            _ => t.text,
        })
        .collect();
    if words.len() > 2 && words[0] == "create" && words[1] == "or" && words[2] == "alter" {
        words.drain(1..3);
    }
    if words.get(1).is_some_and(|w| w == "proc") {
        words[1] = "procedure".into();
    }
    while words.last().is_some_and(|w| w == ";") {
        words.pop();
    }
    words
}

/// The changes that make `target` like `source`, worst effect first.
/// Parts that were not read on either side are not compared.
pub fn compare(source: &Catalog, target: &Catalog) -> Vec<Change> {
    let mut out = Vec::new();
    let own = common_collation(target).unwrap_or_default();
    let names = Names::of(source, target);
    let sides = Sides {
        source,
        target,
        names,
        own: &own,
    };
    if sides.read(CatalogPart::Columns) {
        for t in &source.tables {
            match names.table(target, &t.schema, &t.name) {
                Some(old) => compare_table(t, old, sides, &mut out),
                None => {
                    let mut statements = vec![create_table(t, Some(&own))];
                    statements.extend(key_statements(t));
                    out.push(Change {
                        object: t.full_name(),
                        part: String::new(),
                        what: What::TableMissing,
                        source: "TABLE".into(),
                        target: String::new(),
                        effect: Effect::AddsOnly,
                        git: GitSync::Applies,
                        statements,
                    });
                    for f in &t.foreign_keys {
                        out.push(foreign_key_added(t, f));
                    }
                }
            }
        }
        for t in &target.tables {
            if names.table(source, &t.schema, &t.name).is_none() {
                out.push(Change {
                    object: t.full_name(),
                    part: String::new(),
                    what: What::TableExtra,
                    source: String::new(),
                    target: "TABLE".into(),
                    effect: Effect::LosesData,
                    git: GitSync::LeavesObject,
                    statements: vec![format!("DROP TABLE {};", quote_pair(&t.schema, &t.name))],
                });
            }
        }
    }
    if sides.read(CatalogPart::Modules) {
        compare_modules(source, target, names, &mut out);
    }
    out.sort_by_key(|c| c.effect);
    out
}

fn foreign_key_added(t: &Table, f: &ForeignKey) -> Change {
    Change {
        object: t.full_name(),
        part: f.name.clone(),
        what: What::KeyAdded,
        source: format!(
            "FOREIGN KEY ({}) REFERENCES {}.{}",
            f.columns.join(", "),
            f.ref_schema,
            f.ref_table
        ),
        target: String::new(),
        effect: Effect::ChangesDefinition,
        git: GitSync::Applies,
        statements: vec![add_foreign_key(t, f)],
    }
}

fn compare_table(new: &Table, old: &Table, sides: Sides<'_>, out: &mut Vec<Change>) {
    let names = sides.names;
    let table = quote_pair(&old.schema, &old.name);
    let change =
        |part: &str, what, source: String, target: String, effect, git, statements| Change {
            object: old.full_name(),
            part: part.to_string(),
            what,
            source,
            target,
            effect,
            git,
            statements,
        };
    let mut rebuild: Vec<Change> = Vec::new();
    let mut plain: Vec<Change> = Vec::new();
    for c in &new.columns {
        let Some(was) = names.column(old, &c.name) else {
            if c.nullable && !c.identity {
                plain.push(change(
                    &c.name,
                    What::ColumnAdded,
                    describe(c),
                    String::new(),
                    Effect::AddsOnly,
                    GitSync::Applies,
                    vec![format!(
                        "ALTER TABLE {table} ADD {} {} NULL;",
                        quote(&c.name),
                        typed(c, Some(sides.own))
                    )],
                ));
            } else {
                // ADD takes only nullable columns.
                rebuild.push(change(
                    &c.name,
                    What::ColumnAdded,
                    describe(c),
                    String::new(),
                    Effect::RebuildsTable,
                    GitSync::BlockedByRebuild,
                    Vec::new(),
                ));
            }
            continue;
        };
        let (from, to) = (canonical(&was.ty), canonical(&c.ty));
        let clustered = old.cluster_by.iter().any(|n| names.same(n, &c.name));
        if from != to {
            if widens(&from, &to) && !clustered && !was.identity {
                // Another kind of type gives other results: `int` divides
                // whole, `char` pads with spaces.
                let whole = |t: &SqlType| matches!(t.name.as_str(), "smallint" | "int" | "bigint");
                let effect = if from.name == to.name || (whole(&from) && whole(&to)) {
                    Effect::ChangesDefinition
                } else {
                    Effect::CanBreakCallers
                };
                plain.push(change(
                    &c.name,
                    What::TypeWidened,
                    c.ty.render(),
                    was.ty.render(),
                    effect,
                    GitSync::Applies,
                    vec![format!(
                        "ALTER TABLE {table} ALTER COLUMN {} {} {};",
                        quote(&was.name),
                        typed(&with_collation(c, was), Some(sides.own)),
                        if was.nullable { "NULL" } else { "NOT NULL" }
                    )],
                ));
            } else {
                let loses = can_lose_values(&from, &to);
                rebuild.push(change(
                    &c.name,
                    What::TypeChanged,
                    c.ty.render(),
                    was.ty.render(),
                    if loses {
                        Effect::LosesData
                    } else {
                        Effect::RebuildsTable
                    },
                    if loses {
                        GitSync::BlockedByDataLoss
                    } else {
                        GitSync::BlockedByRebuild
                    },
                    Vec::new(),
                ));
            }
        }
        let mut needs_rebuild = |what, source: String, target: String| {
            rebuild.push(change(
                &c.name,
                what,
                source,
                target,
                Effect::RebuildsTable,
                GitSync::BlockedByRebuild,
                Vec::new(),
            ));
        };
        if was.nullable != c.nullable {
            needs_rebuild(What::NullabilityChanged, describe(c), describe(was));
        }
        if was.identity != c.identity {
            needs_rebuild(What::IdentityChanged, describe(c), describe(was));
        }
        if let (Some(a), Some(b)) = (&c.collation, &was.collation)
            && !a.eq_ignore_ascii_case(b)
        {
            needs_rebuild(What::CollationChanged, a.clone(), b.clone());
        }
    }
    for c in &old.columns {
        if names.column(new, &c.name).is_none() {
            plain.push(change(
                &c.name,
                What::ColumnRemoved,
                String::new(),
                describe(c),
                Effect::LosesData,
                GitSync::BlockedByDataLoss,
                vec![format!(
                    "ALTER TABLE {table} DROP COLUMN {};",
                    quote(&c.name)
                )],
            ));
        }
    }
    if sides.read(CatalogPart::Clustering) && !names.same_list(&new.cluster_by, &old.cluster_by) {
        rebuild.push(change(
            "",
            What::ClusteringChanged,
            new.cluster_by.join(", "),
            old.cluster_by.join(", "),
            Effect::RebuildsTable,
            GitSync::BlockedByRebuild,
            Vec::new(),
        ));
    }
    if sides.read(CatalogPart::Keys) {
        compare_keys(new, old, names, &mut plain);
    }
    if sides.read(CatalogPart::ForeignKeys) {
        compare_foreign_keys(new, old, names, &mut plain);
    }
    if rebuild.is_empty() {
        out.append(&mut plain);
        return;
    }
    // One rebuild carries every other change of the table with it. The script
    // hangs on the worst change, so it appears once.
    for c in &mut plain {
        c.statements.clear();
    }
    let mut all: Vec<Change> = rebuild.into_iter().chain(plain).collect();
    all.sort_by_key(|c| c.effect);
    if let Some(first) = all.first_mut() {
        first.statements = rebuild_script(new, old, sides);
    }
    out.append(&mut all);
}

/// The column with the collation it has now, when the source gives none.
fn with_collation(column: &Column, was: &Column) -> Column {
    let mut column = column.clone();
    if column.collation.is_none() {
        column.collation.clone_from(&was.collation);
    }
    column
}

/// `name` with a suffix, within 128 characters and free on both sides.
fn free_name(sides: Sides<'_>, schema: &str, name: &str, suffix: &str) -> String {
    let taken = |n: &str| sides.target.has_object(schema, n) || sides.source.has_object(schema, n);
    let mut end = suffix.to_string();
    let mut n = 2;
    loop {
        let room = 128 - end.chars().count();
        let candidate: String = name.chars().take(room).chain(end.chars()).collect();
        if !taken(&candidate) {
            return candidate;
        }
        end = format!("{suffix}{n}");
        n += 1;
    }
}

/// `DROP` and `ADD` for the foreign keys of other tables that refer to this
/// one. They follow a renamed table, so without this they would go on
/// pointing at the old copy.
fn inbound_keys(new: &Table, old: &Table, sides: Sides<'_>) -> (Vec<String>, Vec<String>) {
    let names = sides.names;
    let (mut drops, mut adds) = (Vec::new(), Vec::new());
    let refers = |f: &ForeignKey| {
        names.same(&f.ref_schema, &new.schema) && names.same(&f.ref_table, &new.name)
    };
    let from_target = sides.source.is_unread(CatalogPart::ForeignKeys);
    let of_source = sides.source.tables.iter().filter(|_| !from_target);
    // A table the source does not have can still refer to this one.
    let of_target = sides
        .target
        .tables
        .iter()
        .filter(|t| from_target || names.table(sides.source, &t.schema, &t.name).is_none());
    for t in of_source.chain(of_target) {
        let Some(child) = names.table(sides.target, &t.schema, &t.name) else {
            continue;
        };
        if std::ptr::eq(child, old) {
            continue;
        }
        for f in t.foreign_keys.iter().filter(|f| f.is_known() && refers(f)) {
            // The same key can have another name in the target.
            let has = child
                .foreign_keys
                .iter()
                .find(|o| same_foreign_key(f, o, names));
            let mut f = f.clone();
            if let Some(has) = has {
                f.name.clone_from(&has.name);
            }
            drops.push(drop_constraint(child, &f.name));
            adds.push(add_foreign_key(child, &f));
        }
    }
    (drops, adds)
}

/// Copies the table into the new shape, then swaps the two by name in one
/// transaction, which a warehouse documents for `sp_rename` and constraints:
/// <https://learn.microsoft.com/fabric/data-warehouse/transactions>. The swap
/// stays commented out until the copy has been checked, and the old table
/// stays under another name until someone drops it.
fn rebuild_script(new: &Table, old: &Table, sides: Sides<'_>) -> Vec<String> {
    let names = sides.names;
    let mut copy = new.clone();
    copy.schema.clone_from(&old.schema);
    copy.name = free_name(sides, &old.schema, &old.name, "__sqlly_new");
    let kept = free_name(sides, &old.schema, &old.name, "__sqlly_old");
    let old_name = quote_pair(&old.schema, &old.name);
    let new_name = quote_pair(&copy.schema, &copy.name);
    let mut listed = Vec::new();
    let mut values = Vec::new();
    let mut changed = Vec::new();
    let mut notes = vec![
        format!(
            "-- Stop everything that writes to {} first. Rows written after the copy starts are not in the new table.",
            comment(&old_name)
        ),
        "-- Grants, denies, row-level security and column masks do not come along. Script them first, or the new table can show data the old one hid.".to_string(),
    ];
    for part in [
        CatalogPart::Keys,
        CatalogPart::ForeignKeys,
        CatalogPart::Clustering,
    ] {
        if !sides.read(part) {
            notes.push(format!(
                "-- WARNING: {} could not be read in full on one side. Check them on the new table before the swap.",
                part.label()
            ));
        }
    }
    // What the source did not show is kept as it is, not removed.
    if sides.source.is_unread(CatalogPart::Keys) {
        copy.primary_key.clone_from(&old.primary_key);
        copy.uniques.clone_from(&old.uniques);
    }
    if sides.source.is_unread(CatalogPart::ForeignKeys) {
        copy.foreign_keys.clone_from(&old.foreign_keys);
    }
    if sides.source.is_unread(CatalogPart::Clustering) {
        copy.cluster_by.clone_from(&old.cluster_by);
    }
    for c in &mut copy.columns {
        let Some(was) = names.column(old, &c.name) else {
            if !c.nullable && !c.identity {
                notes.push(format!(
                    "-- {} is new and NOT NULL: add it to both lists below with a value.",
                    comment(&quote(&c.name))
                ));
            }
            continue;
        };
        *c = with_collation(c, was);
        listed.push(c.name.clone());
        let name = quote(&was.name);
        let (from, to) = (canonical(&was.ty), canonical(&c.ty));
        if from == to {
            values.push(name);
        } else {
            let ty = c.ty.render();
            values.push(format!("CAST({name} AS {ty})"));
            if can_lose_values(&from, &to) {
                notes.push(format!(
                    "-- {} goes from {} to {ty}. A value that does not fit is cut or rounded without an error, or stops the copy.",
                    comment(&name),
                    was.ty.render()
                ));
                changed.push(format!(
                    "SUM(CASE WHEN {name} IS NULL OR TRY_CAST(TRY_CAST({name} AS {ty}) AS {}) = {name} THEN 0 ELSE 1 END) AS {name}",
                    was.ty.render()
                ));
            }
        }
        if was.nullable && !c.nullable {
            notes.push(format!(
                "-- {} becomes NOT NULL: the copy fails if it holds a NULL.",
                comment(&quote(&c.name))
            ));
        }
    }
    for c in &old.columns {
        if names.column(new, &c.name).is_none() {
            notes.push(format!(
                "-- {} is not in the source: its values are not copied.",
                comment(&quote(&c.name))
            ));
        }
    }
    let identity = copy
        .columns
        .iter()
        .any(|c| c.identity && names.column(old, &c.name).is_some());
    let mut out = vec![format!(
        "-- REBUILD of {}: every row is copied. Time travel history and statistics of the old table are not kept.",
        comment(&old_name)
    )];
    out.append(&mut notes);
    // Without this a second run would add every row again.
    out.push(format!(
        "IF OBJECT_ID({}) IS NOT NULL\nBEGIN;\n    THROW 50000, 'A table from an earlier rebuild is still there. Nothing was copied.', 1;\nEND;",
        literal(&new_name)
    ));
    out.push(create_table(&copy, Some(sides.own)));
    if identity {
        out.push(format!("SET IDENTITY_INSERT {new_name} ON;"));
    }
    out.push(format!(
        "INSERT INTO {new_name} ({})\nSELECT {}\nFROM {old_name};",
        column_list(&listed),
        values.join(", ")
    ));
    if identity {
        out.push(format!(
            "SET IDENTITY_INSERT {new_name} OFF;\nDBCC CHECKIDENT ({}, RESEED);",
            literal(&new_name)
        ));
    }
    out.push(format!(
        "SELECT (SELECT COUNT_BIG(*) FROM {old_name}) AS old_rows, (SELECT COUNT_BIG(*) FROM {new_name}) AS new_rows;"
    ));
    if !changed.is_empty() {
        out.push(format!(
            "-- Rows whose value changes, for each column that can lose something:\nSELECT {}\nFROM {old_name};",
            changed.join(",\n    ")
        ));
    }
    out.push(
        "-- The row counts must be equal. Then remove the comment marks to swap the tables, all in one run."
            .to_string(),
    );
    let mut named = copy.clone();
    named.name.clone_from(&old.name);
    let (inbound_drops, inbound_adds) = inbound_keys(new, old, sides);
    let mut swap = vec![
        "BEGIN TRY".to_string(),
        "BEGIN TRANSACTION;".to_string(),
        format!(
            "IF (SELECT COUNT_BIG(*) FROM {old_name}) <> (SELECT COUNT_BIG(*) FROM {new_name}) BEGIN; THROW 50000, 'The row counts differ. Nothing was swapped.', 1; END;"
        ),
    ];
    swap.extend(inbound_drops);
    // Constraint names are unique in a schema, so the old table gives them up.
    swap.extend(
        old.foreign_keys
            .iter()
            .map(|f| &f.name)
            .chain(old.primary_key.iter().chain(&old.uniques).map(|k| &k.name))
            .map(|name| drop_constraint(old, name)),
    );
    for (from, to) in [(&old_name, &kept), (&new_name, &old.name)] {
        swap.push(format!(
            "EXEC sp_rename {}, {}, 'OBJECT';",
            literal(from),
            literal(to)
        ));
    }
    swap.extend(key_statements(&named));
    swap.extend(
        named
            .foreign_keys
            .iter()
            .map(|f| add_foreign_key(&named, f)),
    );
    swap.extend(inbound_adds);
    let end = [
        "COMMIT TRANSACTION;",
        "END TRY",
        "BEGIN CATCH",
        "IF @@TRANCOUNT > 0 ROLLBACK TRANSACTION;",
        "THROW;",
        "END CATCH;",
    ];
    swap.extend(end.map(str::to_string));
    out.extend(swap.into_iter().map(|s| format!("-- {}", comment(&s))));
    out.push(format!(
        "-- The old rows stay in {0}. When nothing needs them any more: DROP TABLE {0};",
        comment(&quote_pair(&old.schema, &kept))
    ));
    out
}

fn compare_keys(new: &Table, old: &Table, names: Names, out: &mut Vec<Change>) {
    let keys = |t: &Table| -> Vec<(bool, super::catalog::Key)> {
        t.primary_key
            .iter()
            .map(|k| (true, k.clone()))
            .chain(t.uniques.iter().map(|k| (false, k.clone())))
            .collect()
    };
    let word = |primary: bool, columns: &[String]| {
        format!(
            "{} ({})",
            if primary { "PRIMARY KEY" } else { "UNIQUE" },
            columns.join(", ")
        )
    };
    let (new_keys, old_keys) = (keys(new), keys(old));
    // A key without its columns cannot be told from a removed one. The
    // script names it at the top instead.
    if new_keys.iter().chain(&old_keys).any(|(_, k)| !k.is_known()) {
        return;
    }
    let has = |list: &[(bool, super::catalog::Key)], primary: bool, columns: &[String]| {
        list.iter()
            .any(|(p, k)| *p == primary && names.same_list(&k.columns, columns))
    };
    // Drops first: a table takes one primary key.
    for (primary, k) in &old_keys {
        if !has(&new_keys, *primary, &k.columns) {
            out.push(Change {
                object: old.full_name(),
                part: k.name.clone(),
                what: What::KeyRemoved,
                source: String::new(),
                target: word(*primary, &k.columns),
                effect: Effect::ChangesDefinition,
                git: GitSync::Applies,
                statements: vec![drop_constraint(old, &k.name)],
            });
        }
    }
    for (primary, k) in &new_keys {
        if !has(&old_keys, *primary, &k.columns) {
            out.push(Change {
                object: old.full_name(),
                part: k.name.clone(),
                what: What::KeyAdded,
                source: word(*primary, &k.columns),
                target: String::new(),
                effect: Effect::ChangesDefinition,
                git: GitSync::Applies,
                statements: vec![add_key(old, k, *primary)],
            });
        }
    }
}

fn drop_constraint(table: &Table, name: &str) -> String {
    format!(
        "ALTER TABLE {} DROP CONSTRAINT {};",
        quote_pair(&table.schema, &table.name),
        quote(name)
    )
}

fn same_foreign_key(a: &ForeignKey, b: &ForeignKey, names: Names) -> bool {
    names.same_list(&a.columns, &b.columns)
        && names.same(&a.ref_schema, &b.ref_schema)
        && names.same(&a.ref_table, &b.ref_table)
        && (a.ref_columns.is_empty()
            || b.ref_columns.is_empty()
            || names.same_list(&a.ref_columns, &b.ref_columns))
}

fn compare_foreign_keys(new: &Table, old: &Table, names: Names, out: &mut Vec<Change>) {
    let equal = |a: &ForeignKey, b: &ForeignKey| same_foreign_key(a, b, names);
    let mut all = new.foreign_keys.iter().chain(&old.foreign_keys);
    if all.any(|f| !f.is_known()) {
        return;
    }
    for f in &old.foreign_keys {
        if !new.foreign_keys.iter().any(|n| equal(n, f)) {
            out.push(Change {
                object: old.full_name(),
                part: f.name.clone(),
                what: What::KeyRemoved,
                source: String::new(),
                target: format!("FOREIGN KEY ({})", f.columns.join(", ")),
                effect: Effect::ChangesDefinition,
                git: GitSync::Applies,
                statements: vec![drop_constraint(old, &f.name)],
            });
        }
    }
    for f in &new.foreign_keys {
        if !old.foreign_keys.iter().any(|o| equal(f, o)) {
            out.push(foreign_key_added(old, f));
        }
    }
}

fn compare_modules(source: &Catalog, target: &Catalog, names: Names, out: &mut Vec<Change>) {
    let find = |catalog: &Catalog, m: &Module| -> Option<usize> {
        let position = |exact: bool| {
            catalog.modules.iter().position(|o| {
                let hit = if exact {
                    o.schema == m.schema && o.name == m.name
                } else {
                    names.same(&o.schema, &m.schema) && names.same(&o.name, &m.name)
                };
                o.kind == m.kind && hit
            })
        };
        position(true).or_else(|| position(false))
    };
    // In dependency order, so the script runs from top to bottom.
    for ix in module_order(source).0 {
        let m = &source.modules[ix];
        let old = find(target, m).map(|ix| &target.modules[ix]);
        let (what, effect, statement) = match old {
            None => (What::ModuleMissing, Effect::AddsOnly, module_script(m)),
            Some(old) => {
                let equal = match (module_text(m), module_text(old)) {
                    (Some((a, _)), Some((b, _))) => normal(&a, names) == normal(&b, names),
                    // Unreadable on one side: nothing can be said.
                    _ => continue,
                };
                if equal {
                    continue;
                }
                (
                    What::ModuleChanged,
                    Effect::CanBreakCallers,
                    alter_script(m),
                )
            }
        };
        out.push(Change {
            object: m.full_name(),
            part: String::new(),
            what,
            source: m.kind.keyword().into(),
            target: old
                .map(|o| o.kind.keyword().to_string())
                .unwrap_or_default(),
            effect,
            git: GitSync::Applies,
            statements: vec![statement],
        });
    }
    for m in &target.modules {
        if find(source, m).is_none() {
            out.push(Change {
                object: m.full_name(),
                part: String::new(),
                what: What::ModuleExtra,
                source: String::new(),
                target: m.kind.keyword().into(),
                effect: Effect::CanBreakCallers,
                git: GitSync::LeavesObject,
                statements: vec![format!(
                    "DROP {} {};",
                    m.kind.keyword(),
                    quote_pair(&m.schema, &m.name)
                )],
            });
        }
    }
}

/// Whether a module on either side has no readable text, so that it is not
/// compared.
fn hidden_modules(source: &Catalog, target: &Catalog) -> usize {
    source
        .modules
        .iter()
        .chain(&target.modules)
        .filter(|m| m.definition.is_none())
        .count()
}

/// Objects of the target that use a table whose columns change, as comments.
/// A view keeps the old column list until it is refreshed.
fn users_of_changed_tables(target: &Catalog, changes: &[Change]) -> String {
    let mut reached: BTreeSet<String> = changes
        .iter()
        .filter(|c| {
            matches!(
                c.what,
                What::ColumnAdded
                    | What::ColumnRemoved
                    | What::TypeWidened
                    | What::TypeChanged
                    | What::NullabilityChanged
                    | What::IdentityChanged
                    | What::CollationChanged
                    | What::ClusteringChanged
            )
        })
        .map(|c| c.object.to_lowercase())
        .collect();
    if reached.is_empty() {
        return String::new();
    }
    let (found, incomplete) = dependencies(target);
    let mut users: Vec<&Module> = Vec::new();
    // Views on views need it too, so go on until nothing new turns up.
    loop {
        let next: Vec<&Module> = target
            .modules
            .iter()
            .filter(|m| !reached.contains(&m.full_name().to_lowercase()))
            .filter(|m| {
                let name = m.full_name();
                found.iter().any(|d| {
                    d.from.eq_ignore_ascii_case(&name) && reached.contains(&d.to.to_lowercase())
                })
            })
            .collect();
        if next.is_empty() {
            break;
        }
        reached.extend(next.iter().map(|m| m.full_name().to_lowercase()));
        users.extend(next);
    }
    let mut out = String::new();
    if !users.is_empty() {
        out.push_str(
            "-- These use a table whose columns change. Check them, and refresh the views after the change. A view WITH SCHEMABINDING blocks it.\n",
        );
    }
    for m in users {
        let name = quote_pair(&m.schema, &m.name);
        let line = if m.kind == ModuleKind::View {
            format!("EXEC sys.sp_refreshview {};", literal(&name))
        } else {
            format!("{} {name}", m.kind.keyword())
        };
        out.push_str(&format!("--   {}\n", comment(&line)));
    }
    if target.is_unread(CatalogPart::Modules) || !incomplete.is_empty() {
        out.push_str(
            "-- WARNING: not all code of the target could be read, so more objects can use the changed tables.\n",
        );
    }
    out
}

/// Constraints that are only gone because their column is. While the drop of
/// the column is a comment, dropping the constraint would lose it for nothing.
fn waits_for_column(c: &Change, target: &Catalog, changes: &[Change]) -> bool {
    if c.what != What::KeyRemoved {
        return false;
    }
    let of = |what: What| {
        changes
            .iter()
            .filter(move |o| o.what == what && o.object == c.object)
    };
    let Some(table) = target.tables.iter().find(|t| t.full_name() == c.object) else {
        return false;
    };
    let mut columns: Vec<&String> = Vec::new();
    for k in table.primary_key.iter().chain(&table.uniques) {
        if k.name == c.part {
            columns.extend(&k.columns);
        }
    }
    for f in table.foreign_keys.iter().filter(|f| f.name == c.part) {
        columns.extend(&f.columns);
    }
    // A table takes one primary key, and a name only once.
    let primary = table.primary_key.as_ref().is_some_and(|k| k.name == c.part);
    let replaced = of(What::KeyAdded)
        .any(|o| o.part == c.part || (primary && o.source.starts_with("PRIMARY KEY")));
    !replaced && of(What::ColumnRemoved).any(|o| columns.contains(&&o.part))
}

/// The module's text with its first `CREATE` turned into `ALTER`.
fn alter_script(module: &Module) -> String {
    let script = module_script(module);
    let first = tokens(&script).into_iter().next();
    match first {
        Some(t) if t.is("create") => {
            let or_alter = tokens(&script).get(1).is_some_and(|t| t.is("or"));
            if or_alter {
                script
            } else {
                format!("{}ALTER{}", &script[..t.start], &script[t.end..])
            }
        }
        _ => script,
    }
}

/// `sql` with every line as a comment.
fn commented(sql: &str) -> String {
    sql.replace("\r\n", "\n")
        .split(['\r', '\n'])
        .map(|line| format!("-- {line}\n"))
        .collect()
}

/// The changes as one script. Drops of whole objects, and of columns, are
/// written as comments unless `drops` is set, so the default script removes
/// nothing the target already has. They also stay comments when the source
/// was not read in full, or when they make room for another kind of object.
pub fn deploy_script(
    source: &Catalog,
    target: &Catalog,
    changes: &[Change],
    drops: bool,
) -> String {
    let mut out = String::from(
        "-- Makes the target like the source. Read it before you run it.\n\
         -- Statements that remove data are commented out unless you chose to include them.\n",
    );
    out.push_str(&gap_comments(source));
    out.push_str(&gap_comments(target));
    let names = Names::of(source, target);
    let hidden = hidden_modules(source, target);
    if hidden > 0 {
        out.push_str(&format!(
            "-- WARNING: {hidden} definitions could not be read and are not compared.\n"
        ));
    }
    for (side, catalog) in [("source", source), ("target", target)] {
        if catalog.skipped_tables || catalog.skipped_modules {
            out.push_str(&format!(
                "-- WARNING: some statements of the {side} script could not be read, so objects can be missing or out of date here.\n"
            ));
        }
    }
    let columns = likely_renames(source, changes, target);
    let tables = likely_table_renames(source, changes, target);
    for (object, old, new, statement) in &columns {
        out.push_str(&format!(
            "-- POSSIBLE RENAME in {}: {} may now be {}. Adding and dropping loses the values. To keep them, run this in the target and compare again: {}\n",
            comment(object),
            comment(old),
            comment(new),
            comment(statement)
        ));
    }
    for (old, new, statement) in &tables {
        out.push_str(&format!(
            "-- POSSIBLE RENAME: {} may now be {}. The new table starts empty. To keep the rows, run this in the target and compare again: {}\n",
            comment(old),
            comment(new),
            comment(statement)
        ));
    }
    let mut schemas: Vec<&str> = source
        .tables
        .iter()
        .map(|t| t.schema.as_str())
        .chain(source.modules.iter().map(|m| m.schema.as_str()))
        .filter(|s| {
            !s.eq_ignore_ascii_case("dbo")
                && !target.tables.iter().any(|t| names.same(&t.schema, s))
                && !target.modules.iter().any(|m| names.same(&m.schema, s))
        })
        .collect();
    schemas.sort_unstable();
    schemas.dedup();
    for s in schemas {
        out.push_str(&format!(
            "IF SCHEMA_ID({}) IS NULL EXEC({});\nGO\n",
            literal(s),
            literal(&format!("CREATE SCHEMA {}", quote(s)))
        ));
    }
    // A foreign key needs the key it refers to, so it goes first and comes last.
    let step = |c: &Change| match c.what {
        What::KeyRemoved if c.target.starts_with("FOREIGN KEY") => 0,
        What::KeyRemoved => 1,
        What::TableMissing => 2,
        What::KeyAdded if !c.source.starts_with("FOREIGN KEY") => 4,
        What::KeyAdded => 5,
        What::ModuleMissing | What::ModuleChanged => 6,
        // Views before the tables they can hold on to.
        What::ModuleExtra => 7,
        What::TableExtra => 8,
        _ => 3,
    };
    let order: BTreeMap<String, usize> = module_order(source)
        .0
        .into_iter()
        .enumerate()
        .map(|(at, ix)| (source.modules[ix].full_name(), at))
        .collect();
    let place = |c: &Change| match c.what {
        What::ModuleMissing | What::ModuleChanged => order.get(&c.object).copied(),
        _ => None,
    };
    let key = |name: String| {
        if names.case_sensitive {
            name
        } else {
            name.to_ascii_lowercase()
        }
    };
    let all = |catalog: &Catalog| -> BTreeSet<String> {
        let tables = catalog.tables.iter().map(Table::full_name);
        let modules = catalog.modules.iter().map(Module::full_name);
        tables.chain(modules).map(&key).collect()
    };
    let (in_source, in_target) = (all(source), all(target));
    // Tables and modules share their names. One that is missing under its own
    // kind but there under another cannot be created before the drop.
    let clashes = |c: &Change| match c.what {
        What::TableMissing | What::ModuleMissing => in_target.contains(&key(c.object.clone())),
        What::TableExtra | What::ModuleExtra => in_source.contains(&key(c.object.clone())),
        _ => false,
    };
    let not_created: BTreeSet<&str> = changes
        .iter()
        .filter(|c| c.what == What::TableMissing && clashes(c))
        .map(|c| c.object.as_str())
        .collect();
    let mut ordered: Vec<&Change> = changes
        .iter()
        .filter(|c| !c.statements.is_empty())
        .collect();
    ordered.sort_by_key(|c| (step(c), place(c)));
    for c in ordered {
        let removes = matches!(
            c.what,
            What::TableExtra | What::ColumnRemoved | What::ModuleExtra
        ) && c.statements.len() == 1
            || waits_for_column(c, target, changes);
        let unread = if c.what == What::ModuleExtra {
            source.skipped_modules
        } else {
            source.skipped_tables
        };
        let clash = clashes(c);
        let held = clash
            || (c.what == What::KeyAdded && not_created.contains(c.object.as_str()))
            || (removes && (!drops || unread));
        if c.effect == Effect::LosesData {
            out.push_str(&format!("-- LOSES DATA: {}\n", comment(&c.object)));
        }
        if clash {
            out.push_str(&format!(
                "-- WARNING: {} is one kind of object in the source and another in the target. Its create and its drop both stay comments: run the drop first, then the create. Dropping a table loses its rows.\n",
                comment(&c.object)
            ));
        } else if removes && drops && unread {
            out.push_str("-- Stays a comment, because the source was not read in full.\n");
        }
        if c.what == What::KeyAdded && !c.source.starts_with("FOREIGN KEY") {
            out.push_str(
                "-- The key is not enforced. Check for duplicates first: with them, queries can give wrong results.\n",
            );
        }
        for s in &c.statements {
            if held {
                out.push_str(&commented(s));
            } else {
                out.push_str(s);
                out.push('\n');
            }
        }
        out.push_str("GO\n");
    }
    out.push_str(&users_of_changed_tables(target, changes));
    if changes.is_empty() {
        let partial = hidden > 0 || out.contains("-- WARNING: ");
        out.push_str(if partial {
            "-- No differences in what could be read.\n"
        } else {
            "-- No differences.\n"
        });
    }
    out
}

/// A table that is gone and a new one in the same schema with the same
/// columns: `(old name, new name, statement)`.
pub fn likely_table_renames(
    source: &Catalog,
    changes: &[Change],
    target: &Catalog,
) -> Vec<(String, String, String)> {
    let shape = |t: &Table| -> Vec<(String, SqlType)> {
        t.columns
            .iter()
            .map(|c| (c.name.clone(), canonical(&c.ty)))
            .collect()
    };
    let of = |what: What, catalog: &Catalog| -> Vec<Table> {
        catalog
            .tables
            .iter()
            .filter(|t| {
                let name = t.full_name();
                changes.iter().any(|c| c.what == what && c.object == name)
            })
            .cloned()
            .collect()
    };
    let (gone, added) = (of(What::TableExtra, target), of(What::TableMissing, source));
    let mut out = Vec::new();
    for old in &gone {
        let alike = |a: &Table, b: &Table| a.schema == b.schema && shape(a) == shape(b);
        let new: Vec<&Table> = added.iter().filter(|n| alike(old, n)).collect();
        let rivals = gone.iter().filter(|o| alike(old, o)).count();
        if let ([new], 1) = (new.as_slice(), rivals) {
            out.push((
                old.full_name(),
                new.full_name(),
                format!(
                    "EXEC sp_rename {}, {}, 'OBJECT';",
                    literal(&quote_pair(&old.schema, &old.name)),
                    literal(&new.name)
                ),
            ));
        }
    }
    out
}

/// A removed and an added column of one table that are the only ones with
/// their type: likely a rename, where `sp_rename` keeps the data that drop
/// and add would lose.
/// Returns `(table, old column, new column, statement)`.
pub fn likely_renames(
    source: &Catalog,
    changes: &[Change],
    target: &Catalog,
) -> Vec<(String, String, String, String)> {
    let mut out = Vec::new();
    let of = |what: What, object: &str| -> Vec<&Change> {
        changes
            .iter()
            .filter(|c| c.what == what && c.object == object)
            .collect()
    };
    for t in &target.tables {
        let object = t.full_name();
        let (gone, added) = (
            of(What::ColumnRemoved, &object),
            of(What::ColumnAdded, &object),
        );
        let Some(new_table) = source.table(&t.schema, &t.name) else {
            continue;
        };
        let gone: Vec<&Column> = gone.iter().filter_map(|c| t.column(&c.part)).collect();
        let added: Vec<&Column> = added
            .iter()
            .filter_map(|c| new_table.column(&c.part))
            .collect();
        for was in &gone {
            let ty = canonical(&was.ty);
            let alike = |c: &&&Column| canonical(&c.ty) == ty;
            let candidates: Vec<&&Column> = added.iter().filter(alike).collect();
            let rivals = gone.iter().filter(alike).count();
            let ([now], 1) = (candidates.as_slice(), rivals) else {
                continue;
            };
            let path = format!("{}.{}", quote_pair(&t.schema, &t.name), quote(&was.name));
            out.push((
                object.clone(),
                was.name.clone(),
                now.name.clone(),
                format!(
                    "EXEC sp_rename {}, {}, 'COLUMN';",
                    literal(&path),
                    literal(&now.name)
                ),
            ));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::super::parse::parse_script;
    use super::*;

    fn ty(sql: &str) -> SqlType {
        parse_script(&format!("CREATE TABLE t (a {sql})"))
            .catalog
            .tables[0]
            .columns[0]
            .ty
            .clone()
    }

    fn diff(source: &str, target: &str) -> (Vec<Change>, String) {
        let (s, t) = (parse_script(source).catalog, parse_script(target).catalog);
        let changes = compare(&s, &t);
        let script = deploy_script(&s, &t, &changes, false);
        (changes, script)
    }

    #[test]
    fn only_published_widenings_are_in_place() {
        for (from, to, want) in [
            ("smallint", "bigint", true),
            ("bigint", "int", false),
            ("int", "decimal(12,2)", true),
            ("int", "decimal(10,2)", false),
            ("decimal(10,2)", "decimal(12,4)", true),
            ("decimal(10,2)", "decimal(12,5)", false),
            ("decimal(10,2)", "decimal(9,2)", false),
            ("varchar(10)", "varchar(20)", true),
            ("varchar(20)", "varchar(10)", false),
            ("varchar(20)", "varchar(max)", false),
            ("varchar(max)", "varchar(20)", false),
            ("datetime2(3)", "datetime2(6)", true),
            ("datetime2(6)", "datetime2(3)", false),
            ("real", "float", true),
            ("float", "real", false),
            ("int", "varchar(20)", false),
        ] {
            assert_eq!(
                widens(&canonical(&ty(from)), &canonical(&ty(to))),
                want,
                "{from} to {to}"
            );
        }
    }

    #[test]
    fn dropped_things_lose_data_and_stay_commented_out() {
        let (changes, script) = diff(
            "CREATE TABLE a (x int)",
            "CREATE TABLE a (x int, y int); CREATE TABLE b (x int)",
        );
        assert!(changes.iter().all(|c| c.effect == Effect::LosesData));
        assert!(
            script
                .lines()
                .filter(|l| l.contains("DROP"))
                .all(|l| l.starts_with("--"))
        );
        let git: Vec<GitSync> = changes.iter().map(|c| c.git).collect();
        assert!(git.contains(&GitSync::BlockedByDataLoss) && git.contains(&GitSync::LeavesObject));
    }

    #[test]
    fn a_rebuild_is_never_called_an_addition() {
        for (source, target) in [
            ("CREATE TABLE a (x int NOT NULL)", "CREATE TABLE a (x int)"),
            ("CREATE TABLE a (x int)", "CREATE TABLE a (x int NOT NULL)"),
            (
                "CREATE TABLE a (x int, y int NOT NULL)",
                "CREATE TABLE a (x int)",
            ),
            (
                "CREATE TABLE a (x int) WITH (CLUSTER BY (x))",
                "CREATE TABLE a (x int)",
            ),
            (
                "CREATE TABLE a (x bigint IDENTITY)",
                "CREATE TABLE a (x bigint NOT NULL)",
            ),
            (
                "CREATE TABLE a (x varchar(5))",
                "CREATE TABLE a (x varchar(9))",
            ),
        ] {
            let (changes, script) = diff(source, target);
            assert!(
                changes.iter().all(|c| c.effect <= Effect::RebuildsTable),
                "{source}"
            );
            assert_eq!(script.matches("-- REBUILD of").count(), 1, "{source}");
            assert!(!script.lines().any(|l| l.starts_with("DROP TABLE")));
        }
    }

    #[test]
    fn shorter_text_loses_data() {
        let (changes, _) = diff(
            "CREATE TABLE a (x varchar(5))",
            "CREATE TABLE a (x varchar(9))",
        );
        assert_eq!(changes[0].effect, Effect::LosesData);
        assert_eq!(changes[0].git, GitSync::BlockedByDataLoss);
    }

    #[test]
    fn a_widened_clustering_column_needs_a_rebuild() {
        let (changes, _) = diff(
            "CREATE TABLE a (x bigint) WITH (CLUSTER BY (x))",
            "CREATE TABLE a (x int) WITH (CLUSTER BY (x))",
        );
        assert_eq!(changes[0].effect, Effect::RebuildsTable);
    }

    #[test]
    fn a_changed_view_is_altered_and_layout_is_ignored() {
        let (changes, script) = diff(
            "CREATE VIEW dbo.v AS SELECT 2 AS a",
            "CREATE VIEW dbo.v AS SELECT 1 AS a",
        );
        assert_eq!(changes[0].effect, Effect::CanBreakCallers);
        assert!(script.contains("ALTER VIEW dbo.v AS SELECT 2"));
        let (changes, _) = diff(
            "create or alter view [dbo].[v] as select 1 as a;",
            "CREATE VIEW dbo.v AS -- note\n SELECT 1 AS a",
        );
        assert!(changes.is_empty(), "{changes:?}");
    }

    #[test]
    fn an_unread_part_is_not_compared() {
        let mut s = parse_script("CREATE VIEW dbo.v AS SELECT 1 AS a").catalog;
        s.apply(CatalogPart::Modules, Err("denied".into()));
        s.modules.clear();
        let t = parse_script("CREATE VIEW dbo.v AS SELECT 1 AS a").catalog;
        assert!(compare(&s, &t).is_empty(), "not reported as removed");
    }

    fn read(sql: &str) -> Catalog {
        parse_script(sql).catalog
    }

    fn script(source: &Catalog, target: &Catalog, drops: bool) -> String {
        deploy_script(source, target, &compare(source, target), drops)
    }

    /// The lines a server would run.
    fn active(script: &str) -> Vec<&str> {
        script.lines().filter(|l| !l.starts_with("--")).collect()
    }

    #[test]
    fn an_object_of_another_kind_is_neither_dropped_nor_created() {
        let table = "CREATE TABLE x (a int, b int REFERENCES y (b))";
        let view = "CREATE VIEW dbo.x AS\nSELECT 1 AS a";
        let function = "CREATE FUNCTION dbo.x() RETURNS int AS BEGIN RETURN 1 END";
        for (source, target) in [(view, table), (table, view), (function, view)] {
            let sql = script(&read(source), &read(target), true);
            let active: Vec<&str> = active(&sql).into_iter().filter(|l| *l != "GO").collect();
            assert!(active.is_empty(), "{sql}");
            assert!(sql.contains("-- WARNING: dbo.x is one kind of object"));
            assert!(sql.contains("-- DROP ") && sql.contains("-- CREATE "));
        }
        let sql = script(&read(view), &read("CREATE TABLE X (a int)"), true);
        assert!(sql.contains("\nDROP TABLE [dbo].[X];"), "{sql}");
    }

    #[test]
    fn a_source_not_read_in_full_drops_nothing() {
        let target = read(
            "CREATE TABLE a (x int, y int); CREATE TABLE b (x int)\nGO\nCREATE VIEW dbo.v AS SELECT 1 AS a",
        );
        for unread in [
            "ALTER TABLE a ADD y int",
            "CREATE TABLE b AS SELECT 1 AS x",
            "EXEC sp_executesql @sql",
        ] {
            let source = read(&format!("CREATE TABLE a (x int); {unread}"));
            let sql = script(&source, &target, true);
            for drop in ["DROP TABLE", "ALTER TABLE [dbo].[a] DROP COLUMN"] {
                assert!(!sql.contains(&format!("\n{drop}")), "{sql}");
                assert!(sql.contains(&format!("\n-- {drop}")), "{sql}");
            }
            let view = sql.contains("\nDROP VIEW [dbo].[v];");
            assert_eq!(view, !source.skipped_modules, "{sql}");
        }
        let sql = script(&read("CREATE TABLE a (x int)"), &target, true);
        assert!(sql.contains("\nDROP TABLE [dbo].[b];"), "{sql}");
    }

    #[test]
    fn a_new_view_comes_before_a_changed_one_that_uses_it() {
        let sql = script(
            &read(
                "CREATE VIEW dbo.a AS SELECT x FROM dbo.b\nGO\nCREATE VIEW dbo.b AS SELECT 1 AS x",
            ),
            &read("CREATE VIEW dbo.a AS SELECT 1 AS x"),
            false,
        );
        let at = |text: &str| sql.find(text).unwrap_or_else(|| panic!("{text} in {sql}"));
        assert!(at("CREATE VIEW dbo.b") < at("ALTER VIEW dbo.a"));
    }

    #[test]
    fn foreign_keys_go_before_and_come_after_the_keys_they_need() {
        let tables = "CREATE TABLE a (x int NOT NULL); CREATE TABLE b (x int NOT NULL); CREATE TABLE c (x int NOT NULL);";
        let keys = "ALTER TABLE b ADD CONSTRAINT PK_b PRIMARY KEY (x);
            ALTER TABLE a ADD CONSTRAINT FK_a FOREIGN KEY (x) REFERENCES b (x);
            ALTER TABLE c ADD CONSTRAINT FK_c FOREIGN KEY (x) REFERENCES b (x);";
        let (without, with) = (read(tables), read(&format!("{tables} {keys}")));
        let sql = script(&with, &without, false);
        let at = |text: &str| sql.find(text).unwrap_or_else(|| panic!("{text} in {sql}"));
        assert!(at("ADD CONSTRAINT [PK_b]") < at("ADD CONSTRAINT [FK_a]"));
        let sql = script(&without, &with, false);
        let at = |text: &str| sql.find(text).unwrap_or_else(|| panic!("{text} in {sql}"));
        assert!(at("DROP CONSTRAINT [FK_c]") < at("DROP CONSTRAINT [PK_b]"));
    }

    #[test]
    fn a_rebuild_never_drops_the_only_copy() {
        let sql = script(
            &read("CREATE TABLE a (x int NOT NULL)"),
            &read("CREATE TABLE a (x int)"),
            true,
        );
        let at = |text: &str| sql.find(text).unwrap_or_else(|| panic!("{text} in {sql}"));
        assert!(
            at("IF OBJECT_ID('[dbo].[a__sqlly_new]')") < at("CREATE TABLE [dbo].[a__sqlly_new]")
        );
        assert!(at("-- BEGIN TRANSACTION;") < at("-- EXEC sp_rename '[dbo].[a]', 'a__sqlly_old'"));
        assert!(at("'a__sqlly_old'") < at("-- EXEC sp_rename '[dbo].[a__sqlly_new]', 'a'"));
        assert!(at("-- BEGIN TRY") < at("-- BEGIN TRANSACTION;"));
        assert!(at("-- COMMIT TRANSACTION;") < at("-- IF @@TRANCOUNT > 0 ROLLBACK TRANSACTION;"));
        assert!(
            !sql.contains("XACT_ABORT"),
            "not documented for a warehouse"
        );
        assert!(!sql.contains("DROP TABLE [dbo].[a];"), "{sql}");
        assert!(sql.contains("Stop everything that writes to [dbo].[a]"));
        assert!(sql.contains("row-level security"));
        assert!(!active(&sql).iter().any(|l| l.contains("sp_rename")));
    }

    #[test]
    fn a_rebuild_moves_the_keys_that_point_at_the_table() {
        let child = "CREATE TABLE b (x int); ALTER TABLE b ADD CONSTRAINT FK_b FOREIGN KEY (x) REFERENCES a (x) NOT ENFORCED;";
        let key = "ALTER TABLE a ADD CONSTRAINT PK_a PRIMARY KEY NONCLUSTERED (x) NOT ENFORCED;";
        let sql = script(
            &read(&format!(
                "CREATE TABLE a (x int NOT NULL, y int NOT NULL); {key} {child}"
            )),
            &read(&format!(
                "CREATE TABLE a (x int NOT NULL, y int); {key} {child}"
            )),
            false,
        );
        let at = |text: &str| sql.find(text).unwrap_or_else(|| panic!("{text} in {sql}"));
        let swap = at("-- EXEC sp_rename '[dbo].[a]'");
        assert!(at("-- ALTER TABLE [dbo].[b] DROP CONSTRAINT [FK_b]") < swap);
        assert!(at("-- ALTER TABLE [dbo].[a] DROP CONSTRAINT [PK_a]") < swap);
        assert!(swap < at("-- ALTER TABLE [dbo].[a] ADD CONSTRAINT [PK_a]"));
        assert!(
            at("-- ALTER TABLE [dbo].[a] ADD CONSTRAINT [PK_a]")
                < at("-- ALTER TABLE [dbo].[b] ADD CONSTRAINT [FK_b]")
        );
    }

    #[test]
    fn a_rebuild_moves_keys_of_tables_only_the_target_has() {
        let sql = script(
            &read("CREATE TABLE a (x int NOT NULL)"),
            &read("CREATE TABLE a (x int); CREATE TABLE b (x int REFERENCES a (x))"),
            false,
        );
        assert!(
            sql.contains("-- ALTER TABLE [dbo].[b] DROP CONSTRAINT [FK_b_x];"),
            "{sql}"
        );
    }

    #[test]
    fn a_rebuild_does_not_take_a_name_in_use() {
        let target = read("CREATE TABLE a (x int); CREATE TABLE a__sqlly_new (z int)");
        let sql = script(&read("CREATE TABLE a (x int NOT NULL)"), &target, false);
        assert!(sql.contains("INSERT INTO [dbo].[a__sqlly_new2]"), "{sql}");
        let long = "n".repeat(128);
        let sql = script(
            &read(&format!("CREATE TABLE {long} (x int NOT NULL)")),
            &read(&format!("CREATE TABLE {long} (x int)")),
            false,
        );
        assert!(sql.contains(&format!("[{}__sqlly_new]", "n".repeat(117))));
    }

    #[test]
    fn a_cast_that_cuts_values_is_called_out_and_counted() {
        let sql = script(
            &read("CREATE TABLE a (x varchar(5))"),
            &read("CREATE TABLE a (x varchar(9))"),
            false,
        );
        assert!(sql.contains("cut or rounded without an error"), "{sql}");
        assert!(sql.contains("TRY_CAST(TRY_CAST([x] AS varchar(5)) AS varchar(9)) = [x]"));
    }

    #[test]
    fn a_rebuild_reports_the_keys_it_changes() {
        let changes = compare(
            &read("CREATE TABLE a (x int NOT NULL, y int)"),
            &read("CREATE TABLE a (x int, y int, CONSTRAINT U UNIQUE (y))"),
        );
        let key = changes.iter().find(|c| c.what == What::KeyRemoved);
        assert!(key.is_some_and(|c| c.statements.is_empty()), "{changes:?}");
    }

    #[test]
    fn keys_the_source_did_not_show_survive_a_rebuild() {
        let mut source = read("CREATE TABLE a (x int NOT NULL)");
        source.apply(CatalogPart::Keys, Err("denied".into()));
        source.apply(CatalogPart::Clustering, Err("denied".into()));
        let target = read(
            "CREATE TABLE a (x int) WITH (CLUSTER BY (x)); ALTER TABLE a ADD CONSTRAINT U UNIQUE (x)",
        );
        let sql = script(&source, &target, false);
        assert!(sql.contains("ADD CONSTRAINT [U] UNIQUE"), "{sql}");
        assert!(sql.contains("WITH (CLUSTER BY ([x]))"), "{sql}");
        assert!(sql.contains("-- WARNING: keys could not be read in full"));
    }

    #[test]
    fn collations_are_written_out() {
        let with = |ty: &str, collation: &str| {
            let mut c = read(&format!(
                "CREATE TABLE a (p varchar(1), q varchar(1), x {ty})"
            ));
            for column in &mut c.tables[0].columns {
                column.collation = Some("Latin1_General_100_BIN2_UTF8".into());
            }
            c.tables[0].columns[2].collation = Some(collation.into());
            c
        };
        let ci = "Latin1_General_100_CI_AS_KS_WS_SC_UTF8";
        let bin = "Latin1_General_100_BIN2_UTF8";
        let sql = script(&with("varchar(9)", ci), &with("varchar(9)", bin), false);
        assert!(
            sql.contains(&format!("[x] varchar(9) COLLATE {ci} NULL")),
            "{sql}"
        );
        let sql = script(&with("varchar(9)", ci), &with("varchar(5)", ci), false);
        assert!(
            sql.contains(&format!("ALTER COLUMN [x] varchar(9) COLLATE {ci} NULL;")),
            "{sql}"
        );
        let mut target = with("varchar(9)", bin);
        target.tables[0].columns.pop();
        let sql = script(&with("varchar(9)", ci), &target, false);
        assert!(
            sql.contains(&format!("ADD [x] varchar(9) COLLATE {ci} NULL;")),
            "{sql}"
        );
    }

    #[test]
    fn names_that_differ_in_case_are_different_unless_the_collation_says_so() {
        let source = read("CREATE TABLE Sale (x varchar(1)); CREATE TABLE sale (x varchar(1))");
        let mut target = read("CREATE TABLE Sale (x varchar(1), X int)");
        let changes = compare(&source, &target);
        let has = |what: What, name: &str| {
            changes
                .iter()
                .any(|c| c.what == what && (c.object == name || c.part == name))
        };
        assert!(has(What::TableMissing, "dbo.sale"), "{changes:?}");
        assert!(has(What::ColumnRemoved, "X"), "{changes:?}");
        let source = read("CREATE TABLE sale (X varchar(1))");
        target.tables[0].columns.pop();
        target.tables[0].columns[0].collation =
            Some("Latin1_General_100_CI_AS_KS_WS_SC_UTF8".into());
        assert!(compare(&source, &target).is_empty());
    }

    #[test]
    fn a_renamed_column_inside_a_view_is_a_change() {
        let (changes, _) = diff(
            "CREATE VIEW dbo.v AS SELECT a AS Total FROM dbo.t",
            "create view dbo.v as select a as total from dbo.t",
        );
        assert_eq!(changes.len(), 1);
    }

    #[test]
    fn a_key_stays_while_the_drop_of_its_column_is_a_comment() {
        let source = read("CREATE TABLE a (x int)");
        let target = read("CREATE TABLE a (x int, y int, CONSTRAINT U UNIQUE (y))");
        let sql = script(&source, &target, false);
        assert!(!active(&sql).iter().any(|l| l.contains("DROP")), "{sql}");
        let sql = script(&source, &target, true);
        let at = |text: &str| sql.find(text).unwrap();
        assert!(at("\nALTER TABLE [dbo].[a] DROP CONSTRAINT [U]") < at("DROP COLUMN [y]"));
    }

    #[test]
    fn a_key_without_columns_is_neither_dropped_nor_called_equal() {
        let source = read("CREATE TABLE a (x int); ALTER TABLE a ADD CONSTRAINT U UNIQUE (x)");
        let mut target = source.clone();
        target.tables[0].uniques[0].columns.clear();
        assert!(compare(&source, &target).is_empty());
        let sql = script(&source, &target, false);
        assert!(sql.contains("-- WARNING: UNIQUE [U] of dbo.a"), "{sql}");
        assert!(
            sql.contains("No differences in what could be read"),
            "{sql}"
        );
    }

    #[test]
    fn unreadable_code_is_not_no_difference() {
        let source = read("CREATE VIEW dbo.v AS SELECT 1 AS a");
        let mut target = source.clone();
        target.modules[0].definition = None;
        let sql = script(&source, &target, false);
        assert!(sql.contains("1 definitions could not be read"), "{sql}");
        assert!(!sql.contains("-- No differences.\n"), "{sql}");
    }

    #[test]
    fn a_view_on_a_changed_table_is_named() {
        let views = "\nGO\nCREATE VIEW dbo.v AS SELECT * FROM dbo.a\nGO\nCREATE VIEW dbo.w AS SELECT * FROM dbo.v";
        let sql = script(
            &read(&format!("CREATE TABLE a (x bigint){views}")),
            &read(&format!("CREATE TABLE a (x int){views}")),
            false,
        );
        for view in ["v", "w"] {
            assert!(
                sql.contains(&format!("--   EXEC sys.sp_refreshview '[dbo].[{view}]';")),
                "{sql}"
            );
        }
    }

    #[test]
    fn a_change_to_another_kind_of_type_can_break_callers() {
        for (from, to, want) in [
            ("int", "bigint", Effect::ChangesDefinition),
            ("int", "float", Effect::CanBreakCallers),
            ("varchar(5)", "char(9)", Effect::CanBreakCallers),
            ("datetime2", "datetime2(3)", Effect::LosesData),
        ] {
            let (changes, _) = diff(
                &format!("CREATE TABLE a (x {to})"),
                &format!("CREATE TABLE a (x {from})"),
            );
            assert_eq!(changes[0].effect, want, "{from} to {to}");
        }
    }

    #[test]
    fn renames_are_warned_about_in_the_script() {
        let source = read("CREATE TABLE a (p int, q date); CREATE TABLE new (k int, v date)");
        let target = read("CREATE TABLE a (r int, s date); CREATE TABLE old (k int, v date)");
        let changes = compare(&source, &target);
        assert_eq!(likely_renames(&source, &changes, &target).len(), 2);
        let sql = script(&source, &target, true);
        assert!(sql.contains("'[dbo].[a].[r]', 'p', 'COLUMN'"), "{sql}");
        assert!(sql.contains("'[dbo].[old]', 'new', 'OBJECT'"), "{sql}");
    }

    #[test]
    fn a_likely_rename_offers_sp_rename() {
        let s = parse_script("CREATE TABLE a (x int, z int)").catalog;
        let t = parse_script("CREATE TABLE a (x int, y int)").catalog;
        let changes = compare(&s, &t);
        let r = likely_renames(&s, &changes, &t);
        assert_eq!(r[0].3, "EXEC sp_rename '[dbo].[a].[y]', 'z', 'COLUMN';");
    }
}
