//! Writes what a lint run found for people, scripts, code scanning and pull
//! requests. Reads nothing and prints nothing; the caller owns both.

use serde_json::{Value, json};

use super::{Lines, LintReport, Rule, Severity};

/// GitHub reads at most this many results from one SARIF run.
/// <https://docs.github.com/en/code-security/code-scanning/integrating-with-code-scanning/sarif-support-for-code-scanning>
pub const SARIF_MAX_RESULTS: usize = 25_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Issue {
    pub rule: Rule,
    pub severity: Severity,
    /// 1-based, columns in characters; the end is exclusive.
    pub line: usize,
    pub column: usize,
    pub end_line: usize,
    pub end_column: usize,
    pub message: String,
    /// `safe`, `suggestion`, or `None` when there is nothing to offer.
    pub fix: Option<&'static str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Gap {
    pub line: usize,
    pub end_line: usize,
    /// A stable word, and the reason in English.
    pub reason: &'static str,
    pub message: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileResult {
    /// Relative to where the run started, with `/` between its parts.
    pub path: String,
    pub issues: Vec<Issue>,
    pub gaps: Vec<Gap>,
    pub skipped: Vec<Rule>,
    pub suppressed: usize,
    pub fixed: usize,
    pub formatted: bool,
    /// The file could not be read or written.
    pub error: Option<String>,
}

impl FileResult {
    pub fn new(path: String) -> Self {
        Self {
            path,
            ..Self::default()
        }
    }

    /// Adds a report on `text`.
    pub fn take(&mut self, report: LintReport, text: &str) {
        let lines = Lines::new(text);
        for finding in &report.findings {
            let (line, column) = lines.line_column(finding.start);
            let (end_line, end_column) = lines.line_column(finding.end);
            self.issues.push(Issue {
                rule: finding.rule,
                severity: finding.severity,
                line,
                column,
                end_line,
                end_column,
                message: finding.message(),
                fix: finding
                    .fix
                    .as_ref()
                    .map(|f| if f.safe { "safe" } else { "suggestion" }),
            });
        }
        for gap in &report.not_checked {
            self.gaps.push(Gap {
                line: lines.line_column(gap.start).0,
                end_line: lines.line_column(gap.end.saturating_sub(1)).0,
                reason: gap.reason.id(),
                message: gap.reason.summary().to_string(),
            });
        }
        self.skipped = report.skipped;
        self.suppressed = report.suppressed;
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Totals {
    pub files: usize,
    pub errors: usize,
    pub warnings: usize,
    pub infos: usize,
    pub not_checked: usize,
    pub skipped_rules: usize,
    pub suppressed: usize,
    pub fixed: usize,
    pub formatted: usize,
    pub failed_files: usize,
}

pub fn totals(files: &[FileResult]) -> Totals {
    let mut out = Totals {
        files: files.len(),
        ..Totals::default()
    };
    let mut skipped: Vec<Rule> = Vec::new();
    for file in files {
        for issue in &file.issues {
            match issue.severity {
                Severity::Error => out.errors += 1,
                Severity::Warning => out.warnings += 1,
                Severity::Info => out.infos += 1,
            }
        }
        out.not_checked += file.gaps.len();
        out.suppressed += file.suppressed;
        out.fixed += file.fixed;
        out.formatted += usize::from(file.formatted);
        out.failed_files += usize::from(file.error.is_some());
        skipped.extend(&file.skipped);
    }
    skipped.sort_unstable();
    skipped.dedup();
    out.skipped_rules = skipped.len();
    out
}

fn count(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// Control characters in a file name or a name from a script must not reach
/// a terminal.
fn clean(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

pub fn text(files: &[FileResult]) -> String {
    let mut out = String::new();
    for file in files {
        let path = clean(&file.path);
        if let Some(error) = &file.error {
            out.push_str(&format!("{path}: {}\n", clean(error)));
        }
        for issue in &file.issues {
            let fix = match issue.fix {
                Some("safe") => " [--fix]",
                _ => "",
            };
            out.push_str(&format!(
                "{path}:{}:{}: {} {}: {}{fix}\n",
                issue.line,
                issue.column,
                issue.severity.id(),
                issue.rule.id(),
                clean(&issue.message),
            ));
        }
        for gap in &file.gaps {
            out.push_str(&format!(
                "{path}:{}: not checked: {}\n",
                gap.line,
                clean(&gap.message)
            ));
        }
    }
    let t = totals(files);
    if !out.is_empty() {
        out.push('\n');
    }
    out.push_str(&format!(
        "{}: {}, {}, {}.\n",
        count(t.files, "file", "files"),
        count(t.errors, "error", "errors"),
        count(t.warnings, "warning", "warnings"),
        count(t.infos, "note", "notes"),
    ));
    if t.fixed > 0 {
        out.push_str(&format!(
            "Fixed {}.\n",
            count(t.fixed, "problem", "problems")
        ));
    }
    if t.formatted > 0 {
        out.push_str(&format!(
            "Formatted {}.\n",
            count(t.formatted, "file", "files")
        ));
    }
    if t.suppressed > 0 {
        out.push_str(&format!(
            "{} switched off by comments.\n",
            count(t.suppressed, "finding", "findings")
        ));
    }
    if t.not_checked > 0 {
        out.push_str(&format!(
            "{} could not be checked; they are listed above.\n",
            count(t.not_checked, "part", "parts")
        ));
    }
    let skipped = skipped(files);
    if !skipped.is_empty() {
        out.push_str(&format!(
            "Not run without a schema: {}. Use --connection, or list schema scripts in the style file.\n",
            skipped.join(", ")
        ));
    }
    out
}

fn skipped(files: &[FileResult]) -> Vec<&'static str> {
    let mut rules: Vec<Rule> = files.iter().flat_map(|f| f.skipped.clone()).collect();
    rules.sort_unstable();
    rules.dedup();
    rules.into_iter().map(Rule::id).collect()
}

pub fn json(files: &[FileResult]) -> Value {
    let t = totals(files);
    json!({
        "files": files.iter().map(|f| json!({
            "path": f.path,
            "error": f.error,
            "fixed": f.fixed,
            "formatted": f.formatted,
            "suppressed": f.suppressed,
            "findings": f.issues.iter().map(|i| json!({
                "rule": i.rule.id(),
                "severity": i.severity.id(),
                "line": i.line,
                "column": i.column,
                "endLine": i.end_line,
                "endColumn": i.end_column,
                "message": i.message,
                "fix": i.fix,
            })).collect::<Vec<_>>(),
            "notChecked": f.gaps.iter().map(|g| json!({
                "line": g.line,
                "endLine": g.end_line,
                "reason": g.reason,
                "message": g.message,
            })).collect::<Vec<_>>(),
            "rulesNotRun": f.skipped.iter().map(|r| r.id()).collect::<Vec<_>>(),
        })).collect::<Vec<_>>(),
        "totals": {
            "files": t.files,
            "errors": t.errors,
            "warnings": t.warnings,
            "infos": t.infos,
            "notChecked": t.not_checked,
            "suppressed": t.suppressed,
            "fixed": t.fixed,
            "formatted": t.formatted,
            "failedFiles": t.failed_files,
        },
        "rulesNotRun": skipped(files),
    })
}

/// A path as a relative URI: everything but plain characters escaped.
fn uri(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for b in path.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~/".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn level(severity: Severity) -> &'static str {
    match severity {
        Severity::Error => "error",
        Severity::Warning => "warning",
        Severity::Info => "note",
    }
}

/// SARIF 2.1.0. Gaps, rules that did not run and results past GitHub's limit
/// are notifications, so a clean result list is never mistaken for a full
/// check.
pub fn sarif(files: &[FileResult], version: &str) -> Value {
    let location = |path: &str, region: Value| {
        json!([{ "physicalLocation": {
            "artifactLocation": { "uri": uri(path) },
            "region": region,
        }}])
    };
    let mut results = Vec::new();
    let mut notes = Vec::new();
    let mut total = 0usize;
    for file in files {
        for issue in &file.issues {
            total += 1;
            if results.len() == SARIF_MAX_RESULTS {
                continue;
            }
            results.push(json!({
                "ruleId": issue.rule.id(),
                "ruleIndex": issue.rule.index(),
                "level": level(issue.severity),
                "message": { "text": issue.message },
                "locations": location(&file.path, json!({
                    "startLine": issue.line,
                    "startColumn": issue.column,
                    "endLine": issue.end_line,
                    "endColumn": issue.end_column,
                })),
            }));
        }
        for gap in &file.gaps {
            notes.push(json!({
                "level": "note",
                "message": { "text": format!("Not checked: {}", gap.message) },
                "locations": location(&file.path, json!({
                    "startLine": gap.line,
                    "endLine": gap.end_line,
                })),
            }));
        }
        if let Some(error) = &file.error {
            notes.push(json!({
                "level": "error",
                "message": { "text": error },
                "locations": [{ "physicalLocation": {
                    "artifactLocation": { "uri": uri(&file.path) },
                }}],
            }));
        }
    }
    let skipped = skipped(files);
    if !skipped.is_empty() {
        notes.push(json!({
            "level": "note",
            "message": { "text": format!("Not run without a schema: {}", skipped.join(", ")) },
        }));
    }
    if total > results.len() {
        notes.push(json!({
            "level": "warning",
            "message": { "text": format!(
                "{} more results are left out; a run holds at most {SARIF_MAX_RESULTS}.",
                total - results.len()
            ) },
        }));
    }
    json!({
        "$schema": "https://json.schemastore.org/sarif-2.1.0.json",
        "version": "2.1.0",
        "runs": [{
            "tool": { "driver": {
                "name": "SQLly",
                "version": version,
                "informationUri": "https://sqlly.app",
                "rules": Rule::ALL.iter().map(|r| json!({
                    "id": r.id(),
                    "shortDescription": { "text": r.id() },
                    "fullDescription": { "text": r.summary() },
                    "help": { "text": r.summary() },
                    "defaultConfiguration": {
                        "enabled": r.default_level().is_some(),
                        "level": level(r.default_level().unwrap_or(Severity::Warning)),
                    },
                })).collect::<Vec<_>>(),
            }},
            // Columns count characters, not UTF-16 units.
            "columnKind": "unicodeCodePoints",
            "invocations": [{
                "executionSuccessful": files.iter().all(|f| f.error.is_none()),
                "toolExecutionNotifications": notes,
            }],
            "results": results,
        }],
    })
}

/// Escapes as GitHub's own toolkit does:
/// <https://raw.githubusercontent.com/actions/toolkit/main/packages/core/src/command.ts>
fn data(text: &str) -> String {
    text.replace('%', "%25")
        .replace('\r', "%0D")
        .replace('\n', "%0A")
}

fn property(text: &str) -> String {
    data(text).replace(':', "%3A").replace(',', "%2C")
}

/// GitHub Actions workflow commands, one line for each finding.
/// <https://docs.github.com/en/actions/reference/workflow-commands-for-github-actions>
pub fn github(files: &[FileResult]) -> String {
    let mut out = String::new();
    for file in files {
        let path = property(&file.path);
        if let Some(error) = &file.error {
            out.push_str(&format!("::error file={path}::{}\n", data(error)));
        }
        for issue in &file.issues {
            let command = match issue.severity {
                Severity::Error => "error",
                Severity::Warning => "warning",
                Severity::Info => "notice",
            };
            // A column range is only meaningful within one line.
            let columns = if issue.line == issue.end_line {
                format!(",col={},endColumn={}", issue.column, issue.end_column)
            } else {
                String::new()
            };
            out.push_str(&format!(
                "::{command} file={path},line={},endLine={}{columns},title={}::{}\n",
                issue.line,
                issue.end_line,
                property(issue.rule.id()),
                data(&issue.message),
            ));
        }
        for gap in &file.gaps {
            out.push_str(&format!(
                "::notice file={path},line={},endLine={},title=not checked::{}\n",
                gap.line,
                gap.end_line,
                data(&gap.message)
            ));
        }
    }
    let skipped = skipped(files);
    if !skipped.is_empty() {
        out.push_str(&format!(
            "::notice title=not run::Not run without a schema: {}\n",
            skipped.join(", ")
        ));
    }
    out
}
