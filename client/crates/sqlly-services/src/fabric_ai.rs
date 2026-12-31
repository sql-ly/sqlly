//! What the AI assistant is told about Microsoft Fabric, and the check of
//! what it writes for a Fabric warehouse or SQL analytics endpoint.
//!
//! Rules: <https://learn.microsoft.com/en-us/fabric/data-warehouse/tsql-surface-area>
//! (page dated 2026-10-14).

use sqlly_ai::catalog::{
    AttemptCompletion, CatalogStore, DynLlmProvider, LlmError, SqlGenerationOptions,
    SqlGenerationResult, SqlIssueCode, SqlIssueSeverity, SqlValidationIssue, SqlValidationResult,
    generate_sql,
};
use sqlly_core::ConnectionProfile;
use sqlly_intel::fabric_tsql::{
    FabricSqlMode, FabricTsqlDiagnostic, FabricTsqlSeverity, lint_fabric_tsql,
};
use sqlly_lang::sqlmodel::{ConnectionKind, Span};

/// Most lint findings quoted in a prompt.
const MAX_FINDINGS: usize = 20;

const SHARED_RULES: &str = "\
This connection is Microsoft Fabric, not SQL Server. Write T-SQL that Fabric accepts:
- Not available: triggers, synonyms, materialized views, recursive queries, FOR XML, PREDICT, SET ROWCOUNT, SET TRANSACTION ISOLATION LEVEL, CREATE USER, CREATE INDEX, the vector type.
- FOR JSON must be the last operator of the outer query, never in a subquery.
- Do not join system views with user tables in one query.
- Object names must not contain / or \\.
- MERGE, TRUNCATE TABLE, session #temp tables, sequential CTEs, GROUP BY ALL, QUALIFY, APPROX_COUNT_DISTINCT and MEDIAN are available.";

const WAREHOUSE_RULES: &str = "\
It is a Fabric Data Warehouse:
- PRIMARY KEY, UNIQUE and FOREIGN KEY need NOT ENFORCED and are added with ALTER TABLE.
- ALTER TABLE can add a nullable column, drop a column, or add and drop NOT ENFORCED constraints.
- Use varchar and varbinary instead of nvarchar, nchar, text, ntext and image; datetime2 instead of datetime, smalldatetime and datetimeoffset; decimal instead of money and smallmoney.";

const ENDPOINT_RULES: &str = "\
It is a SQL analytics endpoint: tables are read only. Never write INSERT, UPDATE, DELETE, MERGE, TRUNCATE, or CREATE, ALTER or DROP TABLE. Views, functions and procedures can be created. To change table data, say that it has to be done with Spark or a pipeline in the lakehouse.";

const SNAPSHOT_RULES: &str = "\
It is a warehouse snapshot: everything in it is read only. Write only SELECT statements. To change data, say that it has to be done in the warehouse itself.";

/// Which Fabric SQL surface a connection reaches, or `None` when it is not
/// Fabric. The host decides; the name only tells apart a warehouse and a
/// SQL analytics endpoint, which share one host.
pub fn fabric_sql_mode(profile: &ConnectionProfile) -> Option<FabricSqlMode> {
    if profile.database_type.connection_kind() != ConnectionKind::Tds {
        return None;
    }
    let server = profile.server.trim().to_ascii_lowercase();
    let host = server.strip_prefix("tcp:").unwrap_or(&server);
    let host = host
        .split([',', ':'])
        .next()
        .unwrap_or(host)
        .trim()
        .trim_end_matches('.');
    if host.ends_with(".sql.fabric.microsoft.com") {
        return Some(FabricSqlMode::SqlAnalyticsEndpoint);
    }
    if !host.ends_with(".datawarehouse.fabric.microsoft.com")
        && !host.ends_with(".datawarehouse.pbidedicated.windows.net")
    {
        return None;
    }
    let name = profile.name.to_ascii_lowercase();
    let endpoint = profile.block_all_but_select
        || ["lakehouse", "sql analytics endpoint", "sql endpoint"]
            .iter()
            .any(|word| name.contains(word));
    Some(if endpoint {
        FabricSqlMode::SqlAnalyticsEndpoint
    } else {
        FabricSqlMode::Warehouse
    })
}

/// The dialect rules given to a model for `mode`.
pub fn dialect_rules(mode: FabricSqlMode) -> String {
    let own = match mode {
        // The Azure SQL engine: the warehouse rules would be wrong for it.
        FabricSqlMode::SqlDatabase => return String::new(),
        FabricSqlMode::WarehouseSnapshot => SNAPSHOT_RULES,
        FabricSqlMode::Warehouse => WAREHOUSE_RULES,
        FabricSqlMode::SqlAnalyticsEndpoint => ENDPOINT_RULES,
    };
    format!("{SHARED_RULES}\n{own}")
}

