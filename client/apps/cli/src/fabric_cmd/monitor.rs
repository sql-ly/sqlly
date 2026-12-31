//! `sqlly-cli fabric monitor`: live requests, query history, query cost and workspace monitoring.
//!
//! These commands do not connect to a SQL endpoint: `sql` and `kql` print
//! what to run, and `report` reads the result saved as JSON.

use std::path::PathBuf;

use chrono::{DateTime, Utc};
use clap::{Args, Subcommand};
use serde_json::json;
use sqlly_fabric::capacity::price::{CuPrice, PriceSource};
use sqlly_fabric::monitor::capacity_history::hourly_kql;
use sqlly_fabric::monitor::kql::{LOG_QUERIES, LogSource, find};
use sqlly_fabric::monitor::report::{Ask, Context, Kind, Report, build, parse_interval};
use sqlly_fabric::monitor::rows::Rows;

use super::{CmdContext, OutputFormat};

#[derive(Args, Debug)]
pub struct MonitorArgs {
    #[command(subcommand)]
    command: MonitorCommand,
}

#[derive(Subcommand, Debug)]
enum MonitorCommand {
    /// Print the query behind a report, to run on the warehouse, SQL analytics endpoint or eventhouse.
    Sql(SqlArgs),
    /// Turn a saved query result (JSON) into a report. With --sample it uses made-up data.
    Report(ReportArgs),
    /// List the ready-made monitoring queries, or print one.
    Kql(KqlArgs),
}

#[derive(Args, Debug)]
struct SqlArgs {
    /// live, history, top_cpu, long_running, frequently_run, regressions, plan_regressions, pool_pressure or capacity_history.
    report: String,
    /// How far back to look.
    #[arg(long, default_value_t = 24)]
    hours: u32,
    /// Most rows to return.
    #[arg(long, default_value_t = 200)]
    limit: u32,
    /// Also ask for query text, which can hold personal data.
    #[arg(long)]
    text: bool,
    /// history: only queries that ran after this UTC time. Needs --to.
    #[arg(long, requires = "to")]
    from: Option<String>,
    /// history: only queries that ran before this UTC time. Needs --from.
    #[arg(long, requires = "from")]
    to: Option<String>,
    /// capacity_history: the eventhouse table that receives capacity summary events.
    #[arg(long)]
    table: Option<String>,
}

#[derive(Args, Debug)]
struct ReportArgs {
    /// The report the saved result belongs to; the names are those of `sql`.
    report: String,
    /// The saved result: an array of rows, or an object with columns and rows.
    #[arg(long)]
    input: Option<PathBuf>,
    /// When the result was read (UTC). Needed to state its age; defaults to now.
    #[arg(long)]
    read_at: Option<String>,
    /// Price of one capacity unit hour, to add amounts to history.
    #[arg(long)]
    price: Option<f64>,
    /// Currency of --price.
    #[arg(long, default_value = "USD")]
    currency: String,
    /// Keep query text in the report.
    #[arg(long)]
    text: bool,
    /// The --limit the query was printed with. A result with that many rows is marked as cut off.
    #[arg(long, default_value_t = 200)]
    limit: u32,
    /// history: only queries that ran after this UTC time. Needs --to.
    #[arg(long, requires = "to")]
    from: Option<String>,
    /// history: only queries that ran before this UTC time. Needs --from.
    #[arg(long, requires = "from")]
    to: Option<String>,
}

#[derive(Args, Debug)]
struct KqlArgs {
    /// The query to print. Leave out to list them.
    id: Option<String>,
    /// How far back to look.
    #[arg(long, default_value_t = 24)]
    hours: u32,
}

pub(crate) async fn run(args: MonitorArgs, ctx: &CmdContext) -> Result<String, String> {
    match args.command {
        MonitorCommand::Sql(args) => sql(&args),
        MonitorCommand::Report(args) => report(&args, ctx),
        MonitorCommand::Kql(args) => kql(&args, ctx.format),
    }
}

type Interval = Option<(DateTime<Utc>, DateTime<Utc>)>;

fn interval(kind: Kind, from: Option<&str>, to: Option<&str>) -> Result<Interval, String> {
    let (Some(from), Some(to)) = (from, to) else {
        return Ok(None);
    };
    if kind != Kind::History {
        return Err("--from and --to apply to history only".into());
    }
    parse_interval(from, to).map(Some)
}

fn sql(args: &SqlArgs) -> Result<String, String> {
    let kind = Kind::from_name(&args.report)?;
    let ask = Ask {
        hours: args.hours,
        between: interval(kind, args.from.as_deref(), args.to.as_deref())?,
        limit: args.limit,
        text: args.text,
        simple: false,
    };
    match kind.sql(&ask) {
        Some(sql) => Ok(sql),
        None => {
            let table = args
                .table
                .as_deref()
                .ok_or("capacity_history needs --table, the table that receives your capacity summary events")?;
            hourly_kql(table, args.hours.div_ceil(24)).ok_or("--table is not a table name".into())
        }
    }
}

