//! `sqlly-cli masked-copy`: make a smaller copy of a database with personal
//! data masked, from a plan file kept in git.

use std::path::{Path, PathBuf};

use clap::{Args, Subcommand};
use serde_json::{Value, json};
use sqlly_core::ConnectionProfile;
use sqlly_services::masked_copy::{
    self, CopyCancel, CopyEvent, CopyOutcome, CopyPlan, CopyRequest, CopyTarget, LeakReport,
    MaskKey, Problem, RowMode, Severity, TableCount,
};
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};

use crate::agent::connections::{
    apply_database_override, inherited_approved_changes, inherited_rollback, inherited_safety,
    load_store, resolve_connection, store_path,
};
use crate::agent::{CliError, ExitCode, print_json};

#[derive(Debug, Clone, Args)]
pub struct Source {
    /// Saved source connection name or id (see `connections list`).
    pub connection: String,
    #[arg(long)]
    pub database: Option<String>,
}

#[derive(Debug, Clone, Args)]
#[group(required = true, multiple = false)]
pub struct Secret {
    /// Environment variable holding the masking secret.
    #[arg(long, value_name = "ENV_VAR")]
    pub secret_env: Option<String>,
    /// File holding the masking secret.
    #[arg(long, value_name = "FILE")]
    pub secret_file: Option<PathBuf>,
}

#[derive(Debug, Clone, Args)]
pub struct InitArgs {
    #[command(flatten)]
    pub source: Source,
    #[arg(long)]
    pub plan: PathBuf,
    /// Table to start from (`schema.name`). Repeat for more.
    #[arg(long)]
    pub start: Vec<String>,
    /// Rows to take from each starting table.
    #[arg(long, default_value_t = 1000)]
    pub limit: u64,
    /// Complete an existing plan. Decisions already in it stay.
    #[arg(long)]
    pub update: bool,
}

#[derive(Debug, Clone, Args)]
pub struct CheckArgs {
    #[command(flatten)]
    pub source: Source,
    #[arg(long)]
    pub plan: PathBuf,
}

#[derive(Debug, Clone, Args)]
pub struct CountArgs {
    #[command(flatten)]
    pub source: Source,
    #[arg(long)]
    pub plan: PathBuf,
}

#[derive(Debug, Clone, Args)]
pub struct PreviewArgs {
    #[command(flatten)]
    pub source: Source,
    #[arg(long)]
    pub plan: PathBuf,
    #[arg(long)]
    pub table: String,
    #[arg(long, default_value_t = 5)]
    pub rows: usize,
    #[command(flatten)]
    pub secret: Secret,
}

#[derive(Debug, Clone, Args)]
pub struct RunArgs {
    #[command(flatten)]
    pub source: Source,
    #[arg(long)]
    pub plan: PathBuf,
    #[command(flatten)]
    pub secret: Secret,
    /// Saved target connection name or id.
    #[arg(long, required_unless_present = "script", conflicts_with = "script")]
    pub target_profile: Option<String>,
    #[arg(long, requires = "target_profile")]
    pub target_database: Option<String>,
    /// Write a SQL script instead of a database.
    #[arg(long)]
    pub script: Option<PathBuf>,
    /// Replace the script file if it exists.
    #[arg(long, requires = "script")]
    pub overwrite: bool,
    /// Create the tables, views and routines first. The target must have no tables.
    #[arg(long)]
    pub create_structure: bool,
    /// Delete the rows of the planned tables in the target first.
    #[arg(long, conflicts_with_all = ["script", "create_structure"])]
    pub replace_rows: bool,
    /// Keep the copy when original values are found in it. Without this it is undone.
    #[arg(long)]
    pub keep_on_leak: bool,
}

#[derive(Debug, Clone, Subcommand)]
// Each command has its own struct: clap builds the options of an enum in one
// stack frame, and with all of them inline a test thread runs out of stack.
pub enum MaskedCopyAction {
    /// Write a plan with suggested masks, or add new tables and columns to an existing one.
    Init(InitArgs),
    /// Compare a plan with the database. Exits 4 when something has to be decided first.
    Check(CheckArgs),
    /// Show how many rows of each table a run would copy. Writes nothing.
    Count(CountArgs),
    /// Show a few rows of one table before and after masking. The output holds real values.
    Preview(PreviewArgs),
    /// Make the copy, in another database or as a script. Exits 4 when it holds original values, or field names, definitions or kept columns nobody approved, or when it lacks a column, key, constraint, index or trigger of the source, or a table definition holds what looks like personal data.
    Run(RunArgs),
    /// Print a new random masking secret.
    NewSecret,
}

