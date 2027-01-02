//! A plan against the databases as they are now: how each column is read and
//! written, in which order, and everything that stands in the way.

use sqlly_core::{DisplayMessage, ResultColumn};

use super::facts::{Facts, same_table};
use super::lock::{others_wait, unfit};
use super::order::{Link, order};
use super::plan::{Commit, Mask, Mode, SyncPlan, SyncTable};
use super::say;
use super::values::{Writer, is_writable, length_of, mask_fits, reading_only};
use crate::datacompare::proof::canon::{ColumnCodec, FixedChar};
use crate::datacompare::proof::catalog::{Catalog, Column, ObjectKind, Sequence, Table};
use crate::datacompare::proof::doubt::connection_key;
use crate::datacompare::proof::hide::is_hidden;
use crate::datacompare::proof::mapping::{find_table, map_columns, map_tables};
use crate::datacompare::proof::plan::{Endpoint, TableName, TablePair};
use crate::datacompare::proof::reader::{Side, SideCatalog};
use crate::datacompare::proof::rules::{Incomparable, Kind, Tolerances, pair_rule};
use crate::datacompare::proof::sql::read_expr;
use crate::datacompare::proof::types::{ColumnType, Dialect, TypeClass};
use crate::masking::columns_for_ai;
use crate::transfer::plan::{
    NameCasing, TransferColumn, TransferMode, TransferPlan, TransferTable, create_table_sql,
};
use sqlly_lang::sqlmodel::map_column_type;

/// How one column's values are read on each side and written.
#[derive(Debug, Clone)]
pub struct Comparison {
    /// Source value to target.
    pub writer: Writer,
    /// Target value back to the target: finds a row that is already there.
    pub again: Writer,
    pub source: ColumnCodec,
    pub target: ColumnCodec,
}

#[derive(Debug, Clone)]
pub enum How {
    Compared(Box<Comparison>),
    /// Copied, though no comparison of it means anything.
    Copied(Box<Writer>),
    Masked(Mask),
}

#[derive(Debug, Clone)]
pub struct Carry {
    pub source: Column,
    pub target: Column,
    pub how: How,
    pub is_key: bool,
    /// The server numbers it, so an existing row's value stays.
    pub numbered: bool,
    /// Part of a foreign key that is filled in after the rows are there.
    pub deferred: bool,
    /// PostgreSQL's name for the target type.
    pub cast: Option<String>,
    /// A masking rule covers it: its values are never shown.
    pub hidden: bool,
}

impl Carry {
    pub fn comparison(&self) -> Option<&Comparison> {
        match &self.how {
            How::Compared(comparison) => Some(comparison),
            _ => None,
        }
    }

    /// Whether a difference in it makes a row one to update.
    pub fn decides(&self) -> bool {
        self.comparison().is_some() && (self.is_key || !self.numbered)
    }
}

#[derive(Debug, Clone)]
pub struct Resolved {
    /// Its place in the plan.
    pub at: usize,
    pub table: SyncTable,
    pub carries: Vec<Carry>,
    /// Carries that make up the key.
    pub key: Vec<usize>,
    /// `CREATE TABLE`, when the target does not have it.
    pub create: Option<String>,
    /// SELECT of every carry, in order.
    pub read_source: String,
    /// SELECT of the carries that decide, in order.
    pub read_target: String,
    /// What the proof compares.
    pub pair: TablePair,
    /// Target columns the server numbers itself.
    pub has_numbered: bool,
    /// PostgreSQL sequences to move on.
    pub sequences: Vec<Sequence>,
    pub has_triggers: bool,
    pub no_rollback: bool,
    /// Tables a delete here would spread to, with child and own columns. A
    /// row they still point at is not deleted.
    pub reached: Vec<Reached>,
    /// Made by this run, or about to be: there are no rows to compare with.
    pub empty: bool,
}

/// Said by every plan that writes to a table others can reach.
pub fn others_changes() -> DisplayMessage {
    say(
        OTHERS_CHANGES,
        "The target tables are not locked. Rows that someone else changes there during the run can be overwritten, and with Mirror or Replace deleted.",
        &[],
    )
}

pub const OTHERS_CHANGES: &str = "services.sync.others_changes";

/// A table whose rows change when one they point at is deleted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reached {
    pub child: TableName,
    /// Its column, and the column it points at.
    pub columns: Vec<(String, String)>,
}

#[derive(Debug, Clone, Default)]
pub struct Resolution {
    /// Parents first.
    pub tables: Vec<Resolved>,
    /// Any of these and nothing is written.
    pub blockers: Vec<DisplayMessage>,
    pub warnings: Vec<DisplayMessage>,
    /// Why the target cannot be locked. Empty when it can.
    pub lock_refusals: Vec<DisplayMessage>,
}

/// One database, as it was read.
#[derive(Clone, Copy)]
pub struct End<'a> {
    pub side: &'a Side,
    pub catalog: &'a SideCatalog,
}

/// `name(12)`, `decimal(18,2)`, `timestamp(6) with time zone` as the check's
/// own type.
pub fn type_of(dialect: Dialect, spelled: &str) -> ColumnType {
    let spelled = spelled.trim().to_ascii_lowercase();
    let spelled = spelled.strip_suffix(" unsigned").unwrap_or(&spelled);
    let (base, arguments) = match spelled.split_once('(') {
        Some((base, rest)) => {
            let (arguments, after) = rest.split_once(')').unwrap_or((rest, ""));
            (format!("{} {}", base.trim(), after.trim()), arguments)
        }
        None => (spelled.to_string(), ""),
    };
    let mut numbers = arguments.split(',').map(|n| match n.trim() {
        "max" => Some(-1),
        n => n.split(' ').next().and_then(|n| n.parse::<i64>().ok()),
    });
    let first = numbers.next().flatten();
    let second = numbers.next().flatten();
    let scale = second.or_else(|| first.map(|_| 0));
    ColumnType::new(dialect, base.trim(), first, first, scale)
}

