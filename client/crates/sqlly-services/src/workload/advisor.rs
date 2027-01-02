//! Indexes for a whole workload: what the plans of the heaviest statements
//! ask for, merged, checked against the indexes that exist, and costed by the
//! server where it can cost an index it does not have.
//!
//! Without such an estimate a suggestion is a candidate. Nothing here says
//! how much faster anything gets.

use std::collections::{BTreeMap, BTreeSet};

use sqlly_intel::plans::{
    ExecutionPlan, ExplainOptions, IndexDdl, IndexDdlDialect, IndexWish, PlanContext, PlanDialect,
    SchemaIndex, SchemaTable, explain_sql_with_options, index_wishes, parse_captured_plan,
    plan_with_context,
};
use tokio_util::sync::CancellationToken;

use super::capture::{CaptureError, Captured, Origin, capture, run_script};
use super::catalog::{Catalog, read_catalog};
use super::snapshot::Ranking;
use super::stats::pg_facts;
use super::{Engine, Target, literal};
use crate::query::EPHEMERAL_LANE_PREFIX;
use crate::tool_read::{ReadError, ToolTable};

/// Statements planned for one analysis.
pub const STATEMENTS: usize = 25;

/// Candidates costed with HypoPG, and statements costed for each.
const COSTED: usize = 10;
const COSTED_STATEMENTS: usize = 3;

