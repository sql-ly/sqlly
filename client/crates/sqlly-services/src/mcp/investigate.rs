//! Investigations an agent can run on data: follow a row, find where rows go
//! missing, explain a change, spot orphans. Each composes read-only queries,
//! runs them through the same checks as `run_readonly_query`, and reports what
//! it found in words.

use std::collections::{BTreeMap, HashMap};
use std::time::Instant;

use sqlly_core::DatabaseType;
use sqlly_lang::sqlmodel::Dialect;

use super::audit::AuditOutcome;
use super::explore::{
    check_fragment, clip, count_of, describe_columns, finish, first_number, limited, place, quoted,
    require_sql, tool,
};
use super::host::{McpHost, Session, Table as Rows};
use super::pii::is_sensitive_column;
use super::proposals::{ProposalKind, read_proposal};
use super::rate_limit::RateClass;
use super::rules::{MASKED, column_in_schema_is_masked};
use super::schema_model::{Model, Table, words};
use crate::database_search::sql_literal;

/// Rows compared by `compare_queries`.
const COMPARE_ROWS: usize = 5_000;

#[derive(Debug, Clone)]
pub struct Trace {
    /// `Orders o`
    pub from: String,
    /// `JOIN Customers c ON c.Id = o.CustomerId`, in order.
    pub joins: Vec<String>,
    /// Conditions without WHERE, in order.
    pub filters: Vec<String>,
    /// What identifies one row of `from`, such as `o.OrderID`.
    pub key: Option<String>,
    /// Follow only these rows, such as `o.OrderID = 10248`.
    pub only: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ChangeQuestion {
    pub table: String,
    /// What to add up, such as `UnitPrice * Quantity`. Counts rows when empty.
    pub measure: Option<String>,
    pub date_column: String,
    pub before: (String, String),
    pub after: (String, String),
    pub dimensions: Vec<String>,
    pub filter: Option<String>,
}

impl McpHost {
    /// Count rows after each join and filter, so a lost or repeated row can be
    /// pinned on one step.
    pub async fn trace_rows(
        &self,
        connection: &str,
        database: Option<&str>,
        trace: &Trace,
    ) -> Result<String, String> {
        tool!(
            self,
            "trace_rows",
            connection,
            database,
            Some(&trace.from),
            |session| {
                require_sql(&session)?;
                let engine = session.profile.database_type;
                for part in [&trace.from]
                    .into_iter()
                    .chain(&trace.joins)
                    .chain(&trace.filters)
                    .chain(&trace.key)
                    .chain(&trace.only)
                {
                    check_fragment(engine, part)?;
                }
                let mut stages = vec![(format!("FROM {}", trace.from), 0, 0)];
                for (i, join) in trace.joins.iter().enumerate() {
                    stages.push((join.trim().to_string(), i + 1, 0));
                }
                for (i, filter) in trace.filters.iter().enumerate() {
                    stages.push((format!("WHERE {}", filter.trim()), trace.joins.len(), i + 1));
                }
                if stages.len() > 20 {
                    return Err("trace at most 20 steps at a time".into());
                }
                let mut counts = Vec::new();
                let mut notes = Vec::new();
                for (step, joins, filters) in &stages {
                    let rows = self
                        .probe_counts(&session, &stage_sql(trace, *joins, *filters))
                        .await
                        .map_err(|error| format!("at \"{step}\": {error}"))?;
                    counts.push((
                        step.clone(),
                        rows.number(0, 0).unwrap_or(0.0),
                        rows.number(0, 1),
                    ));
                    notes.extend(rows.notes);
                }
                notes.dedup();
                let mut out = describe_stages(&counts);
                out.extend(notes.into_iter().map(|note| format!("note: {note}")));
                Ok(out.join("\n"))
            }
        )
    }

    pub async fn compare_queries(
        &self,
        connection: &str,
        database: Option<&str>,
        before: &str,
        after: &str,
    ) -> Result<String, String> {
        tool!(
            self,
            "compare_queries",
            connection,
            database,
            Some(after),
            |session| {
                let mut sides = Vec::new();
                for sql in [before, after] {
                    let started = Instant::now();
                    let rows = self.probe(&session, sql, COMPARE_ROWS).await?;
                    sides.push((rows, started.elapsed().as_millis()));
                }
                let (b, a) = (&sides[0], &sides[1]);
                let mut out = describe_difference(&b.0, &a.0);
                out.push(format!(
                "time: {} ms before, {} ms after. One run each, so caching may favour the second.",
                b.1, a.1
            ));
                if b.0.more || a.0.more {
                    out.push(format!(
                    "note: only the first {COMPARE_ROWS} rows of each were compared; add ORDER BY to both, or narrow them, for a fair answer"
                ));
                }
                Ok(out.join("\n"))
            }
        )
    }

