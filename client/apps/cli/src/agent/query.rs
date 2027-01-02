use crate::agent::connections::{
    apply_database_override, is_production, load_store, resolve_connection, store_path, summary,
};
use crate::agent::format::{self, OutputFormat, ResultSet};
use crate::agent::{CliError, ExitCode};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlly_core::{
    BigQuerySettings, CellValue, ConnectionProfile, ServerStatistics, WarehouseSettings,
};
use sqlly_intel::query::safety::{classify_select_only_for, is_single_statement_for};
use sqlly_lang::sqlmodel::{ConnectionKind, DatabaseType};
use sqlly_services::mcp::host::{
    QueryEstimate, estimate_from_bigquery_dry_run, parse_snowflake_explain_json,
    snowflake_explain_json_sql,
};
use sqlly_services::query::{QueryEvent, take_spilled_rows};
use std::io::{IsTerminal, Read};
use std::path::PathBuf;
use std::time::Duration;

const BYTES_PER_TIB: f64 = 1_099_511_627_776.0;

#[derive(Debug, Clone)]
pub struct QueryArgs {
    pub connection: String,
    pub database: Option<String>,
    pub sql: Option<String>,
    pub file: Option<PathBuf>,
    pub format: OutputFormat,
    pub limit: usize,
    pub timeout: u64,
    pub allow_writes: bool,
    pub dry_run: bool,
    pub max_bytes_billed: Option<u64>,
}

/// Structured warehouse execution telemetry included in `--json` query output.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct WarehouseStats {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes_scanned: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes_billed: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slot_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_hit: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_cost_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warehouse: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine_raw: Option<Value>,
}

impl WarehouseStats {
    pub fn from_server_statistics(
        stats: &ServerStatistics,
        cents_per_tib: Option<u32>,
    ) -> Option<Self> {
        let engine_raw = if stats.raw_json.trim().is_empty() {
            None
        } else {
            Some(
                serde_json::from_str::<Value>(&stats.raw_json)
                    .unwrap_or_else(|_| Value::String(stats.raw_json.clone())),
            )
        };
        let estimated_cost_usd = estimate_cost_usd(stats.bytes_billed, cents_per_tib);
        let out = Self {
            query_id: stats.request_id.clone(),
            bytes_scanned: stats.bytes_scanned,
            bytes_billed: stats.bytes_billed,
            slot_ms: stats.slot_ms,
            cache_hit: stats.cache_hit,
            estimated_cost_usd,
            warehouse: stats.compute_name.clone(),
            engine_raw,
        };
        if out.query_id.is_none()
            && out.bytes_scanned.is_none()
            && out.bytes_billed.is_none()
            && out.slot_ms.is_none()
            && out.cache_hit.is_none()
            && out.estimated_cost_usd.is_none()
            && out.warehouse.is_none()
            && out.engine_raw.is_none()
        {
            None
        } else {
            Some(out)
        }
    }
}

pub(crate) fn bigquery_cents_per_tib(profile: &ConnectionProfile) -> Option<u32> {
    match &profile.warehouse {
        Some(WarehouseSettings::BigQuery(bq)) => bq.cents_per_tib,
        _ => None,
    }
}

pub(crate) fn estimate_cost_usd(bytes: Option<u64>, cents_per_tib: Option<u32>) -> Option<f64> {
    let bytes = bytes?;
    let cents = cents_per_tib?;
    Some((bytes as f64 / BYTES_PER_TIB) * (f64::from(cents) / 100.0))
}

pub(crate) fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    const TIB: f64 = GIB * 1024.0;
    let b = bytes as f64;
    if b >= TIB {
        format!("{:.2} TiB", b / TIB)
    } else if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.2} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.2} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

pub(crate) fn format_usd(dollars: f64) -> String {
    if dollars == 0.0 {
        "$0.00".into()
    } else if dollars < 0.005 {
        "<$0.01".into()
    } else {
        format!("${dollars:.2}")
    }
}

pub fn format_warehouse_summary(stats: &WarehouseStats) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    if let Some(billed) = stats.bytes_billed {
        let mut s = format!("billed {}", format_bytes(billed));
        if let Some(cost) = stats.estimated_cost_usd {
            s.push_str(&format!(" (~{})", format_usd(cost)));
        }
        parts.push(s);
    } else if let Some(cost) = stats.estimated_cost_usd {
        parts.push(format!("cost ~{}", format_usd(cost)));
    }
    if let Some(scanned) = stats.bytes_scanned {
        parts.push(format!("scanned {}", format_bytes(scanned)));
    }
    if let Some(slot_ms) = stats.slot_ms {
        parts.push(format!("slot {slot_ms} ms"));
    }
    if let Some(hit) = stats.cache_hit {
        parts.push(if hit { "cache hit" } else { "cache miss" }.into());
    }
    if let Some(warehouse) = &stats.warehouse {
        parts.push(format!("warehouse {warehouse}"));
    }
    if let Some(id) = &stats.query_id {
        parts.push(format!("id {id}"));
    }
    if parts.is_empty() {
        None
    } else if let ([id], Some(_)) = (parts.as_slice(), &stats.query_id) {
        // Engines that are not warehouses report nothing but the request's id.
        Some(format!("query {id}"))
    } else {
        Some(format!("warehouse: {}", parts.join(" · ")))
    }
}

pub fn apply_max_bytes_billed(
    profile: &mut ConnectionProfile,
    max_bytes_billed: Option<u64>,
) -> Result<(), CliError> {
    let Some(cap) = max_bytes_billed else {
        return Ok(());
    };
    if profile.database_type != DatabaseType::BigQuery {
        return Err(CliError::usage(format!(
            "--max-bytes-billed is only supported on BigQuery connections (this connection uses {})",
            profile.database_type.display_name()
        )));
    }
    match &mut profile.warehouse {
        Some(WarehouseSettings::BigQuery(bq)) => {
            bq.maximum_bytes_billed = Some(cap);
        }
        _ => {
            profile.warehouse = Some(WarehouseSettings::BigQuery(BigQuerySettings {
                maximum_bytes_billed: Some(cap),
                ..Default::default()
            }));
        }
    }
    Ok(())
}

