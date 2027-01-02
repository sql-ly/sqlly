//! `workload`: ranked statements, their plans, what got slower, index advice
//! and locks. Every subcommand only reads.

use std::fmt::Write as _;

use serde_json::{Value, json};
use sqlly_services::plans::{findings_for_plan, human_duration_ms, plan_tree_rows};
use sqlly_services::tool_read::ReadError;
use sqlly_services::workload::Target;
use sqlly_services::workload::advisor::{Advice, Basis, Candidate, Overlap, advise};
use sqlly_services::workload::capture::{CaptureError, Captured, Origin, capture};
use sqlly_services::workload::locks::{chains, read_sessions, session_label};
use sqlly_services::workload::period::{Comparison, Span, Top, compare, top};
use sqlly_services::workload::regression::{PlanKnowledge, Slower};
use sqlly_services::workload::snapshot::{RankBy, Ranked, Window, order};
use sqlly_services::workload::stats::{Counters, StatsError};
use sqlly_services::workload::store::{Store, remember};
use tokio_util::sync::CancellationToken;

use crate::agent::notebook::policy::read_only_profile;
use crate::agent::{CliError, ExitCode, connections, emit};

#[derive(Debug, clap::Args)]
pub struct Args {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, clap::Subcommand)]
enum Command {
    /// Rank statements by time, calls, rows or cache hit.
    Top {
        #[command(flatten)]
        on: On,
        #[command(flatten)]
        period: Period,
        #[arg(long, value_enum, default_value_t = By::Time)]
        by: By,
        /// Statements to list.
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Save the server's counters on this computer. Run it on a schedule to
    /// build the history that `top` and `regressions` compare with.
    Snapshot {
        #[command(flatten)]
        on: On,
    },
    /// Statements whose average time rose against the period before.
    Regressions {
        #[command(flatten)]
        on: On,
        #[command(flatten)]
        period: Period,
    },
    /// The plan of one statement, with what is wrong at each step.
    Plan {
        #[command(flatten)]
        on: On,
        #[command(flatten)]
        period: Period,
        /// The statement's id, as `top` prints it.
        statement: String,
    },
    /// Indexes the most expensive statements ask for, merged.
    Advise {
        #[command(flatten)]
        on: On,
        #[command(flatten)]
        period: Period,
    },
    /// Who is blocking whom.
    Locks {
        #[command(flatten)]
        on: On,
    },
}

#[derive(Debug, clap::Args)]
struct On {
    /// Saved connection name or id.
    #[arg(long, short = 'c')]
    connection: String,
    /// Database to use in place of the connection's own.
    #[arg(long, short = 'd')]
    database: Option<String>,
}

#[derive(Debug, clap::Args)]
struct Period {
    #[arg(long = "period", value_enum, default_value_t = Length::Day)]
    length: Length,
}

#[derive(Clone, Copy, Debug, clap::ValueEnum)]
enum Length {
    Hour,
    Day,
    Week,
    All,
}

impl Length {
    fn span(self) -> Span {
        match self {
            Self::Hour => Span::Hour,
            Self::Day => Span::Day,
            Self::Week => Span::Week,
            Self::All => Span::All,
        }
    }
}

#[derive(Clone, Copy, Debug, clap::ValueEnum)]
enum By {
    Time,
    Calls,
    Rows,
    CacheHit,
}

impl By {
    fn rank(self) -> RankBy {
        match self {
            Self::Time => RankBy::Time,
            Self::Calls => RankBy::Calls,
            Self::Rows => RankBy::Rows,
            Self::CacheHit => RankBy::CacheHit,
        }
    }
}

/// Text for people and the same facts as JSON.
type Output = (String, Value);

pub async fn run(args: Args, json: bool) -> ExitCode {
    match execute(args.command).await {
        Ok((text, value)) => emit(json, Some(text), Ok(value)),
        Err(error) => emit(json, None, Err(error)),
    }
}

async fn execute(command: Command) -> Result<Output, CliError> {
    let cancel = cancel_on_ctrl_c();
    match command {
        Command::Top {
            on,
            period,
            by,
            limit,
        } => {
            let (target, store) = open(on)?;
            let mut found = top(&target, store.as_ref(), period.length.span(), &cancel)
                .await
                .map_err(stats_error)?;
            order(&mut found.ranking.statements, by.rank());
            Ok(show_top(&found, limit))
        }
        Command::Snapshot { on } => {
            let (target, store) = open(on)?;
            let Some(store) = store else {
                return Err(CliError::io("this computer has no data folder"));
            };
            let found = top(&target, Some(&store), Span::Hour, &cancel)
                .await
                .map_err(stats_error)?;
            if let Some(why) = found.save_error {
                return Err(CliError::io(format!("the snapshot was not saved: {why}")));
            }
            let kept = store.snapshot_times().len();
            let source = found.ranking.source.name();
            let text = if kept == 0 {
                format!("{source} keeps its own history, so no snapshot is needed.")
            } else {
                format!("Saved a snapshot of {source}. Snapshots kept: {kept}.")
            };
            Ok((text, json!({ "source": source, "snapshots": kept })))
        }
        Command::Regressions { on, period } => {
            let span = match period.length.span() {
                Span::All => {
                    return Err(CliError::usage(
                        "--period all has no period before it to compare with",
                    ));
                }
                span => span,
            };
            let (target, store) = open(on)?;
            let found = compare(&target, store.as_ref(), span, &cancel)
                .await
                .map_err(stats_error)?;
            Ok(show_comparison(&found))
        }
        Command::Plan {
            on,
            period,
            statement,
        } => {
            let (target, store) = open(on)?;
            let found = top(&target, store.as_ref(), period.length.span(), &cancel)
                .await
                .map_err(stats_error)?;
            let Some(ranked) = found
                .ranking
                .statements
                .iter()
                .find(|ranked| ranked.id == statement)
            else {
                return Err(CliError::not_found(format!(
                    "statement {statement} is not in the ranking for this period"
                )));
            };
            let captured = capture(&target, ranked, &cancel)
                .await
                .map_err(capture_error)?;
            let (_, save_error) = remember(
                store.as_ref(),
                &ranked.id,
                &captured,
                ranked.counters.mean_ms(),
                chrono::Utc::now(),
            );
            Ok(show_plan(ranked, &captured, save_error))
        }
        Command::Advise { on, period } => {
            let (target, store) = open(on)?;
            if !target.engine.has_indexes_and_locks() {
                return Err(CliError::usage(
                    "index advice is not available for this engine",
                ));
            }
            let found = top(&target, store.as_ref(), period.length.span(), &cancel)
                .await
                .map_err(stats_error)?;
            let advice = advise(&target, &found.ranking, &cancel)
                .await
                .map_err(read_error)?;
            Ok(show_advice(&advice, &found.ranking.window))
        }
        Command::Locks { on } => {
            let (target, _) = open(on)?;
            if !target.engine.has_indexes_and_locks() {
                return Err(CliError::usage("locks are not available for this engine"));
            }
            let sessions = read_sessions(&target, &cancel).await.map_err(read_error)?;
            let links = chains(&sessions);
            let mut text = String::new();
            let mut rows = Vec::new();
            for link in &links {
                let session = sessions.iter().find(|session| session.id == link.id);
                let _ = writeln!(
                    text,
                    "{}{} {} waiting: {}{}  {}",
                    "  ".repeat(link.depth),
                    session_label(link.id),
                    session.and_then(|s| s.user.as_deref()).unwrap_or("-"),
                    link.waiting,
                    if link.cycle { " (deadlock)" } else { "" },
                    one_line(session.and_then(|s| s.statement.as_deref()), 100),
                );
                rows.push(json!({
                    "session": session_label(link.id),
                    "depth": link.depth,
                    "waiting": link.waiting,
                    "deadlock": link.cycle,
                    "user": session.and_then(|s| s.user.clone()),
                    "program": session.and_then(|s| s.program.clone()),
                    "host": session.and_then(|s| s.host.clone()),
                    "database": session.and_then(|s| s.database.clone()),
                    "state": session.and_then(|s| s.state.clone()),
                    "wait": session.and_then(|s| s.wait.clone()),
                    "seconds": session.and_then(|s| s.seconds),
                    "statement": session.and_then(|s| s.statement.clone()),
                }));
            }
            if links.is_empty() {
                text = "No session is waiting for another.".to_string();
            }
            Ok((
                text.trim_end().to_string(),
                json!({ "sessions": sessions.len(), "blocking": rows }),
            ))
        }
    }
}

/// The connection, limited to reads whatever its own settings allow.
fn open(on: On) -> Result<(Target, Option<Store>), CliError> {
    let saved = connections::load_store(&connections::store_path())?;
    let profile = connections::resolve_connection(&saved, &on.connection)?;
    let profile = connections::apply_database_override(profile, on.database)?;
    let store = Store::for_profile(&profile);
    let profile = read_only_profile(&profile);
    let queries = sqlly_services::Services::new().queries.clone();
    let rules = super::jobs::host::masking_rules().map_err(CliError::internal)?;
    let target = Target::new(queries, &profile, rules).ok_or_else(|| {
        CliError::usage(
            "workload works with SQL Server, PostgreSQL, MySQL, MariaDB, ClickHouse and Oracle",
        )
    })?;
    Ok((target, store))
}

fn cancel_on_ctrl_c() -> CancellationToken {
    let cancel = CancellationToken::new();
    let signal = cancel.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            signal.cancel();
        }
    });
    cancel
}