/// A query's result as a table. SQLite does not say what an expression is, so
/// `untyped` is asked for the partner's type.
pub fn query_table(
    dialect: Dialect,
    name: &TableName,
    columns: &[ResultColumn],
    untyped: impl Fn(&str) -> Option<ColumnType>,
) -> Table {
    Table {
        name: name.clone(),
        columns: columns
            .iter()
            .map(|c| Column {
                name: c.name.clone(),
                ty: match (dialect, c.data_type.trim()) {
                    (_, "") => untyped(&c.name).unwrap_or_else(|| type_of(dialect, "text")),
                    // MySQL gives no length here. Read as one character, an
                    // empty text would turn into a space.
                    (Dialect::MySql, "char") => untyped(&c.name)
                        .and_then(|partner| match partner.class {
                            TypeClass::Char { length } => Some(format!("char({length})")),
                            _ => None,
                        })
                        .map_or_else(
                            || type_of(dialect, "varchar"),
                            |spelled| type_of(dialect, &spelled),
                        ),
                    (_, spelled) => type_of(dialect, spelled),
                },
                nullable: true,
                generated: false,
            })
            .collect(),
        primary_key: None,
        unique_keys: Vec::new(),
    }
}

/// Where a new table goes: the schema most of the target's tables are in.
pub fn home_schema(target: End<'_>, endpoint: &Endpoint) -> String {
    if let Some(schema) = endpoint.schemas.first() {
        return schema.clone();
    }
    let mut counts: std::collections::BTreeMap<&str, usize> = Default::default();
    for table in &target.catalog.catalog.tables {
        *counts.entry(&table.name.schema).or_default() += 1;
    }
    if let Some((schema, _)) = counts.iter().max_by_key(|(_, count)| **count) {
        return (*schema).to_string();
    }
    let profile = &target.side.profile;
    match target.side.dialect {
        Dialect::SqlServer => "dbo".into(),
        Dialect::Postgres => "public".into(),
        Dialect::MySql => profile.database.clone().unwrap_or_default(),
        Dialect::Oracle => profile
            .authentication
            .username()
            .unwrap_or_default()
            .to_ascii_uppercase(),
        Dialect::Sqlite => String::new(),
    }
}

/// Every source table with its partner, or with the table that would be made
/// for it.
pub fn candidates(source: End<'_>, target: End<'_>, plan: &SyncPlan) -> Vec<SyncTable> {
    let mapped = map_tables(&source.catalog.catalog, &target.catalog.catalog);
    let schema = home_schema(target, &plan.target);
    source
        .catalog
        .catalog
        .tables
        .iter()
        .map(|table| {
            let partner = mapped.tables.iter().find(|pair| pair.source == table.name);
            SyncTable {
                source: table.name.clone(),
                target: partner.map_or_else(
                    || TableName {
                        schema: schema.clone(),
                        table: plan.casing.apply(&table.name.table),
                    },
                    |pair| pair.target.clone(),
                ),
                mode: Mode::Merge,
                create: partner.is_none(),
                masks: Vec::new(),
                leave_out: Vec::new(),
            }
        })
        .collect()
}

fn at(table: &TableName, column: &str) -> [(&'static str, String); 2] {
    [
        ("table_name", table.to_string()),
        ("column_name", column.to_string()),
    ]
}

/// A message about one column.
fn about(key: &'static str, template: &str, table: &TableName, column: &str) -> DisplayMessage {
    let [a, b] = at(table, column);
    say(key, template, &[(a.0, &a.1), (b.0, &b.1)])
}

/// Whether a value of `a` can lose something in a `b`.
fn loses(source: Dialect, a: &ColumnType, target: Dialect, b: &ColumnType) -> bool {
    use TypeClass as T;
    let finer = |dialect| matches!(dialect, Dialect::SqlServer | Dialect::Oracle);
    let coarser = |dialect| matches!(dialect, Dialect::Postgres | Dialect::MySql);
    // A code page: SQL Server writes a question mark for what it lacks.
    let one_byte = |dialect, ty: &ColumnType| {
        dialect == Dialect::SqlServer && matches!(ty.base(), "char" | "varchar" | "text")
    };
    let whole_seconds =
        a.base() == "smalldatetime" || matches!((source, a.base()), (Dialect::Oracle, "date"));
    // MySQL's own default is no fraction at all, and the catalog does not say.
    let timed = matches!(b.class, T::Timestamp | T::Instant { .. } | T::Time);
    let drops_fraction = timed
        && (target == Dialect::MySql && source != Dialect::MySql
            || target == Dialect::Oracle && b.base() == "date");
    match (&a.class, &b.class) {
        (T::Exact { scale: x }, T::Exact { scale: Some(y) }) => x.is_none_or(|x| x > *y),
        (T::Float32 | T::Float64, T::Exact { .. }) => true,
        (T::Exact { scale }, T::Float32 | T::Float64) => {
            *scale != Some(0) || matches!(a.base(), "bigint" | "int8" | "number")
        }
        (T::Float64, T::Float32) => true,
        (T::Text { .. } | T::Char { .. }, T::Text { .. } | T::Char { .. })
            if one_byte(target, b) && !one_byte(source, a) =>
        {
            true
        }
        (T::Text { .. } | T::Char { .. }, T::Text { .. } | T::Char { .. }) => {
            match (length_of(a), length_of(b)) {
                (_, None) => false,
                (None, Some(_)) => true,
                (Some(x), Some(y)) => x > y,
            }
        }
        (T::Timestamp | T::Instant { .. }, T::Date) => true,
        (
            T::Instant { keeps_offset: true },
            T::Instant {
                keeps_offset: false,
            },
        ) => true,
        (T::Timestamp | T::Instant { .. } | T::Time, _) => {
            finer(source) && coarser(target) && !matches!(a.base(), "datetime" | "smalldatetime")
                || target == Dialect::SqlServer && matches!(b.base(), "datetime" | "smalldatetime")
                || drops_fraction && !whole_seconds
        }
        _ => false,
    }
}

struct Building<'a> {
    plan: &'a SyncPlan,
    source: End<'a>,
    target: End<'a>,
    facts: &'a Facts,
    fresh: &'a [TableName],
    out: Resolution,
}

