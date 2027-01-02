//! A team's SQL style in the editor: the rules of the style file that
//! applies to the open file, as diagnostics with quick fixes, and its layout
//! for Format SQL and format on save.
//!
//! The rules run off the main thread with the other lints; the wording has to
//! happen on it, because the language is chosen per thread.

use std::path::PathBuf;
use std::sync::Arc;

use sqlly_intel::style_rules::{
    Effective, Finding, Lines, LintInput, LintReport, NotChecked, NotCheckedReason, Rule, Severity,
    StyleError, StyleFile, StyleProblem, apply_edits, lint,
};
use sqlly_lang::sqlformat::{SqlDialect, SqlFormattingPreferences};

use super::types::{DiagnosticFix, DiagnosticSeverity, DiagnosticSource, ValidationDiagnostic};
use crate::localization::{format, text};

/// The style file behind one open SQL file. Replaced, never changed: a new
/// `Arc` means the file on disk changed.
#[derive(Debug)]
pub struct StyleContext {
    pub style_path: PathBuf,
    /// Modification time and size, to see a change without reading it.
    pub stamp: Option<(std::time::SystemTime, u64)>,
    /// The SQL file as the style file's patterns name it.
    pub relative: String,
    style: Result<InForce, StyleError>,
}

#[derive(Debug)]
struct InForce {
    /// `None` when the style file excludes this SQL file.
    effective: Option<Effective>,
    format_on_save: Option<bool>,
}

impl StyleContext {
    pub fn new(
        style_path: PathBuf,
        stamp: Option<(std::time::SystemTime, u64)>,
        style: Result<StyleFile, StyleError>,
        relative: &str,
    ) -> Self {
        Self {
            style_path,
            stamp,
            relative: relative.to_string(),
            style: style.map(|style| InForce {
                effective: (!style.excludes(relative)).then(|| style.for_path(relative)),
                format_on_save: style.format_on_save,
            }),
        }
    }

    fn effective(&self) -> Option<&Effective> {
        self.style.as_ref().ok()?.effective.as_ref()
    }

    /// The team's layout in place of `personal`, which keeps only when to
    /// format: that is a habit, not a style.
    pub(super) fn formatting(
        &self,
        personal: &SqlFormattingPreferences,
    ) -> Option<SqlFormattingPreferences> {
        let mut prefs = self.effective()?.format.clone()?;
        prefs.format_as_you_go = personal.format_as_you_go;
        prefs.format_on_paste = personal.format_on_paste;
        prefs.format_on_save = personal.format_on_save;
        Some(prefs)
    }

    /// Whether saving formats, or `None` to leave it to the person.
    pub(super) fn format_on_save(&self) -> Option<bool> {
        match &self.style {
            // The layout is unknown, and the personal one may be wrong here.
            Err(_) => Some(false),
            Ok(style) => style.effective.as_ref().and(style.format_on_save),
        }
    }

    fn file_name(&self) -> String {
        self.style_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    }
}

/// The most findings marked in one file: they are worded on the main thread.
const MAX_MARKS: usize = 1_000;

/// What the background pass needs to check a buffer.
pub(super) struct StyleWork {
    pub content: gpui::SharedString,
    pub context: Arc<StyleContext>,
    /// The connection's dialect, for a style file that names none.
    pub dialect: SqlDialect,
}

impl StyleWork {
    /// Findings the editor does not already mark by itself, and what was not
    /// checked.
    pub fn run(&self) -> LintReport {
        report(&self.content, &self.context, self.dialect)
    }
}

fn report(content: &str, context: &StyleContext, connection: SqlDialect) -> LintReport {
    let Some(style) = context.effective() else {
        return LintReport::default();
    };
    let dialect = match style.dialect {
        SqlDialect::AutoDetect => connection,
        fixed => fixed,
    };
    let mut rules = style.rules.clone();
    for rule in Rule::ALL.iter().filter(|r| r.checked_live_by_editor()) {
        rules.set_level(*rule, None);
    }
    lint(LintInput {
        text: content,
        dialect,
        rules: &rules,
        schema: None,
    })
}