fn show_top(found: &Top, limit: usize) -> Output {
    let ranking = &found.ranking;
    let mut text = format!(
        "{}, {}\n\n{:<20} {:>10} {:>6} {:>10} {:>10} {:>6}  statement\n",
        ranking.source.name(),
        window(&ranking.window),
        "id",
        "total",
        "share",
        "calls",
        "average",
        "cache"
    );
    for ranked in ranking.statements.iter().take(limit) {
        let c = &ranked.counters;
        let _ = writeln!(
            text,
            "{:<20} {:>10} {:>5.1}% {:>10.0} {:>10} {:>6}  {}{}",
            ranked.id,
            human_duration_ms(c.total_ms),
            ranked.share * 100.0,
            c.calls,
            c.mean_ms().map_or("-".to_string(), human_duration_ms),
            c.cache_hit()
                .map_or("-".to_string(), |hit| format!("{:.0}%", hit * 100.0)),
            one_line(ranked.text.as_deref(), 80),
            if ranked.restarted {
                " [counted since it restarted]"
            } else if ranked.maybe_earlier {
                " [may include earlier calls]"
            } else {
                ""
            },
        );
    }
    let mut notes = Vec::new();
    if ranking.statements.len() > limit {
        notes.push(format!(
            "Showing {limit} of {} statements.",
            ranking.statements.len()
        ));
    }
    if ranking.reset {
        notes.push("The counters were reset during the period.".to_string());
    }
    if found.short_history {
        notes.push("Saved snapshots do not reach back to the start of the period.".to_string());
    }
    if ranking.truncated {
        notes.push("The server holds more statements than were read.".to_string());
    }
    if ranking.hidden > 0 {
        notes.push(format!(
            "{} statements have hidden text: this account may not read them.",
            ranking.hidden
        ));
    }
    if ranking.evicted.is_some() || ranking.unnamed_ms.is_some() {
        notes.push("The server dropped some statements to save space.".to_string());
    }
    if let Some(why) = &found.save_error {
        notes.push(format!("The snapshot was not saved: {why}"));
    }
    append_notes(&mut text, &notes);
    let statements: Vec<Value> = ranking.statements.iter().take(limit).map(ranked).collect();
    (
        text.trim_end().to_string(),
        json!({
            "source": ranking.source.id(),
            "window": window_json(&ranking.window),
            "statements": statements,
            "total_statements": ranking.statements.len(),
            "truncated": ranking.truncated,
            "hidden": ranking.hidden,
            "counters_reset": ranking.reset,
            "short_history": found.short_history,
            "notes": notes,
        }),
    )
}