struct Report {
    exit: ExitCode,
    /// Why the exit code is not 0.
    problem: Option<(&'static str, &'static str)>,
    data: Value,
    text: String,
}

impl Report {
    fn ok(data: Value, text: String) -> Self {
        Self {
            exit: ExitCode::Ok,
            problem: None,
            data,
            text,
        }
    }

    fn failed(code: &'static str, words: &'static str, data: Value, text: String) -> Self {
        Self {
            exit: ExitCode::AssertionFailed,
            problem: Some((code, words)),
            data,
            text,
        }
    }
}

pub async fn dispatch(action: &MaskedCopyAction, json: bool) -> ExitCode {
    match act(action).await {
        Ok(report) => {
            match (json, report.problem) {
                (true, None) => print_json(&json!({ "ok": true, "data": report.data })),
                (true, Some((code, words))) => print_json(&json!({
                    "ok": false,
                    "data": report.data,
                    "error": { "code": code, "message": words },
                })),
                (false, problem) => {
                    println!("{}", report.text);
                    if let Some((_, words)) = problem {
                        eprintln!("error: {words}");
                    }
                }
            }
            report.exit
        }
        Err(error) => crate::agent::emit(json, None, Err(error)),
    }
}

async fn act(action: &MaskedCopyAction) -> Result<Report, CliError> {
    match action {
        MaskedCopyAction::Init(InitArgs {
            source,
            plan,
            start,
            limit,
            update,
        }) => init(&profile(source)?, plan, start, *limit, *update).await,
        MaskedCopyAction::Check(CheckArgs { source, plan }) => {
            let plan = CopyPlan::load(plan)?;
            let schema = masked_copy::load_schema(&profile(source)?).await?;
            Ok(problems_report(&plan.check(&schema, None)))
        }
        MaskedCopyAction::Count(CountArgs { source, plan }) => {
            let plan = CopyPlan::load(plan)?;
            let source = profile(source)?;
            let (events, printer) = progress();
            let result = masked_copy::count_rows(&source, &plan, &cancel(), &events).await;
            drop(events);
            let _ = printer.await;
            let count = result?;
            let warnings = texts(&count.warnings);
            Ok(Report::ok(
                json!({
                    "tables": tables_json(&count.tables),
                    "rows": count.rows,
                    "warnings": warnings,
                }),
                format!(
                    "{}{}",
                    tables_text(&count.tables, count.rows),
                    lines(&warnings)
                ),
            ))
        }
        MaskedCopyAction::Preview(PreviewArgs {
            source,
            plan,
            table,
            rows,
            secret,
        }) => {
            let plan = CopyPlan::load(plan)?;
            let shown =
                masked_copy::preview(&profile(source)?, &plan, &key(secret)?, table, *rows).await?;
            let mut text = shown.table.clone();
            for row in &shown.rows {
                text.push('\n');
                for (at, column) in shown.columns.iter().enumerate() {
                    let show = |value: &Option<String>| {
                        value.clone().unwrap_or_else(|| "NULL".to_string())
                    };
                    let before = show(&row.before[at]);
                    text.push_str(&if shown.masked[at] {
                        format!("\n  {column}: {before} -> {}", show(&row.after[at]))
                    } else {
                        format!("\n  {column}: {before} (kept)")
                    });
                }
            }
            let rows: Vec<Value> = shown
                .rows
                .iter()
                .map(|row| json!({ "before": row.before, "after": row.after }))
                .collect();
            Ok(Report::ok(
                json!({
                    "table": shown.table,
                    "columns": shown.columns,
                    "masked": shown.masked,
                    "rows": rows,
                }),
                text,
            ))
        }
        MaskedCopyAction::Run(RunArgs {
            source,
            plan,
            secret,
            target_profile,
            target_database,
            script,
            overwrite,
            create_structure,
            replace_rows,
            keep_on_leak,
        }) => {
            let target = match (target_profile, script) {
                (Some(name), _) => {
                    let store = load_store(&store_path())?;
                    let target = apply_database_override(
                        resolve_connection(&store, name)?,
                        target_database.clone(),
                    )?;
                    super::connections::refuse_unknown_group(&store, &target)?;
                    let (production, select_only) = inherited_safety(&store, &target);
                    if production {
                        return Err(CliError::policy(
                            "masked copies are never written to a production connection",
                            None,
                        ));
                    }
                    if inherited_approved_changes(&store, &target) {
                        return Err(CliError::policy(
                            "the target connection only takes changes through an approved request",
                            None,
                        ));
                    }
                    if select_only {
                        return Err(CliError::policy(
                            "the target connection only allows reading",
                            None,
                        ));
                    }
                    if inherited_rollback(&store, &target) {
                        return Err(CliError::policy(
                            "the target connection rolls back everything that runs on it",
                            None,
                        ));
                    }
                    CopyTarget::Database {
                        profile: Box::new(target),
                        production: false,
                    }
                }
                (None, Some(path)) => CopyTarget::Script {
                    path: path.clone(),
                    overwrite: *overwrite,
                },
                (None, None) => {
                    return Err(CliError::usage("name a --target-profile or a --script"));
                }
            };
            let request = CopyRequest {
                source: profile(source)?,
                plan: CopyPlan::load(plan)?,
                key: key(secret)?,
                target,
                create_structure: *create_structure,
                replace_rows: *replace_rows,
                undo_on_leak: !keep_on_leak,
            };
            let (events, printer) = progress();
            let result = masked_copy::run_copy(
                &sqlly_services::Services::new(),
                &request,
                &cancel(),
                &events,
            )
            .await;
            drop(events);
            let _ = printer.await;
            Ok(outcome_report(&result?))
        }
        MaskedCopyAction::NewSecret => {
            let secret = MaskKey::generate_secret();
            Ok(Report::ok(json!({ "secret": secret }), secret))
        }
    }
}