/// The findings as diagnostics on `content`, the text they were made from. A
/// style file with a mistake in it is reported on the first line.
pub(super) fn style_diagnostics(
    content: &str,
    context: &StyleContext,
    report: LintReport,
) -> Vec<ValidationDiagnostic> {
    let findings = report.findings;
    let file = context.file_name();
    if let Err(error) = &context.style {
        return vec![ValidationDiagnostic {
            severity: DiagnosticSeverity::Warning,
            source: DiagnosticSource::Lint,
            message: format(
                "workbench.style_rules.editor.broken_file",
                &[("file", &file), ("problem", &style_error_text(error))],
            ),
            line: 0,
            identifier: None,
            start_byte: 0,
            end_byte: content.find('\n').unwrap_or(content.len()),
            explainer: Some(text("workbench.style_rules.editor.broken_file_note")),
            fix: None,
        }];
    }
    let lines = Lines::new(content);
    let rest = findings.get(MAX_MARKS).map(|next| ValidationDiagnostic {
        severity: DiagnosticSeverity::Info,
        source: DiagnosticSource::Lint,
        message: format(
            "workbench.style_rules.editor.more_findings",
            &[("count", &(findings.len() - MAX_MARKS).to_string())],
        ),
        line: lines.line(next.start),
        identifier: None,
        start_byte: next.start,
        end_byte: next.end,
        explainer: None,
        fix: None,
    });
    // One note for the file, on the first part that was not checked.
    let unchecked = report.not_checked.first().map(|part| {
        let rest = content.get(part.start..part.end).unwrap_or("");
        ValidationDiagnostic {
            severity: DiagnosticSeverity::Info,
            source: DiagnosticSource::Lint,
            message: gaps(&report.not_checked).join("; "),
            line: lines.line(part.start),
            identifier: None,
            start_byte: part.start,
            end_byte: part.start + rest.find(['\r', '\n']).unwrap_or(rest.len()),
            explainer: None,
            fix: None,
        }
    });
    findings
        .into_iter()
        .take(MAX_MARKS)
        .map(|finding| ValidationDiagnostic {
            severity: match finding.severity {
                Severity::Info => DiagnosticSeverity::Info,
                Severity::Warning => DiagnosticSeverity::Warning,
                Severity::Error => DiagnosticSeverity::Error,
            },
            source: DiagnosticSource::Lint,
            message: finding_text(&finding),
            line: lines.line(finding.start),
            identifier: Some(finding.rule.id().to_string()),
            start_byte: finding.start,
            end_byte: finding.end,
            explainer: Some(format(
                "workbench.style_rules.editor.rule_note",
                &[("rule", finding.rule.id()), ("file", file.as_str())],
            )),
            fix: finding.fix.as_ref().map(|fix| DiagnosticFix::Style {
                label: text(if fix.safe {
                    "workbench.style_rules.editor.fix_safe"
                } else {
                    "workbench.style_rules.editor.fix_suggestion"
                }),
                rule: finding.rule,
            }),
        })
        .chain(rest)
        .chain(unchecked)
        .collect()
}

/// The buffer with the fix of `rule` at `start` applied, and the caret after
/// it. Computed again from the text as it is now.
pub(super) fn style_fix_at(
    content: &str,
    context: &StyleContext,
    connection: SqlDialect,
    rule: Rule,
    start: usize,
) -> Option<(String, usize)> {
    let fix = report(content, context, connection)
        .findings
        .into_iter()
        .find(|f| f.rule == rule && f.start == start)?
        .fix?;
    let cursor = fix.edits.first().map(|e| e.start + e.text.len())?;
    Some((apply_edits(content, fix.edits), cursor))
}

/// A finding in the app's language.
pub(crate) fn finding_text(finding: &Finding) -> String {
    let message = rule_text(finding.rule);
    if finding.detail.is_empty() {
        message
    } else {
        format(
            "workbench.style_rules.finding_with_detail",
            &[("message", &message), ("detail", &finding.detail)],
        )
    }
}

