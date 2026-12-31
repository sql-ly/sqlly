//! MCP tools: live requests, query history, query cost and workspace monitoring.
//!
//! Reads go through [`McpHost::run_readonly_query_structured`], so the
//! read-only check, table policy, masking, row limits and audit log apply
//! as they do to the user's own queries. Nothing here changes anything.

use chrono::Utc;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlly_fabric::capacity::price::{CuPrice, PriceSource};
use sqlly_fabric::monitor::kql::{LOG_QUERIES, LogSource, find};
use sqlly_fabric::monitor::live::{self, Visibility};
use sqlly_fabric::monitor::report::{Ask, Context, Kind, build, hold_back_texts, parse_interval};
use sqlly_fabric::monitor::rows::Rows;
use sqlly_services::mcp::host::{McpHost, ToolOutput};
use sqlly_services::mcp::server_activity::QUERY_HELD_BACK;

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FabricQueryInsightsRequest {
    /// One of `live`, `history`, `top_cpu`, `long_running`, `frequently_run`, `regressions`, `plan_regressions` (SQL database only) or `pool_pressure`.
    pub report: String,
    /// Saved connection to a Fabric warehouse, SQL analytics endpoint or SQL database. Not needed with `sample`.
    pub connection: Option<String>,
    pub database: Option<String>,
    /// How far back to look, 1 to 720 (default 24).
    pub hours: Option<u32>,
    /// Most rows to read (default 200). The MCP row limit still applies.
    pub limit: Option<u32>,
    /// `history` only: start of an interval in UTC, such as `2026-12-20T10:00:00Z`. Returns the queries that ran during it.
    pub from: Option<String>,
    /// `history` only: end of the interval.
    pub to: Option<String>,
    /// Include query text, which can hold personal data (default false).
    pub include_query_text: Option<bool>,
    /// Price of one capacity unit hour, to add estimated amounts to `history`.
    pub price_per_cu_hour: Option<f64>,
    /// Currency of the price (default `USD`).
    pub currency: Option<String>,
    /// Use the built-in made-up sample instead of a connection.
    pub sample: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FabricMonitoringKqlRequest {
    /// The query to return. Leave out to list them.
    pub id: Option<String>,
    /// How far back the query looks (default 24).
    pub hours: Option<u32>,
}

pub async fn handle_query_insights(
    host: &McpHost,
    req: FabricQueryInsightsRequest,
) -> Result<ToolOutput, String> {
    let kind = Kind::from_name(&req.report)?;
    if kind == Kind::CapacityHistory {
        return Err("capacity_history is read from an eventhouse; use `sqlly-cli fabric monitor sql capacity_history` for its query".into());
    }
    let between = match (&req.from, &req.to) {
        (None, None) => None,
        (Some(from), Some(to)) if kind == Kind::History => Some(parse_interval(from, to)?),
        (Some(_), Some(_)) => return Err("`from` and `to` apply to `history` only".into()),
        _ => return Err("`from` and `to` go together".into()),
    };
    let price = match req.price_per_cu_hour {
        Some(p) if p.is_finite() && p > 0.0 => Some(CuPrice {
            per_cu_hour: p,
            currency: req.currency.as_deref().unwrap_or("USD").to_uppercase(),
            region: String::new(),
            source: PriceSource::Entered,
        }),
        Some(_) => return Err("`price_per_cu_hour` must be a positive number".into()),
        None => None,
    };
    let text = req.include_query_text.unwrap_or(false);
    let mut ask = Ask {
        hours: req.hours.unwrap_or(24),
        between,
        limit: req.limit.unwrap_or(200),
        text,
        simple: false,
    };
    let now = Utc::now();
    let mut held_back = 0;
    let (rows, cut_off, visibility, masked) = if req.sample == Some(true) {
        (
            kind.sample(now),
            false,
            Some(Visibility::AllSessions),
            Value::Null,
        )
    } else {
        let connection = req
            .connection
            .as_deref()
            .ok_or("fabric_query_insights needs a `connection`, or `sample: true`")?;
        let database = req.database.as_deref();
        let mut answer = read(host, connection, database, kind, &ask).await;
        // A refusal by SQLly's own rules or rate limit is not worth a retry.
        if let Err(message) = &answer
            && !message.starts_with("refused")
            && !message.starts_with("rate_limited")
            && kind.has_simple_form(message)
        {
            ask.simple = true;
            answer = read(host, connection, database, kind, &ask).await;
        }
        let structured = answer?.structured;
        let mut rows = Rows::from_value(&structured)?;
        restore_nulls(&mut rows);
        if text && let Some(may_show) = host.may_show_query_texts(connection, database)? {
            // A list of sessions does not say which database each one is in.
            let ran_in = database.filter(|_| kind != Kind::Live);
            held_back = hold_back_texts(kind, &mut rows, QUERY_HELD_BACK, |sql| {
                may_show(ran_in, sql)
            });
        }
        let cut_off = is_cut_off(&structured, &rows, kind, ask.limit);
        refuse_a_useless_part(kind, cut_off)?;
        let visibility = if kind == Kind::Live {
            let probe = host
                .run_readonly_query_structured(
                    connection,
                    database,
                    live::VISIBILITY_SQL,
                    Some(1),
                    None,
                )
                .await;
            Some(match &probe {
                Ok(_) => Visibility::AllSessions,
                // SQLly's own MCP rules said no: that tells nothing about
                // the reader's role in Fabric.
                Err(message) if message.starts_with("refused") => Visibility::Unknown,
                Err(message) => live::visibility(Err(message)),
            })
        } else {
            None
        };
        (
            rows,
            cut_off,
            visibility,
            structured
                .get("masked_columns")
                .cloned()
                .unwrap_or(Value::Null),
        )
    };
    let mut report = build(
        kind,
        rows,
        now,
        Context {
            price: price.as_ref(),
            visibility,
            cut_off,
            text,
        },
    );
    if let Some((from, to)) = between {
        report = report.during(from, to);
    }
    let mut value = report.to_value();
    value["masked_columns"] = masked;
    if held_back > 0 {
        value["query_texts_not_shown"] = json!({
            "count": held_back,
            "why": "They read a table that the MCP table policy does not allow, or SQLly cannot tell which tables they read.",
        });
    }
    Ok(ToolOutput {
        text: serde_json::to_string_pretty(&value).map_err(|e| e.to_string())?,
        structured: value,
    })
}

async fn read(
    host: &McpHost,
    connection: &str,
    database: Option<&str>,
    kind: Kind,
    ask: &Ask,
) -> Result<ToolOutput, String> {
    let sql = kind.sql(ask).ok_or("this report has no SQL")?;
    // Findings are worked out from many rows; a list is only as long as asked.
    let limit = match kind {
        Kind::Regressions | Kind::PlanRegressions | Kind::PoolPressure => usize::MAX,
        _ => ask.limit as usize,
    };
    host.run_readonly_query_structured(connection, database, &sql, Some(limit), None)
        .await
}

/// The runs come by query shape, so the first hundred rows are one or two
/// shapes: no answer to "which queries became slower".
const TOO_MANY_RUNS: &str = "regressions: there are more runs to compare than an MCP answer may read, so only one or two queries would be looked at. Use the Monitor section of Fabric Studio in SQLly, or run the query from `sqlly-cli fabric monitor sql regressions` and pass its result to `sqlly-cli fabric monitor report regressions --input`. `top_cpu` and `long_running` do work here.";

fn refuse_a_useless_part(kind: Kind, cut_off: bool) -> Result<(), String> {
    if cut_off && kind == Kind::Regressions {
        return Err(TOO_MANY_RUNS.into());
    }
    Ok(())
}

/// The host writes a null as the text `NULL`. A whole cell of a report that
/// says just that is a null; text that only contains the word stays.
fn restore_nulls(rows: &mut Rows) {
    for cell in rows.rows.iter_mut().flatten() {
        if cell.as_deref() == Some("NULL") {
            *cell = None;
        }
    }
}

/// The host reports rows it left out as a flag or a count. It cannot see the
/// ones that `TOP` left out: exactly as many rows as asked for almost surely
/// means there were more.
fn is_cut_off(structured: &Value, rows: &Rows, kind: Kind, limit: u32) -> bool {
    if kind.takes_limit() && rows.rows.len() >= limit.max(1) as usize {
        return true;
    }
    match structured.get("truncated_rows") {
        Some(Value::Bool(cut)) => *cut,
        Some(Value::Number(n)) => n.as_u64() != Some(0),
        _ => false,
    }
}

pub fn handle_monitoring_kql(req: FabricMonitoringKqlRequest) -> Result<String, String> {
    let hours = req.hours.unwrap_or(24);
    let describe = |q: &sqlly_fabric::monitor::kql::LogQuery| {
        json!({
            "id": q.id,
            "runs_on": match q.source {
                LogSource::WorkspaceMonitoring => "the workspace's monitoring KQL database",
                LogSource::LogAnalytics => "the Log Analytics workspace that receives semantic model logs",
                LogSource::AppInsights => "the Application Insights resource connected to the data agent",
            },
            "table": q.table,
            "returns_query_text": q.shows_text,
            "docs": q.source.docs_url(),
        })
    };
    let value = match &req.id {
        Some(id) => {
            let query = find(id).ok_or_else(|| {
                format!("unknown query `{id}`; call without `id` to list the queries")
            })?;
            let mut value = describe(query);
            value["kql"] = json!(query.text(hours));
            value
        }
        None => json!({ "queries": LOG_QUERIES.iter().map(describe).collect::<Vec<_>>() }),
    };
    serde_json::to_string_pretty(&value).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cut_read_is_noticed_as_flag_or_count() {
        for (value, want) in [
            (json!({"truncated_rows": true}), true),
            (json!({"truncated_rows": 3}), true),
            (json!({"truncated_rows": 0}), false),
            (json!({"truncated_rows": false}), false),
            (json!({}), false),
        ] {
            let none = Rows::default();
            assert_eq!(is_cut_off(&value, &none, Kind::History, 5), want, "{value}");
        }
    }

    #[test]
    fn as_many_rows_as_asked_for_count_as_a_cut_read() {
        let value = json!({"truncated_rows": false});
        let rows = Rows::new(&["query_hash"], vec![vec![Some("h".into())]; 5]);
        assert!(is_cut_off(&value, &rows, Kind::History, 5));
        assert!(!is_cut_off(&value, &rows, Kind::History, 6));
        // This read has a limit of its own, not the one asked for.
        assert!(!is_cut_off(&value, &rows, Kind::PoolPressure, 5));
    }

    #[test]
    fn a_part_of_the_runs_is_refused_and_a_part_of_a_list_is_not() {
        assert!(refuse_a_useless_part(Kind::Regressions, true).is_err());
        assert!(refuse_a_useless_part(Kind::Regressions, false).is_ok());
        assert!(refuse_a_useless_part(Kind::PlanRegressions, true).is_ok());
        assert!(refuse_a_useless_part(Kind::History, true).is_ok());
    }

    #[test]
    fn the_hosts_null_text_is_a_null_again() {
        let mut rows = Rows::from_value(&json!({
            "columns": ["query_hash", "command"],
            "rows": [["h", "NULL"], ["NULL", "SELECT NULL"]],
        }))
        .unwrap();
        restore_nulls(&mut rows);
        assert_eq!(
            rows.rows,
            [
                vec![Some("h".to_string()), None],
                vec![None, Some("SELECT NULL".to_string())]
            ]
        );
    }

    #[test]
    fn the_queries_are_listed_and_returned() {
        let ask = |id: Option<&str>| {
            handle_monitoring_kql(FabricMonitoringKqlRequest {
                id: id.map(str::to_string),
                hours: Some(6),
            })
        };
        assert!(ask(None).unwrap().contains("warehouse_slow"));
        assert!(ask(Some("la_refresh")).unwrap().contains("ago(6h)"));
        assert!(ask(Some("nope")).is_err());
    }
}