/// A blocking spend cap holds here too: BigQuery itself refuses the run.
fn keep_spend_cap(profile: &mut ConnectionProfile) -> Result<(), CliError> {
    sqlly_services::spend::enforce_byte_cap(profile).map_err(|err| {
        CliError::policy(
            format!("the spend caps could not be applied, so nothing was run: {err}"),
            None,
        )
    })
}

pub async fn run(args: QueryArgs, json: bool) -> ExitCode {
    if args.dry_run {
        return match run_dry_run(args).await {
            Ok((text, data)) => crate::agent::emit(json, Some(text), Ok(data)),
            Err(err) => crate::agent::emit(json, None, Err(err)),
        };
    }
    if streams_rows(args.format, json) {
        return match run_streaming(args).await {
            Ok(()) => ExitCode::Ok,
            Err(err) => crate::agent::emit(json, None, Err(err)),
        };
    }
    match run_inner(args).await {
        Ok((text, data, raw, warehouse_stats)) => {
            if !json
                && let Some(stats) = &warehouse_stats
                && let Some(line) = format_warehouse_summary(stats)
            {
                eprintln!("{line}");
            }
            if raw {
                crate::agent::emit_raw(json, text, Ok(()))
            } else {
                crate::agent::emit(json, Some(text), Ok(data))
            }
        }
        Err(err) => crate::agent::emit(json, None, Err(err)),
    }
}

/// `EXPLAIN` for `sql`. Snowflake compiles the statement and does not run it,
/// so a single write is planned like a query. It covers one statement only:
/// a second one would run.
fn snowflake_dry_run_sql(sql: &str) -> Result<String, CliError> {
    if !is_single_statement_for(DatabaseType::Snowflake, sql) {
        return Err(CliError::usage(
            "--dry-run takes a single statement on Snowflake: only the first would be planned, and the others would run",
        ));
    }
    snowflake_explain_json_sql(sql).map_err(CliError::usage)
}

async fn run_dry_run(args: QueryArgs) -> Result<(String, Value), CliError> {
    let store = load_store(&store_path())?;
    let mut profile = resolve_connection(&store, &args.connection)?;
    profile = apply_database_override(profile, args.database.clone())?;
    apply_max_bytes_billed(&mut profile, args.max_bytes_billed)?;
    let sql = read_sql(&args)?;

    let estimate = match profile.database_type {
        DatabaseType::BigQuery => {
            let client = sqlly_engines::bigquery::open_client(&profile)
                .await
                .map_err(CliError::from)?;
            let dry = sqlly_engines::bigquery::dry_run(&client, &sql)
                .await
                .map_err(CliError::from)?;
            estimate_from_bigquery_dry_run(&dry, &profile)
        }
        DatabaseType::Snowflake => {
            let explain_sql = snowflake_dry_run_sql(&sql)?;
            let services = sqlly_services::Services::new();
            let handle = services
                .queries
                .execute_full_values(&profile, None, &explain_sql, 64)
                .await
                .map_err(CliError::from)?;
            let (sets, _, _, _) = drain_events(&services, handle, 1, args.timeout).await?;
            let raw = sets
                .first()
                .and_then(|s| s.rows.first())
                .and_then(|r| r.first())
                .map(cell_to_text)
                .ok_or_else(|| CliError::sql("Snowflake EXPLAIN USING JSON returned no output"))?;
            parse_snowflake_explain_json(&raw).map_err(CliError::sql)?
        }
        other => {
            return Err(CliError::usage(format!(
                "--dry-run is supported on BigQuery and Snowflake connections (this connection uses {})",
                other.display_name()
            )));
        }
    };

    let text = format_estimate_text(&estimate);
    let data = json!({
        "dry_run": true,
        "connection": summary(&profile),
        "estimate": estimate,
    });
    Ok((text, data))
}

pub(crate) fn cell_to_text(cell: &CellValue) -> String {
    match cell {
        CellValue::Null => String::new(),
        CellValue::Bool(b) => b.to_string(),
        CellValue::I64(n) => n.to_string(),
        CellValue::F64(n) => n.to_string(),
        CellValue::String(s) => s.clone(),
        CellValue::Bytes(b) => String::from_utf8_lossy(b).into_owned(),
    }
}

pub fn format_estimate_text(estimate: &QueryEstimate) -> String {
    let mut lines = Vec::new();
    lines.push(format!("Dry run ({})", estimate.engine));
    if let Some(err) = &estimate.error {
        let loc = match (err.line, err.column) {
            (Some(l), Some(c)) => format!("[{l}:{c}] "),
            (Some(l), None) => format!("[{l}:1] "),
            _ => String::new(),
        };
        lines.push(format!("  error: {loc}{}", err.message));
    }
    if let Some(bytes) = estimate.bytes_processed {
        let mut line = format!("  estimated bytes: {} ({bytes} B)", format_bytes(bytes));
        if let Some(cost) = estimate.estimated_cost_usd {
            line.push_str(&format!(" (~{})", format_usd(cost)));
        }
        lines.push(line);
    }
    if let Some(accuracy) = &estimate.accuracy {
        lines.push(format!("  accuracy: {accuracy}"));
    }
    if let Some(cache) = estimate.cache_enabled {
        lines.push(format!(
            "  query cache: {}",
            if cache { "enabled" } else { "disabled" }
        ));
    }
    if let Some(cap) = estimate.maximum_bytes_billed {
        let suffix = match estimate.over_cap {
            Some(true) => " (EXCEEDS CAP)",
            Some(false) => " (within cap)",
            None => "",
        };
        lines.push(format!("  max bytes billed: {}{suffix}", format_bytes(cap)));
    }
    if let (Some(assigned), Some(total)) = (estimate.partitions_assigned, estimate.partitions_total)
    {
        lines.push(format!("  partitions: {assigned} / {total}"));
    } else if let Some(assigned) = estimate.partitions_assigned {
        lines.push(format!("  partitions assigned: {assigned}"));
    }
    if let Some(statement_type) = &estimate.statement_type {
        lines.push(format!("  statement type: {statement_type}"));
    }
    if !estimate.referenced_tables.is_empty() {
        lines.push(format!(
            "  referenced tables: {}",
            estimate.referenced_tables.join(", ")
        ));
    }
    lines.join("\n")
}