fn ranked(ranked: &Ranked) -> Value {
    let c = &ranked.counters;
    json!({
        "id": ranked.id,
        "statement": ranked.text,
        "database": ranked.database,
        "user": ranked.user,
        "calls": c.calls,
        "total_ms": c.total_ms,
        "mean_ms": c.mean_ms(),
        "rows": c.rows,
        "cache_hit": c.cache_hit(),
        "share": ranked.share,
        "counted_since_restart": ranked.restarted,
        "may_include_earlier_calls": ranked.maybe_earlier,
    })
}

fn show_comparison(found: &Comparison) -> Output {
    let (before, after, slower, reset) = match found {
        Comparison::NeedsHistory(count) => {
            return (
                format!(
                    "Not enough history yet. Snapshots saved: {count}. Run `sqlly-cli workload snapshot` on a schedule."
                ),
                json!({ "ready": false, "snapshots": count }),
            );
        }
        Comparison::Ready {
            before,
            after,
            slower,
            reset,
        } => (before, after, slower, *reset),
    };
    let mut text = format!("Now: {}\nBefore: {}\n\n", window(after), window(before));
    if slower.is_empty() {
        text.push_str("No statement got clearly slower.\n");
    }
    for one in slower {
        let _ = writeln!(
            text,
            "{}  {} -> {} ({:.1}x), rows per call {} -> {}, {}\n    {}",
            one.now.id,
            one.before
                .mean_ms()
                .map_or("-".to_string(), human_duration_ms),
            one.now
                .counters
                .mean_ms()
                .map_or("-".to_string(), human_duration_ms),
            one.ratio,
            per_call(&one.before),
            per_call(&one.now.counters),
            plan_knowledge(one.plan),
            one_line(one.now.text.as_deref(), 100),
        );
    }
    if reset {
        text.push_str("\nNote: The counters were reset during the period.\n");
    }
    let rows: Vec<Value> = slower.iter().map(slower_json).collect();
    (
        text.trim_end().to_string(),
        json!({
            "ready": true,
            "before": window_json(before),
            "after": window_json(after),
            "counters_reset": reset,
            "slower": rows,
        }),
    )
}