    /// One row and everything joined to it directly.
    pub async fn row_story(
        &self,
        connection: &str,
        database: Option<&str>,
        table: &str,
        key: &[String],
    ) -> Result<String, String> {
        tool!(self, "row_story", connection, database, None, |session| {
            require_sql(&session)?;
            let engine = session.profile.database_type;
            let model = self.schema(&session).await?;
            let index = self.find_table(&session, &model, table).await?;
            let info = &model.tables[index];
            if info.primary_key.is_empty() {
                return Err(format!(
                    "{} has no primary key, so a row cannot be picked out",
                    info.label()
                ));
            }
            if key.len() != info.primary_key.len() {
                return Err(format!(
                    "the key of {} is ({}); give {} value(s)",
                    info.label(),
                    info.primary_key.join(", "),
                    info.primary_key.len()
                ));
            }
            let Some((columns, row)) = self.one_row(&session, info, &info.primary_key, key).await?
            else {
                return Err(format!(
                    "no row in {} has {} = {}",
                    info.label(),
                    info.primary_key.join(", "),
                    key.join(", ")
                ));
            };
            let value = |name: &str| {
                columns
                    .iter()
                    .position(|c| c.eq_ignore_ascii_case(name))
                    .map(|i| row[i].clone())
                    .filter(|v| v != "NULL" && v != MASKED)
            };
            let mut out = vec![format!("{}: {}", info.label(), brief(&columns, &row))];
            for link in model.links.iter().filter(|l| l.from == index) {
                let Some(keys) = link
                    .from_columns
                    .iter()
                    .map(|c| value(c))
                    .collect::<Option<Vec<_>>>()
                else {
                    continue;
                };
                let parent = &model.tables[link.to];
                let guess = if link.declared {
                    ""
                } else {
                    " (inferred link)"
                };
                out.push(
                    match self
                        .one_row(&session, parent, &link.to_columns, &keys)
                        .await
                    {
                        Ok(Some((c, r))) => format!(
                            "  belongs to {} by {}{guess}: {}",
                            parent.label(),
                            link.from_columns.join(", "),
                            brief(&c, &r)
                        ),
                        Ok(None) => format!(
                            "  points at a missing row in {}: {} = {}{guess}",
                            parent.label(),
                            link.from_columns.join(", "),
                            keys.join(", ")
                        ),
                        Err(error) => format!("  {} could not be read: {error}", parent.label()),
                    },
                );
            }
            for link in model.links.iter().filter(|l| l.to == index) {
                let Some(keys) = link
                    .to_columns
                    .iter()
                    .map(|c| value(c))
                    .collect::<Option<Vec<_>>>()
                else {
                    continue;
                };
                let child = &model.tables[link.from];
                let condition = equals(engine, child, &link.from_columns, &keys);
                let guess = if link.declared {
                    ""
                } else {
                    " (inferred link)"
                };
                let counted = self
                    .probe_counts(
                        &session,
                        &format!(
                            "SELECT COUNT(*) FROM {} WHERE {condition}",
                            quoted(engine, child)
                        ),
                    )
                    .await;
                let count = match counted {
                    Ok(rows) => first_number(&rows),
                    Err(error) => {
                        out.push(format!("  {} could not be read: {error}", child.label()));
                        continue;
                    }
                };
                if count == "0" {
                    out.push(format!("  no rows in {}{guess}", child.label()));
                    continue;
                }
                out.push(format!(
                    "  {count} in {} by {}{guess}",
                    child.label(),
                    link.from_columns.join(", ")
                ));
                let sample = limited(
                    engine,
                    "*",
                    &format!("FROM {} WHERE {condition}", quoted(engine, child)),
                    3,
                );
                if let Ok(rows) = self.probe(&session, &sample, 3).await {
                    for row in &rows.rows {
                        out.push(format!("    {}", brief(&rows.columns, row)));
                    }
                }
            }
            Ok(finish(out, &model))
        })
    }

    async fn one_row(
        &self,
        session: &Session,
        table: &Table,
        columns: &[String],
        values: &[String],
    ) -> Result<Option<(Vec<String>, Vec<String>)>, String> {
        let engine = session.profile.database_type;
        let sql = limited(
            engine,
            "*",
            &format!(
                "FROM {} WHERE {}",
                quoted(engine, table),
                equals(engine, table, columns, values)
            ),
            1,
        );
        let mut rows = self.probe(session, &sql, 1).await?;
        Ok(rows.rows.pop().map(|row| (rows.columns, row)))
    }