fn profile(source: &Source) -> Result<ConnectionProfile, CliError> {
    let store = load_store(&store_path())?;
    let profile = resolve_connection(&store, &source.connection)?;
    apply_database_override(profile, source.database.clone())
}

fn key(secret: &Secret) -> Result<MaskKey, CliError> {
    let text = match (&secret.secret_env, &secret.secret_file) {
        (Some(name), _) => std::env::var(name)
            .map_err(|_| CliError::usage(format!("the environment variable {name} is not set")))?,
        (None, Some(path)) => std::fs::read_to_string(path)
            .map_err(|error| CliError::io(format!("could not read {}: {error}", path.display())))?,
        (None, None) => return Err(CliError::usage("name a --secret-env or a --secret-file")),
    };
    MaskKey::new(&text).map_err(|_| {
        CliError::usage(format!(
            "the masking secret must have at least {} characters",
            masked_copy::mask::MIN_SECRET_CHARS
        ))
    })
}

async fn init(
    source: &ConnectionProfile,
    path: &Path,
    start: &[String],
    limit: u64,
    update: bool,
) -> Result<Report, CliError> {
    if path.exists() && !update {
        return Err(CliError::usage(format!(
            "{} already exists; add --update to complete it",
            path.display()
        )));
    }
    let existing = path.exists().then(|| CopyPlan::load(path)).transpose()?;
    let inspection = masked_copy::inspect(source, &cancel()).await?;
    let mut plan = existing.unwrap_or_else(|| masked_copy::suggest::new_plan(&inspection.schema));
    let suggestions = inspection.fill(&mut plan);
    for name in start {
        let Some(table) = plan.tables.get_mut(name) else {
            return Err(CliError::not_found(format!("no table {name}")));
        };
        table.rows = RowMode::Start;
        table.limit = Some(limit);
    }
    plan.save(path)?;
    let undecided: Vec<String> = plan
        .tables
        .iter()
        .flat_map(|(table, planned)| {
            planned
                .columns
                .iter()
                .filter(|(_, rule)| rule.mask == masked_copy::MaskKind::Undecided)
                .map(move |(column, _)| format!("{table}.{column}"))
        })
        .collect();
    let kept: Vec<String> = plan
        .tables
        .iter()
        .flat_map(|(table, planned)| {
            planned
                .columns
                .iter()
                .filter(|(_, rule)| rule.suggested)
                .map(move |(column, _)| format!("{table}.{column}"))
        })
        .collect();
    // Field names of the columns whose JSON is masked, from the sample.
    let fields: Vec<_> = inspection
        .field_names()
        .into_iter()
        .filter(|found| {
            plan.tables
                .get(&found.table)
                .and_then(|table| table.columns.get(&found.column))
                .is_some_and(|rule| {
                    rule.mask == masked_copy::MaskKind::Json && !rule.mask_fields
                        || rule.mask == masked_copy::MaskKind::Undecided
                })
        })
        .collect();
    let sensitive = suggestions
        .values()
        .filter(|suggestion| suggestion.sensitive)
        .count();
    let mut text = format!(
        "Wrote {}: {} tables, {sensitive} columns that look personal, {} left for you to decide.",
        path.display(),
        plan.tables.len(),
        undecided.len()
    );
    text.push_str(&lines(&undecided));
    if !kept.is_empty() {
        text.push_str(
            "\n\nKept unmasked on SQLly's suggestion. Check each one, then remove `suggested = true`:",
        );
        text.push_str(&lines(&kept));
    }
    if !fields.is_empty() {
        text.push_str(
            "\n\nJSON field names in the sample. List the ones that may be copied as `fields = [...]` in the column's rule, and add `mask_fields = true` to mask all others:",
        );
        text.push_str(&lines(&fields.iter().map(fields_text).collect::<Vec<_>>()));
    }
    Ok(Report::ok(
        json!({
            "plan": path,
            "tables": plan.tables.len(),
            "sensitive_columns": sensitive,
            "undecided": undecided,
            "kept_unchecked": kept,
            "json_field_names": fields.iter().map(fields_json).collect::<Vec<_>>(),
        }),
        text,
    ))
}