fn slower_json(one: &Slower) -> Value {
    json!({
        "id": one.now.id,
        "statement": one.now.text,
        "mean_ms_before": one.before.mean_ms(),
        "mean_ms_now": one.now.counters.mean_ms(),
        "ratio": one.ratio,
        "rows_per_call_before": one.before.rows_per_call(),
        "rows_per_call_now": one.now.counters.rows_per_call(),
        "extra_ms": one.extra_ms,
        "plan": plan_knowledge(one.plan),
    })
}

fn per_call(counters: &Counters) -> String {
    counters
        .rows_per_call()
        .map_or("-".to_string(), |rows| format!("{rows:.1}"))
}

fn plan_knowledge(plan: PlanKnowledge) -> &'static str {
    match plan {
        PlanKnowledge::Changed => "a different plan was seen",
        PlanKnowledge::Same => "the same plan was seen",
        PlanKnowledge::Unknown => "plan change unknown",
    }
}

fn show_plan(ranked: &Ranked, captured: &Captured, save_error: Option<String>) -> Output {
    let origin = match captured.origin {
        Origin::Stored => "the plan the server used",
        Origin::Generic => {
            "a generic plan, made without the parameter values; the one that ran may differ"
        }
        Origin::Sample => "an estimate for one recorded run; other values may plan differently",
        Origin::Estimated => "an estimate; the plan that ran may differ",
        Origin::Measured => "measured by running the statement once",
    };
    let mut text = format!(
        "{}\nThis is {origin}.\n",
        one_line(ranked.text.as_deref(), 200)
    );
    let mut shown = Vec::new();
    for (position, plans) in captured.plans.iter().enumerate() {
        if captured.plans.len() > 1 {
            let _ = writeln!(text, "\nPlan {}", position + 1);
        }
        for plan in plans {
            text.push('\n');
            let mut steps = Vec::new();
            for row in plan_tree_rows(plan) {
                let _ = writeln!(
                    text,
                    "{}{} ({:.0}% of cost, {:.0} rows expected)",
                    "  ".repeat(row.depth),
                    row.title,
                    row.cost_percent,
                    row.estimated_rows,
                );
                steps.push(json!({
                    "node": row.node_id,
                    "depth": row.depth,
                    "operator": row.title,
                    "cost_percent": row.cost_percent,
                    "estimated_rows": row.estimated_rows,
                    "actual_rows": row.actual_rows,
                }));
            }
            let mut problems = Vec::new();
            for finding in findings_for_plan(plan) {
                let _ = writeln!(
                    text,
                    "\n- {}\n  Why: {}\n  Fix: {}",
                    finding.summary.fallback(),
                    finding.why.fallback(),
                    finding.action.fallback(),
                );
                if let Some(sql) = &finding.action_sql {
                    let _ = writeln!(text, "  SQL: {}", one_line(Some(sql), 400));
                }
                problems.push(json!({
                    "kind": finding.kind.as_str(),
                    "node": finding.node_id,
                    "summary": finding.summary.fallback(),
                    "why": finding.why.fallback(),
                    "fix": finding.action.fallback(),
                    "sql": finding.action_sql,
                }));
            }
            if problems.is_empty() {
                text.push_str("\nNothing stands out in this plan.\n");
            }
            shown.push(json!({ "plan": position + 1, "steps": steps, "findings": problems }));
        }
    }
    if let Some(why) = &save_error {
        let _ = writeln!(text, "\nNote: The plan was not saved: {why}");
    }
    (
        text.trim_end().to_string(),
        json!({
            "id": ranked.id,
            "origin": origin,
            "plans": shown,
            "save_error": save_error,
        }),
    )
}