fn report(args: &ReportArgs, ctx: &CmdContext) -> Result<String, String> {
    let kind = Kind::from_name(&args.report)?;
    let between = interval(kind, args.from.as_deref(), args.to.as_deref())?;
    let rows = match (&args.input, ctx.sample) {
        (Some(path), _) => {
            let text = std::fs::read_to_string(path)
                .map_err(|e| format!("could not read {}: {e}", path.display()))?;
            Rows::from_json(&text)?
        }
        (None, true) => kind.sample(ctx.now),
        (None, false) => {
            return Err(format!(
                "run the query from `fabric monitor sql {}`, save the result as JSON and pass it with --input, or use --sample",
                kind.name()
            ));
        }
    };
    let read_at = match &args.read_at {
        Some(text) => sqlly_fabric::monitor::rows::parse_time(text)
            .ok_or("--read-at is not a time such as 2026-12-20T10:00:00Z")?,
        None => ctx.now,
    };
    let price = match args.price {
        Some(p) if p.is_finite() && p > 0.0 => Some(CuPrice {
            per_cu_hour: p,
            currency: args.currency.trim().to_uppercase(),
            region: String::new(),
            source: PriceSource::Entered,
        }),
        Some(_) => return Err("--price must be a positive number".into()),
        None => None,
    };
    // A saved result with exactly the rows asked for almost surely had more.
    let cut_off =
        args.input.is_some() && kind.takes_limit() && rows.rows.len() == args.limit as usize;
    let mut out = build(
        kind,
        rows,
        read_at,
        Context {
            price: price.as_ref(),
            text: args.text,
            cut_off,
            ..Context::default()
        },
    );
    if let Some((from, to)) = between {
        out = out.during(from, to);
    }
    render(&out, ctx.format)
}

fn render(report: &Report, format: OutputFormat) -> Result<String, String> {
    match format {
        OutputFormat::Json => {
            serde_json::to_string_pretty(&report.to_value()).map_err(|e| e.to_string())
        }
        OutputFormat::Csv => Ok(report.to_csv()),
        OutputFormat::Markdown => Ok(report.to_markdown()),
        _ => Err("monitor reports support json, csv and markdown".into()),
    }
}

fn kql(args: &KqlArgs, format: OutputFormat) -> Result<String, String> {
    if let Some(id) = &args.id {
        return find(id)
            .map(|q| q.text(args.hours))
            .ok_or_else(|| format!("unknown query `{id}`; run `fabric monitor kql` for the list"));
    }
    let source = |s| match s {
        LogSource::WorkspaceMonitoring => "workspace monitoring",
        LogSource::LogAnalytics => "Log Analytics",
        LogSource::AppInsights => "Application Insights",
    };
    if format == OutputFormat::Json {
        let list: Vec<_> = LOG_QUERIES
            .iter()
            .map(|q| {
                json!({
                    "id": q.id,
                    "source": source(q.source),
                    "table": q.table,
                    "returns_query_text": q.shows_text,
                })
            })
            .collect();
        return serde_json::to_string_pretty(&list).map_err(|e| e.to_string());
    }
    let mut out = String::from("| id | source | table |\n|---|---|---|\n");
    for q in LOG_QUERIES {
        out.push_str(&format!(
            "| {} | {} | {} |\n",
            q.id,
            source(q.source),
            q.table
        ));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context(sample: bool) -> CmdContext {
        CmdContext {
            sample,
            token: None,
            onelake_token: None,
            format: OutputFormat::Json,
            now: Utc::now(),
        }
    }

    fn args(report: &str) -> ReportArgs {
        ReportArgs {
            report: report.into(),
            input: None,
            read_at: None,
            price: None,
            currency: "usd".into(),
            text: false,
            limit: 200,
            from: None,
            to: None,
        }
    }

    #[test]
    fn made_up_data_needs_the_sample_flag() {
        assert!(report(&args("history"), &context(true)).is_ok());
        assert!(
            report(&args("history"), &context(false))
                .unwrap_err()
                .contains("--input")
        );
    }

    #[test]
    fn a_price_must_be_positive() {
        let mut a = args("history");
        a.price = Some(-1.0);
        assert!(report(&a, &context(true)).is_err());
        a.price = Some(0.2);
        assert!(report(&a, &context(true)).unwrap().contains("USD"));
    }

    #[test]
    fn a_saved_result_is_read_from_its_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rows.json");
        std::fs::write(
            &path,
            r#"[{"start_time":"2026-12-20T10:00:00","end_time":"2026-12-20T10:00:05","allocated_cpu_time_ms":1000,"is_accelerated":0,"command":"SELECT 1"}]"#,
        )
        .unwrap();
        let mut a = args("history");
        a.input = Some(path);
        let out = report(&a, &context(false)).unwrap();
        assert!(out.contains("0.538") && !out.contains("SELECT 1"));
        assert!(!out.contains("row limit"));
        a.limit = 1;
        let out = report(&a, &context(false)).unwrap();
        assert!(out.contains("row limit"), "as many rows as asked for");
    }

    #[test]
    fn capacity_history_asks_for_its_table() {
        let mut a = SqlArgs {
            report: "capacity_history".into(),
            hours: 48,
            limit: 1,
            text: false,
            from: None,
            to: None,
            table: None,
        };
        assert!(sql(&a).unwrap_err().contains("--table"));
        a.table = Some("Events".into());
        assert!(sql(&a).unwrap().contains("ago(2d)"));
    }
}