/// `query` is the source as a table, when the plan reads a query. `fresh`
/// are tables this very run has made: they are known to be empty.
pub fn resolve(
    plan: &SyncPlan,
    source: End<'_>,
    target: End<'_>,
    facts: &Facts,
    query: Option<&Table>,
    fresh: &[TableName],
) -> Resolution {
    let mut b = Building {
        plan,
        source,
        target,
        facts,
        fresh,
        out: Resolution::default(),
    };
    b.ends();
    let mut tables: Vec<Resolved> = Vec::new();
    for (at, table) in plan.tables.iter().enumerate() {
        let from = query.or_else(|| find_table(&source.catalog.catalog, &table.source));
        let Some(from) = from else {
            b.out.blockers.push(say(
                "services.sync.source_missing",
                "{table_name} is not on the source.",
                &[("table_name", &table.source.to_string())],
            ));
            continue;
        };
        if let Some(resolved) = b.table(at, table, from) {
            tables.push(resolved);
        }
    }
    b.arrange(tables);
    b.out
}

impl Building<'_> {
    fn block(&mut self, message: DisplayMessage) {
        self.out.blockers.push(message);
    }

    fn warn(&mut self, message: DisplayMessage) {
        self.out.warnings.push(message);
    }

    /// Whether these are the databases the plan was made for, and two of them.
    fn ends(&mut self) {
        for (end, key) in [
            (self.source, &self.plan.source_key),
            (self.target, &self.plan.target_key),
        ] {
            if connection_key(&end.side.profile) != *key {
                self.block(say(
                    "services.sync.connection_moved",
                    "{connection_name} does not lead to the database this plan was made for. Make the plan again.",
                    &[("connection_name", &end.side.profile.name)],
                ));
            }
        }
        if self.source.side.dialect != self.target.side.dialect {
            if self.target.side.dialect == Dialect::Oracle {
                self.warn(say(
                    "services.sync.oracle_empty_text",
                    "Oracle stores empty text as NULL. Empty texts of the source are reported as changed after the copy.",
                    &[],
                ));
            }
            return;
        }
        let same =
            connection_key(&self.source.side.profile) == connection_key(&self.target.side.profile);
        let same = if same {
            Some(true)
        } else {
            self.source
                .catalog
                .identity
                .is_same(self.target.side.dialect, &self.target.catalog.identity)
        };
        match same {
            Some(false) => {}
            Some(true) => {
                // SQLite: one file cannot be read and written by two
                // connections at once. A server can copy between two tables.
                let file = self.target.side.dialect == Dialect::Sqlite;
                let own: Vec<String> = self
                    .plan
                    .tables
                    .iter()
                    .filter(|t| {
                        file || self.plan.query.is_none()
                            && same_table(self.target.side.dialect, &t.source, &t.target)
                    })
                    .map(|t| t.target.to_string())
                    .collect();
                for table in own {
                    self.block(say(
                        "services.sync.same_place",
                        "{table_name} would be copied onto its own database file or table.",
                        &[("table_name", &table)],
                    ));
                }
            }
            None if self.plan.different_databases => {}
            None => self.block(say(
                "services.sync.maybe_same_database",
                "The servers do not say whether these are two different databases. Confirm that they are.",
                &[],
            )),
        }
    }

    fn table(&mut self, at: usize, table: &SyncTable, from: &Table) -> Option<Resolved> {
        let (sd, td) = (self.source.side.dialect, self.target.side.dialect);
        for (catalog, name) in [
            (self.source.catalog, &table.source),
            (self.target.catalog, &table.target),
        ] {
            if catalog.hidden.rows.contains(name) {
                self.block(say(
                    "services.sync.rows_hidden",
                    "The server hides rows of {table_name} from this login, so a copy would not be complete.",
                    &[("table_name", &name.to_string())],
                ));
            }
        }
        let existing = find_table(&self.target.catalog.catalog, &table.target).cloned();
        if existing.is_none() {
            // A name that differs only in case would be made next to it.
            let near = self
                .target
                .catalog
                .catalog
                .tables
                .iter()
                .find(|t| {
                    t.name.schema.eq_ignore_ascii_case(&table.target.schema)
                        && t.name.table.eq_ignore_ascii_case(&table.target.table)
                })
                .map(|t| t.name.to_string());
            if let Some(near) = near {
                self.block(say(
                    "services.sync.name_differs_in_case",
                    "The target already has {table_name}, written in other letters.",
                    &[("table_name", &near)],
                ));
                return None;
            }
            if !table.create {
                self.block(say(
                    "services.sync.target_missing",
                    "{table_name} is not on the target. Turn on creating it, or pick another table.",
                    &[("table_name", &table.target.to_string())],
                ));
                return None;
            }
        }
        for mask in &table.masks {
            if from.column(&mask.column).is_none() {
                self.block(about(
                    "services.sync.mask_column_missing",
                    "{table_name}.{column_name} has a mask in the plan but is not on the source any more.",
                    &table.source,
                    &mask.column,
                ));
            }
        }
        let hidden = self.hidden_columns(table, from);
        let made = existing.is_none();
        let to = match &existing {
            Some(to) => to.clone(),
            None => self.new_table(table, from),
        };
        let mut pair = map_columns(from, &to);
        pair.source.clone_from(&table.source);
        // The source's key is of no use where the target may repeat it.
        let mut known_key = is_unique_on(&to, &pair);
        if !known_key && let Some(own) = own_key(&to, &pair) {
            pair.key = own;
            known_key = true;
        }
        let mut carries = Vec::new();
        let mut kept = Vec::new();
        for column in std::mem::take(&mut pair.columns) {
            let (Some(a), Some(b)) = (from.column(&column.source), to.column(&column.target))
            else {
                continue;
            };
            let covered = hidden.contains(&a.name)
                || is_hidden(
                    &self.target.side.masking,
                    &self.target.side.profile.masking,
                    &table.target,
                    &b.name,
                );
            let is_key = pair.key.contains(&a.name);
            let skip = |pair: &mut TablePair| {
                pair.skipped_source_columns.push(a.name.clone());
                pair.skipped_target_columns.push(b.name.clone());
            };
            if table.leave_out.contains(&a.name) {
                skip(&mut pair);
                continue;
            }
            if b.generated {
                // The server works it out; the proof still compares it.
                kept.push(column);
                continue;
            }
            match self.carry(table, (a, b), is_key, covered) {
                Some(carry) => {
                    if carry.comparison().is_some() {
                        kept.push(column);
                    } else {
                        skip(&mut pair);
                    }
                    carries.push(carry);
                }
                None => skip(&mut pair),
            }
        }
        pair.columns = kept;
        if !pair.key.iter().all(|k| {
            carries
                .iter()
                .any(|c| c.source.name == *k && c.comparison().is_some())
        }) {
            pair.key.clear();
            known_key = false;
        }
        for carry in &mut carries {
            carry.is_key = pair.key.contains(&carry.source.name);
        }
        if carries.is_empty() {
            self.block(say(
                "services.sync.nothing_to_copy",
                "{table_name} has no column that can be copied.",
                &[("table_name", &table.source.to_string())],
            ));
            return None;
        }
        // Only a key the target knows finds one row and no other.
        let key: Vec<usize> = pair
            .key
            .iter()
            .filter(|_| known_key)
            .filter_map(|k| carries.iter().position(|c| c.source.name == *k))
            .collect();
        let empty = made || self.fresh.contains(&table.target);
        if self.plan.query.is_some() && table.mode.removes_rows() && !made {
            self.warn(say(
                "services.sync.query_removes",
                "The source is a query. Every row of {table_name} that the query does not return is removed, also rows its WHERE leaves out.",
                &[("table_name", &table.target.to_string())],
            ));
        }
        if key.is_empty() && !empty && table.mode != Mode::Replace {
            self.block(say(
                "services.sync.needs_key",
                "{table_name} has no key to match rows by. Use Replace for it.",
                &[("table_name", &table.target.to_string())],
            ));
        }
        for name in to
            .columns
            .iter()
            .filter(|c| !c.generated && !pair.columns.iter().any(|p| p.target == c.name))
            .filter(|c| !carries.iter().any(|x| x.target.name == c.name))
            .map(|c| c.name.clone())
            .collect::<Vec<_>>()
        {
            self.warn(about(
                "services.sync.target_only_column",
                "{table_name}.{column_name} gets no value from the source.",
                &table.target,
                &name,
            ));
        }
        let mut names = std::collections::HashSet::new();
        let twice = carries
            .iter()
            .map(|c| c.target.name.to_lowercase())
            .find(|name| made && !names.insert(name.clone()));
        if let Some(name) = twice {
            self.block(say(
                "services.sync.names_collide",
                "Two columns of {table_name} would both be named {column_name}.",
                &[
                    ("table_name", &table.target.to_string()),
                    ("column_name", &name),
                ],
            ));
        }
        let create = made.then(|| self.create_sql(table, from, &carries));
        if made {
            self.warn(say(
                "services.sync.creates_table",
                "{table_name} is created before the copy and stays, empty, if the copy stops. Its indexes, foreign keys and automatic numbers are not copied; use Schema Compare for those.",
                &[("table_name", &table.target.to_string())],
            ));
        }
        let own = |name: &TableName| same_table(td, name, &table.target);
        let triggers: Vec<String> = self
            .facts
            .triggers
            .iter()
            .filter(|(name, _)| own(name))
            .map(|(_, trigger)| trigger.clone())
            .collect();
        for trigger in &triggers {
            self.warn(say(
                "services.sync.trigger_runs",
                "Trigger {trigger_name} on {table_name} runs for every row written, and what it does is not counted here.",
                &[
                    ("trigger_name", trigger),
                    ("table_name", &table.target.to_string()),
                ],
            ));
        }
        let no_rollback = self.facts.no_rollback.iter().any(own);
        if no_rollback {
            self.warn(say(
                "services.sync.no_rollback",
                "{table_name} is stored by an engine without transactions. Rows written to it stay if the run stops.",
                &[("table_name", &table.target.to_string())],
            ));
        }
        let read_source = {
            let list: Vec<String> = carries.iter().map(|carry| source_expr(sd, carry)).collect();
            let from = match &self.plan.query {
                Some(sql) => format!("({}\n) sqlly_query", bare(sql)),
                None => sd.table(&table.source.schema, &table.source.table),
            };
            format!("SELECT {} FROM {from}", list.join(", "))
        };
        let read_target = {
            let list: Vec<String> = carries
                .iter()
                .filter(|carry| carry.decides())
                .filter_map(|carry| {
                    let kind = carry.comparison()?.target.kind;
                    let name = td.quote(&carry.target.name);
                    Some(read_expr(td, &carry.target.ty, kind, &name))
                })
                .collect();
            format!(
                "SELECT {} FROM {}",
                list.join(", "),
                td.table(&table.target.schema, &table.target.table)
            )
        };
        let sequences = if td == Dialect::Postgres {
            self.target
                .catalog
                .sequences
                .iter()
                .flatten()
                .filter(|s| own(&s.table) && carries.iter().any(|c| c.target.name == s.column))
                .cloned()
                .collect()
        } else {
            Vec::new()
        };
        Some(Resolved {
            at,
            table: table.clone(),
            has_numbered: carries.iter().any(|c| c.numbered),
            carries,
            key,
            create,
            read_source,
            read_target,
            pair,
            sequences,
            has_triggers: !triggers.is_empty() || !self.facts.triggers_read,
            no_rollback,
            reached: Vec::new(),
            empty,
        })
    }

    /// Source columns whose values a masking rule covers.
    fn hidden_columns(&self, table: &SyncTable, from: &Table) -> Vec<String> {
        let side = self.source.side;
        let names: Vec<String> = from.columns.iter().map(|c| c.name.clone()).collect();
        let flags: Vec<bool> = match &self.plan.query {
            // A value that cannot be traced to a column counts as covered.
            Some(sql) => {
                columns_for_ai(&side.masking, &side.profile.masking, sql, &names).hide(true)
            }
            None => names
                .iter()
                .map(|name| is_hidden(&side.masking, &side.profile.masking, &table.source, name))
                .collect(),
        };
        names
            .into_iter()
            .zip(flags)
            .filter(|(_, hidden)| *hidden)
            .map(|(name, _)| name)
            .collect()
    }

    /// The table that would be made, as the catalog will describe it.
    fn new_table(&self, table: &SyncTable, from: &Table) -> Table {
        let (source, target) = (
            self.source.side.profile.database_type,
            self.target.side.profile.database_type,
        );
        let cased = |name: &String| self.plan.casing.apply(name);
        Table {
            name: table.target.clone(),
            columns: from
                .columns
                .iter()
                .map(|c| {
                    let mapped = map_column_type(&c.ty.declared, source, target);
                    Column {
                        name: cased(&c.name),
                        ty: type_of(self.target.side.dialect, &mapped.target_ddl),
                        nullable: c.nullable,
                        generated: false,
                    }
                })
                .collect(),
            primary_key: from
                .primary_key
                .as_ref()
                .map(|key| key.iter().map(cased).collect()),
            unique_keys: Vec::new(),
        }
    }

    fn create_sql(&self, table: &SyncTable, from: &Table, carries: &[Carry]) -> String {
        let key = from.primary_key.clone().unwrap_or_default();
        // A key with a column left out would not be one.
        let whole = key
            .iter()
            .all(|k| carries.iter().any(|c| c.source.name == *k));
        let made = TransferTable {
            schema: Some(table.target.schema.clone()),
            name: table.target.table.clone(),
            columns: carries
                .iter()
                .map(|c| TransferColumn {
                    name: c.target.name.clone(),
                    source_type: c.source.ty.declared.clone(),
                    nullable: c.target.nullable,
                    is_identity: false,
                    pk_ordinal: key
                        .iter()
                        .position(|k| whole && *k == c.source.name)
                        .and_then(|at| i64::try_from(at + 1).ok()),
                })
                .collect(),
            depends_on: Vec::new(),
        };
        let plan = TransferPlan {
            source: self.source.side.profile.database_type,
            target: self.target.side.profile.database_type,
            target_schema: Some(table.target.schema.clone()),
            mode: TransferMode::CreateTable,
            casing: NameCasing::AsIs,
            tables: Vec::new(),
        };
        create_table_sql(&plan, &made).0
    }

    fn carry(
        &mut self,
        table: &SyncTable,
        (a, b): (&Column, &Column),
        is_key: bool,
        covered: bool,
    ) -> Option<Carry> {
        let (sd, td) = (self.source.side.dialect, self.target.side.dialect);
        for (catalog, name, column) in [
            (self.source.catalog, &table.source, &a.name),
            (self.target.catalog, &table.target, &b.name),
        ] {
            if catalog
                .hidden
                .columns
                .contains(&(name.clone(), column.clone()))
            {
                self.block(about(
                    "services.sync.values_hidden",
                    "The server shows this login altered values of {table_name}.{column_name}, not the real ones.",
                    name,
                    column,
                ));
            }
        }
        let pg = self
            .facts
            .pg_columns
            .iter()
            .find(|c| c.table == table.target && c.column == b.name);
        let numbered = match td {
            Dialect::Postgres => pg.is_some_and(|c| c.identity),
            Dialect::SqlServer => self
                .target
                .catalog
                .sequences
                .iter()
                .flatten()
                .any(|s| s.table == table.target && s.column == b.name),
            _ => false,
        };
        let cast = pg.map(|c| c.cast.clone());
        let always = self
            .facts
            .always_numbered
            .iter()
            .any(|(name, column)| *name == table.target && *column == b.name);
        if always {
            self.block(about(
                "services.sync.always_numbered",
                "{table_name}.{column_name} is always numbered by Oracle, so the source value cannot be kept. Change it to GENERATED BY DEFAULT, or leave it out.",
                &table.target,
                &b.name,
            ));
        }
        let carry = |how| Carry {
            source: a.clone(),
            target: b.clone(),
            how,
            is_key,
            numbered,
            deferred: false,
            cast: cast.clone(),
            hidden: covered,
        };
        let chosen = match table.mask(&a.name) {
            Some(Mask::Real) => None,
            Some(mask) => Some(mask.clone()),
            None if covered => {
                let fallback = [Mask::Null, Mask::Hash]
                    .into_iter()
                    .find(|mask| !is_key && mask_fits(mask, &b.ty, b.nullable));
                if fallback.is_none() {
                    self.block(about(
                        "services.sync.mask_needed",
                        "{table_name}.{column_name} is covered by a masking rule and cannot be masked by itself. Choose a mask, leave it out, or choose to copy the real value.",
                        &table.source,
                        &a.name,
                    ));
                }
                Some(fallback?)
            }
            None => None,
        };
        if let Some(mask) = chosen {
            if is_key {
                self.block(about(
                    "services.sync.mask_on_key",
                    "{table_name}.{column_name} is part of a key, so it cannot be masked.",
                    &table.source,
                    &a.name,
                ));
            } else if !mask_fits(&mask, &b.ty, b.nullable) {
                self.block(about(
                    "services.sync.mask_unfit",
                    "The mask of {table_name}.{column_name} does not fit the target column.",
                    &table.source,
                    &a.name,
                ));
            }
            self.warn(about(
                "services.sync.masked_column",
                "{table_name}.{column_name} is masked and will not be compared. Rows that need no other change keep the value they have now.",
                &table.source,
                &a.name,
            ));
            return Some(carry(How::Masked(mask)));
        }
        let forms = self.plan.tolerances.clone();
        let reading = reading_only(&forms);
        let zone = forms
            .assume_time_zone
            .as_deref()
            .and_then(|zone| zone.parse::<chrono_tz::Tz>().ok());
        let codec = |dialect: Dialect,
                     ty: &ColumnType,
                     kind: Kind,
                     fixed_char: FixedChar,
                     tolerances: &Tolerances| ColumnCodec {
            dialect,
            class: ty.class.clone(),
            kind,
            fixed_char,
            is_key,
            tolerances: tolerances.clone(),
            zone,
        };
        let writer = |from: Dialect, ty: &ColumnType, kind: Kind| Writer {
            codec: codec(from, ty, kind, FixedChar::Neither, &reading),
            dialect: td,
            target: b.ty.clone(),
        };
        let rule = pair_rule((sd, &a.ty), (td, &b.ty), None, &forms);
        let why = match rule {
            Ok(rule) if is_writable(td, &b.ty) => {
                if loses(sd, &a.ty, td, &b.ty) {
                    let [t, c] = at(&table.source, &a.name);
                    self.warn(say(
                        "services.sync.loses_detail",
                        "{table_name}.{column_name}: {source_type} to {target_type} can lose detail. Values that change are reported after the copy.",
                        &[
                            (t.0, &t.1),
                            (c.0, &c.1),
                            ("source_type", &a.ty.declared),
                            ("target_type", &b.ty.declared),
                        ],
                    ));
                }
                let fixed = |ty: &ColumnType| matches!(ty.class, TypeClass::Char { .. });
                let fixed_char = match (fixed(&a.ty), fixed(&b.ty)) {
                    (true, true) if rule.kind == Kind::Text => FixedChar::Both,
                    (false, false) => FixedChar::Neither,
                    _ => FixedChar::One,
                };
                return Some(carry(How::Compared(Box::new(Comparison {
                    writer: writer(sd, &a.ty, rule.kind),
                    again: writer(td, &b.ty, rule.kind),
                    source: codec(sd, &a.ty, rule.kind, fixed_char, &forms),
                    target: codec(td, &b.ty, rule.kind, fixed_char, &forms),
                }))));
            }
            Ok(_) => Incomparable::NoExactText,
            Err(Incomparable::Xml) if text_like(&a.ty) && text_like(&b.ty) => {
                self.warn(about(
                    "services.sync.copied_not_compared",
                    "{table_name}.{column_name} is copied but not compared, because every server rewrites XML.",
                    &table.source,
                    &a.name,
                ));
                return Some(carry(How::Copied(Box::new(writer(sd, &a.ty, Kind::Text)))));
            }
            Err(why) => why,
        };
        let [t, c] = at(&table.source, &a.name);
        let reason = why.message();
        self.warn(
            DisplayMessage::new(
                "services.sync.column_left_out",
                format!("{}.{} is not copied: {reason}", t.1, c.1),
            )
            .with_arg("table_name", t.1)
            .with_arg("column_name", c.1)
            .with_message_arg("reason", reason),
        );
        None
    }

    fn lock_refusals(&self, tables: &[Resolved]) -> Vec<DisplayMessage> {
        let db = self.target.side.profile.database_type;
        let mut out: Vec<DisplayMessage> = unfit(db, self.plan.commit).into_iter().collect();
        // A new table is made before the transaction. Someone could write to
        // it, and a lock that is then not given would come after a change.
        if tables.iter().any(|t| t.create.is_some()) {
            out.push(say(
                "services.sync.lock_new_tables",
                "The target cannot be locked in a run that makes new tables. Make them in a run without the lock first.",
                &[],
            ));
        }
        out.extend(tables.iter().filter(|t| t.no_rollback).map(|t| {
            say(
                "services.sync.lock_no_transactions",
                "{table_name} cannot be locked: its storage engine has no transactions.",
                &[("table_name", &t.table.target.to_string())],
            )
        }));
        out
    }

    /// Foreign keys, deletes and transactions, over all tables together.
    fn arrange(&mut self, mut tables: Vec<Resolved>) {
        let td = self.target.side.dialect;
        let mut links: Vec<Link> = Vec::new();
        for object in &self.target.catalog.objects {
            let (ObjectKind::ForeignKey, Some((parent, _))) = (object.kind, &object.references)
            else {
                continue;
            };
            let place = |name: &TableName| {
                tables
                    .iter()
                    .position(|t| same_table(td, &t.table.target, name))
            };
            let (Some(child), Some(parent)) = (place(&object.table), place(parent)) else {
                continue;
            };
            let table = &tables[child];
            let breakable = !table.key.is_empty()
                && object.columns.iter().all(|name| {
                    table.carries.iter().any(|c| {
                        c.target.name == *name
                            && c.target.nullable
                            && !c.is_key
                            && !c.numbered
                            && c.comparison().is_some()
                    })
                });
            links.push(Link {
                child,
                parent,
                name: object.name.clone(),
                columns: object.columns.clone(),
                breakable,
            });
        }
        for link in &links {
            let masked = tables[link.child].carries.iter().find(|c| {
                link.columns.contains(&c.target.name)
                    && matches!(&c.how, How::Masked(mask) if *mask != Mask::Null)
            });
            if let Some(masked) = masked {
                let message = about(
                    "services.sync.mask_on_key",
                    "{table_name}.{column_name} is part of a key, so it cannot be masked.",
                    &tables[link.child].table.source,
                    &masked.source.name,
                );
                self.block(message);
            }
        }
        let found = order(tables.len(), &links);
        for at in &found.stuck {
            self.block(say(
                "services.sync.closed_circle",
                "Foreign key {constraint_name} closes a circle of tables, and its columns cannot be empty for a moment to open it.",
                &[("constraint_name", &links[*at].name)],
            ));
        }
        for at in &found.deferred {
            let link = &links[*at];
            for carry in &mut tables[link.child].carries {
                carry.deferred |= link.columns.contains(&carry.target.name);
            }
        }
        self.deletes(&mut tables);
        if self.plan.commit == Commit::PerTable {
            if self.plan.removes_rows() || !found.deferred.is_empty() {
                self.block(say(
                    "services.sync.per_table_unfit",
                    "One transaction per table works only for Merge, without circular foreign keys.",
                    &[],
                ));
            }
            self.warn(say(
                "services.sync.state_per_table",
                "Each table is saved on its own. If the run stops, finished tables stay changed and the others are unchanged.",
                &[],
            ));
        } else if !tables.iter().any(|t| t.no_rollback) {
            self.warn(say(
                "services.sync.state_whole",
                "All rows are written in one transaction. If the run stops, every row on the target is as it was.",
                &[],
            ));
        }
        let refusals = self.lock_refusals(&tables);
        if !self.plan.lock_target {
            if tables.iter().any(|t| !t.empty) {
                self.warn(others_changes());
            }
        } else if refusals.is_empty() {
            self.warn(others_wait(td));
        } else {
            for why in &refusals {
                self.block(why.clone());
            }
        }
        self.out.lock_refusals = refusals;
        if !self.target.catalog.objects_read {
            self.warn(say(
                "services.sync.foreign_keys_unknown",
                "Could not read the target's foreign keys, so the order of tables is a guess. A wrong order stops the run and nothing is saved.",
                &[],
            ));
            if self.plan.commit == Commit::PerTable {
                self.block(say(
                    "services.sync.foreign_keys_needed",
                    "One transaction per table needs the target's foreign keys, and they could not be read.",
                    &[],
                ));
            }
        }
        if !self.facts.triggers_read {
            self.warn(say(
                "services.sync.triggers_unknown",
                "Could not read which triggers the target tables have.",
                &[],
            ));
        }
        if td == Dialect::Oracle
            && self
                .target
                .catalog
                .sequences
                .iter()
                .flatten()
                .any(|s| tables.iter().any(|t| t.table.target == s.table))
        {
            self.warn(say(
                "services.sync.oracle_numbers",
                "Oracle does not move automatic numbers past the copied values. Do that before the application adds rows.",
                &[],
            ));
        }
        let mut slots: Vec<Option<Resolved>> = tables.into_iter().map(Some).collect();
        self.out.tables = found
            .tables
            .iter()
            .filter_map(|at| slots[*at].take())
            .collect();
    }

    /// A delete may not reach rows that nobody was asked about.
    fn deletes(&mut self, tables: &mut [Resolved]) {
        let td = self.target.side.dialect;
        for at in 0..tables.len() {
            let mode = tables[at].table.mode;
            if !mode.removes_rows() {
                continue;
            }
            let target = tables[at].table.target.clone();
            if !self.facts.spreads_read {
                self.block(say(
                    "services.sync.spread_unknown",
                    "Could not read whether removing rows of {table_name} would change other tables.",
                    &[("table_name", &target.to_string())],
                ));
                continue;
            }
            let mut reached: Vec<Reached> = Vec::new();
            for spread in &self.facts.spreads {
                if !same_table(td, &spread.parent, &target) {
                    continue;
                }
                let child = tables
                    .iter()
                    .find(|t| same_table(td, &t.table.target, &spread.child))
                    .map(|t| t.table.mode);
                // Replace empties its tables before anything is written, so
                // the child must be written again in full. Mirror removes
                // last, and checks that no row still points at the one to go.
                // MySQL cannot ask that of the table it deletes from.
                let itself = same_table(td, &spread.child, &target);
                let links = match (mode, child) {
                    (Mode::Replace, Some(Mode::Replace)) => Some(Vec::new()),
                    (Mode::Mirror, Some(child))
                        if child.removes_rows() && !(itself && td == Dialect::MySql) =>
                    {
                        self.links(&spread.child, &target)
                    }
                    _ => None,
                };
                if let Some(links) = links {
                    for link in links {
                        if !reached.contains(&link) {
                            reached.push(link);
                        }
                    }
                    continue;
                }
                self.block(say(
                    "services.sync.delete_spreads",
                    "Removing rows of {table_name} would also change {child_name}, through {constraint_name}. Use Merge, or use Replace for both tables.",
                    &[
                        ("table_name", &target.to_string()),
                        ("child_name", &spread.child.to_string()),
                        ("constraint_name", &spread.constraint),
                    ],
                ));
            }
            tables[at].reached = reached;
        }
    }

    /// The columns of every foreign key between two tables; `None` when they
    /// are not all known.
    fn links(&self, child: &TableName, parent: &TableName) -> Option<Vec<Reached>> {
        let td = self.target.side.dialect;
        let mut out = Vec::new();
        for object in &self.target.catalog.objects {
            let (ObjectKind::ForeignKey, Some((to, columns))) = (object.kind, &object.references)
            else {
                continue;
            };
            if !same_table(td, &object.table, child) || !same_table(td, to, parent) {
                continue;
            }
            if columns.is_empty() || columns.len() != object.columns.len() {
                return None;
            }
            out.push(Reached {
                child: object.table.clone(),
                columns: object
                    .columns
                    .iter()
                    .cloned()
                    .zip(columns.iter().cloned())
                    .collect(),
            });
        }
        (!out.is_empty()).then_some(out)
    }
}

