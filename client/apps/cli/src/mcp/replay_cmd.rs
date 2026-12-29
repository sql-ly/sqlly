//! `sqlly-cli mcp export-trace` and `sqlly-cli mcp replay` commands.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use serde_json::Value;
use sqlly_services::Services;
use sqlly_services::mcp::audit;
use sqlly_services::mcp::host::{FilePolicy, FileStore, McpHost};
use sqlly_services::mcp::replay::{
    ReplayCase, ReplayCaseResult, ReplaySuite, check_regression_thresholds, estimate_tokens,
    export_anonymized_trace, format_replay_report_markdown, summarize_replay,
};

pub fn export_trace(output: &Path, limit: usize) -> anyhow::Result<()> {
    let records = audit::read_recent(limit).map_err(|e| anyhow::anyhow!(e))?;
    let suite = export_anonymized_trace(&records, &BTreeMap::new(), limit);
    if let Some(parent) = output.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let rendered = serde_json::to_string_pretty(&suite)?;
    std::fs::write(output, format!("{rendered}\n"))?;
    println!(
        "Exported {} anonymized replay cases (from {} audit records) to {}",
        suite.cases.len(),
        suite.source_records,
        output.display()
    );
    Ok(())
}

pub async fn run_replay(
    suite_path: &Path,
    connection_override: Option<&str>,
    json: bool,
    max_p95_ms: Option<u64>,
) -> anyhow::Result<()> {
    super::install_tunnel_resolver();
    let raw = std::fs::read_to_string(suite_path)?;
    let suite: ReplaySuite = serde_json::from_str(&raw)?;

    let host = McpHost::new(Services::new(), Arc::new(FileStore), Arc::new(FilePolicy));
    let mut results = Vec::with_capacity(suite.cases.len());

    for case in &suite.cases {
        let start = Instant::now();
        let exec_res = execute_case(&host, case, connection_override).await;
        let duration_ms = start.elapsed().as_millis() as u64;
        let latency_delta_ms = case
            .baseline_duration_ms
            .map(|base| duration_ms as i64 - base as i64);

        let result = match exec_res {
            Ok(text) => {
                let response_bytes = text.len();
                let estimated_tokens = estimate_tokens(&text);
                let outcome = "ok".to_string();
                let passed = case.expected_outcome.eq_ignore_ascii_case("ok");
                ReplayCaseResult {
                    id: case.id.clone(),
                    tool: case.tool.clone(),
                    passed,
                    outcome,
                    duration_ms,
                    response_bytes,
                    estimated_tokens,
                    baseline_duration_ms: case.baseline_duration_ms,
                    latency_delta_ms,
                    error: if passed {
                        None
                    } else {
                        Some(format!("expected `{}`, got `ok`", case.expected_outcome))
                    },
                }
            }
            Err(err_msg) => {
                let response_bytes = err_msg.len();
                let estimated_tokens = estimate_tokens(&err_msg);
                let outcome = if err_msg.to_ascii_lowercase().contains("refused") {
                    "refused".to_string()
                } else {
                    "error".to_string()
                };
                let passed = case.expected_outcome.eq_ignore_ascii_case(&outcome);
                ReplayCaseResult {
                    id: case.id.clone(),
                    tool: case.tool.clone(),
                    passed,
                    outcome,
                    duration_ms,
                    response_bytes,
                    estimated_tokens,
                    baseline_duration_ms: case.baseline_duration_ms,
                    latency_delta_ms,
                    error: Some(err_msg),
                }
            }
        };
        results.push(result);
    }

    let summary = summarize_replay(results);
    if json {
        println!("{}", serde_json::to_string_pretty(&summary)?);
    } else {
        print!("{}", format_replay_report_markdown(&summary));
    }

    if let Err(violations) = check_regression_thresholds(&summary, max_p95_ms, 0) {
        anyhow::bail!("replay regression check failed: {}", violations.join("; "));
    }
    Ok(())
}

fn str_arg<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(|v| v.as_str())
}

fn usize_arg(args: &Value, key: &str) -> Option<usize> {
    args.get(key).and_then(|v| v.as_u64()).map(|n| n as usize)
}

fn bool_arg(args: &Value, key: &str) -> Option<bool> {
    args.get(key).and_then(|v| v.as_bool())
}