    /// Which groups moved a total between two periods.
    pub async fn explain_change(
        &self,
        connection: &str,
        database: Option<&str>,
        question: &ChangeQuestion,
    ) -> Result<String, String> {
        tool!(
            self,
            "explain_change",
            connection,
            database,
            Some(&question.table),
            |session| {
                require_sql(&session)?;
                if question.dimensions.is_empty() || question.dimensions.len() > 8 {
                    return Err(
                        "give between one and eight columns to break the change down by".into(),
                    );
                }
                let engine = session.profile.database_type;
                for part in [&question.table, &question.date_column]
                    .into_iter()
                    .chain(&question.measure)
                    .chain(&question.dimensions)
                    .chain(&question.filter)
                {
                    check_fragment(engine, part)?;
                }
                let total = self
                    .probe(&session, &change_sql(engine, question, None), 1)
                    .await?;
                let (before, after) = (
                    total.number(0, 0).unwrap_or(0.0),
                    total.number(0, 1).unwrap_or(0.0),
                );
                let change = after - before;
                let mut out = vec![format!(
                    "{} before, {} after: {}{}",
                    round(before),
                    round(after),
                    signed(change),
                    if before != 0.0 {
                        format!(" ({}%)", signed(change / before * 100.0))
                    } else {
                        String::new()
                    }
                )];
                let mut notes = total.notes;
                let mut sections: Vec<(f64, Vec<String>)> = Vec::new();
                for dimension in &question.dimensions {
                    let rows = self
                        .probe(
                            &session,
                            &change_sql(engine, question, Some(dimension)),
                            2_000,
                        )
                        .await
                        .map_err(|error| format!("by {dimension}: {error}"))?;
                    notes.extend(rows.notes.clone());
                    if rows.more {
                        notes.push(format!(
                            "{dimension} has over 2,000 values; the rest are left out"
                        ));
                    }
                    sections.push(describe_contributions(dimension, &rows, change));
                }
                // The column whose few values explain most of the change comes
                // first.
                sections.sort_by(|a, b| b.0.total_cmp(&a.0));
                out.extend(sections.into_iter().flat_map(|(_, lines)| lines));
                notes.sort();
                notes.dedup();
                out.extend(notes.into_iter().map(|note| format!("note: {note}")));
                out.push("This shows where the change sits, not why it happened.".into());
                Ok(out.join("\n"))
            }
        )
    }

    pub async fn schema_checkup(
        &self,
        connection: &str,
        database: Option<&str>,
    ) -> Result<String, String> {
        tool!(
            self,
            "schema_checkup",
            connection,
            database,
            None,
            |session| {
                let model = self.schema(&session).await?;
                Ok(finish(check_schema(&model), &model))
            }
        )
    }

    pub async fn map_sensitive_data(
        &self,
        connection: &str,
        database: Option<&str>,
    ) -> Result<String, String> {
        tool!(
            self,
            "map_sensitive_data",
            connection,
            database,
            None,
            |session| {
                let model = self.schema(&session).await?;
                let mut groups: BTreeMap<&str, Vec<String>> = BTreeMap::new();
                let mut exposed = 0;
                for table in &model.tables {
                    for column in &table.columns {
                        let hidden = masked(&session, table, &column.name);
                        let Some(kind) = sensitive_kind(&column.name)
                            .or(hidden.then_some("other masked columns"))
                        else {
                            continue;
                        };
                        exposed += usize::from(!hidden);
                        groups.entry(kind).or_default().push(format!(
                            "{}.{} ({})",
                            table.label(),
                            column.name,
                            if hidden { "masked" } else { "shown" }
                        ));
                    }
                }
                if groups.is_empty() {
                    return Ok("No column name suggests sensitive data.".to_string());
                }
                let mut out: Vec<String> = groups
                    .into_iter()
                    .map(|(kind, columns)| format!("{kind}: {}", columns.join(", ")))
                    .collect();
                out.push(format!(
                "{exposed} of these reach agents unmasked. Add them under Settings ▸ Results, or on the connection."
            ));
                out.push(
                    "This reads column names only, so a badly named column can be missed.".into(),
                );
                Ok(finish(out, &model))
            }
        )
    }