/// What a suggestion rests on.
#[derive(Clone, Debug, PartialEq)]
pub enum Basis {
    /// The plans suggest it. Nobody has costed it.
    Candidate,
    /// PostgreSQL planned the statements with and without it (HypoPG). In
    /// planner units, weighted by calls.
    Planner { before: f64, after: f64 },
    /// SQL Server recorded this need itself while compiling queries.
    Server { impact_percent: f64, uses: f64 },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Overlap {
    /// The new index does everything this one does.
    Replaces(String),
    /// Starts with the same column.
    SharesFirstColumn(String),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Candidate {
    pub schema: String,
    pub table: String,
    pub key: Vec<String>,
    pub descending: Vec<String>,
    pub include: Vec<String>,
    /// Statement id to the share of its time spent where the index would
    /// help, heaviest first.
    pub statements: Vec<(String, f64)>,
    /// Time spent in those steps during the period. An upper bound on what
    /// the index can save, not a promise.
    pub time_ms: f64,
    pub basis: Basis,
    /// [`TableFacts::writes`](super::catalog::TableFacts::writes).
    pub writes: Option<f64>,
    /// Indexes the table already has. Each one adds work to every write.
    pub existing: usize,
    pub overlaps: Vec<Overlap>,
    pub script: String,
}

#[derive(Clone, Debug, Default)]
pub struct Advice {
    pub candidates: Vec<Candidate>,
    /// Statements whose plan was read.
    pub planned: usize,
    /// Statements without a plan, and why.
    pub skipped: Vec<(String, CaptureError)>,
    /// Share of the ranked time the planned statements account for.
    pub covered: f64,
    pub catalog_truncated: bool,
    /// HypoPG is installed but costing failed, in the server's words.
    pub costing_error: Option<String>,
    /// PostgreSQL without HypoPG.
    pub hypopg_missing: bool,
    /// SQL Server's own records could not be read, in its words.
    pub records_error: Option<String>,
}

/// One statement and its plan.
struct Planned {
    id: String,
    text: String,
    origin: Origin,
    calls: f64,
    total_ms: f64,
    plans: Vec<ExecutionPlan>,
}

pub async fn advise(
    target: &Target,
    ranking: &Ranking,
    cancel: &CancellationToken,
) -> Result<Advice, ReadError> {
    let mut advice = Advice::default();
    let (Some(dialect), true) = (
        crate::plan_dialect(target.profile.database_type),
        target.engine.has_indexes_and_locks(),
    ) else {
        return Ok(advice);
    };
    let mut planned: Vec<Planned> = Vec::new();
    let mut databases: Vec<Option<String>> = Vec::new();
    for statement in ranking.statements.iter().take(STATEMENTS) {
        match capture(target, statement, cancel).await {
            Ok(Captured { origin, sql, plans }) => {
                advice.covered += statement.share;
                databases.push(statement.database.clone());
                // Several stored plans: the one used last is the one to fix.
                planned.push(Planned {
                    id: statement.id.clone(),
                    text: sql,
                    origin,
                    calls: statement.counters.calls,
                    total_ms: statement.counters.total_ms,
                    plans: plans.into_iter().next().unwrap_or_default(),
                });
            }
            Err(CaptureError::Read(ReadError::Cancelled)) => return Err(ReadError::Cancelled),
            Err(error) => advice.skipped.push((statement.id.clone(), error)),
        }
    }
    advice.planned = planned.len();
    // MySQL prints aliases; the statement's own text says what they stand
    // for.
    for (statement, database) in planned.iter_mut().zip(databases) {
        let context = PlanContext::new().with_query_text(Some(&statement.text));
        statement.plans = statement
            .plans
            .iter()
            .map(|plan| plan_with_context(plan, &context))
            .collect();
        if matches!(target.engine, Engine::MySql | Engine::MariaDb) {
            name_database(&mut statement.plans, database.as_deref());
        }
    }
    let records = if target.engine == Engine::SqlServer {
        match target.read(MISSING_INDEX_SQL, cancel).await {
            Ok(table) => parse_records(&table),
            Err(ReadError::Cancelled) => return Err(ReadError::Cancelled),
            Err(error) => {
                advice.records_error = Some(error.to_string());
                Vec::new()
            }
        }
    } else {
        Vec::new()
    };
    let mut tables: BTreeSet<String> = planned
        .iter()
        .flat_map(|s| &s.plans)
        .flat_map(|plan| &plan.nodes)
        .filter_map(|node| node.relation.as_deref())
        .map(bare)
        .collect();
    tables.extend(records.iter().map(|record| record.wish.table.clone()));
    let catalog = read_catalog(target, dialect, &tables, cancel).await?;
    advice.catalog_truncated = catalog.truncated;
    advice.candidates = candidates(dialect, &catalog, &planned, records);

    if target.engine == Engine::Postgres && !advice.candidates.is_empty() {
        let facts = pg_facts(target, cancel).await?;
        match facts.hypopg_schema {
            None => advice.hypopg_missing = true,
            Some(schema) => {
                let schema = IndexDdlDialect::Postgres.quote(&schema);
                // Hypothetical indexes live in one server session. A session
                // of our own keeps them out of the plans the user captures,
                // and it is closed after each script, also a failed one.
                let session = format!(
                    "{EPHEMERAL_LANE_PREFIX}workload-hypopg-{}",
                    uuid::Uuid::new_v4()
                );
                for candidate in advice.candidates.iter_mut().take(COSTED) {
                    match cost(target, &session, &schema, candidate, &planned, cancel).await {
                        Ok(basis) => candidate.basis = basis,
                        Err(ReadError::Cancelled) => return Err(ReadError::Cancelled),
                        Err(error) => advice.costing_error = Some(error.to_string()),
                    }
                }
            }
        }
    }
    Ok(advice)
}

/// A MySQL plan does not say which database a table is in. Unless the
/// statement did, it is the one it ran in.
fn name_database(plans: &mut [ExecutionPlan], database: Option<&str>) {
    for node in plans.iter_mut().flat_map(|plan| &mut plan.nodes) {
        if node.relation.is_some() && node.schema.is_none() {
            node.schema = database.map(str::to_string);
        }
    }
}

/// A need SQL Server recorded.
struct Record {
    wish: IndexWish,
    impact_percent: f64,
    uses: f64,
}

const MISSING_INDEX_SQL: &str = "SELECT TOP (100) \
     OBJECT_SCHEMA_NAME(d.object_id, d.database_id) AS schema_name, \
     OBJECT_NAME(d.object_id, d.database_id) AS table_name, \
     d.equality_columns, d.inequality_columns, d.included_columns, \
     s.user_seeks + s.user_scans AS uses, s.avg_user_impact AS impact \
     FROM sys.dm_db_missing_index_group_stats s \
     JOIN sys.dm_db_missing_index_groups g ON g.index_group_handle = s.group_handle \
     JOIN sys.dm_db_missing_index_details d ON d.index_handle = g.index_handle \
     WHERE d.database_id = DB_ID() \
     ORDER BY s.avg_total_user_cost * s.avg_user_impact * (s.user_seeks + s.user_scans) DESC";

fn parse_records(table: &ToolTable) -> Vec<Record> {
    (0..table.rows.len())
        .filter_map(|row| {
            let columns = |name: &str| {
                table
                    .text(row, &[name])
                    .map(|text| bracketed(&text))
                    .unwrap_or_default()
            };
            // Equality columns go before the others in the key.
            let mut key = columns("equality_columns");
            key.extend(columns("inequality_columns"));
            if key.is_empty() {
                return None;
            }
            Some(Record {
                wish: IndexWish {
                    schema: table.text(row, &["schema_name"]),
                    table: table.text(row, &["table_name"])?,
                    key,
                    descending: Vec::new(),
                    include: columns("included_columns"),
                    node_id: None,
                    impact: None,
                    exists: None,
                },
                impact_percent: table.number(row, &["impact"])?,
                uses: table.number(row, &["uses"]).unwrap_or(0.0),
            })
        })
        .collect()
}

/// `[a], [b]]c]` as names.
fn bracketed(text: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '[' {
            continue;
        }
        let mut name = String::new();
        while let Some(c) = chars.next() {
            if c != ']' {
                name.push(c);
            } else if chars.peek() == Some(&']') {
                chars.next();
                name.push(']');
            } else {
                break;
            }
        }
        names.push(name);
    }
    names
}

/// The last part of a possibly quoted, possibly qualified name.
fn bare(name: &str) -> String {
    let last = if name.ends_with([']', '"', '`']) {
        name
    } else {
        name.rsplit('.').next().unwrap_or(name)
    };
    last.trim_matches(['[', ']', '"', '`']).to_string()
}

fn starts_with(long: &[String], short: &[String]) -> bool {
    short.len() <= long.len()
        && short
            .iter()
            .zip(long)
            .all(|(a, b)| a.eq_ignore_ascii_case(b))
}

fn has(list: &[String], name: &str) -> bool {
    list.iter().any(|item| item.eq_ignore_ascii_case(name))
}

fn candidates(
    dialect: PlanDialect,
    catalog: &Catalog,
    planned: &[Planned],
    records: Vec<Record>,
) -> Vec<Candidate> {
    let Some(ddl) = IndexDdlDialect::for_plan(dialect) else {
        return Vec::new();
    };
    let context = PlanContext::new().with_schema(Some(&catalog.schema));
    let mut out: Vec<Candidate> = Vec::new();
    for statement in planned {
        for wish in statement
            .plans
            .iter()
            .flat_map(|plan| index_wishes(plan, &context))
        {
            // No share means the plan gives nothing to weigh it by.
            let share = wish.impact.map_or(0.0, |impact| impact.share);
            if let Some(at) = merge(&mut out, catalog, &wish) {
                let served = &mut out[at].statements;
                match served.iter_mut().find(|(id, _)| *id == statement.id) {
                    // Two steps of one statement: their shares can overlap.
                    Some((_, known)) => *known = known.max(share),
                    None => served.push((statement.id.clone(), share)),
                }
            }
        }
    }
    for record in records {
        if let Some(at) = merge(&mut out, catalog, &record.wish) {
            // Several records can end in one candidate. Keep the one used
            // most.
            let known = match out[at].basis {
                Basis::Server { uses, .. } => uses,
                _ => -1.0,
            };
            if record.uses > known {
                out[at].basis = Basis::Server {
                    impact_percent: record.impact_percent,
                    uses: record.uses,
                };
            }
        }
    }
    let totals: BTreeMap<&str, f64> = planned
        .iter()
        .map(|s| (s.id.as_str(), s.total_ms))
        .collect();
    let time = |(id, share): &(String, f64)| totals.get(id.as_str()).unwrap_or(&0.0) * share;
    for candidate in &mut out {
        candidate
            .statements
            .sort_by(|a, b| time(b).total_cmp(&time(a)));
        candidate.time_ms = candidate.statements.iter().map(time).sum();
        check_existing(candidate, catalog);
        candidate.script = script(candidate, ddl, catalog);
    }
    out.sort_by(|a, b| {
        b.time_ms
            .total_cmp(&a.time_ms)
            .then_with(|| uses(b).total_cmp(&uses(a)))
            .then_with(|| (&a.table, &a.key).cmp(&(&b.table, &b.key)))
    });
    out
}

fn uses(candidate: &Candidate) -> f64 {
    match candidate.basis {
        Basis::Server { uses, .. } => uses,
        _ => 0.0,
    }
}

/// The one table a plan means. With the name in several schemas and no
/// schema given, or only in another schema, there is none: an index on the
/// wrong table helps nobody.
fn the_table<'a>(
    catalog: &'a Catalog,
    schema: Option<&str>,
    name: &str,
) -> Option<&'a SchemaTable> {
    let schema = schema.map(bare).filter(|schema| !schema.is_empty());
    let mut found = catalog.schema.tables.iter().filter(|table| {
        table.name.eq_ignore_ascii_case(name)
            && schema
                .as_ref()
                .is_none_or(|schema| table.schema.eq_ignore_ascii_case(schema))
    });
    let table = found.next()?;
    found.next().is_none().then_some(table)
}