pub(crate) fn rule_text(rule: Rule) -> String {
    text(match rule {
        Rule::Format => "workbench.style_rules.rule.format",
        Rule::SelectStar => "workbench.style_rules.rule.select_star",
        Rule::ImplicitJoin => "workbench.style_rules.rule.implicit_join",
        Rule::JoinWithoutCondition => "workbench.style_rules.rule.join_without_condition",
        Rule::JoinType => "workbench.style_rules.rule.join_type",
        Rule::TableAlias => "workbench.style_rules.rule.table_alias",
        Rule::ExpressionAlias => "workbench.style_rules.rule.expression_alias",
        Rule::ColumnAliasAs => "workbench.style_rules.rule.column_alias_as",
        Rule::UnqualifiedColumn => "workbench.style_rules.rule.unqualified_column",
        Rule::Naming => "workbench.style_rules.rule.naming",
        Rule::NotEqual => "workbench.style_rules.rule.not_equal",
        Rule::NullComparison => "workbench.style_rules.rule.null_comparison",
        Rule::PositionalReference => "workbench.style_rules.rule.positional_reference",
        Rule::UnionDistinct => "workbench.style_rules.rule.union_distinct",
        Rule::LimitWithoutOrder => "workbench.style_rules.rule.limit_without_order",
        Rule::NotInSubquery => "workbench.style_rules.rule.not_in_subquery",
        Rule::MissingWhere => "workbench.style_rules.rule.missing_where",
        Rule::NolockHint => "workbench.style_rules.rule.nolock_hint",
        Rule::PipeIsOr => "workbench.style_rules.rule.pipe_is_or",
        Rule::EmptyStringIsNull => "workbench.style_rules.rule.empty_string_is_null",
        Rule::UngroupedColumn => "workbench.style_rules.rule.ungrouped_column",
        Rule::UnknownTable => "workbench.style_rules.rule.unknown_table",
        Rule::UnknownColumn => "workbench.style_rules.rule.unknown_column",
        Rule::AmbiguousColumn => "workbench.style_rules.rule.ambiguous_column",
        Rule::Suppression => "workbench.style_rules.rule.suppression",
    })
}

/// One line for each reason something was not checked, with how often.
pub(crate) fn gaps(not_checked: &[NotChecked]) -> Vec<String> {
    [
        NotCheckedReason::TemplateExpression,
        NotCheckedReason::TemplateBranches,
        NotCheckedReason::RoutineBody,
        NotCheckedReason::Unreadable,
        NotCheckedReason::TooLarge,
    ]
    .into_iter()
    .filter_map(|reason| {
        let count = not_checked.iter().filter(|n| n.reason == reason).count();
        let why = match reason {
            NotCheckedReason::TemplateExpression => "workbench.style_rules.gap.template_expression",
            NotCheckedReason::TemplateBranches => "workbench.style_rules.gap.template_branches",
            NotCheckedReason::RoutineBody => "workbench.style_rules.gap.routine_body",
            NotCheckedReason::Unreadable => "workbench.style_rules.gap.unreadable",
            NotCheckedReason::TooLarge => "workbench.style_rules.gap.too_large",
        };
        (count > 0).then(|| {
            format(
                "workbench.style_rules.gap.line",
                &[("why", &text(why)), ("count", &count.to_string())],
            )
        })
    })
    .collect()
}

