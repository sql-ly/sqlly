use std::path::PathBuf;

use clap::{Args, Subcommand, ValueEnum};
use serde_json::{Value, json};
use sqlly_services::security_simulator::{
    AccessRequest, CancelToken, DiscoveryScope, ExportOptions, NativeId, ReportFormat,
    SecuritySnapshot, SessionContext, adapter_for, demo_postgres_snapshot, demo_redis_snapshot,
    demo_sqlserver_snapshot, evaluate_risk_findings, export_results_csv, export_security_review,
    import_scenarios_csv, import_scenarios_json, inspect_query_authorization,
    redact_sensitive_text, run_policy_lab_scenario,
};

use crate::agent::connections::{
    apply_database_override, load_store, resolve_connection, store_path,
};
use crate::agent::{CliError, ExitCode, emit};

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum FixtureKindArg {
    SqlServer,
    Postgres,
    Redis,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum ReportFormatArg {
    Markdown,
    Json,
    Csv,
}

impl From<ReportFormatArg> for ReportFormat {
    fn from(value: ReportFormatArg) -> Self {
        match value {
            ReportFormatArg::Markdown => ReportFormat::Markdown,
            ReportFormatArg::Json => ReportFormat::Json,
            ReportFormatArg::Csv => ReportFormat::Csv,
        }
    }
}

#[derive(Debug, Clone, Args)]
pub struct SnapshotSourceArgs {
    /// Saved connection name or id to capture a live read-only snapshot from.
    #[arg(long)]
    pub connection: Option<String>,
    /// Optional database override when capturing from `--connection`.
    #[arg(long)]
    pub database: Option<String>,
    /// Load a snapshot JSON file previously exported from SQLLY.
    #[arg(long, conflicts_with = "connection")]
    pub snapshot: Option<PathBuf>,
    /// Use a built-in deterministic synthetic fixture (`sql-server`, `postgres`, `redis`).
    #[arg(long, value_enum, conflicts_with_all = ["connection", "snapshot"])]
    pub fixture: Option<FixtureKindArg>,
}

#[derive(Debug, Clone, Subcommand)]
pub enum SecuritySimAction {
    /// Explain effective access for one principal, action, and resource.
    Explain {
        #[command(flatten)]
        source: SnapshotSourceArgs,
        #[arg(long)]
        principal: String,
        #[arg(long)]
        resource: String,
        #[arg(long)]
        action: String,
        #[arg(long)]
        column: Option<String>,
        #[arg(long)]
        tenant_id: Option<String>,
    },
    /// Generate a redacted security review (risk findings, inventory scope, and matrix sample).
    Review {
        #[command(flatten)]
        source: SnapshotSourceArgs,
        #[arg(long, value_enum, default_value_t = ReportFormatArg::Markdown)]
        report_format: ReportFormatArg,
        #[arg(long)]
        output: Option<PathBuf>,
    },
    /// Run Policy Lab / multi-tenant isolation scenarios from a JSON or CSV scenario file.
    TenantTest {
        #[command(flatten)]
        source: SnapshotSourceArgs,
        /// Scenario file (.json or .csv).
        #[arg(long)]
        scenarios: PathBuf,
        #[arg(long)]
        fail_on_mismatch: bool,
    },
    /// Statically inspect a SQL statement's required privileges and context transitions.
    InspectSql {
        #[command(flatten)]
        source: SnapshotSourceArgs,
        #[arg(long)]
        principal: String,
        #[arg(long, allow_hyphen_values = true)]
        sql: String,
    },
}

pub async fn dispatch(action: &SecuritySimAction, json_envelope: bool) -> ExitCode {
    match run_inner(action).await {
        Ok((text, val, assertion_failed)) => {
            let code = emit(json_envelope, Some(text), Ok(val));
            if code == ExitCode::Ok && assertion_failed {
                ExitCode::AssertionFailed
            } else {
                code
            }
        }
        Err(err) => emit(json_envelope, None, Err(err)),
    }
}

async fn load_snapshot(source: &SnapshotSourceArgs) -> Result<SecuritySnapshot, CliError> {
    if let Some(fixture) = source.fixture {
        return Ok(match fixture {
            FixtureKindArg::SqlServer => demo_sqlserver_snapshot(),
            FixtureKindArg::Postgres => demo_postgres_snapshot(),
            FixtureKindArg::Redis => demo_redis_snapshot(),
        });
    }
    if let Some(path) = &source.snapshot {
        let raw = std::fs::read_to_string(path)
            .map_err(|e| CliError::io(format!("cannot read {}: {e}", path.display())))?;
        let parsed: serde_json::Value = serde_json::from_str(&raw)
            .map_err(|e| CliError::usage(format!("{} is not valid JSON: {e}", path.display())))?;
        if parsed.get("report_version").is_some() {
            return Err(CliError::usage(format!(
                "{} is a security review export, which does not carry the full snapshot; pass a snapshot JSON file instead",
                path.display()
            )));
        }
        let snap_val = parsed.get("snapshot").cloned().unwrap_or(parsed);
        return serde_json::from_value(snap_val).map_err(|e| {
            CliError::usage(format!(
                "{} is not a SecuritySnapshot JSON file: {e}",
                path.display()
            ))
        });
    }
    if let Some(conn_name) = &source.connection {
        let store = load_store(&store_path())?;
        let mut profile = resolve_connection(&store, conn_name)?;
        profile = apply_database_override(profile, source.database.clone())?;
        let services = sqlly_services::Services::new();
        let adapter = adapter_for(profile.database_type);
        let scope = DiscoveryScope::for_profile(&profile);
        let cancel = CancelToken::new();
        return Ok(adapter
            .discover(services.queries.as_ref(), &profile, &scope, &cancel)
            .await);
    }
    Err(CliError::usage(
        "pass one of --connection <name>, --snapshot <file>, or --fixture <sql-server|postgres|redis>",
    ))
}

/// Serializes a result for `--json` output with credentials, tokens and password hashes scrubbed.
/// Decisions and Policy Lab traces quote catalog text, which can carry them.
fn scrubbed_json<T: serde::Serialize>(value: &T) -> Result<Value, CliError> {
    fn scrub(v: &mut Value) {
        match v {
            Value::String(s) => {
                let (clean, n) = redact_sensitive_text(s, true, false);
                if n > 0 {
                    *s = clean;
                }
            }
            Value::Array(items) => items.iter_mut().for_each(scrub),
            Value::Object(map) => map.values_mut().for_each(scrub),
            _ => {}
        }
    }
    let mut val = serde_json::to_value(value).map_err(|e| CliError::internal(e.to_string()))?;
    scrub(&mut val);
    Ok(val)
}

/// One line naming incomplete discovery, so a partial snapshot is never read as a clean one.
fn discovery_note(snap: &SecuritySnapshot) -> Option<String> {
    if snap.partial_errors.is_empty() {
        return None;
    }
    Some(format!(
        "note: discovery was incomplete ({} catalog error(s)); unknown is not the same as denied",
        snap.partial_errors.len()
    ))
}

async fn run_inner(action: &SecuritySimAction) -> Result<(String, Value, bool), CliError> {
    match action {
        SecuritySimAction::Explain {
            source,
            principal,
            resource,
            action,
            column,
            tenant_id,
        } => {
            let snap = load_snapshot(source).await?;
            let adapter = adapter_for(snap.database_type);
            let mut session = SessionContext::default();
            if let Some(tid) = tenant_id {
                session.tenant_id = Some(tid.clone());
                session
                    .attributes
                    .insert("TenantId".to_string(), tid.clone());
                session
                    .attributes
                    .insert("app.tenant_id".to_string(), tid.clone());
            }
            let mut req =
                AccessRequest::new(principal.as_str(), resource.as_str(), action.as_str())
                    .with_session(session);
            if let Some(col) = column {
                req = req.with_column(col.clone());
            }
            let decision = adapter.evaluate(&snap, &req);
            let mut text = format!(
                "{} {} | rows={} columns={} | {}",
                decision.authorization.symbol(),
                decision.authorization.code(),
                decision.row_access.code(),
                decision.column_access.code(),
                redact_sensitive_text(&decision.summary_chain(), true, false).0
            );
            if let Some(note) = discovery_note(&snap) {
                text.push('\n');
                text.push_str(&note);
            }
            Ok((text, scrubbed_json(&decision)?, false))
        }
        SecuritySimAction::Review {
            source,
            report_format,
            output,
        } => {
            let snap = load_snapshot(source).await?;
            let adapter = adapter_for(snap.database_type);
            let findings =
                evaluate_risk_findings(&snap, &[], &chrono::Utc::now().to_rfc3339(), false);
            let mut decisions = Vec::new();
            let default_actions = adapter.default_matrix_actions();
            for p in snap.principals.iter().take(8) {
                for r in snap.resources.iter().take(8) {
                    if let Some(act) = default_actions.first() {
                        let req = AccessRequest::new(p.id.clone(), r.id.clone(), act.clone());
                        decisions.push(adapter.evaluate(&snap, &req));
                    }
                }
            }
            let report = export_security_review(
                &snap,
                &decisions,
                &findings,
                None,
                &ExportOptions {
                    format: (*report_format).into(),
                    redact_secrets: true,
                    redact_policy_literals: true,
                },
            );
            if let Some(out_path) = output {
                std::fs::write(out_path, &report.body).map_err(|e| {
                    CliError::io(format!("cannot write {}: {e}", out_path.display()))
                })?;
            }
            let val = json!({
                "snapshot_id": snap.id,
                "scope_summary": report.scope_summary,
                "findings_count": findings.len(),
                "redacted_items_count": report.redacted_items_count,
                "limitations": report.limitations,
                "report": report.body,
            });
            Ok((report.body, val, false))
        }
        SecuritySimAction::TenantTest {
            source,
            scenarios,
            fail_on_mismatch,
        } => {
            let snap = load_snapshot(source).await?;
            let adapter = adapter_for(snap.database_type);
            let raw = std::fs::read_to_string(scenarios)
                .map_err(|e| CliError::io(format!("cannot read {}: {e}", scenarios.display())))?;
            let is_csv = scenarios
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("csv"));
            let parsed_scenarios = if is_csv {
                import_scenarios_csv(&raw).map_err(CliError::usage)?
            } else {
                import_scenarios_json(&raw).map_err(CliError::usage)?
            };

            let mut results = Vec::new();
            for sc in &parsed_scenarios {
                let req = AccessRequest::new(
                    sc.principal.clone(),
                    sc.resource.clone(),
                    sc.action.clone(),
                )
                .with_session(sc.session.clone());
                let base_dec = adapter.evaluate(&snap, &req);
                results.push(run_policy_lab_scenario(&snap, &base_dec, sc));
            }

            let any_mismatch = results.iter().any(|r| !r.matched_expectations);
            let csv_summary = export_results_csv(&results);
            let val = json!({
                "total": results.len(),
                "all_matched": !any_mismatch,
                "results": scrubbed_json(&results)?,
            });
            Ok((csv_summary, val, *fail_on_mismatch && any_mismatch))
        }
        SecuritySimAction::InspectSql {
            source,
            principal,
            sql,
        } => {
            let snap = load_snapshot(source).await?;
            let adapter = adapter_for(snap.database_type);
            let pid = NativeId::new(principal.as_str());
            let session = SessionContext::default();
            let report = inspect_query_authorization(&snap, &pid, &session, &[], sql, |s, req| {
                adapter.evaluate(s, req)
            });
            let mut summary_lines = vec![format!(
                "Overall outcome: {} ({} required privilege check(s))",
                report.overall_outcome.code(),
                report.required_privileges.len()
            )];
            for req in &report.required_privileges {
                let status = req
                    .decision
                    .as_ref()
                    .map(|d| d.authorization.code())
                    .unwrap_or("UNKNOWN");
                summary_lines.push(format!(
                    "- {} on {} ({}) -> {}",
                    req.action, req.raw_object_ref, req.resolved_via, status
                ));
            }
            for w in &report.dynamic_sql_warnings {
                summary_lines.push(format!("warning: {w}"));
            }
            if let Some(note) = discovery_note(&snap) {
                summary_lines.push(note);
            }
            Ok((summary_lines.join("\n"), scrubbed_json(&report)?, false))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mssql_fixture_source() -> SnapshotSourceArgs {
        SnapshotSourceArgs {
            connection: None,
            database: None,
            snapshot: None,
            fixture: Some(FixtureKindArg::SqlServer),
        }
    }

    #[tokio::test]
    async fn cli_security_sim_explain_review_tenant_test_and_inspect_sql() {
        let (explain_text, explain_json, failed) = run_inner(&SecuritySimAction::Explain {
            source: mssql_fixture_source(),
            principal: "alice".to_string(),
            resource: "HR.Payroll".to_string(),
            action: "SELECT".to_string(),
            column: Some("TaxId".to_string()),
            tenant_id: Some("t1".to_string()),
        })
        .await
        .expect("explain");
        assert!(!failed);
        assert!(explain_text.contains("ALLOWED"));
        assert_eq!(explain_json["authorization"], "ALLOWED");

        let (review_body, review_json, _) = run_inner(&SecuritySimAction::Review {
            source: mssql_fixture_source(),
            report_format: ReportFormatArg::Markdown,
            output: None,
        })
        .await
        .expect("review");
        assert!(review_body.replace("\r\n", "\n").contains("HR.Payroll"));
        assert!(review_json["findings_count"].as_u64().is_some());

        let dir = tempfile::tempdir().expect("tempdir");
        let sc_path = dir.path().join("scenarios.csv");
        std::fs::write(
            &sc_path,
            "id,name,principal,resource,action,tenant_key,tenant_value,row_col,row_val,expected_vis\ns1,Cross tenant,api_worker,app.invoices,SELECT,app.tenant_id,t1,tenant_id,t2,false\n",
        )
        .expect("write csv");
        let (csv_out, tt_json, mismatch_exit) = run_inner(&SecuritySimAction::TenantTest {
            source: SnapshotSourceArgs {
                connection: None,
                database: None,
                snapshot: None,
                fixture: Some(FixtureKindArg::Postgres),
            },
            scenarios: sc_path,
            fail_on_mismatch: true,
        })
        .await
        .expect("tenant-test");
        assert!(!mismatch_exit);
        assert_eq!(tt_json["all_matched"], true);
        assert!(csv_out.replace("\r\n", "\n").contains("Cross tenant"));

        let (sql_out, sql_json, _) = run_inner(&SecuritySimAction::InspectSql {
            source: mssql_fixture_source(),
            principal: "alice".to_string(),
            sql: "SELECT TaxId FROM HR.Payroll".to_string(),
        })
        .await
        .expect("inspect-sql");
        assert!(sql_out.contains("ALLOWED"));
        assert_eq!(sql_json["overall_outcome"], "ALLOWED");
    }

    #[tokio::test]
    async fn cli_security_sim_rejects_review_exports_as_snapshots_and_scrubs_output() {
        let dir = tempfile::tempdir().expect("tempdir");
        let review = dir.path().join("review.json");
        std::fs::write(&review, r#"{"report_version":2,"decisions":[]}"#).expect("write");
        let err = run_inner(&SecuritySimAction::Explain {
            source: SnapshotSourceArgs {
                connection: None,
                database: None,
                snapshot: Some(review),
                fixture: None,
            },
            principal: "alice".to_string(),
            resource: "HR.Payroll".to_string(),
            action: "SELECT".to_string(),
            column: None,
            tenant_id: None,
        })
        .await
        .expect_err("review export is not a snapshot");
        assert!(format!("{err:?}").contains("security review export"));

        let missing = dir.path().join("nope.json");
        let err = run_inner(&SecuritySimAction::InspectSql {
            source: SnapshotSourceArgs {
                connection: None,
                database: None,
                snapshot: Some(missing),
                fixture: None,
            },
            principal: "alice".to_string(),
            sql: "SELECT 1".to_string(),
        })
        .await
        .expect_err("missing file");
        assert!(format!("{err:?}").contains("nope.json"));

        let scrubbed = scrubbed_json(&serde_json::json!({
            "detail": "Password=Hunter2!; token sk-1234567890abcdefghijklmnop"
        }))
        .expect("scrub");
        let text = scrubbed.to_string();
        assert!(
            !text.contains("Hunter2") && !text.contains("sk-1234567890"),
            "{text}"
        );
    }
}