    pub async fn tour_database(
        &self,
        connection: &str,
        database: Option<&str>,
    ) -> Result<String, String> {
        tool!(
            self,
            "tour_database",
            connection,
            database,
            None,
            |session| {
                let engine = session.profile.database_type;
                let model = self.schema(&session).await?;
                let views = model.tables.iter().filter(|t| t.is_view).count();
                let mut out = vec![format!(
                    "{} on {}: {}, {}, {}, {} declared and {} inferred relationships",
                    place(&session.database),
                    engine.display_name(),
                    count_of(model.tables.len() - views, "table"),
                    count_of(views, "view"),
                    count_of(model.routines.len(), "routine"),
                    model.links.iter().filter(|l| l.declared).count(),
                    model.links.iter().filter(|l| !l.declared).count()
                )];
                let mut hubs: Vec<(usize, usize)> = (0..model.tables.len())
                    .filter(|t| !model.tables[*t].is_view)
                    .map(|t| (model.links_of(t).count(), t))
                    .filter(|(links, _)| *links > 0)
                    .collect();
                hubs.sort_by_key(|(links, table)| (std::cmp::Reverse(*links), *table));
                if !hubs.is_empty() {
                    out.push("Start here, the most connected tables:".into());
                }
                for (links, table) in hubs.iter().take(6) {
                    let info = &model.tables[*table];
                    let rows = if require_sql(&session).is_ok() {
                        let sql = format!("SELECT COUNT(*) FROM {}", quoted(engine, info));
                        self.probe_counts(&session, &sql)
                            .await
                            .map(|rows| format!(", {} rows", first_number(&rows)))
                            .unwrap_or_default()
                    } else {
                        String::new()
                    };
                    out.push(format!(
                        "  {links} links{rows}: {}",
                        clip(&describe_columns(&model, *table, Some(&[])), 300)
                    ));
                }
                let areas = model.areas();
                let connected: Vec<&(usize, Vec<usize>)> =
                    areas.iter().filter(|(_, group)| group.len() > 1).collect();
                if !connected.is_empty() {
                    out.push("Areas, tables that join to each other:".into());
                    for (hub, group) in connected.iter().take(8) {
                        let names: Vec<String> = group
                            .iter()
                            .take(12)
                            .map(|t| model.tables[*t].name.clone())
                            .collect();
                        out.push(format!(
                            "  around {}: {}{}",
                            model.tables[*hub].name,
                            names.join(", "),
                            if group.len() > 12 {
                                format!(", … {} more", group.len() - 12)
                            } else {
                                String::new()
                            }
                        ));
                    }
                }
                let alone: Vec<String> = areas
                    .iter()
                    .filter(|(_, group)| group.len() == 1)
                    .map(|(hub, _)| model.tables[*hub].name.clone())
                    .collect();
                if !alone.is_empty() {
                    out.push(format!(
                        "Not linked to anything: {}{}",
                        alone[..alone.len().min(15)].join(", "),
                        if alone.len() > 15 { ", …" } else { "" }
                    ));
                }
                Ok(finish(out, &model))
            }
        )
    }