/// Keeps its entries in key order, so it can serve ranges and prefixes. A
/// hash, GIN, full-text or bitmap index cannot stand in for one that does.
fn ordered(index: &SchemaIndex) -> bool {
    index.method.as_deref().is_none_or(|method| {
        matches!(
            method,
            "btree" | "clustered" | "nonclustered" | "normal" | "function-based normal"
        ) || method.starts_with("iot")
    })
}

/// Whether `index` answers for the column `name` without the table.
fn holds(table: &SchemaTable, index: &SchemaIndex, name: &str, mysql: bool) -> bool {
    // The rows themselves are stored in this index.
    let is_table = |index: &SchemaIndex| {
        index.clustered == Some(true)
            || (mysql && index.primary)
            || index
                .method
                .as_deref()
                .is_some_and(|method| method.starts_with("iot"))
    };
    let in_key = |index: &SchemaIndex| {
        index
            .columns
            .iter()
            .any(|column| column.name.eq_ignore_ascii_case(name))
    };
    is_table(index)
        || in_key(index)
        || has(&index.include_columns, name)
        // Every other index ends with the key of that one.
        || table.all_indexes().any(|other| is_table(other) && in_key(other))
}

/// Put a wish into the list: into a candidate that serves it or that it
/// extends, else as a new one. `None` when the table is not one we know, or
/// an index already does the job.
fn merge(out: &mut Vec<Candidate>, catalog: &Catalog, wish: &IndexWish) -> Option<usize> {
    if wish.exists.is_some() || wish.key.is_empty() {
        return None;
    }
    let table = the_table(catalog, wish.schema.as_deref(), &bare(&wish.table))?;
    let mysql = matches!(
        catalog.schema.dialect,
        Some(PlanDialect::MySql | PlanDialect::MariaDb)
    );
    let covered = table.all_indexes().any(|index| {
        let key: Vec<String> = index.columns.iter().map(|c| c.name.clone()).collect();
        index.filter.is_none()
            && ordered(index)
            && !index
                .columns
                .iter()
                .any(|c| c.expression || c.prefix_length.is_some())
            && starts_with(&key, &wish.key)
            && wish
                .include
                .iter()
                .all(|name| holds(table, index, name, mysql))
    });
    if covered {
        return None;
    }
    let found = out.iter().position(|c| {
        c.schema == table.schema
            && c.table == table.name
            && (starts_with(&c.key, &wish.key) || starts_with(&wish.key, &c.key))
            // Shared columns must sort the same way.
            && c.key.iter().filter(|name| has(&wish.key, name)).all(|name| {
                has(&c.descending, name) == has(&wish.descending, name)
            })
    });
    let at = found.unwrap_or_else(|| {
        out.push(Candidate {
            schema: table.schema.clone(),
            table: table.name.clone(),
            key: Vec::new(),
            descending: Vec::new(),
            include: Vec::new(),
            statements: Vec::new(),
            time_ms: 0.0,
            basis: Basis::Candidate,
            writes: None,
            existing: 0,
            overlaps: Vec::new(),
            script: String::new(),
        });
        out.len() - 1
    });
    let candidate = &mut out[at];
    if wish.key.len() > candidate.key.len() {
        candidate.key.clone_from(&wish.key);
        candidate.descending.clone_from(&wish.descending);
    }
    for name in &wish.include {
        if !has(&candidate.include, name) {
            candidate.include.push(name.clone());
        }
    }
    let Candidate { key, include, .. } = candidate;
    include.retain(|name| !has(key, name));
    Some(at)
}