/// `system` with the Fabric rules added when `profile` is a Fabric
/// connection.
pub fn with_dialect_rules(profile: &ConnectionProfile, system: Option<String>) -> Option<String> {
    let Some(mode) = fabric_sql_mode(profile) else {
        return system;
    };
    let rules = dialect_rules(mode);
    Some(match system {
        Some(system) => format!("{system}\n\n{rules}"),
        None => rules,
    })
}

/// The Fabric problems found in `sql`, one line each, or `None`.
pub fn findings_text(mode: FabricSqlMode, sql: &str) -> Option<String> {
    let findings = lint_fabric_tsql(sql, mode);
    if findings.is_empty() {
        return None;
    }
    let mut lines: Vec<String> = findings
        .iter()
        .take(MAX_FINDINGS)
        .map(|f| {
            let fix = f.suggestion.as_deref().unwrap_or("");
            format!("- Line {}: {} {}", f.line, f.message, fix)
                .trim_end()
                .to_string()
        })
        .collect();
    if findings.len() > MAX_FINDINGS {
        lines.push(format!("- and {} more", findings.len() - MAX_FINDINGS));
    }
    Some(lines.join("\n"))
}

/// The request to convert a script for Fabric. The user sees it in the
/// prompt box before anything is sent.
pub fn convert_script_prompt(mode: FabricSqlMode, sql: &str) -> String {
    let target = match mode {
        FabricSqlMode::Warehouse => "a Fabric Data Warehouse",
        FabricSqlMode::SqlAnalyticsEndpoint => "a Fabric SQL analytics endpoint",
        FabricSqlMode::WarehouseSnapshot => "a read-only Fabric warehouse snapshot",
        FabricSqlMode::SqlDatabase => "a SQL database in Fabric",
    };
    let findings = findings_text(mode, sql)
        .map(|f| format!("\n\nProblems SQLly already found:\n{f}"))
        .unwrap_or_default();
    format!(
        "Rewrite this T-SQL script so it runs on {target}. Keep its meaning, and put a short comment above each statement you changed saying what changed. If something has no equivalent, leave the original commented out and say why instead of inventing a replacement.{findings}\n\nScript:\n{sql}"
    )
}

/// Adds what Fabric would reject in `sql` to a validation result. An error
/// makes the SQL invalid; a warning asks for a look.
pub fn add_findings(mode: FabricSqlMode, sql: &str, validation: &mut SqlValidationResult) {
    for finding in lint_fabric_tsql(sql, mode) {
        let severity = match finding.severity {
            FabricTsqlSeverity::Error => {
                validation.is_valid = false;
                SqlIssueSeverity::Error
            }
            FabricTsqlSeverity::Warning => SqlIssueSeverity::Warning,
        };
        validation.issues.push(issue(&finding, severity));
    }
}

fn issue(finding: &FabricTsqlDiagnostic, severity: SqlIssueSeverity) -> SqlValidationIssue {
    let message = match &finding.suggestion {
        Some(fix) => format!("{}: {} {fix}", finding.code, finding.message),
        None => format!("{}: {}", finding.code, finding.message),
    };
    SqlValidationIssue {
        code: SqlIssueCode::ParseError,
        severity,
        message,
        identifier: None,
        object_keys: Vec::new(),
        span: Some(Span::new(finding.start, finding.end)),
    }
}

/// [`generate_sql`], and for a Fabric connection a check of the result with
/// at most one correction. SQL that waits for the user's confirmation is
/// never rewritten.
pub(crate) async fn generate_checked(
    store: &CatalogStore,
    llm: &DynLlmProvider,
    profile: &ConnectionProfile,
    question: &str,
    options: &SqlGenerationOptions,
) -> Result<SqlGenerationResult, LlmError> {
    let mut first = generate_sql(store, llm, question, options).await?;
    let Some(mode) = fabric_sql_mode(profile) else {
        return Ok(first);
    };
    let correction = correction_question(mode, question, &first)
        .filter(|_| options.max_attempts.is_none_or(|n| n > 1));
    check_result(mode, &mut first);
    let Some(correction) = correction else {
        return Ok(first);
    };
    let once = SqlGenerationOptions {
        max_attempts: Some(1),
        ..options.clone()
    };
    // The first answer stands when the correction fails or is no better.
    let Ok(mut second) = generate_sql(store, llm, &correction, &once).await else {
        return Ok(first);
    };
    check_result(mode, &mut second);
    if !second.validation.is_valid || second.intent != first.intent {
        return Ok(first);
    }
    let mut attempts = first.attempts;
    for mut attempt in second.attempts {
        attempt.attempt = attempts.len() + 1;
        attempts.push(attempt);
    }
    second.attempts = attempts;
    Ok(second)
}