/// The target's own keys, by their source columns.
fn own_keys(to: &Table, pair: &TablePair) -> Vec<Vec<String>> {
    let source_of = |name: &String| {
        let mapped = pair.columns.iter().find(|c| c.target == *name)?;
        Some(mapped.source.clone())
    };
    to.primary_key
        .iter()
        .chain(&to.unique_keys)
        .filter(|key| !key.is_empty())
        .filter_map(|key| key.iter().map(source_of).collect())
        .collect()
}

/// Whether the target itself keeps the pair's key from repeating.
fn is_unique_on(to: &Table, pair: &TablePair) -> bool {
    own_keys(to, pair)
        .iter()
        .any(|own| own.iter().all(|column| pair.key.contains(column)))
}

fn own_key(to: &Table, pair: &TablePair) -> Option<Vec<String>> {
    own_keys(to, pair).into_iter().next()
}

fn text_like(ty: &ColumnType) -> bool {
    matches!(ty.class, TypeClass::Xml | TypeClass::Text { .. })
}

/// The statement without what would end it inside brackets.
pub fn bare(sql: &str) -> &str {
    sql.trim().trim_end_matches(';').trim_end()
}

fn source_expr(dialect: Dialect, carry: &Carry) -> String {
    let name = dialect.quote(&carry.source.name);
    match &carry.how {
        How::Compared(c) => read_expr(dialect, &carry.source.ty, c.source.kind, &name),
        How::Copied(_) => read_expr(dialect, &carry.source.ty, Kind::Text, &name),
        // Not read at all: what never arrives cannot leak.
        How::Masked(Mask::Hash) => read_expr(dialect, &carry.source.ty, Kind::Text, &name),
        How::Masked(_) => "NULL".to_string(),
    }
}