fn check_existing(candidate: &mut Candidate, catalog: &Catalog) {
    let Some(table) = catalog
        .schema
        .table(Some(&candidate.schema), &candidate.table)
    else {
        return;
    };
    candidate.existing = table.all_indexes().count();
    candidate.writes = catalog
        .facts(&candidate.schema, &candidate.table)
        .and_then(|facts| facts.writes);
    candidate.overlaps = table
        .all_indexes()
        .filter(|index| !index.name.is_empty() && !index.columns.is_empty())
        .filter_map(|index| {
            let key: Vec<String> = index.columns.iter().map(|c| c.name.clone()).collect();
            // A unique index also enforces a rule, and a filtered one holds
            // other rows, so neither is ever replaced.
            let replaced = !index.unique
                && !index.primary
                && index.filter.is_none()
                && ordered(index)
                && index.clustered != Some(true)
                && index.columns.iter().all(|c| {
                    !c.expression
                        && c.prefix_length.is_none()
                        && c.descending == has(&candidate.descending, &c.name)
                })
                && starts_with(&candidate.key, &key)
                && index
                    .include_columns
                    .iter()
                    .all(|name| has(&candidate.key, name) || has(&candidate.include, name));
            if replaced {
                Some(Overlap::Replaces(index.name.clone()))
            } else if starts_with(&key, &candidate.key[..1]) {
                Some(Overlap::SharesFirstColumn(index.name.clone()))
            } else {
                None
            }
        })
        .collect();
}