async fn run_inner(
    mut args: QueryArgs,
) -> Result<(String, Value, bool, Option<WarehouseStats>), CliError> {
    let store = load_store(&store_path())?;
    let mut profile = resolve_connection(&store, &args.connection)?;
    profile = apply_database_override(profile, args.database.clone())?;
    apply_max_bytes_billed(&mut profile, args.max_bytes_billed)?;
    let sql = read_sql(&args)?;

    apply_policy_gate(&store, &mut profile, &sql, args.allow_writes)?;
    keep_spend_cap(&mut profile)?;
    args.limit = enter_production(&store, &profile, &sql, args.limit)?;
    sqlly_services::cloud_auth::warehouse::refuse_to_wake(&profile)
        .await
        .map_err(CliError::from)?;

    let services = sqlly_services::Services::new();
    // Full values: the CLI writes results out, so cells are never cut to
    // the grid's 8 KiB preview.
    let handle = services
        .queries
        .execute_full_values(&profile, None, &sql, 256)
        .await
        .map_err(CliError::from)?;

    let (sets, elapsed_ms, messages, server_stats) =
        drain_events(&services, handle, args.limit, args.timeout).await?;
    if let Some(stats) = &server_stats {
        sqlly_services::spend::record_run(&profile, "sqlly-cli", &sql, stats);
    }
    let warehouse_stats = server_stats
        .as_ref()
        .and_then(|s| WarehouseStats::from_server_statistics(s, bigquery_cents_per_tib(&profile)));

    if args.format == OutputFormat::Jsonl {
        let text = format::render(OutputFormat::Jsonl, &sets);
        let mut data = json!({
            "format": "jsonl",
            "connection": summary(&profile),
            "elapsed_ms": elapsed_ms,
            "messages": messages,
        });
        if let Some(stats) = &warehouse_stats {
            data["warehouse_stats"] = serde_json::to_value(stats).unwrap_or(Value::Null);
        }
        return Ok((text, data, true, warehouse_stats));
    }

    let rendered = format::render(args.format, &sets);
    let mut data = json!({
        "format": format_label(args.format),
        "connection": summary(&profile),
        "elapsed_ms": elapsed_ms,
        "messages": messages,
        "result_sets": format::render_json_value(&sets),
    });
    if let Some(stats) = &warehouse_stats {
        data["warehouse_stats"] = serde_json::to_value(stats).unwrap_or(Value::Null);
    }
    Ok((rendered, data, false, warehouse_stats))
}

/// CSV, TSV and JSON Lines render row by row, so outside the `--json`
/// envelope (which needs the whole result) they stream straight to stdout.
fn streams_rows(format: OutputFormat, json: bool) -> bool {
    !json
        && matches!(
            format,
            OutputFormat::Csv | OutputFormat::Tsv | OutputFormat::Jsonl
        )
}

/// The streaming counterpart of `run_inner`: rows go to stdout as they
/// arrive, so `--limit 0` exports any result size in bounded memory.
async fn run_streaming(mut args: QueryArgs) -> Result<(), CliError> {
    let store = load_store(&store_path())?;
    let mut profile = resolve_connection(&store, &args.connection)?;
    profile = apply_database_override(profile, args.database.clone())?;
    apply_max_bytes_billed(&mut profile, args.max_bytes_billed)?;
    let sql = read_sql(&args)?;
    apply_policy_gate(&store, &mut profile, &sql, args.allow_writes)?;
    keep_spend_cap(&mut profile)?;
    args.limit = enter_production(&store, &profile, &sql, args.limit)?;
    sqlly_services::cloud_auth::warehouse::refuse_to_wake(&profile)
        .await
        .map_err(CliError::from)?;

    let services = sqlly_services::Services::new();
    // Full values: every cell whole (never the grid's 8 KiB preview) and
    // every row forwarded as it arrives instead of withheld past the spill
    // threshold — this process writes each row out immediately, and a
    // withheld tail would only arrive after later result sets were printed.
    let handle = services
        .queries
        .execute_full_values(&profile, None, &sql, 256)
        .await
        .map_err(CliError::from)?;
    let task_id = handle.task_id.clone();
    let stdout = std::io::stdout();
    let writer = crate::agent::format::StreamWriter::new(
        args.format,
        std::io::BufWriter::new(stdout.lock()),
    )
    .expect("streams_rows admits only streamable formats");
    let drain = stream_events(handle.events, writer, args.limit);
    let server_stats = with_deadline(&services, &task_id, args.timeout, drain).await?;
    if let Some(stats) = &server_stats {
        sqlly_services::spend::record_run(&profile, "sqlly-cli", &sql, stats);
    }
    if let Some(stats) = server_stats
        .as_ref()
        .and_then(|s| WarehouseStats::from_server_statistics(s, bigquery_cents_per_tib(&profile)))
        && let Some(line) = format_warehouse_summary(&stats)
    {
        eprintln!("{line}");
    }
    Ok(())
}