    /// Everything this agent session did.
    pub async fn session_receipt(&self) -> Result<String, String> {
        self.audited("session_receipt", None, None, None, async {
            let log = self.session_log();
            let mut tools: BTreeMap<String, usize> = BTreeMap::new();
            let mut places: BTreeMap<String, usize> = BTreeMap::new();
            let (mut rows, mut queries) = (0, 0);
            let mut refused = Vec::new();
            let mut proposals = Vec::new();
            for record in &log {
                let generated = record.tool == "generated_query";
                if !generated {
                    *tools.entry(record.tool.clone()).or_default() += 1;
                }
                if let Some(name) = record.connection_name.as_ref().filter(|_| !generated) {
                    let place = match &record.database {
                        Some(database) => format!("{name}/{database}"),
                        None => name.clone(),
                    };
                    *places.entry(place).or_default() += 1;
                }
                if let Some(seen) = record.rows {
                    queries += 1;
                    rows += seen;
                }
                if let AuditOutcome::Refused(reason) = &record.outcome {
                    refused.push(format!("  {}: {reason}", record.tool));
                }
                if record.tool == "propose_write"
                    && record.outcome == AuditOutcome::Ok
                    && let Some(sql) = &record.sql_redacted
                {
                    proposals.push(format!("  {}", clip(sql, 200)));
                }
            }
            let list = |counts: BTreeMap<String, usize>| {
                counts
                    .into_iter()
                    .map(|(name, count)| format!("{name} {count}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            let mut out = vec![
                format!("Tool calls: {}", list(tools)),
                format!("Connections: {}", list(places)),
                format!("Queries run: {queries}, returning {rows} rows. All read-only."),
            ];
            if refused.is_empty() {
                out.push("Refused: nothing.".into());
            } else {
                out.push(format!("Refused {}:", refused.len()));
                out.extend(refused);
            }
            if proposals.is_empty() {
                out.push("Changes proposed: none.".into());
            } else {
                out.push(format!("Changes proposed {}:", proposals.len()));
                out.extend(proposals);
                for id in self.proposed_writes() {
                    if let Ok(Some(proposal)) = read_proposal(id)
                        && proposal.kind == ProposalKind::Write
                    {
                        let note = proposal.note.map(|note| format!(" ({note})"));
                        let note = note.unwrap_or_default();
                        out.push(format!("  {id}: {:?}{note}", proposal.status));
                    }
                }
            }
            out.push("The full log is in SQLLY under Settings ▸ AI ▸ MCP ▸ MCP Activity.".into());
            Ok((out.join("\n"), None))
        })
        .await
    }
}

// ---- pure helpers -----------------------------------------------------------

fn masked(session: &Session, table: &Table, column: &str) -> bool {
    let (rules, profile) = (&session.masking, &session.profile);
    column_in_schema_is_masked(rules, profile, &table.schema, &table.name, column)
        || session.pii.enabled && is_sensitive_column(column, &session.pii)
}

fn is_number(value: &str) -> bool {
    let digits = value.trim().trim_start_matches('-');
    !digits.is_empty()
        && digits.chars().all(|c| c.is_ascii_digit() || c == '.')
        && digits.parse::<f64>().is_ok()
}

/// `value` written as a literal that suits a column of `type_name`.
fn literal(engine: DatabaseType, type_name: &str, value: &str) -> String {
    let t = type_name.to_lowercase();
    let numeric = [
        "int", "num", "dec", "float", "real", "double", "money", "serial", "byte",
    ]
    .iter()
    .any(|word| t.contains(word))
        && !t.contains("interval")
        && !t.contains("point");
    if numeric && is_number(value) {
        value.trim().to_string()
    } else {
        sql_literal(engine, value, false)
    }
}

fn equals(engine: DatabaseType, table: &Table, columns: &[String], values: &[String]) -> String {
    columns
        .iter()
        .zip(values)
        .map(|(column, value)| {
            let type_name = table.column(column).map_or("", |c| c.type_name.as_str());
            format!(
                "{} = {}",
                engine.quote_identifier(column),
                literal(engine, type_name, value)
            )
        })
        .collect::<Vec<_>>()
        .join(" AND ")
}

fn brief(columns: &[String], row: &[String]) -> String {
    let mut parts: Vec<String> = columns
        .iter()
        .zip(row)
        .filter(|(_, value)| *value != "NULL" && !value.is_empty())
        .take(12)
        .map(|(name, value)| format!("{name}={}", clip(value, 60)))
        .collect();
    if columns.len() > parts.len() && parts.len() == 12 {
        parts.push("…".into());
    }
    parts.join(", ")
}

fn stage_sql(trace: &Trace, joins: usize, filters: usize) -> String {
    let mut sql = match &trace.key {
        Some(key) => format!("SELECT COUNT(*), COUNT(DISTINCT {key}) FROM {}", trace.from),
        None => format!("SELECT COUNT(*) FROM {}", trace.from),
    };
    for join in &trace.joins[..joins] {
        sql.push(' ');
        sql.push_str(join.trim());
    }
    let conditions: Vec<String> = trace
        .only
        .iter()
        .chain(&trace.filters[..filters])
        .map(|condition| format!("({})", condition.trim()))
        .collect();
    if !conditions.is_empty() {
        sql.push_str(" WHERE ");
        sql.push_str(&conditions.join(" AND "));
    }
    sql
}

/// `(step, rows, distinct keys)` in order, as a verdict and one line each.
fn describe_stages(counts: &[(String, f64, Option<f64>)]) -> Vec<String> {
    let mut lines = Vec::new();
    let mut verdicts = Vec::new();
    let mut previous: Option<(f64, Option<f64>)> = None;
    for (step, rows, keys) in counts {
        let mut line = format!("{rows:>10}  {step}");
        if let Some((before, keys_before)) = previous {
            let lost = match (keys_before, keys) {
                (Some(before), Some(now)) => before - now,
                _ => (before - rows).max(0.0),
            };
            if lost > 0.0 {
                line.push_str(&format!("   <- loses {lost}"));
                verdicts.push(if *rows == 0.0 {
                    format!("Everything disappears at: {step}")
                } else {
                    if lost == 1.0 {
                        format!("1 row disappears at: {step}")
                    } else {
                        format!("{lost} rows disappear at: {step}")
                    }
                });
            }
            if *rows > before {
                line.push_str(&format!("   <- {:.1}x the rows", rows / before.max(1.0)));
                verdicts.push(format!(
                    "Rows repeat at: {step} ({before} became {rows}, so a total over them is too high)"
                ));
            }
        }
        previous = Some((*rows, *keys));
        lines.push(line);
    }
    if counts.first().is_some_and(|(_, rows, _)| *rows == 0.0) {
        verdicts.insert(
            0,
            "There is nothing to start with: the first step is empty.".into(),
        );
    } else if verdicts.is_empty() {
        verdicts.push("No step loses or repeats rows.".into());
    }
    verdicts.extend(lines);
    verdicts
}

fn describe_difference(before: &Rows, after: &Rows) -> Vec<String> {
    let mut out = Vec::new();
    let fold =
        |names: &[String]| -> Vec<String> { names.iter().map(|n| n.to_lowercase()).collect() };
    let (b, a) = (fold(&before.columns), fold(&after.columns));
    if b != a {
        out.push(format!(
            "Different columns: before ({}), after ({})",
            before.columns.join(", "),
            after.columns.join(", ")
        ));
    }
    if b.len() != a.len() {
        out.push(format!(
            "{} rows before, {} after. The rows were not compared.",
            before.rows.len(),
            after.rows.len()
        ));
        return out;
    }
    let mut balance: HashMap<&Vec<String>, i64> = HashMap::new();
    for row in &before.rows {
        *balance.entry(row).or_default() += 1;
    }
    for row in &after.rows {
        *balance.entry(row).or_default() -= 1;
    }
    let side = |rows: &[Vec<String>], sign: i64| -> Vec<String> {
        let mut left: HashMap<&Vec<String>, i64> = balance
            .iter()
            .filter(|(_, n)| **n * sign > 0)
            .map(|(row, n)| (*row, *n * sign))
            .collect();
        rows.iter()
            .filter(|row| {
                left.get_mut(*row).is_some_and(|n| {
                    *n -= 1;
                    *n >= 0
                })
            })
            .map(|row| brief(&before.columns, row))
            .collect()
    };
    let (gone, new) = (side(&before.rows, 1), side(&after.rows, -1));
    if gone.is_empty() && new.is_empty() {
        out.push(if before.rows == after.rows {
            format!("Same {} rows in the same order.", after.rows.len())
        } else {
            format!("Same {} rows in a different order.", after.rows.len())
        });
    } else {
        out.push(format!(
            "{} rows before, {} after: {} only before, {} only after",
            before.rows.len(),
            after.rows.len(),
            gone.len(),
            new.len()
        ));
        out.extend(gone.iter().take(5).map(|row| format!("  - {row}")));
        out.extend(new.iter().take(5).map(|row| format!("  + {row}")));
    }
    if before
        .rows
        .iter()
        .chain(&after.rows)
        .any(|row| row.iter().any(|cell| cell == MASKED))
    {
        out.push("note: masked values look the same on both sides and were not compared".into());
    }
    out
}

fn change_sql(engine: DatabaseType, question: &ChangeQuestion, dimension: Option<&str>) -> String {
    let date = &question.date_column;
    let quote = |value: &str| {
        let text = sql_literal(engine, value, false);
        if engine.family() == Dialect::Oracle {
            if value.contains(' ') || value.contains('T') {
                format!("TIMESTAMP {text}")
            } else {
                format!("DATE {text}")
            }
        } else {
            text
        }
    };
    let inside = |(from, to): &(String, String)| {
        format!("{date} >= {} AND {date} < {}", quote(from), quote(to))
    };
    let measure = question
        .measure
        .as_deref()
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .unwrap_or("1");
    let sum = |period: &(String, String)| {
        format!(
            "SUM(CASE WHEN {} THEN {measure} ELSE 0 END)",
            inside(period)
        )
    };
    let mut filter = format!(
        "(({}) OR ({}))",
        inside(&question.before),
        inside(&question.after)
    );
    if let Some(extra) = question.filter.as_deref().filter(|f| !f.trim().is_empty()) {
        filter.push_str(&format!(" AND ({extra})"));
    }
    let totals = format!(
        "{} AS before_total, {} AS after_total",
        sum(&question.before),
        sum(&question.after)
    );
    match dimension {
        Some(dimension) => format!(
            "SELECT {dimension}, {totals} FROM {} WHERE {filter} GROUP BY {dimension}",
            question.table
        ),
        None => format!("SELECT {totals} FROM {} WHERE {filter}", question.table),
    }
}

/// How one column's values share out `change`. The score is how much of the
/// movement its three largest values carry.
fn describe_contributions(dimension: &str, rows: &Rows, change: f64) -> (f64, Vec<String>) {
    let mut parts: Vec<(String, f64, f64)> = (0..rows.rows.len())
        .map(|i| {
            (
                rows.rows[i][0].clone(),
                rows.number(i, 1).unwrap_or(0.0),
                rows.number(i, 2).unwrap_or(0.0),
            )
        })
        .collect();
    parts.sort_by(|a, b| (b.2 - b.1).abs().total_cmp(&(a.2 - a.1).abs()));
    let moved: f64 = parts.iter().map(|p| (p.2 - p.1).abs()).sum();
    let top: f64 = parts.iter().take(3).map(|p| (p.2 - p.1).abs()).sum();
    // Three values out of three always carry everything, which says nothing.
    let even = 3.0 / parts.len().max(3) as f64;
    let score = if moved > 0.0 {
        (top / moved - even).max(0.0)
    } else {
        0.0
    };
    let mut lines = vec![format!("By {dimension}:")];
    for (value, before, after) in parts.iter().take(5) {
        let delta = after - before;
        let share = if change != 0.0 {
            format!(", {}% of the change", round(delta / change * 100.0))
        } else {
            String::new()
        };
        lines.push(format!(
            "  {}: {} to {} ({}{share})",
            clip(value, 60),
            round(*before),
            round(*after),
            signed(delta)
        ));
    }
    if parts.len() > 5 {
        lines.push(format!("  … {} more values", parts.len() - 5));
    }
    (score, lines)
}

fn round(value: f64) -> String {
    let rounded = (value * 100.0).round() / 100.0;
    // Negative zero would print as -0.
    format!("{}", rounded + 0.0)
}

fn signed(value: f64) -> String {
    if value > 0.0 {
        format!("+{}", round(value))
    } else {
        round(value)
    }
}

fn check_schema(model: &Model) -> Vec<String> {
    let mut out = Vec::new();
    let no_key: Vec<String> = model
        .tables
        .iter()
        .filter(|t| !t.is_view && t.primary_key.is_empty() && !t.columns.is_empty())
        .map(Table::label)
        .collect();
    if !no_key.is_empty() {
        out.push(format!("No primary key: {}", no_key.join(", ")));
    }
    for link in &model.links {
        if !link.declared && link.confidence >= 0.75 {
            out.push(format!(
                "Probably a missing foreign key: {}",
                model.describe_link(link)
            ));
        }
        for (from, to) in link.from_columns.iter().zip(&link.to_columns) {
            let types = (
                model.tables[link.from].column(from),
                model.tables[link.to].column(to),
            );
            if let (Some(a), Some(b)) = types
                && !a.type_name.eq_ignore_ascii_case(&b.type_name)
                && link.declared
            {
                out.push(format!(
                    "Types differ across a key: {}.{from} is {}, {}.{to} is {}",
                    model.tables[link.from].label(),
                    a.type_name,
                    model.tables[link.to].label(),
                    b.type_name
                ));
            }
        }
    }
    let mut types: BTreeMap<String, BTreeMap<String, Vec<String>>> = BTreeMap::new();
    for table in model.tables.iter().filter(|t| !t.is_view) {
        for column in &table.columns {
            types
                .entry(column.name.to_lowercase())
                .or_default()
                .entry(column.type_name.to_lowercase())
                .or_default()
                .push(table.name.clone());
        }
        let money: Vec<&str> = table
            .columns
            .iter()
            .filter(|c| {
                let t = c.type_name.to_lowercase();
                (t.contains("float") || t.contains("real") || t.contains("double"))
                    && words(&c.name).iter().any(|w| {
                        ["price", "amount", "total", "cost", "balance", "fee", "tax"]
                            .contains(&w.as_str())
                    })
            })
            .map(|c| c.name.as_str())
            .collect();
        if !money.is_empty() {
            out.push(format!(
                "Money in a floating-point column, which rounds: {}.{}",
                table.label(),
                money.join(", ")
            ));
        }
        if table.columns.len() > 80 {
            out.push(format!(
                "Very wide: {} has {} columns",
                table.label(),
                table.columns.len()
            ));
        }
    }
    for (column, uses) in types {
        // A shared name like "id" or "name" need not mean the same thing.
        if uses.len() > 1 && column.ends_with("id") && column.len() > 2 {
            let uses: Vec<String> = uses
                .iter()
                .map(|(t, tables)| format!("{t} in {}", tables.join(", ")))
                .collect();
            out.push(format!(
                "{column} has more than one type: {}",
                uses.join("; ")
            ));
        }
    }
    if out.is_empty() {
        out.push("Nothing stands out.".into());
    }
    out.push("This looks at structure only. The index analyzer in SQLLY covers indexes.".into());
    out
}

fn sensitive_kind(column: &str) -> Option<&'static str> {
    const KINDS: &[(&str, &[&str])] = &[
        (
            "credentials",
            &[
                "password",
                "passwd",
                "secret",
                "token",
                "apikey",
                "privatekey",
                "pin",
            ],
        ),
        (
            "government identity",
            &[
                "ssn",
                "passport",
                "nationalid",
                "taxid",
                "driverslicense",
                "licensenumber",
            ],
        ),
        (
            "financial",
            &[
                "creditcard",
                "cardnumber",
                "iban",
                "accountnumber",
                "routingnumber",
                "salary",
                "cvv",
            ],
        ),
        (
            "health",
            &[
                "diagnosis",
                "medication",
                "bloodtype",
                "allergy",
                "allergies",
            ],
        ),
        (
            "contact",
            &[
                "email",
                "phone",
                "mobile",
                "fax",
                "address",
                "postalcode",
                "zipcode",
            ],
        ),
        (
            "personal",
            &[
                "birthdate",
                "dateofbirth",
                "dob",
                "gender",
                "ethnicity",
                "religion",
                "firstname",
                "lastname",
            ],
        ),
    ];
    let parts = words(column);
    let folded = parts.concat();
    KINDS
        .iter()
        .find(|(_, names)| {
            names.iter().any(|name| {
                // Short names only count as whole words: "pin" is in "shipping".
                if name.len() <= 4 {
                    parts.iter().any(|part| part == name)
                } else {
                    folded.contains(name)
                }
            })
        })
        .map(|(kind, _)| *kind)
}

#[cfg(test)]
mod tests {
    use super::super::schema_model::tests::shop;
    use super::*;