fn ddl_of(candidate: &Candidate, name: String) -> IndexDdl {
    IndexDdl {
        schema: candidate.schema.clone(),
        table: candidate.table.clone(),
        name,
        columns: candidate.key.clone(),
        include_columns: candidate.include.clone(),
        descending_columns: candidate.descending.clone(),
        nonclustered: true,
        ..IndexDdl::default()
    }
}

fn script(candidate: &Candidate, dialect: IndexDdlDialect, catalog: &Catalog) -> String {
    let base = format!("ix_{}_{}", candidate.table, candidate.key.join("_"));
    // PostgreSQL cuts names at 63 bytes; leave room for a number.
    let base: String = base
        .char_indices()
        .take_while(|(at, c)| at + c.len_utf8() <= 58)
        .map(|(_, c)| c)
        .collect();
    let taken = |name: &str| {
        catalog
            .schema
            .tables
            .iter()
            .flat_map(|table| table.all_indexes())
            .any(|index| index.name.eq_ignore_ascii_case(name))
    };
    let mut name = base.clone();
    let mut number = 2;
    while taken(&name) {
        name = format!("{base}_{number}");
        number += 1;
    }
    ddl_of(candidate, name).render(dialect)
}

/// Plan the candidate's heaviest statements with and without it.
async fn cost(
    target: &Target,
    session: &str,
    schema: &str,
    candidate: &Candidate,
    planned: &[Planned],
    cancel: &CancellationToken,
) -> Result<Basis, ReadError> {
    let statements: Vec<&Planned> = candidate
        .statements
        .iter()
        .filter_map(|(id, _)| planned.iter().find(|p| p.id == *id))
        .take(COSTED_STATEMENTS)
        .collect();
    if statements.is_empty() {
        return Ok(Basis::Candidate);
    }
    let sets = run_script(
        target,
        Some(session),
        &costing_script(schema, candidate, &statements),
        cancel,
    )
    .await?;
    let costs: Vec<f64> = sets
        .iter()
        .filter(|set| set.column(&["QUERY PLAN"]).is_some())
        .filter_map(plan_cost)
        .collect();
    // One missing plan and before no longer lines up with after.
    if costs.len() != statements.len() * 2 {
        return Ok(Basis::Candidate);
    }
    let (before, after) = costs.split_at(statements.len());
    let weigh = |costs: &[f64]| -> f64 {
        costs
            .iter()
            .zip(&statements)
            .map(|(cost, statement)| cost * statement.calls.max(1.0))
            .sum()
    };
    Ok(Basis::Planner {
        before: weigh(before),
        after: weigh(after),
    })
}