fn show_advice(advice: &Advice, over: &Window) -> Output {
    let mut text = format!(
        "Read {} plans, {:.0}% of the ranked time, {}.\n\n",
        advice.planned,
        advice.covered * 100.0,
        window(over)
    );
    if advice.candidates.is_empty() {
        text.push_str("No index stands out for these statements.\n");
    }
    for one in &advice.candidates {
        let _ = writeln!(
            text,
            "{}\n  {}. Touches {} statements that took {}.{}",
            one.script.trim_end(),
            basis(&one.basis),
            one.statements.len(),
            human_duration_ms(one.time_ms),
            one.writes.map_or(String::new(), |writes| format!(
                " The table took {writes:.0} writes, and each one would also update this index."
            )),
        );
        for overlap in &one.overlaps {
            let _ = writeln!(text, "  {}", overlap_text(overlap));
        }
        text.push('\n');
    }
    let mut notes = vec!["Test an index on a copy before building it.".to_string()];
    if !advice.skipped.is_empty() {
        notes.push(format!(
            "{} statements had no readable plan and are not covered.",
            advice.skipped.len()
        ));
    }
    if advice.catalog_truncated {
        notes.push("Not every column and index was read, so an overlap may be missing.".into());
    }
    if advice.hypopg_missing {
        notes
            .push("Install HypoPG to have the planner cost each index without building it.".into());
    }
    if let Some(why) = &advice.costing_error {
        notes.push(format!("The planner could not cost the indexes: {why}"));
    }
    if let Some(why) = &advice.records_error {
        notes.push(format!(
            "The server's missing-index records were not read: {why}"
        ));
    }
    append_notes(&mut text, &notes);
    let candidates: Vec<Value> = advice.candidates.iter().map(candidate).collect();
    (
        text.trim_end().to_string(),
        json!({
            "window": window_json(over),
            "plans_read": advice.planned,
            "share_covered": advice.covered,
            "candidates": candidates,
            "skipped": advice
                .skipped
                .iter()
                .map(|(id, why)| json!({ "id": id, "reason": why.to_string() }))
                .collect::<Vec<_>>(),
            "notes": notes,
        }),
    )
}

fn candidate(one: &Candidate) -> Value {
    let statements: Vec<&String> = one.statements.iter().map(|(id, _)| id).collect();
    json!({
        "schema": one.schema,
        "table": one.table,
        "key": one.key,
        "descending": one.descending,
        "include": one.include,
        "statements": statements,
        "time_ms": one.time_ms,
        "basis": basis(&one.basis),
        "table_writes": one.writes,
        "existing_indexes": one.existing,
        "overlaps": one.overlaps.iter().map(overlap_text).collect::<Vec<_>>(),
        "script": one.script,
    })
}

fn basis(basis: &Basis) -> String {
    match basis {
        Basis::Candidate => "Candidate, not costed by the server".to_string(),
        Basis::Planner { before, after } if *after >= before * 0.99 => {
            "The planner would not use it".to_string()
        }
        Basis::Planner { before, after } => format!(
            "The planner's cost falls by {:.0}% with it",
            (1.0 - after / before) * 100.0
        ),
        Basis::Server {
            impact_percent,
            uses,
        } => format!(
            "The server estimates {impact_percent:.0}% lower cost for {uses:.0} searches since it started counting"
        ),
    }
}