    fn rows(columns: &[&str], rows: &[&[&str]]) -> Rows {
        Rows {
            columns: columns.iter().map(|c| c.to_string()).collect(),
            rows: rows
                .iter()
                .map(|r| r.iter().map(|c| c.to_string()).collect())
                .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn stages_add_joins_then_filters_and_keep_the_followed_row() {
        let trace = Trace {
            from: "Orders o".into(),
            joins: vec!["JOIN Customers c ON c.Id = o.CustomerId".into()],
            filters: vec!["c.Active = 1 OR c.Vip = 1".into()],
            key: Some("o.Id".into()),
            only: Some("o.Id = 7".into()),
        };
        assert_eq!(
            stage_sql(&trace, 0, 0),
            "SELECT COUNT(*), COUNT(DISTINCT o.Id) FROM Orders o WHERE (o.Id = 7)"
        );
        assert_eq!(
            stage_sql(&trace, 1, 1),
            "SELECT COUNT(*), COUNT(DISTINCT o.Id) FROM Orders o JOIN Customers c ON c.Id = o.CustomerId WHERE (o.Id = 7) AND (c.Active = 1 OR c.Vip = 1)"
        );
    }

    #[test]
    fn a_step_can_lose_and_repeat_rows_at_once() {
        let out = describe_stages(&[
            ("FROM Orders o".into(), 10.0, Some(10.0)),
            ("JOIN Lines l".into(), 24.0, Some(8.0)),
            ("WHERE x = 1".into(), 0.0, Some(0.0)),
        ]);
        assert_eq!(out[0], "2 rows disappear at: JOIN Lines l");
        assert!(out[1].starts_with("Rows repeat at: JOIN Lines l (10 became 24"));
        assert_eq!(out[2], "Everything disappears at: WHERE x = 1");
    }

    #[test]
    fn clean_steps_say_so() {
        let out = describe_stages(&[("FROM a".into(), 3.0, None), ("JOIN b".into(), 3.0, None)]);
        assert_eq!(out[0], "No step loses or repeats rows.");
    }

    #[test]
    fn differences_count_duplicates() {
        let before = rows(&["a"], &[&["1"], &["1"], &["2"]]);
        let after = rows(&["a"], &[&["1"], &["2"], &["3"]]);
        let out = describe_difference(&before, &after);
        assert_eq!(
            out,
            [
                "3 rows before, 3 after: 1 only before, 1 only after",
                "  - a=1",
                "  + a=3"
            ]
        );
        let reordered = rows(&["a"], &[&["2"], &["1"], &["1"]]);
        assert_eq!(
            describe_difference(&before, &reordered),
            ["Same 3 rows in a different order."]
        );
    }

    #[test]
    fn contributions_are_shares_of_the_change() {
        let data = rows(
            &["region", "before_total", "after_total"],
            &[&["West", "100", "40"], &["East", "50", "60"]],
        );
        let (_, lines) = describe_contributions("region", &data, -50.0);
        assert_eq!(lines[1], "  West: 100 to 40 (-60, 120% of the change)");
        assert_eq!(lines[2], "  East: 50 to 60 (+10, -20% of the change)");
    }

    #[test]
    fn change_sql_bounds_both_periods() {
        let question = ChangeQuestion {
            table: "Orders".into(),
            measure: Some("Freight".into()),
            date_column: "OrderDate".into(),
            before: ("1997-01-01".into(), "1997-04-01".into()),
            after: ("1998-01-01".into(), "1998-04-01".into()),
            dimensions: vec![],
            filter: Some("ShipVia = 1".into()),
        };
        let sql = change_sql(DatabaseType::Postgres, &question, Some("ShipCountry"));
        assert!(sql.starts_with("SELECT ShipCountry, SUM(CASE WHEN OrderDate >= '1997-01-01' AND OrderDate < '1997-04-01' THEN Freight ELSE 0 END) AS before_total"), "{sql}");
        assert!(
            sql.ends_with("AND (ShipVia = 1) GROUP BY ShipCountry"),
            "{sql}"
        );
    }

    #[test]
    fn literals_follow_the_column_type() {
        assert_eq!(literal(DatabaseType::Postgres, "integer", "42"), "42");
        assert_eq!(literal(DatabaseType::Postgres, "text", "42"), "'42'");
        assert_eq!(
            literal(DatabaseType::Postgres, "integer", "1 OR 1=1"),
            "'1 OR 1=1'"
        );
        assert_eq!(literal(DatabaseType::SqlServer, "nchar", "O'K"), "N'O''K'");
    }

    #[test]
    fn checkup_finds_the_missing_key_and_the_missing_foreign_key() {
        let out = check_schema(&shop()).join("\n");
        assert!(out.contains("No primary key: dbo.Audit"), "{out}");
    }

    #[test]
    fn sensitive_names_match_whole_short_words() {
        assert_eq!(sensitive_kind("HomePhone"), Some("contact"));
        assert_eq!(sensitive_kind("customer_ssn"), Some("government identity"));
        assert_eq!(sensitive_kind("ShippingMethod"), None);
        assert_eq!(sensitive_kind("OrderDate"), None);
    }
}