fn fields_text(fields: &masked_copy::FieldNames) -> String {
    let names: Vec<String> = fields
        .names
        .iter()
        .map(|(name, count)| format!("{name} ({count})"))
        .collect();
    let more = fields.distinct.saturating_sub(names.len() as u64);
    let end = if more > 0 {
        format!(" and {more} more")
    } else {
        String::new()
    };
    format!(
        "{}.{}: {}{end}",
        fields.table,
        fields.column,
        names.join(", ")
    )
}

fn fields_json(fields: &masked_copy::FieldNames) -> Value {
    let names: Vec<Value> = fields
        .names
        .iter()
        .map(|(name, count)| json!({ "name": name, "count": count }))
        .collect();
    json!({
        "table": fields.table,
        "column": fields.column,
        "names": names,
        "distinct": fields.distinct,
        "more_not_counted": fields.distinct >= masked_copy::run::MAX_FIELDS as u64,
    })
}

fn problems_report(problems: &[Problem]) -> Report {
    let list: Vec<Value> = problems
        .iter()
        .map(|problem| {
            json!({
                "blocking": problem.severity == Severity::Block,
                "table": problem.table,
                "column": problem.column,
                "message": problem.message.fallback(),
            })
        })
        .collect();
    let blocking = problems
        .iter()
        .filter(|problem| problem.severity == Severity::Block)
        .count();
    let mut text = format!(
        "{blocking} to fix, {} to look at",
        problems.len() - blocking
    );
    for problem in problems {
        let mark = match problem.severity {
            Severity::Block => "fix ",
            Severity::Warning => "look",
        };
        text.push_str(&format!("\n  {mark}  {}", problem.message.fallback()));
    }
    let data = json!({ "blocking": blocking, "problems": list });
    if blocking == 0 {
        Report::ok(data, text)
    } else {
        Report::failed("plan_blocked", "the plan cannot run yet", data, text)
    }
}

fn outcome_report(outcome: &CopyOutcome) -> Report {
    let warnings = texts(&outcome.warnings);
    let points = texts(&outcome.points);
    let data = json!({
        "tables": tables_json(&outcome.tables),
        "rows": outcome.rows,
        "kept": outcome.kept,
        "script": outcome.script,
        "warnings": warnings,
        "leak_check": leaks_json(&outcome.leaks),
        "unapproved_field_names": outcome.fields.iter().map(fields_json).collect::<Vec<_>>(),
        "definitions_with_originals": outcome.definitions,
        "points_to_check": { "count": points.len(), "points": points },
        "accepted_points": texts(&outcome.accepted),
        "acceptable_points": outcome.acceptable.iter().map(|point| {
            json!({ "object": point.object, "part": point.part, "text": point.text })
        }).collect::<Vec<_>>(),
        "unreviewed_columns": outcome.unreviewed,
        "clean": outcome.is_clean(),
        "elapsed_ms": u64::try_from(outcome.elapsed.as_millis()).unwrap_or(u64::MAX),
    });
    let mut text = tables_text(&outcome.tables, outcome.rows);
    text.push_str(&lines(&warnings));
    text.push_str(&format!(
        "\nLeak check: {} original values compared with {} cells, {} places found.",
        outcome.leaks.originals,
        outcome.leaks.cells_checked,
        outcome.leaks.findings.len()
    ));
    for finding in &outcome.leaks.findings {
        text.push_str(&format!(
            "\n  {}.{}: {} cells hold values from {}",
            finding.table, finding.column, finding.cells, finding.origin
        ));
    }
    if outcome.leaks.not_compared > 0 {
        text.push_str(&format!(
            "\n  {} masked values were not compared (short values, small numbers, dates, amounts, binary data).",
            outcome.leaks.not_compared
        ));
    }
    if outcome.leaks.originals == 0 {
        text.push_str("\n  Nothing could be compared, so this check says nothing about the copy.");
    }
    if outcome.leaks.whole_only > 0 {
        text.push_str(&format!(
            "\n  {} of the original values were only compared as whole values, not searched for inside longer text.",
            outcome.leaks.whole_only
        ));
    }
    text.push_str(
        "\n  Names shorter than four letters, nicknames and misspellings are not looked for.",
    );
    if !points.is_empty() {
        text.push_str(&format!("\nPoints to check: {}", points.len()));
        text.push_str(&lines(&points));
    }
    if !outcome.accepted.is_empty() {
        text.push_str(&format!(
            "\nAccepted in the plan: {}",
            outcome.accepted.len()
        ));
        text.push_str(&lines(&texts(&outcome.accepted)));
    }
    if !outcome.acceptable.is_empty() {
        text.push_str(
            "\nTo accept a point after looking at it, add its lines to the end of the plan:\n",
        );
        for point in &outcome.acceptable {
            text.push_str(&point.plan_text());
        }
    }
    if !outcome.unreviewed.is_empty() {
        text.push_str(
            "\nKept on SQLly's suggestion and not reviewed by anyone. Check them, then remove `suggested = true` in the plan or choose a mask:",
        );
        text.push_str(&lines(&outcome.unreviewed));
    }
    if outcome.leaks.findings.is_empty() {
        if outcome.unapproved() {
            return Report::failed(
                "needs_review",
                "the copy holds JSON field names, definitions or kept columns that nobody approved, or lacks parts of the source tables; see the points to check",
                data,
                text,
            );
        }
        return Report::ok(data, text);
    }
    let words = if outcome.kept {
        "original values were found in the copy; it was kept"
    } else {
        "original values were found in the copy; it was undone"
    };
    Report::failed("leak_found", words, data, text)
}