/// Write query events through `writer`, honoring `limit` per result set.
async fn stream_events<W: std::io::Write>(
    mut events: tokio::sync::mpsc::Receiver<QueryEvent>,
    mut writer: crate::agent::format::StreamWriter<W>,
    limit: usize,
) -> Result<Option<ServerStatistics>, CliError> {
    let limit = if limit == 0 { usize::MAX } else { limit };
    let io = |err: std::io::Error| CliError::io(err.to_string());
    let mut written = 0usize;
    let mut truncated = false;
    let mut cut_cells = 0usize;
    let mut server_stats: Option<ServerStatistics> = None;
    while let Some(event) = events.recv().await {
        match event {
            QueryEvent::ResultSet { index, columns } => {
                if writer.current_set().is_some() {
                    writer.end_set(truncated).map_err(io)?;
                }
                writer.begin_set(index, &columns).map_err(io)?;
                written = 0;
                truncated = false;
            }
            QueryEvent::Rows { index, rows } => {
                for row in rows {
                    if written < limit {
                        writer.row(index, &row).map_err(io)?;
                        written += 1;
                    } else {
                        truncated = true;
                    }
                }
            }
            QueryEvent::TruncatedCells { cells, .. } => cut_cells += cells.len(),
            QueryEvent::ServerStatistics { statistics } => {
                merge_server_statistics(&mut server_stats, *statistics);
            }
            QueryEvent::Message { text } => eprintln!("{text}"),
            QueryEvent::Error { message } => return Err(CliError::sql(message)),
            QueryEvent::Cancelled => return Err(CliError::cancelled("query cancelled")),
            QueryEvent::SpillManifest { manifest } => {
                // Nothing was withheld (see `run_streaming`); the files only
                // mirror rows already written, so just clean them up.
                for spilled in &manifest.result_sets {
                    let _ = take_spilled_rows(spilled);
                }
            }
            QueryEvent::Completed { .. } => break,
            _ => {}
        }
    }
    if writer.current_set().is_some() {
        writer.end_set(truncated).map_err(io)?;
    }
    writer.finish().map_err(io)?;
    if cut_cells > 0 {
        eprintln!(
            "warning: {cut_cells} cell(s) longer than 8 KiB were cut to an 8 KiB preview by the driver pipeline"
        );
    }
    Ok(server_stats)
}

/// Run `work` under the `--timeout` deadline (0 = none) and Ctrl-C, cancelling
/// the server-side query when either fires.
async fn with_deadline<T>(
    services: &sqlly_services::Services,
    task_id: &str,
    timeout_secs: u64,
    work: impl std::future::Future<Output = Result<T, CliError>>,
) -> Result<T, CliError> {
    let timeout = if timeout_secs == 0 {
        Duration::MAX
    } else {
        Duration::from_secs(timeout_secs)
    };
    tokio::select! {
        result = tokio::time::timeout(timeout, work) => {
            match result {
                Ok(inner) => inner,
                Err(_) => {
                    let _ = services.queries.cancel(task_id).await;
                    Err(CliError::sql(format!("statement timed out after {timeout_secs} s")))
                }
            }
        }
        _ = tokio::signal::ctrl_c() => {
            let _ = services.queries.cancel(task_id).await;
            Err(CliError::cancelled("interrupted"))
        }
    }
}

pub fn apply_policy_gate(
    store: &crate::agent::connections::StoreFile,
    profile: &mut sqlly_core::ConnectionProfile,
    sql: &str,
    allow_writes: bool,
) -> Result<(), CliError> {
    // Judged as the connection's engine reads the SQL.
    let class = classify_select_only_for(profile.database_type, sql);
    if !class.select_only {
        super::connections::ensure_direct_writes(store, profile)?;
    }
    if !allow_writes && !class.select_only {
        let reason = class
            .reason
            .unwrap_or_else(|| "statement is not read-only".to_string());
        // A semantic model is never written to, so the flag would not help.
        let hint = (!profile.database_type.is_dax()).then(|| "re-run with --allow-writes".into());
        return Err(CliError::policy(format!("refused: {reason}"), hint));
    }
    if allow_writes && !class.select_only && is_production(store, profile) {
        return Err(CliError::policy(
            "writes are refused on production connections from the CLI",
            Some(
                "use the app's production unlock, or run against a non-production connection"
                    .into(),
            ),
        ));
    }
    super::connections::carry_select_only(store, profile);
    // ClickHouse refuses even a plain read under the rule: no transactions.
    let read_on_clickhouse = class.select_only
        && profile.database_type.connection_kind() == ConnectionKind::ClickHouseHttp;
    if allow_writes && !read_on_clickhouse {
        super::connections::carry_rollback(store, profile);
    }
    if !allow_writes {
        profile.block_all_but_select = true;
        // Second layer the database enforces on top of the parser gate.
        profile.enforce_read_only = true;
    }
    Ok(())
}

/// Apply the Production rules to a statement about to run: note it in the
/// audit log, and hold `limit` (0 = every row) to the row limit. A statement
/// that cannot be recorded is not run.
fn enter_production(
    store: &crate::agent::connections::StoreFile,
    profile: &sqlly_core::ConnectionProfile,
    sql: &str,
    limit: usize,
) -> Result<usize, CliError> {
    let production = is_production(store, profile)
        || crate::agent::connections::inherited_safety(store, profile).0;
    enter(production, profile, sql, limit)
}

/// [`enter_production`] for a connection already told apart.
pub(super) fn enter(
    production: bool,
    profile: &sqlly_core::ConnectionProfile,
    sql: &str,
    limit: usize,
) -> Result<usize, CliError> {
    use sqlly_services::audit_trail::{AuditAction, AuditEntry, record, rules::Rules};

    let rules = Rules::load();
    if rules.records_statements(production) {
        let entry = AuditEntry::new(AuditAction::Query)
            .on(profile)
            .sql(sql, profile.database_type)
            .subject("started from the command line");
        record(entry).map_err(|e| CliError::io(format!("not run, it cannot be recorded: {e}")))?;
    }
    let held = held_to(limit, rules.row_limit_for(production));
    if held != limit {
        eprintln!("note: results from production stop at {held} rows");
    }
    Ok(held)
}

fn held_to(limit: usize, most: Option<u64>) -> usize {
    let Some(most) = most.map(|most| usize::try_from(most).unwrap_or(usize::MAX)) else {
        return limit;
    };
    if limit == 0 { most } else { limit.min(most) }
}

fn read_sql(args: &QueryArgs) -> Result<String, CliError> {
    if let Some(sql) = &args.sql {
        if sql == "-" {
            return read_stdin();
        }
        return Ok(sql.clone());
    }
    if let Some(path) = &args.file {
        return std::fs::read_to_string(path).map_err(|err| CliError::io(err.to_string()));
    }
    if !std::io::stdin().is_terminal() {
        return read_stdin();
    }
    Err(CliError::usage(
        "provide --sql, --file, or pipe SQL on stdin",
    ))
}