fn overlap_text(overlap: &Overlap) -> String {
    match overlap {
        Overlap::Replaces(name) => format!("Covers everything {name} does"),
        Overlap::SharesFirstColumn(name) => format!("Starts with the same column as {name}"),
    }
}

fn append_notes(text: &mut String, notes: &[String]) {
    if !notes.is_empty() {
        text.push('\n');
    }
    for note in notes {
        let _ = writeln!(text, "Note: {note}");
    }
}

fn window(window: &Window) -> String {
    match window {
        Window::Between(from, to) => {
            format!(
                "{} to {} UTC",
                from.format("%Y-%m-%d %H:%M"),
                to.format("%Y-%m-%d %H:%M")
            )
        }
        Window::SinceReset(from) => {
            format!(
                "since the counters started at {} UTC",
                from.format("%Y-%m-%d %H:%M")
            )
        }
        Window::SinceUnknown => {
            "since the counters started; the server does not say when".to_string()
        }
    }
}

fn window_json(window: &Window) -> Value {
    match window {
        Window::Between(from, to) => json!({ "from": from, "to": to }),
        Window::SinceReset(from) => json!({ "from": from, "since_reset": true }),
        Window::SinceUnknown => json!({ "from": null, "since_reset": true }),
    }
}

/// One line of at most `limit` characters.
fn one_line(text: Option<&str>, limit: usize) -> String {
    let Some(text) = text else {
        return "(text hidden from this account)".to_string();
    };
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() <= limit {
        return line;
    }
    let mut short: String = line.chars().take(limit).collect();
    short.push('…');
    short
}

fn read_error(error: ReadError) -> CliError {
    match error {
        ReadError::Cancelled => CliError::cancelled("cancelled"),
        ReadError::NotARead(why) => CliError::policy(why, None),
        ReadError::EndedEarly => CliError::sql(error.to_string()),
        ReadError::Failed(why) => CliError::sql(why),
    }
}

fn stats_error(error: StatsError) -> CliError {
    match error {
        StatsError::ExtensionMissing => CliError::sql(
            "pg_stat_statements is not installed in this database. Add it to shared_preload_libraries, restart, then run CREATE EXTENSION pg_stat_statements.",
        ),
        StatsError::PerformanceSchemaOff => CliError::sql(
            "performance_schema is off on this server. Set performance_schema=ON and restart it.",
        ),
        StatsError::Read(error) => read_error(error),
    }
}

fn capture_error(error: CaptureError) -> CliError {
    match error {
        CaptureError::Read(error) => read_error(error),
        other => CliError::sql(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Debug, Parser)]
    struct Cli {
        #[command(flatten)]
        args: Args,
    }

    #[test]
    fn commands_parse_and_default_to_a_day_by_time() {
        let cli = Cli::try_parse_from(["workload", "top", "-c", "prod"]).unwrap();
        let Command::Top {
            period, by, limit, ..
        } = cli.args.command
        else {
            panic!("not top");
        };
        assert!(matches!(period.length, Length::Day));
        assert!(matches!(by, By::Time));
        assert_eq!(limit, 20);
        // Ending a session needs the app's confirmation; no command does it.
        assert!(Cli::try_parse_from(["workload", "kill", "-c", "prod"]).is_err());
    }

    #[test]
    fn advice_never_calls_an_uncosted_index_a_gain() {
        assert!(basis(&Basis::Candidate).starts_with("Candidate"));
        let unused = Basis::Planner {
            before: 100.0,
            after: 100.0,
        };
        assert_eq!(basis(&unused), "The planner would not use it");
        let used = Basis::Planner {
            before: 100.0,
            after: 25.0,
        };
        assert!(basis(&used).contains("75%"));
    }

    #[test]
    fn long_statements_are_cut_by_characters() {
        assert_eq!(one_line(Some("é\n é é"), 3), "é é…");
        assert_eq!(one_line(Some("a  b"), 3), "a b");
    }
}
