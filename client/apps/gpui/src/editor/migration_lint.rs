//! Migration Preflight while typing: the rules behind `sqlly-cli check` on
//! the schema changes of a buffer.
//!
//! The analysis runs off the main thread; the wording has to happen on it,
//! because the language is chosen per thread. Findings are at most warnings:
//! the editor points them out and never holds a statement back for them.

use super::types::ValidationDiagnostic;
use sqlly_lang::sqlmodel::DatabaseType;

#[cfg(not(target_arch = "wasm32"))]
pub(crate) use native::{Findings, applies, diagnostics, findings};
#[cfg(target_arch = "wasm32")]
pub(crate) use web::{Findings, applies, diagnostics, findings};

#[cfg(not(target_arch = "wasm32"))]
mod native {
    use super::super::types::{DiagnosticSeverity, DiagnosticSource};
    use super::*;
    use crate::localization::message;
    use sqlly_services::drift::check::{self, Report, Severity};

    pub(crate) type Findings = Option<Report>;

    /// Whether there is anything to look for in the buffer.
    pub(crate) fn applies(content: &str, db: DatabaseType) -> bool {
        use sqlly_core::release::{Feature, is_released};
        is_released(Feature::Drift) && check::is_supported(db) && check::may_change_schema(content)
    }

    pub(crate) fn findings(content: &str, db: DatabaseType) -> Findings {
        applies(content, db).then(|| check::check_buffer(db, None, content))
    }

    /// Findings as diagnostics on the text they were made from.
    pub(crate) fn diagnostics(findings: Findings) -> Vec<ValidationDiagnostic> {
        let Some(report) = findings else {
            return Vec::new();
        };
        let mut out: Vec<ValidationDiagnostic> = report
            .open()
            .map(|finding| {
                let mut explainer = message(&finding.advice);
                if !finding.doc.is_empty() {
                    explainer = format!(
                        "{explainer}\n{}: {}",
                        message(finding.applies.message()),
                        finding.doc
                    );
                }
                ValidationDiagnostic {
                    severity: match finding.severity {
                        Severity::Error | Severity::Warning => DiagnosticSeverity::Warning,
                        Severity::Info => DiagnosticSeverity::Info,
                    },
                    source: DiagnosticSource::Lint,
                    message: message(&finding.message),
                    line: finding.place.line - 1,
                    identifier: Some(finding.rule.to_string()),
                    start_byte: finding.place.start,
                    end_byte: finding.place.end,
                    explainer: Some(explainer),
                    fix: None,
                }
            })
            .collect();
        out.extend(
            report
                .not_checked
                .iter()
                .filter(|n| n.allowed.is_none())
                .map(|n| ValidationDiagnostic {
                    severity: DiagnosticSeverity::Info,
                    source: DiagnosticSource::Lint,
                    message: message(n.why.message()),
                    line: n.place.line - 1,
                    identifier: Some(check::rules::NOT_CHECKED.to_string()),
                    start_byte: n.place.start,
                    end_byte: n.place.end,
                    explainer: None,
                    fix: None,
                }),
        );
        out
    }
}

/// The browser build has no migration check.
#[cfg(target_arch = "wasm32")]
mod web {
    use super::*;

    pub(crate) struct Findings;

    pub(crate) fn applies(_: &str, _: DatabaseType) -> bool {
        false
    }

    pub(crate) fn findings(_: &str, _: DatabaseType) -> Findings {
        Findings
    }

    pub(crate) fn diagnostics(_: Findings) -> Vec<ValidationDiagnostic> {
        Vec::new()
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::super::types::DiagnosticSeverity;
    use super::*;

    #[test]
    fn a_dangerous_change_is_underlined_and_never_an_error() {
        if !sqlly_core::release::is_released(sqlly_core::release::Feature::Drift) {
            return;
        }
        let sql = "SELECT 1;\nDROP TABLE t;";
        let found = diagnostics(findings(sql, DatabaseType::Postgres));
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].line, 1);
        assert_eq!(&sql[found[0].start_byte..found[0].end_byte], "DROP TABLE t");
        assert!(found[0].severity == DiagnosticSeverity::Warning);
    }

    #[test]
    fn plain_queries_are_left_alone() {
        for sql in ["SELECT * FROM t", "UPDATE t SET a = 1", "EXEC p"] {
            assert!(!applies(sql, DatabaseType::SqlServer), "{sql}");
        }
        assert!(diagnostics(findings("DROP TABLE #t", DatabaseType::SqlServer)).is_empty());
    }
}