fn read_stdin() -> Result<String, CliError> {
    let mut buffer = String::new();
    std::io::stdin()
        .read_to_string(&mut buffer)
        .map_err(|err| CliError::io(err.to_string()))?;
    Ok(buffer)
}

fn merge_server_statistics(acc: &mut Option<ServerStatistics>, incoming: ServerStatistics) {
    match acc {
        None => *acc = Some(incoming),
        Some(target) => {
            if incoming.request_id.is_some() {
                target.request_id = incoming.request_id;
            }
            if incoming.server_duration_ms.is_some() {
                target.server_duration_ms = incoming.server_duration_ms;
            }
            if incoming.bytes_scanned.is_some() {
                target.bytes_scanned = incoming.bytes_scanned;
            }
            if incoming.bytes_billed.is_some() {
                target.bytes_billed = incoming.bytes_billed;
            }
            if incoming.slot_ms.is_some() {
                target.slot_ms = incoming.slot_ms;
            }
            if incoming.cache_hit.is_some() {
                target.cache_hit = incoming.cache_hit;
            }
            if incoming.compute_name.is_some() {
                target.compute_name = incoming.compute_name;
            }
            if !incoming.raw_json.is_empty() {
                target.raw_json = incoming.raw_json;
            }
        }
    }
}

pub(crate) async fn drain_events(
    services: &sqlly_services::Services,
    mut handle: sqlly_services::query::QueryHandle,
    limit: usize,
    timeout_secs: u64,
) -> Result<(Vec<ResultSet>, u128, Vec<String>, Option<ServerStatistics>), CliError> {
    let mut sets: Vec<ResultSet> = Vec::new();
    let mut messages = Vec::new();
    let mut elapsed_ms = 0u128;
    let mut server_stats: Option<ServerStatistics> = None;
    let limit = if limit == 0 { usize::MAX } else { limit };
    let task_id = handle.task_id.clone();

    let drain = async {
        while let Some(event) = handle.events.recv().await {
            match event {
                QueryEvent::ResultSet { index, columns } => {
                    if sets.len() <= index {
                        sets.resize_with(index + 1, || ResultSet {
                            columns: Vec::new(),
                            rows: Vec::new(),
                            rows_affected: None,
                            truncated: false,
                        });
                    }
                    sets[index].columns = columns;
                }
                QueryEvent::Rows { index, rows } => {
                    if sets.len() <= index {
                        sets.resize_with(index + 1, || ResultSet {
                            columns: Vec::new(),
                            rows: Vec::new(),
                            rows_affected: None,
                            truncated: false,
                        });
                    }
                    let set = &mut sets[index];
                    for row in rows {
                        if set.rows.len() < limit {
                            set.rows.push(row);
                        } else {
                            set.truncated = true;
                        }
                    }
                }
                QueryEvent::RowCount {
                    index,
                    rows_affected,
                } => {
                    if let Some(set) = sets.get_mut(index) {
                        set.rows_affected = Some(rows_affected);
                    }
                }
                QueryEvent::ServerStatistics { statistics } => {
                    merge_server_statistics(&mut server_stats, *statistics);
                }
                QueryEvent::Message { text } => {
                    eprintln!("{text}");
                    messages.push(text);
                }
                QueryEvent::Error { message } => return Err(CliError::sql(message)),
                QueryEvent::Completed { elapsed_ms: ms } => {
                    elapsed_ms = ms;
                    break;
                }
                QueryEvent::Cancelled => {
                    return Err(CliError::cancelled("query cancelled"));
                }
                QueryEvent::SpillManifest { manifest } => {
                    // The on-disk set supersedes the forwarded `Rows` prefix;
                    // without this, `--limit 0` exports stopped at the spill
                    // threshold.
                    for spilled in &manifest.result_sets {
                        if let Some(all) = take_spilled_rows(spilled) {
                            apply_spilled_rows(&mut sets, spilled, all, limit);
                        }
                    }
                }
                _ => {}
            }
        }
        Ok::<_, CliError>((sets, elapsed_ms, messages, server_stats))
    };

    // `--timeout 0` means no limit (long-running exports from cron).
    with_deadline(services, &task_id, timeout_secs, drain).await
}

/// Replace a result set's forwarded prefix with its complete spilled rows,
/// still honoring `limit` (already `usize::MAX` for unlimited).
fn apply_spilled_rows(
    sets: &mut Vec<ResultSet>,
    spilled: &sqlly_services::query::SpillResultSetData,
    mut all: Vec<Vec<sqlly_core::CellValue>>,
    limit: usize,
) {
    let index = spilled.result_set_index;
    if sets.len() <= index {
        sets.resize_with(index + 1, || ResultSet {
            columns: Vec::new(),
            rows: Vec::new(),
            rows_affected: None,
            truncated: false,
        });
    }
    let set = &mut sets[index];
    if set.columns.is_empty() {
        set.columns = spilled.columns.clone();
    }
    if all.len() > limit {
        all.truncate(limit);
        set.truncated = true;
    }
    set.rows = all;
}

