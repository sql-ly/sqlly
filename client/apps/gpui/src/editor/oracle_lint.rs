//! Live Oracle SQL and PL/SQL lint: words the findings of
//! [`sqlly_intel::oracle::lint`] and turns them into editor
//! diagnostics.
//!
//! The analysis runs off the main thread; the wording has to happen on it,
//! because the language is chosen per thread.

use super::types::{DiagnosticSeverity, DiagnosticSource, ValidationDiagnostic};
use crate::localization::{format, text};
use sqlly_intel::oracle::lint::{
    OracleLintDiagnostic, OracleLintRule, OracleLintSeverity, lint_oracle_sql,
};
use sqlly_lang::sqlmodel::DatabaseType;

/// The findings for a buffer; none unless the connection is Oracle (Db2 and
/// others share its dialect family, not these rules).
pub(crate) fn oracle_findings(content: &str, db: DatabaseType) -> Vec<OracleLintDiagnostic> {
    if db == DatabaseType::Oracle {
        lint_oracle_sql(content)
    } else {
        Vec::new()
    }
}

/// Findings (in source order) as diagnostics on `content`, the text they were
/// made from.
pub(crate) fn oracle_lint_diagnostics(
    content: &str,
    findings: Vec<OracleLintDiagnostic>,
) -> Vec<ValidationDiagnostic> {
    let mut line = 0;
    let mut counted = 0;
    findings
        .into_iter()
        .map(|finding| {
            line += content.as_bytes()[counted..finding.start]
                .iter()
                .filter(|b| **b == b'\n')
                .count();
            counted = finding.start;
            let (message, suggestion) =
                wording(finding.rule, finding.subject.as_deref().unwrap_or_default());
            ValidationDiagnostic {
                severity: match finding.rule.severity() {
                    OracleLintSeverity::Warning => DiagnosticSeverity::Warning,
                    OracleLintSeverity::Info => DiagnosticSeverity::Info,
                },
                source: DiagnosticSource::Lint,
                message,
                line,
                identifier: Some(finding.rule.code().to_string()),
                start_byte: finding.start,
                end_byte: finding.end,
                explainer: Some(suggestion),
                fix: None,
            }
        })
        .collect()
}

/// What is wrong, and what to do about it.
fn wording(rule: OracleLintRule, subject: &str) -> (String, String) {
    use OracleLintRule as Rule;
    match rule {
        Rule::SwallowedException => (
            text("editor.oracle_lint.swallowed_exception.message"),
            text("editor.oracle_lint.swallowed_exception.suggestion"),
        ),
        Rule::LegacyVarchar => (
            text("editor.oracle_lint.legacy_varchar.message"),
            text("editor.oracle_lint.legacy_varchar.suggestion"),
        ),
        Rule::RownumBeforeOrderBy => (
            text("editor.oracle_lint.rownum_before_order_by.message"),
            text("editor.oracle_lint.rownum_before_order_by.suggestion"),
        ),
        Rule::BulkCollectWithoutLimit => (
            text("editor.oracle_lint.bulk_collect_without_limit.message"),
            text("editor.oracle_lint.bulk_collect_without_limit.suggestion"),
        ),
        Rule::TransactionControlInTrigger => (
            format(
                "editor.oracle_lint.transaction_control_in_trigger.message",
                &[("keyword", subject)],
            ),
            text("editor.oracle_lint.transaction_control_in_trigger.suggestion"),
        ),
        Rule::SelectStarInto => (
            text("editor.oracle_lint.select_star_into.message"),
            text("editor.oracle_lint.select_star_into.suggestion"),
        ),
        Rule::DynamicSqlConcatenation => (
            text("editor.oracle_lint.dynamic_sql_concatenation.message"),
            text("editor.oracle_lint.dynamic_sql_concatenation.suggestion"),
        ),
        Rule::CountForExistence => (
            text("editor.oracle_lint.count_for_existence.message"),
            text("editor.oracle_lint.count_for_existence.suggestion"),
        ),
        Rule::NotInSubquery => (
            text("editor.oracle_lint.not_in_subquery.message"),
            text("editor.oracle_lint.not_in_subquery.suggestion"),
        ),
        Rule::CommitInLoop => (
            text("editor.oracle_lint.commit_in_loop.message"),
            text("editor.oracle_lint.commit_in_loop.suggestion"),
        ),
        Rule::ToDateWithoutFormat => (
            text("editor.oracle_lint.to_date_without_format.message"),
            text("editor.oracle_lint.to_date_without_format.suggestion"),
        ),
        Rule::UpdateWithoutWhere => (
            text("editor.oracle_lint.update_without_where.message"),
            text("editor.oracle_lint.update_without_where.suggestion"),
        ),
        Rule::DeleteWithoutWhere => (
            text("editor.oracle_lint.delete_without_where.message"),
            text("editor.oracle_lint.delete_without_where.suggestion"),
        ),
        Rule::DeprecatedLong => (
            text("editor.oracle_lint.deprecated_long.message"),
            text("editor.oracle_lint.deprecated_long.suggestion"),
        ),
        Rule::DeprecatedWmConcat => (
            text("editor.oracle_lint.deprecated_wm_concat.message"),
            text("editor.oracle_lint.deprecated_wm_concat.suggestion"),
        ),
        Rule::UnhandledNoDataFound => (
            text("editor.oracle_lint.unhandled_no_data_found.message"),
            text("editor.oracle_lint.unhandled_no_data_found.suggestion"),
        ),
        Rule::FunctionOnFilteredColumn => (
            format(
                "editor.oracle_lint.function_on_filtered_column.message",
                &[("function_name", subject)],
            ),
            text("editor.oracle_lint.function_on_filtered_column.suggestion"),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lint(sql: &str, db: DatabaseType) -> Vec<ValidationDiagnostic> {
        oracle_lint_diagnostics(sql, oracle_findings(sql, db))
    }

    #[test]
    fn findings_carry_their_line_severity_and_advice() {
        let sql = "SELECT 1 FROM dual;\n\nDELETE FROM emp;\nSELECT a FROM t\nWHERE UPPER(n) = 'X';";
        let diags = lint(sql, DatabaseType::Oracle);
        assert_eq!(diags.len(), 2);
        assert_eq!((diags[0].line, diags[1].line), (2, 4));
        assert_eq!(diags[0].severity, DiagnosticSeverity::Warning);
        assert_eq!(diags[1].severity, DiagnosticSeverity::Info);
        assert_eq!(diags[0].identifier.as_deref(), Some("ORA-LINT-012"));
        assert_eq!(&sql[diags[0].start_byte..diags[0].end_byte], "DELETE");
        assert!(diags[1].message.contains("UPPER()"), "{}", diags[1].message);
        assert!(diags.iter().all(|d| d.explainer.is_some()
            && d.source == DiagnosticSource::Lint
            && !d.message.starts_with("editor.")));
    }

    #[test]
    fn only_oracle_connections_are_checked() {
        for db in [DatabaseType::SqlServer, DatabaseType::Db2] {
            assert!(lint("DELETE FROM emp;", db).is_empty());
        }
    }
}