fn leaks_json(leaks: &LeakReport) -> Value {
    let findings: Vec<Value> = leaks
        .findings
        .iter()
        .map(|finding| {
            json!({
                "table": finding.table,
                "column": finding.column,
                "origin": finding.origin,
                "cells": finding.cells,
                "inside_text": finding.inside,
            })
        })
        .collect();
    let words: Vec<Value> = leaks
        .words
        .iter()
        .map(|word| {
            json!({
                "table": word.table,
                "column": word.column,
                "origin": word.origin,
                "cells": word.cells,
            })
        })
        .collect();
    json!({
        "findings": findings,
        "name_words": words,
        "originals": leaks.originals,
        "cells_checked": leaks.cells_checked,
        "not_compared": leaks.not_compared,
        "coincidences": leaks.coincidences,
        "whole_values_only": leaks.whole_only,
    })
}

fn tables_json(tables: &[TableCount]) -> Vec<Value> {
    tables
        .iter()
        .map(|table| json!({ "table": table.table, "rows": table.rows }))
        .collect()
}

fn tables_text(tables: &[TableCount], rows: u64) -> String {
    let mut text = format!("{rows} rows in {} tables", tables.len());
    for table in tables {
        text.push_str(&format!("\n  {:>10}  {}", table.rows, table.table));
    }
    text
}

fn texts(messages: &[sqlly_core::DisplayMessage]) -> Vec<String> {
    messages
        .iter()
        .map(|message| message.fallback().to_string())
        .collect()
}

fn lines(items: &[String]) -> String {
    items.iter().map(|item| format!("\n  {item}")).collect()
}

/// Ctrl-C asks the run to stop, which rolls the target back.
fn cancel() -> CopyCancel {
    let cancel = CopyCancel::default();
    let on_signal = cancel.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            on_signal.cancel();
        }
    });
    cancel
}

/// Prints progress to stderr, a few lines a second at most.
fn progress() -> (UnboundedSender<CopyEvent>, tokio::task::JoinHandle<()>) {
    let (sender, mut receiver) = unbounded_channel();
    let printer = tokio::spawn(async move {
        let mut last = None::<std::time::Instant>;
        while let Some(event) = receiver.recv().await {
            let finished =
                matches!(&event, CopyEvent::Writing { done, total, .. } if done == total);
            if !finished && last.is_some_and(|last| last.elapsed().as_millis() < 250) {
                continue;
            }
            last = Some(std::time::Instant::now());
            match event {
                CopyEvent::Selecting { table, rows } => {
                    eprintln!("selecting {table}: {rows} rows");
                }
                CopyEvent::CreatingStructure => eprintln!("creating the structure"),
                CopyEvent::Writing { table, done, total } => {
                    eprintln!("writing {table}: {done} of {total}");
                }
                CopyEvent::Checking { table } => eprintln!("checking {table}"),
            }
        }
    });
    (sender, printer)
}