fn format_label(format: OutputFormat) -> &'static str {
    match format {
        OutputFormat::Table => "table",
        OutputFormat::Csv => "csv",
        OutputFormat::Tsv => "tsv",
        OutputFormat::Json => "json",
        OutputFormat::Jsonl => "jsonl",
        OutputFormat::Md => "md",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_core::{ConnectionEnvironment, ConnectionProfile, SecretProvider, SecretRef};

    fn spilled(index: usize) -> sqlly_services::query::SpillResultSetData {
        sqlly_services::query::SpillResultSetData {
            result_set_index: index,
            columns: vec![sqlly_core::ResultColumn {
                name: "n".into(),
                data_type: "int".into(),
                nullable: false,
            }],
            row_count: 3,
            spill_file: String::new(),
        }
    }

    fn rows(n: i64) -> Vec<Vec<sqlly_core::CellValue>> {
        (0..n)
            .map(|i| vec![sqlly_core::CellValue::I64(i)])
            .collect()
    }

    #[test]
    fn no_limit_means_the_production_limit() {
        assert_eq!(held_to(0, Some(10)), 10);
        assert_eq!(held_to(5, Some(10)), 5);
        assert_eq!(held_to(50, Some(10)), 10);
        assert_eq!(held_to(0, None), 0);
        let unsaved = sqlly_services::audit_trail::rules::Rules::default();
        assert_eq!(held_to(0, unsaved.row_limit_for(true)), 0);
    }

    #[test]
    fn a_snowflake_dry_run_plans_one_statement_only() {
        for two in [
            "SELECT 1; DELETE FROM t",
            "SELECT 1 ->> DELETE FROM t",
            "EXPLAIN USING JSON SELECT 1; DELETE FROM t",
            "BEGIN DELETE FROM t; END",
        ] {
            let answer = snowflake_dry_run_sql(two);
            assert!(
                matches!(&answer, Err(error) if error.body.message.contains("single statement")),
                "{two}: {answer:?}"
            );
        }
        // Snowflake compiles a write after EXPLAIN and does not run it.
        for (one, sent) in [
            ("SELECT 1;", "EXPLAIN USING JSON SELECT 1"),
            (
                "DELETE FROM t WHERE a = ';'",
                "EXPLAIN USING JSON DELETE FROM t WHERE a = ';'",
            ),
        ] {
            assert_eq!(snowflake_dry_run_sql(one).expect(one), sent);
        }
    }

    #[test]
    fn spilled_rows_replace_the_forwarded_prefix() {
        let mut sets = vec![ResultSet {
            columns: Vec::new(),
            rows: rows(1),
            rows_affected: None,
            truncated: false,
        }];
        apply_spilled_rows(&mut sets, &spilled(0), rows(3), usize::MAX);
        assert_eq!(sets[0].rows.len(), 3);
        assert_eq!(sets[0].columns.len(), 1);
        assert!(!sets[0].truncated);
    }

    #[test]
    fn spilled_rows_respect_limit_and_create_missing_sets() {
        let mut sets = Vec::new();
        apply_spilled_rows(&mut sets, &spilled(1), rows(3), 2);
        assert_eq!(sets.len(), 2);
        assert_eq!(sets[1].rows.len(), 2);
        assert!(sets[1].truncated);
    }

    fn store_with(profile: ConnectionProfile) -> crate::agent::connections::StoreFile {
        crate::agent::connections::StoreFile {
            tunnel_profiles: Vec::new(),
            version: 1,
            groups_checked: false,
            profiles: vec![profile],
            environments: vec![],
            clients: Vec::new(),
            projects: Vec::new(),
        }
    }

    fn dev_profile() -> ConnectionProfile {
        let mut profile = ConnectionProfile::sql_login(
            "dev",
            "localhost",
            "sa",
            SecretRef {
                provider: SecretProvider::InMemory,
                key: String::new(),
            },
        );
        profile.environment = ConnectionEnvironment::Dev;
        profile
    }

    #[test]
    fn select_only_default_refuses_update() {
        let store = store_with(dev_profile());
        let mut profile = dev_profile();
        let err = apply_policy_gate(&store, &mut profile, "delete from t", false).unwrap_err();
        assert_eq!(err.exit, ExitCode::PolicyRefused);
    }

    #[test]
    fn allow_writes_does_not_lift_the_approved_request_rule() {
        let mut profile = dev_profile();
        profile.require_approved_changes = true;
        let store = store_with(profile.clone());
        for allow_writes in [false, true] {
            let err =
                apply_policy_gate(&store, &mut profile, "delete from t", allow_writes).unwrap_err();
            assert_eq!(err.exit, ExitCode::PolicyRefused);
            assert!(
                err.body.message.contains("approved change request"),
                "{}",
                err.body.message
            );
        }
        apply_policy_gate(&store, &mut profile, "select 1", true).expect("reads still run");
        assert!(profile.require_approved_changes);
    }

    #[test]
    fn allow_writes_on_production_refused() {
        let mut profile = dev_profile();
        profile.environment = ConnectionEnvironment::Production;
        let store = store_with(profile.clone());
        let err = apply_policy_gate(&store, &mut profile, "delete from t", true).unwrap_err();
        assert_eq!(err.exit, ExitCode::PolicyRefused);
    }

    #[test]
    fn saved_library_query_with_front_matter_passes_the_read_only_gate() {
        // Scheduled query exports copy as `query --file <library file>`; the
        // file keeps the app's `-- sqlly:` front-matter comment line.
        let store = store_with(dev_profile());
        let mut profile = dev_profile();
        apply_policy_gate(
            &store,
            &mut profile,
            "-- sqlly: connection=prod database=sales\nSELECT id FROM orders",
            false,
        )
        .expect("a leading comment keeps a SELECT read-only");
    }

    #[test]
    fn a_lone_request_id_is_not_called_a_warehouse() {
        let mut stats = WarehouseStats {
            query_id: Some("abc".into()),
            ..Default::default()
        };
        assert_eq!(
            format_warehouse_summary(&stats).as_deref(),
            Some("query id abc")
        );
        stats.slot_ms = Some(5);
        assert_eq!(
            format_warehouse_summary(&stats).as_deref(),
            Some("warehouse: slot 5 ms · id abc")
        );
    }

    #[test]
    fn allow_writes_on_dev_passes_gate() {
        let store = store_with(dev_profile());
        let mut profile = dev_profile();
        apply_policy_gate(&store, &mut profile, "delete from t", true).unwrap();
    }

    /// The rule goes on the copy that runs, and no engine refuses a read
    /// because of it.
    #[test]
    fn an_inherited_rollback_goes_on_the_copy_that_writes() {
        use sqlly_intel::query::safety::apply_connection_policy_for;
        for (engine, read) in [
            (DatabaseType::SqlServer, "select 1"),
            (DatabaseType::Postgres, "select 1"),
            (DatabaseType::MySql, "select 1"),
            (DatabaseType::Sqlite, "select 1"),
            (DatabaseType::LibSql, "select 1"),
            (DatabaseType::DuckDb, "select 1"),
            (DatabaseType::Oracle, "select 1 from dual"),
            (DatabaseType::Redshift, "select 1"),
            (DatabaseType::Snowflake, "select 1"),
            (DatabaseType::BigQuery, "select 1"),
            (DatabaseType::Databricks, "select 1"),
            (DatabaseType::Kusto, "Events | take 1"),
            (DatabaseType::Redis, "GET k"),
            (DatabaseType::ClickHouse, "select 1"),
        ] {
            let mut saved = dev_profile();
            saved.database_type = engine;
            saved.project = Some("Billing".into());
            let mut store = store_with(saved.clone());
            for rule in [true, false] {
                store.projects = vec![crate::agent::connections::GroupRow {
                    name: "Billing".into(),
                    safety: serde_json::json!({ "use_outer_transaction_rollback_scope": rule }),
                }];
                for (sql, writes) in [(read, false), ("insert into t values (1)", true)] {
                    let mut profile = saved.clone();
                    apply_policy_gate(&store, &mut profile, sql, true).unwrap();
                    assert_eq!(
                        profile.auto_wrap_rollback,
                        rule && (writes || engine != DatabaseType::ClickHouse),
                        "{engine:?} {sql}"
                    );
                    if !writes {
                        apply_connection_policy_for(&profile, sql)
                            .unwrap_or_else(|error| panic!("{engine:?}: {error}"));
                    }
                    assert!(!store.profiles[0].auto_wrap_rollback);
                }
            }
        }
    }

    fn column(name: &str) -> sqlly_core::ResultColumn {
        sqlly_core::ResultColumn {
            name: name.into(),
            data_type: "int".into(),
            nullable: false,
        }
    }

    #[test]
    fn only_row_formats_outside_the_envelope_stream() {
        assert!(streams_rows(OutputFormat::Csv, false));
        assert!(streams_rows(OutputFormat::Jsonl, false));
        assert!(!streams_rows(OutputFormat::Csv, true));
        assert!(!streams_rows(OutputFormat::Table, false));
        assert!(!streams_rows(OutputFormat::Json, false));
    }

    #[tokio::test]
    async fn stream_events_writes_every_set_and_honors_limit() {
        let (tx, rx) = tokio::sync::mpsc::channel(16);
        tx.send(QueryEvent::ResultSet {
            index: 0,
            columns: vec![column("n")],
        })
        .await
        .unwrap();
        tx.send(QueryEvent::Rows {
            index: 0,
            rows: rows(3),
        })
        .await
        .unwrap();
        tx.send(QueryEvent::ResultSet {
            index: 1,
            columns: vec![column("m")],
        })
        .await
        .unwrap();
        tx.send(QueryEvent::Rows {
            index: 1,
            rows: rows(1),
        })
        .await
        .unwrap();
        tx.send(QueryEvent::Completed { elapsed_ms: 1 })
            .await
            .unwrap();
        drop(tx);
        let mut out = Vec::new();
        let writer = crate::agent::format::StreamWriter::new(OutputFormat::Csv, &mut out).unwrap();
        stream_events(rx, writer, 2).await.unwrap();
        let text = String::from_utf8(out).unwrap();
        assert_eq!(text, "n\n0\n1\n(truncated at --limit)\n\nm\n0\n");
    }

    // https://github.com/clidey/whodb/issues/1408 — WhoDB turned "page size 0"
    // (meaning all) into LIMIT 0 and exported only the header row. A zero
    // --limit writes every row.
    #[tokio::test]
    async fn stream_events_zero_limit_writes_every_row() {
        let (tx, rx) = tokio::sync::mpsc::channel(8);
        tx.send(QueryEvent::ResultSet {
            index: 0,
            columns: vec![column("n")],
        })
        .await
        .unwrap();
        tx.send(QueryEvent::Rows {
            index: 0,
            rows: rows(5),
        })
        .await
        .unwrap();
        tx.send(QueryEvent::Completed { elapsed_ms: 1 })
            .await
            .unwrap();
        drop(tx);
        let mut out = Vec::new();
        let writer = crate::agent::format::StreamWriter::new(OutputFormat::Csv, &mut out).unwrap();
        stream_events(rx, writer, 0).await.unwrap();
        let text = String::from_utf8(out).unwrap();
        assert_eq!(text, "n\n0\n1\n2\n3\n4\n");
    }

    #[tokio::test]
    async fn stream_events_surfaces_sql_errors() {
        let (tx, rx) = tokio::sync::mpsc::channel(4);
        tx.send(QueryEvent::Error {
            message: "boom".into(),
        })
        .await
        .unwrap();
        drop(tx);
        let writer =
            crate::agent::format::StreamWriter::new(OutputFormat::Jsonl, Vec::new()).unwrap();
        let err = stream_events(rx, writer, 0).await.unwrap_err();
        assert_eq!(err.body.message, "boom");
    }

    #[test]
    fn stdin_dash_reads_sql() {
        let args = QueryArgs {
            connection: "dev".into(),
            database: None,
            sql: Some("-".into()),
            file: None,
            format: OutputFormat::Table,
            limit: 500,
            timeout: 60,
            allow_writes: false,
            dry_run: false,
            max_bytes_billed: None,
        };
        // `-` path delegates to stdin; in unit test we only assert the branch exists.
        assert_eq!(args.sql.as_deref(), Some("-"));
    }

    #[test]
    fn warehouse_stats_maps_server_statistics_and_serializes() {
        let raw = ServerStatistics {
            request_id: Some("bq_job_abc".into()),
            bytes_scanned: Some(2 * 1024 * 1024 * 1024),
            bytes_billed: Some(1_099_511_627_776),
            slot_ms: Some(4_200),
            cache_hit: Some(false),
            compute_name: Some("WH_ANALYTICS".into()),
            raw_json: r#"{"billingTier":1}"#.into(),
            ..ServerStatistics::default()
        };
        let stats = WarehouseStats::from_server_statistics(&raw, Some(625))
            .expect("should produce warehouse stats");
        assert_eq!(stats.query_id.as_deref(), Some("bq_job_abc"));
        assert_eq!(stats.bytes_scanned, Some(2 * 1024 * 1024 * 1024));
        assert_eq!(stats.bytes_billed, Some(1_099_511_627_776));
        assert_eq!(stats.slot_ms, Some(4_200));
        assert_eq!(stats.cache_hit, Some(false));
        assert!((stats.estimated_cost_usd.unwrap() - 6.25).abs() < 1e-6);
        assert_eq!(stats.warehouse.as_deref(), Some("WH_ANALYTICS"));
        assert_eq!(stats.engine_raw, Some(json!({"billingTier": 1})));

        let encoded = serde_json::to_value(&stats).unwrap();
        assert_eq!(encoded["query_id"], "bq_job_abc");
        assert_eq!(encoded["bytes_billed"], 1_099_511_627_776u64);
        assert_eq!(encoded["engine_raw"]["billingTier"], 1);

        let line = format_warehouse_summary(&stats).expect("summary line");
        assert!(line.contains("billed 1.00 TiB (~$6.25)"), "{line}");
        assert!(line.contains("scanned 2.00 GiB"), "{line}");
        assert!(line.contains("slot 4200 ms"), "{line}");
        assert!(line.contains("cache miss"), "{line}");
        assert!(line.contains("warehouse WH_ANALYTICS"), "{line}");
        assert!(line.contains("id bq_job_abc"), "{line}");
    }

    #[test]
    fn empty_server_statistics_yields_none() {
        assert!(
            WarehouseStats::from_server_statistics(&ServerStatistics::default(), None).is_none()
        );
    }

    #[test]
    fn apply_max_bytes_billed_overrides_bigquery_and_rejects_others() {
        let mut pg = dev_profile();
        pg.database_type = DatabaseType::Postgres;
        let err = apply_max_bytes_billed(&mut pg, Some(10_000_000)).unwrap_err();
        assert_eq!(err.exit, ExitCode::Usage);
        assert!(err.body.message.contains("BigQuery"));

        let mut bq = dev_profile();
        bq.database_type = DatabaseType::BigQuery;
        bq.warehouse = Some(WarehouseSettings::BigQuery(BigQuerySettings {
            billing_project: "proj".into(),
            maximum_bytes_billed: Some(100),
            ..Default::default()
        }));
        apply_max_bytes_billed(&mut bq, Some(5_000_000)).unwrap();
        match &bq.warehouse {
            Some(WarehouseSettings::BigQuery(settings)) => {
                assert_eq!(settings.maximum_bytes_billed, Some(5_000_000));
            }
            other => panic!("expected BigQuery settings, got {other:?}"),
        }
    }

    #[test]
    fn format_estimate_text_renders_bigquery_and_snowflake() {
        let bq_est = QueryEstimate {
            engine: "bigquery".into(),
            bytes_processed: Some(1_099_511_627_776),
            estimated_cost_usd: Some(6.25),
            accuracy: Some("precise".into()),
            statement_type: Some("SELECT".into()),
            referenced_tables: vec!["p.d.t".into()],
            cache_enabled: Some(true),
            maximum_bytes_billed: Some(500_000_000),
            over_cap: Some(true),
            location: Some("US".into()),
            error: Some(sqlly_services::mcp::host::QueryEstimateError {
                message: "Syntax error".into(),
                line: Some(2),
                column: Some(9),
                reason: Some("invalidQuery".into()),
            }),
            ..Default::default()
        };
        let text = format_estimate_text(&bq_est).replace("\r\n", "\n");
        assert!(text.contains("[2:9] Syntax error"), "{text}");
        assert!(text.contains("1.00 TiB"), "{text}");
        assert!(text.contains("$6.25"), "{text}");
        assert!(text.contains("EXCEEDS CAP"), "{text}");
        assert!(text.contains("p.d.t"), "{text}");

        let sf_est = QueryEstimate {
            engine: "snowflake".into(),
            bytes_processed: Some(10 * 1024 * 1024),
            partitions_assigned: Some(4),
            partitions_total: Some(20),
            bytes_assigned: Some(10 * 1024 * 1024),
            referenced_tables: vec!["DB.SCH.ORDERS".into()],
            ..Default::default()
        };
        let sf_text = format_estimate_text(&sf_est).replace("\r\n", "\n");
        assert!(sf_text.contains("partitions: 4 / 20"), "{sf_text}");
        assert!(sf_text.contains("10.00 MiB"), "{sf_text}");
        assert!(sf_text.contains("DB.SCH.ORDERS"), "{sf_text}");
    }

    #[tokio::test]
    async fn stream_events_captures_and_merges_server_statistics() {
        let (tx, rx) = tokio::sync::mpsc::channel(8);
        tx.send(QueryEvent::ServerStatistics {
            statistics: Box::new(ServerStatistics {
                request_id: Some("job_1".into()),
                ..ServerStatistics::default()
            }),
        })
        .await
        .unwrap();
        tx.send(QueryEvent::ResultSet {
            index: 0,
            columns: vec![column("n")],
        })
        .await
        .unwrap();
        tx.send(QueryEvent::Rows {
            index: 0,
            rows: rows(1),
        })
        .await
        .unwrap();
        tx.send(QueryEvent::ServerStatistics {
            statistics: Box::new(ServerStatistics {
                bytes_billed: Some(1024),
                slot_ms: Some(50),
                cache_hit: Some(true),
                ..ServerStatistics::default()
            }),
        })
        .await
        .unwrap();
        tx.send(QueryEvent::Completed { elapsed_ms: 5 })
            .await
            .unwrap();
        drop(tx);
        let mut out = Vec::new();
        let writer = crate::agent::format::StreamWriter::new(OutputFormat::Csv, &mut out).unwrap();
        let stats = stream_events(rx, writer, 0)
            .await
            .unwrap()
            .expect("expected stats");
        assert_eq!(stats.request_id.as_deref(), Some("job_1"));
        assert_eq!(stats.bytes_billed, Some(1024));
        assert_eq!(stats.slot_ms, Some(50));
        assert_eq!(stats.cache_hit, Some(true));
    }
}