fn costing_script(schema: &str, candidate: &Candidate, statements: &[&Planned]) -> String {
    let explains: String = statements
        .iter()
        .map(|statement| {
            let mut options = ExplainOptions::estimated_defaults();
            options.pg.generic_plan = statement.origin == Origin::Generic;
            let sql =
                explain_sql_with_options(PlanDialect::Postgres, &options, false, &statement.text);
            // On a line of its own: the text may end in a comment.
            format!("{sql}\n;\n")
        })
        .collect();
    let ddl = ddl_of(candidate, "candidate".to_string()).render(IndexDdlDialect::Postgres);
    let ddl = literal(Engine::Postgres, ddl.trim_end().trim_end_matches(';'));
    format!(
        "SELECT {schema}.hypopg_reset();\n{explains}\
         SELECT * FROM {schema}.hypopg_create_index({ddl});\n{explains}\
         SELECT {schema}.hypopg_reset();"
    )
}

fn plan_cost(set: &ToolTable) -> Option<f64> {
    let document = (0..set.rows.len())
        .filter_map(|row| set.text(row, &["QUERY PLAN"]))
        .collect::<Vec<_>>()
        .join("\n");
    let plans = parse_captured_plan(PlanDialect::Postgres, &document).ok()?;
    plans.first().map(|plan| plan.total_subtree_cost)
}

#[cfg(test)]
mod tests {
    use super::super::catalog::tests::orders;
    use super::super::testing::table;
    use super::*;

    fn wish(key: &[&str], include: &[&str]) -> IndexWish {
        let names = |list: &[&str]| list.iter().map(|n| (*n).to_string()).collect();
        IndexWish {
            schema: Some("shop".into()),
            table: "orders".into(),
            key: names(key),
            descending: Vec::new(),
            include: names(include),
            node_id: None,
            impact: None,
            exists: None,
        }
    }

    fn merged(wishes: &[IndexWish]) -> Vec<Candidate> {
        let catalog = orders();
        let mut out = Vec::new();
        for wish in wishes {
            merge(&mut out, &catalog, wish);
        }
        for candidate in &mut out {
            check_existing(candidate, &catalog);
            candidate.script = script(candidate, IndexDdlDialect::Postgres, &catalog);
        }
        out
    }