/// The tables of a catalog that a plan does not mention.
pub fn others<'a>(
    catalog: &'a Catalog,
    named: &'a [TableName],
) -> impl Iterator<Item = &'a TableName> {
    catalog
        .tables
        .iter()
        .map(|t| &t.name)
        .filter(|name| !named.contains(name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spelled_types_are_read_with_their_arguments() {
        let ty = type_of(Dialect::SqlServer, "decimal(18,2)");
        assert_eq!(ty.class, TypeClass::Exact { scale: Some(2) });
        let ty = type_of(Dialect::SqlServer, "nvarchar(max)");
        assert_eq!(ty.class, TypeClass::Text { large: true });
        let ty = type_of(Dialect::Oracle, "timestamp(6) with time zone");
        assert_eq!(ty.class, TypeClass::Instant { keeps_offset: true });
        let ty = type_of(Dialect::MySql, "bigint unsigned");
        assert_eq!(ty.class, TypeClass::Exact { scale: Some(0) });
        assert_eq!(
            length_of(&type_of(Dialect::Postgres, "varchar(20)")),
            Some(20)
        );
    }

    #[test]
    fn loss_is_seen_before_it_happens() {
        let ms = |t: &str| type_of(Dialect::SqlServer, t);
        let pg = |t: &str| type_of(Dialect::Postgres, t);
        let loses =
            |a: &str, b: &str| super::loses(Dialect::SqlServer, &ms(a), Dialect::Postgres, &pg(b));
        assert!(loses("decimal(18,4)", "numeric(18,2)"));
        assert!(!loses("decimal(18,2)", "numeric(18,2)"));
        assert!(loses("nvarchar(50)", "varchar(20)"));
        assert!(!loses("nvarchar(50)", "text"));
        assert!(loses("datetimeoffset", "timestamp with time zone"));
        assert!(loses("datetime2", "timestamp"));
        assert!(!loses("int", "integer"));

        let pg_to = |a: &str, target, b: &str| {
            super::loses(Dialect::Postgres, &pg(a), target, &type_of(target, b))
        };
        // MySQL rounds to whole seconds, and Oracle's DATE has no fraction.
        assert!(pg_to("timestamp", Dialect::MySql, "datetime"));
        assert!(pg_to("timestamp", Dialect::Oracle, "date"));
        assert!(!pg_to("timestamp", Dialect::MySql, "varchar(40)"));
        assert!(pg_to("varchar(20)", Dialect::SqlServer, "varchar(20)"));
        assert!(!pg_to("varchar(20)", Dialect::SqlServer, "nvarchar(20)"));
    }

    #[test]
    fn a_query_with_a_fixed_length_column_keeps_empty_text_empty() {
        let name = TableName {
            schema: String::new(),
            table: "query".into(),
        };
        let columns = [ResultColumn {
            name: "code".into(),
            data_type: "char".into(),
            nullable: true,
        }];
        let class = |partner: Option<&str>| {
            let table = query_table(Dialect::MySql, &name, &columns, |_| {
                partner.map(|t| type_of(Dialect::Postgres, t))
            });
            table.columns[0].ty.class.clone()
        };
        assert_eq!(class(None), TypeClass::Text { large: false });
        assert_eq!(class(Some("varchar(9)")), TypeClass::Text { large: false });
        assert_eq!(class(Some("character(9)")), TypeClass::Char { length: 9 });
    }
}