fn check_result(mode: FabricSqlMode, result: &mut SqlGenerationResult) {
    add_findings(mode, &result.sql, &mut result.validation);
    if let Some(last) = result.attempts.last_mut() {
        last.validation = result.validation.clone();
        if !last.validation.is_valid && last.completion == AttemptCompletion::Valid {
            last.completion = AttemptCompletion::Stopped;
        }
    }
}

/// The question for one correction: only for SQL that was otherwise valid
/// and that Fabric would reject.
fn correction_question(
    mode: FabricSqlMode,
    question: &str,
    result: &SqlGenerationResult,
) -> Option<String> {
    if !result.validation.is_valid || result.validation.requires_confirmation {
        return None;
    }
    let rejected = lint_fabric_tsql(&result.sql, mode)
        .iter()
        .any(|f| f.severity == FabricTsqlSeverity::Error);
    if !rejected {
        return None;
    }
    let findings = findings_text(mode, &result.sql)?;
    Some(format!(
        "{question}\n\nYour previous SQL:\n{}\n\nMicrosoft Fabric would reject it:\n{findings}\n\nReturn corrected SQL that answers the original request.",
        result.sql
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_ai::catalog::SqlIntent;
    use sqlly_core::{SecretProvider, SecretRef};

    fn profile(name: &str, server: &str) -> ConnectionProfile {
        ConnectionProfile::sql_login(
            name,
            server,
            "u",
            SecretRef {
                provider: SecretProvider::InMemory,
                key: "k".into(),
            },
        )
    }

    fn result(sql: &str, is_valid: bool, requires_confirmation: bool) -> SqlGenerationResult {
        SqlGenerationResult {
            sql: sql.into(),
            intent: SqlIntent::Select,
            validation: SqlValidationResult {
                is_valid,
                requires_confirmation,
                detected_intent: SqlIntent::Select,
                issues: Vec::new(),
                referenced_objects: Vec::new(),
                referenced_columns: Vec::new(),
            },
            grounded_in: Vec::new(),
            provider_meta: Default::default(),
            attempts: Vec::new(),
        }
    }

    #[test]
    fn only_fabric_hosts_get_fabric_rules() {
        let wh = "x.datawarehouse.fabric.microsoft.com";
        assert_eq!(
            fabric_sql_mode(&profile("Sales", &format!("tcp:{wh},1433"))),
            Some(FabricSqlMode::Warehouse)
        );
        assert_eq!(
            fabric_sql_mode(&profile("Gold Lakehouse", wh)),
            Some(FabricSqlMode::SqlAnalyticsEndpoint)
        );
        assert_eq!(fabric_sql_mode(&profile("a", "localhost")), None);
        assert_eq!(
            fabric_sql_mode(&profile(
                "a",
                "datawarehouse.fabric.microsoft.com.evil.example"
            )),
            None
        );
        let plain = with_dialect_rules(&profile("a", "localhost"), Some("ctx".into()));
        assert_eq!(plain.as_deref(), Some("ctx"));
        let fabric = with_dialect_rules(&profile("a", wh), Some("ctx".into())).unwrap();
        assert!(fabric.starts_with("ctx\n\n") && fabric.contains("NOT ENFORCED"));
    }

    #[test]
    fn sql_fabric_rejects_is_not_reported_as_valid() {
        let sql = "CREATE CLUSTERED INDEX ix ON dbo.t (id);";
        let mut r = result(sql, true, false);
        check_result(FabricSqlMode::Warehouse, &mut r);
        assert!(!r.validation.is_valid);
        assert!(r.validation.issues[0].message.starts_with("FAB007"));
    }

    #[test]
    fn a_correction_is_asked_for_only_when_it_cannot_change_intent() {
        let bad = "CREATE CLUSTERED INDEX ix ON dbo.t (id);";
        let mode = FabricSqlMode::Warehouse;
        assert!(correction_question(mode, "q", &result(bad, true, false)).is_some());
        assert!(correction_question(mode, "q", &result(bad, true, true)).is_none());
        assert!(correction_question(mode, "q", &result(bad, false, false)).is_none());
        assert!(correction_question(mode, "q", &result("SELECT 1", true, false)).is_none());
    }

    #[test]
    fn a_conversion_names_the_target_and_the_known_problems() {
        let p = convert_script_prompt(
            FabricSqlMode::Warehouse,
            "CREATE CLUSTERED INDEX ix ON dbo.t (id);",
        );
        assert!(p.contains("Fabric Data Warehouse") && p.contains("- Line 1:"));
    }
}