    #[test]
    fn wishes_of_many_statements_become_one_index() {
        let out = merged(&[
            wish(&["customer_id"], &["total"]),
            wish(&["customer_id", "status"], &[]),
            wish(&["customer_id"], &["status"]),
        ]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].key, ["customer_id", "status"]);
        // A key column is not stored a second time.
        assert_eq!(out[0].include, ["total"]);
        assert_eq!(out[0].existing, 2);
        assert_eq!(out[0].writes, Some(250.0));
    }

    #[test]
    fn opposite_sort_orders_are_not_merged() {
        let mut down = wish(&["customer_id"], &[]);
        down.descending = vec!["customer_id".into()];
        assert_eq!(merged(&[wish(&["customer_id"], &[]), down]).len(), 2);
    }

    #[test]
    fn an_index_that_exists_is_not_suggested_again() {
        assert!(merged(&[wish(&["status"], &["total"])]).is_empty());
        assert!(merged(&[wish(&["id"], &[])]).is_empty());
        let mut elsewhere = wish(&["a"], &[]);
        elsewhere.table = "unknown".into();
        assert!(merged(&[elsewhere]).is_empty());
    }

    #[test]
    fn a_table_is_never_guessed_between_schemas() {
        let mut other = wish(&["customer_id"], &[]);
        other.schema = Some("archive".into());
        assert!(merged(std::slice::from_ref(&other)).is_empty());
        other.schema = None;
        assert_eq!(merged(std::slice::from_ref(&other)).len(), 1);
        let mut catalog = orders();
        let mut twin = catalog.schema.tables[0].clone();
        twin.schema = "archive".into();
        catalog.schema.tables.push(twin);
        assert_eq!(merge(&mut Vec::new(), &catalog, &other), None);
        other.schema = Some("archive".into());
        let mut out = Vec::new();
        assert_eq!(merge(&mut out, &catalog, &other), Some(0));
        assert_eq!(out[0].schema, "archive");
    }

    #[test]
    fn an_index_that_holds_the_whole_row_covers_every_column() {
        let mut catalog = orders();
        let by_id = wish(&["id"], &["total"]);
        assert!(merge(&mut Vec::new(), &catalog, &by_id).is_some());
        let table = &mut catalog.schema.tables[0];
        table.primary_key.as_mut().unwrap().clustered = Some(true);
        assert_eq!(merge(&mut Vec::new(), &catalog, &by_id), None);
        // The other indexes end with its key.
        let by_status = wish(&["status"], &["id"]);
        assert_eq!(merge(&mut Vec::new(), &catalog, &by_status), None);
    }

    #[test]
    fn an_index_without_an_order_does_not_stand_in() {
        let mut catalog = orders();
        catalog.schema.tables[0].indexes[0].method = Some("gin".into());
        let mut out = Vec::new();
        assert_eq!(
            merge(&mut out, &catalog, &wish(&["status"], &["total"])),
            Some(0)
        );
        check_existing(&mut out[0], &catalog);
        assert_eq!(
            out[0].overlaps,
            [Overlap::SharesFirstColumn("by_status".into())]
        );
    }

    #[test]
    fn overlap_with_existing_indexes_is_named() {
        let out = merged(&[wish(&["status", "customer_id"], &["total"])]);
        assert_eq!(out[0].overlaps, [Overlap::Replaces("by_status".into())]);
        // Without `total` the old index still answers something the new one
        // does not.
        let out = merged(&[wish(&["status", "customer_id"], &[])]);
        assert_eq!(
            out[0].overlaps,
            [Overlap::SharesFirstColumn("by_status".into())]
        );
        // The primary key enforces a rule and is never called replaceable.
        let out = merged(&[wish(&["id", "status"], &[])]);
        assert_eq!(
            out[0].overlaps,
            [Overlap::SharesFirstColumn("orders_pkey".into())]
        );
    }

    #[test]
    fn server_records_keep_their_column_order_and_odd_names() {
        let t = table(
            &[
                "schema_name",
                "table_name",
                "equality_columns",
                "inequality_columns",
                "included_columns",
                "uses",
                "impact",
            ],
            &[&["dbo", "t", "[b], [a]]x, y]", "[c]", "", "12", "81.5"]],
        );
        let records = parse_records(&t);
        assert_eq!(records[0].wish.key, ["b", "a]x, y", "c"]);
        assert_eq!(records[0].impact_percent, 81.5);
        let verdict = sqlly_intel::query::safety::classify_select_only_for(
            sqlly_core::DatabaseType::SqlServer,
            MISSING_INDEX_SQL,
        );
        assert!(verdict.select_only, "{:?}", verdict.reason);
    }

    #[test]
    fn costing_always_ends_by_removing_the_hypothetical_index() {
        let out = merged(&[wish(&["customer_id"], &[])]);
        let statement = Planned {
            id: "1".into(),
            text: "SELECT * FROM shop.orders WHERE customer_id = $1 -- x".into(),
            origin: Origin::Generic,
            calls: 5.0,
            total_ms: 10.0,
            plans: Vec::new(),
        };
        let script = costing_script("\"public\"", &out[0], &[&statement]);
        assert!(script.starts_with("SELECT \"public\".hypopg_reset();"));
        assert!(script.ends_with("SELECT \"public\".hypopg_reset();"));
        assert_eq!(script.matches("GENERIC_PLAN").count(), 2);
        assert!(!script.contains("ANALYZE"));
        assert!(script.contains("-- x\n;"));
    }

    #[test]
    fn a_long_name_is_cut_on_a_character_and_kept_free() {
        let catalog = orders();
        let mut candidate = merged(&[wish(&["customer_id"], &[])]).remove(0);
        candidate.key = vec!["é".repeat(60)];
        let sql = script(&candidate, IndexDdlDialect::Postgres, &catalog);
        assert!(sql.starts_with("CREATE INDEX \"ix_orders_é"));
    }
}