async fn execute_case(
    host: &McpHost,
    case: &ReplayCase,
    connection_override: Option<&str>,
) -> Result<String, String> {
    let args = &case.arguments;
    let conn = || -> Result<String, String> {
        connection_override
            .or_else(|| str_arg(args, "connection"))
            .or(case.connection.as_deref())
            .map(ToString::to_string)
            .ok_or_else(|| format!("replay case `{}` missing `connection`", case.id))
    };
    let db = str_arg(args, "database").or(case.database.as_deref());

    match case.tool.as_str() {
        "list_connections" => host
            .list_connections_structured(&Default::default())
            .await
            .map(|o| o.text),
        "list_databases" => host.list_databases(&conn()?).await,
        "list_schemas" => host.list_schemas(&conn()?, db).await,
        "list_tables" => host
            .list_tables_structured(&conn()?, db, str_arg(args, "schema"))
            .await
            .map(|o| o.text),
        "describe_table" => {
            let table = str_arg(args, "table")
                .ok_or_else(|| format!("replay case `{}` missing `table`", case.id))?;
            host.describe_table_structured(&conn()?, db, table)
                .await
                .map(|o| o.text)
        }
        "list_relationships" => {
            host.list_relationships(&conn()?, db, str_arg(args, "table"))
                .await
        }
        "get_sample_rows" => {
            let table = str_arg(args, "table")
                .ok_or_else(|| format!("replay case `{}` missing `table`", case.id))?;
            host.get_sample_rows_structured(&conn()?, db, table, usize_arg(args, "limit"))
                .await
                .map(|o| o.text)
        }
        "get_schema_context" => {
            let budget = usize_arg(args, "budget").unwrap_or(2000);
            host.get_schema_context(&conn()?, db, str_arg(args, "schema"), budget)
                .await
        }
        "run_readonly_query" => {
            let sql = str_arg(args, "sql")
                .ok_or_else(|| format!("replay case `{}` missing `sql`", case.id))?;
            host.run_readonly_query_structured(
                &conn()?,
                db,
                sql,
                usize_arg(args, "limit"),
                usize_arg(args, "cell_char_limit"),
            )
            .await
            .map(|o| o.text)
        }
        "explain_query" => {
            let sql = str_arg(args, "sql")
                .ok_or_else(|| format!("replay case `{}` missing `sql`", case.id))?;
            host.explain_query(&conn()?, db, sql, bool_arg(args, "raw").unwrap_or(false))
                .await
        }
        "search_across_tables" => {
            let value = str_arg(args, "value")
                .ok_or_else(|| format!("replay case `{}` missing `value`", case.id))?;
            host.search_across_tables_structured(
                &conn()?,
                db,
                value,
                str_arg(args, "mode"),
                usize_arg(args, "max_tables"),
                usize_arg(args, "max_hits"),
            )
            .await
            .map(|o| o.text)
        }
        "diff_schemas" => {
            let left = connection_override
                .or_else(|| str_arg(args, "left_connection"))
                .ok_or_else(|| format!("replay case `{}` missing `left_connection`", case.id))?;
            let right = connection_override
                .or_else(|| str_arg(args, "right_connection"))
                .ok_or_else(|| format!("replay case `{}` missing `right_connection`", case.id))?;
            host.diff_schemas_structured(
                left,
                right,
                str_arg(args, "left_database"),
                str_arg(args, "right_database"),
                str_arg(args, "schema"),
            )
            .await
            .map(|o| o.text)
        }
        "profile_table" => {
            let table = str_arg(args, "table")
                .ok_or_else(|| format!("replay case `{}` missing `table`", case.id))?;
            host.profile_table_structured(
                &conn()?,
                db,
                table,
                usize_arg(args, "sample_limit").unwrap_or(500),
            )
            .await
            .map(|o| o.text)
        }
        "compare_query_plans" => {
            let baseline = str_arg(args, "baseline_sql")
                .ok_or_else(|| format!("replay case `{}` missing `baseline_sql`", case.id))?;
            let candidate = str_arg(args, "candidate_sql")
                .ok_or_else(|| format!("replay case `{}` missing `candidate_sql`", case.id))?;
            host.compare_query_plans_structured(&conn()?, db, baseline, candidate)
                .await
                .map(|o| o.text)
        }
        "inspect_indexes" => host
            .inspect_indexes_structured(&conn()?, db, str_arg(args, "table"))
            .await
            .map(|o| o.text),
        "list_code_objects" => {
            host.list_code_objects(&conn()?, db, str_arg(args, "schema"), str_arg(args, "kind"))
                .await
        }
        "get_object_ddl" => {
            let object = str_arg(args, "object")
                .ok_or_else(|| format!("replay case `{}` missing `object`", case.id))?;
            host.get_object_ddl(&conn()?, db, object, str_arg(args, "kind"))
                .await
        }
        "impact_analysis" => {
            let table = str_arg(args, "table")
                .ok_or_else(|| format!("replay case `{}` missing `table`", case.id))?;
            host.impact_analysis_structured(&conn()?, db, table, str_arg(args, "column"))
                .await
                .map(|o| o.text)
        }
        "simulate_write" => {
            let sql = str_arg(args, "sql")
                .ok_or_else(|| format!("replay case `{}` missing `sql`", case.id))?;
            host.simulate_write(&conn()?, db, sql).await.map(|o| o.text)
        }
        "generate_migration_sql" => {
            let left = connection_override
                .or_else(|| str_arg(args, "left_connection"))
                .ok_or_else(|| format!("replay case `{}` missing `left_connection`", case.id))?;
            let right = connection_override
                .or_else(|| str_arg(args, "right_connection"))
                .ok_or_else(|| format!("replay case `{}` missing `right_connection`", case.id))?;
            host.generate_migration_sql(
                left,
                right,
                str_arg(args, "left_database"),
                str_arg(args, "right_database"),
                str_arg(args, "schema"),
                bool_arg(args, "include_drops").unwrap_or(false),
                bool_arg(args, "include_rollback").unwrap_or(true),
                bool_arg(args, "wrap_in_transaction").unwrap_or(true),
            )
            .await
            .map(|o| o.text)
        }
        "find_join_path" => {
            let from_table = str_arg(args, "from_table")
                .ok_or_else(|| format!("replay case `{}` missing `from_table`", case.id))?;
            let to_table = str_arg(args, "to_table")
                .ok_or_else(|| format!("replay case `{}` missing `to_table`", case.id))?;
            host.find_join_path(
                &conn()?,
                db,
                from_table,
                to_table,
                usize_arg(args, "max_hops"),
            )
            .await
            .map(|o| o.text)
        }
        "check_referential_integrity" => host
            .check_referential_integrity(
                &conn()?,
                db,
                str_arg(args, "table"),
                bool_arg(args, "include_soft_fks").unwrap_or(false),
                usize_arg(args, "max_checks"),
            )
            .await
            .map(|o| o.text),
        "inspect_server_activity" => host
            .inspect_server_activity(&conn()?, db)
            .await
            .map(|o| o.text),
        "get_er_diagram" => host
            .get_er_diagram(
                &conn()?,
                db,
                str_arg(args, "schema"),
                str_arg(args, "focus_table"),
                usize_arg(args, "hops"),
                str_arg(args, "format"),
                usize_arg(args, "max_tables"),
            )
            .await
            .map(|o| o.text),
        "lint_sql" => {
            let sql = str_arg(args, "sql")
                .ok_or_else(|| format!("replay case `{}` missing `sql`", case.id))?;
            let opt_conn = connection_override
                .or_else(|| str_arg(args, "connection"))
                .or(case.connection.as_deref());
            host.lint_sql(opt_conn, db, str_arg(args, "dialect"), sql)
                .await
                .map(|o| o.text)
        }
        "translate_sql" => {
            let sql = str_arg(args, "sql")
                .ok_or_else(|| format!("replay case `{}` missing `sql`", case.id))?;
            let src = str_arg(args, "source_dialect")
                .ok_or_else(|| format!("replay case `{}` missing `source_dialect`", case.id))?;
            let dst = str_arg(args, "target_dialect")
                .ok_or_else(|| format!("replay case `{}` missing `target_dialect`", case.id))?;
            host.translate_sql(sql, src, dst).await.map(|o| o.text)
        }
        other => Err(format!("unsupported replay tool `{other}`")),
    }
}