/// What is wrong with a style file, with its line.
pub(crate) fn style_error_text(error: &StyleError) -> String {
    let problem = match &error.problem {
        StyleProblem::TooLarge => text("workbench.style_rules.problem.too_large"),
        StyleProblem::TooDeep => text("workbench.style_rules.problem.too_deep"),
        StyleProblem::Alias => text("workbench.style_rules.problem.alias"),
        StyleProblem::SeveralDocuments => text("workbench.style_rules.problem.several_documents"),
        StyleProblem::NotYaml(why) => {
            format("workbench.style_rules.problem.not_yaml", &[("why", why)])
        }
        StyleProblem::Duplicate { key } => {
            format("workbench.style_rules.problem.duplicate", &[("key", key)])
        }
        StyleProblem::UnknownKey { key, allowed } => format(
            "workbench.style_rules.problem.unknown_key",
            &[("key", key), ("allowed", allowed)],
        ),
        StyleProblem::BadValue {
            key,
            value,
            allowed,
        } => format(
            "workbench.style_rules.problem.bad_value",
            &[("key", key), ("value", value), ("allowed", allowed)],
        ),
        StyleProblem::Unreadable(why) => {
            format("workbench.style_rules.problem.unreadable", &[("why", why)])
        }
    };
    match error.line {
        Some(line) => format(
            "workbench.style_rules.problem.at_line",
            &[("line", &line.to_string()), ("problem", &problem)],
        ),
        None => problem,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context(style: &str) -> StyleContext {
        StyleContext::new(
            PathBuf::from("repo/.sqlly-style.yml"),
            None,
            StyleFile::parse(style),
            "models/a.sql",
        )
    }

    #[test]
    fn a_fix_is_worked_out_from_the_text_as_it_is() {
        let context = context("rules:\n  column-alias-as: error\n");
        let sql = "SELECT a b FROM t";
        let found = report(sql, &context, SqlDialect::Postgresql).findings;
        let alias = found
            .iter()
            .find(|f| f.rule == Rule::ColumnAliasAs)
            .unwrap();
        assert_eq!(
            style_fix_at(
                sql,
                &context,
                SqlDialect::Postgresql,
                alias.rule,
                alias.start
            ),
            Some(("SELECT a AS b FROM t".to_string(), 12))
        );
        // The text changed since: nothing is applied to the wrong place.
        assert_eq!(
            style_fix_at(
                "SELECT 1",
                &context,
                SqlDialect::Postgresql,
                alias.rule,
                alias.start
            ),
            None
        );
    }

    #[test]
    fn a_missing_group_by_is_marked_in_a_script_without_an_insert() {
        // The editor's own check of this only runs on scripts with one.
        let context = context("rules:\n  ungrouped-column: error\n");
        let sql = "SELECT a, COUNT(*) AS n FROM t";
        assert!(
            report(sql, &context, SqlDialect::Postgresql)
                .findings
                .iter()
                .any(|f| f.rule == Rule::UngroupedColumn)
        );
    }

    #[test]
    fn a_broken_style_file_is_shown_and_stops_format_on_save() {
        let context = context("rules:\n  nope: error\n");
        let shown = style_diagnostics("SELECT 1\nFROM t", &context, LintReport::default());
        assert_eq!(shown.len(), 1);
        assert_eq!((shown[0].start_byte, shown[0].end_byte), (0, 8));
        assert_eq!(context.format_on_save(), Some(false));
        assert!(
            context
                .formatting(&SqlFormattingPreferences::default())
                .is_none()
        );
    }

    #[test]
    fn findings_past_the_limit_are_counted() {
        let context = context("rules:\n  column-alias-as: error\n");
        let sql = "SELECT a b FROM t;\n".repeat(MAX_MARKS + 7);
        let found = report(&sql, &context, SqlDialect::Postgresql);
        assert_eq!(found.findings.len(), MAX_MARKS + 7);
        let shown = style_diagnostics(&sql, &context, found);
        assert_eq!(shown.len(), MAX_MARKS + 1);
        assert!(shown[MAX_MARKS].message.contains('7'));
        assert_eq!(shown[MAX_MARKS].line, MAX_MARKS);
    }

    #[test]
    fn an_excluded_file_keeps_the_personal_settings() {
        let context = context("format: {}\nformatOnSave: true\nexclude: [models/]\n");
        assert_eq!(context.format_on_save(), None);
        assert_eq!(
            report("SELECT * FROM t", &context, SqlDialect::Postgresql),
            LintReport::default()
        );
    }

    #[test]
    fn parts_that_were_not_checked_get_one_note() {
        let context = context("rules:\n  select-star: off\n");
        let sql = "SELECT a FROM t\nWHERE {{ one() }} AND {{ two() }}";
        let shown = style_diagnostics(sql, &context, report(sql, &context, SqlDialect::Postgresql));
        let notes: Vec<_> = shown.iter().filter(|d| d.identifier.is_none()).collect();
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].line, 1);
        assert_eq!(&sql[notes[0].start_byte..notes[0].end_byte], "{{ one() }}");
        assert!(notes[0].message.contains('2'), "{}", notes[0].message);
    }
}
