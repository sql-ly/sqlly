//! Live T-SQL checks for Microsoft Fabric: words the findings of
//! [`sqlly_intel::fabric_tsql`] and turns them into editor diagnostics.
//!
//! The analysis runs off the main thread; the wording has to happen on it,
//! because the language is chosen per thread.

use super::types::{DiagnosticSeverity, DiagnosticSource, ValidationDiagnostic};
use crate::app::FabricConnection;
use crate::localization::{format, text};
use sqlly_intel::fabric_tsql::{
    FabricContext, FabricLintInput, FabricRule, FabricSurface, FabricTsqlDiagnostic,
    FabricTsqlSeverity, lint_fabric, may_call_external_ai,
};
use sqlly_intel::intellisense::CompletionCatalog;
use sqlly_lang::sqlmodel::{ConnectionKind, DatabaseType};

/// Whether [`fabric_findings`] can have anything to say about `content`.
pub(crate) fn wants_fabric_lint(
    content: &str,
    db: DatabaseType,
    fabric: Option<&FabricConnection>,
) -> bool {
    // Not the family: Kusto and Access share it, but do not run T-SQL.
    db.connection_kind() == ConnectionKind::Tds
        && (fabric.is_some() || may_call_external_ai(content))
}

/// The findings for a buffer. SQL Server and Azure SQL get only the external
/// AI warning, never a Fabric limit.
pub(crate) fn fabric_findings(
    content: &str,
    db: DatabaseType,
    fabric: Option<&FabricConnection>,
    catalog: &CompletionCatalog,
) -> Vec<FabricTsqlDiagnostic> {
    if !wants_fabric_lint(content, db, fabric) {
        return Vec::new();
    }
    let plain = FabricContext::guess(FabricSurface::SqlDatabase);
    lint_fabric(
        content,
        FabricLintInput {
            context: fabric.map_or(&plain, |f| &f.context),
            database: fabric.and_then(|f| f.database.as_deref()),
            catalog: Some(catalog),
        },
    )
}

pub(crate) fn fabric_lint_diagnostics(
    findings: Vec<FabricTsqlDiagnostic>,
) -> Vec<ValidationDiagnostic> {
    findings
        .into_iter()
        .map(|finding| ValidationDiagnostic {
            severity: match finding.severity {
                FabricTsqlSeverity::Error => DiagnosticSeverity::Error,
                FabricTsqlSeverity::Warning => DiagnosticSeverity::Warning,
            },
            source: DiagnosticSource::Lint,
            message: format!(
                "[{}] {}",
                finding.code,
                wording(finding.rule, &finding.subject)
            ),
            line: finding.line.saturating_sub(1),
            identifier: Some(finding.code.to_string()),
            start_byte: finding.start,
            end_byte: finding.end,
            explainer: None,
            fix: None,
        })
        .collect()
}

/// What is wrong and what to do instead.
fn wording(rule: FabricRule, subject: &str) -> String {
    use FabricRule as Rule;
    let with = |key: &str| format(key, &[("subject", subject)]);
    match rule {
        Rule::Trigger => text("editor.fabric_lint.trigger"),
        Rule::IdentityForm => text("editor.fabric_lint.identity_form"),
        Rule::ConstraintInCreateTable => with("editor.fabric_lint.constraint_in_create_table"),
        Rule::ConstraintNotEnforced => with("editor.fabric_lint.constraint_not_enforced"),
        Rule::DefaultConstraint => text("editor.fabric_lint.default_constraint"),
        Rule::LinkedServer => text("editor.fabric_lint.linked_server"),
        Rule::MergeOutput => text("editor.fabric_lint.merge_output"),
        Rule::ColumnType => with(match subject {
            "NCHAR" | "NVARCHAR" => "editor.fabric_lint.column_type_unicode",
            "DATETIME" | "SMALLDATETIME" | "DATETIMEOFFSET" => {
                "editor.fabric_lint.column_type_datetime"
            }
            "MONEY" | "SMALLMONEY" => "editor.fabric_lint.column_type_money",
            "TINYINT" => "editor.fabric_lint.column_type_tinyint",
            "TEXT" | "NTEXT" | "XML" | "JSON" => "editor.fabric_lint.column_type_text",
            _ => "editor.fabric_lint.column_type_other",
        }),
        Rule::TimePrecision => with("editor.fabric_lint.time_precision"),
        Rule::Index => text("editor.fabric_lint.index"),
        Rule::EndpointWrite => with("editor.fabric_lint.endpoint_write"),
        Rule::SnapshotWrite => with("editor.fabric_lint.snapshot_write"),
        Rule::DatabaseNotInWorkspace => with("editor.fabric_lint.database_not_in_workspace"),
        Rule::UnsupportedObject | Rule::UnsupportedFeature => {
            with("editor.fabric_lint.unsupported")
        }
        Rule::ForXml => text("editor.fabric_lint.for_xml"),
        Rule::RecursiveCte => with("editor.fabric_lint.recursive_cte"),
        Rule::SetRowcount => text("editor.fabric_lint.set_rowcount"),
        Rule::IsolationIgnored => text("editor.fabric_lint.isolation_ignored"),
        Rule::GlobalTempTable => text("editor.fabric_lint.global_temp_table"),
        Rule::TransactionForm => text("editor.fabric_lint.transaction_form"),
        Rule::ForJsonSubquery => text("editor.fabric_lint.for_json_subquery"),
        Rule::NameCase => with("editor.fabric_lint.name_case"),
        Rule::ExternalAi => with("editor.fabric_lint.external_ai"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lint(
        sql: &str,
        db: DatabaseType,
        surface: Option<FabricSurface>,
    ) -> Vec<ValidationDiagnostic> {
        let fabric = surface.map(|surface| FabricConnection {
            context: FabricContext::guess(surface),
            database: None,
        });
        fabric_lint_diagnostics(fabric_findings(
            sql,
            db,
            fabric.as_ref(),
            &CompletionCatalog::default(),
        ))
    }

    #[test]
    fn a_kql_query_never_gets_t_sql_findings() {
        let text = "SELECT AI_GENERATE_EMBEDDINGS(name USE MODEL m) FROM dbo.t";
        assert!(!lint(text, DatabaseType::SqlServer, None).is_empty());
        for db in [DatabaseType::Kusto, DatabaseType::Access] {
            assert!(lint(text, db, None).is_empty(), "{db:?}");
        }
    }

    #[test]
    fn findings_carry_code_line_and_wording() {
        let sql = "SELECT 1\nCREATE TABLE dbo.t (a MONEY)";
        let found = lint(sql, DatabaseType::SqlServer, Some(FabricSurface::Warehouse));
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].line, 1);
        assert_eq!(found[0].identifier.as_deref(), Some("FAB006"));
        assert_eq!(found[0].severity, DiagnosticSeverity::Error);
        assert_eq!(&sql[found[0].start_byte..found[0].end_byte], "MONEY");
        assert!(found[0].message.contains("MONEY"), "{}", found[0].message);
    }

    #[test]
    fn other_servers_get_the_ai_warning_and_no_fabric_limit() {
        let sql = "CREATE TRIGGER dbo.t ON dbo.x AFTER INSERT AS SELECT 1;\nSELECT AI_GENERATE_EMBEDDINGS(a USE MODEL m) FROM dbo.x";
        for db in [DatabaseType::SqlServer, DatabaseType::AzureSqlDatabase] {
            let found = lint(sql, db, None);
            assert_eq!(found.len(), 1);
            assert_eq!(found[0].identifier.as_deref(), Some("FAB019"));
        }
        assert!(lint(sql, DatabaseType::Postgres, None).is_empty());
    }
}
