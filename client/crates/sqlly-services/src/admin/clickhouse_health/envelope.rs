//! Portable `ReportEnvelope` (JSON, Markdown, self-contained HTML) with
//! optional SQL-literal & identifier redaction, plus `compare_reports`
//! baseline diffing.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use super::{CheckStatus, EvidenceTable, HealthFinding, HealthReport, RuleResult, Severity};

/// Current `ReportEnvelope` schema version.
pub const REPORT_SCHEMA_VERSION: u32 = 1;

/// Scope metadata recorded on an exported health report.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReportScope {
    pub database: Option<String>,
    pub cluster: Option<String>,
}

/// Optional sanitization controls when exporting a health report to share
/// externally (support tickets, Slack, GitHub issues).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RedactOptions {
    pub redact_sql_literals: bool,
    pub redact_identifiers: bool,
}

/// Portable envelope around a [`HealthReport`] with version, deployment, and
/// scope context.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReportEnvelope {
    pub schema_version: u32,
    pub generated_at: String,
    pub server_version: Option<String>,
    pub deployment: Option<String>,
    pub scope: ReportScope,
    pub report: HealthReport,
}

impl ReportEnvelope {
    pub fn new(
        report: HealthReport,
        server_version: Option<String>,
        deployment: Option<String>,
        scope: ReportScope,
    ) -> Self {
        Self {
            schema_version: REPORT_SCHEMA_VERSION,
            generated_at: chrono::Utc::now().to_rfc3339(),
            server_version,
            deployment,
            scope,
            report,
        }
    }

    /// Return a copy with the requested redactions applied.
    pub fn redacted(&self, redact: &RedactOptions) -> Self {
        if !redact.redact_sql_literals && !redact.redact_identifiers {
            return self.clone();
        }
        let scope = if redact.redact_identifiers {
            ReportScope {
                database: self
                    .scope
                    .database
                    .as_ref()
                    .map(|_| "<redacted>".to_string()),
                cluster: self
                    .scope
                    .cluster
                    .as_ref()
                    .map(|_| "<redacted>".to_string()),
            }
        } else {
            self.scope.clone()
        };
        let checks: Vec<RuleResult> = self
            .report
            .checks
            .iter()
            .map(|check| {
                let mut cloned = check.clone();
                cloned.findings = cloned
                    .findings
                    .into_iter()
                    .map(|f| redact_finding(f, redact))
                    .collect();
                cloned
            })
            .collect();
        let findings = checks
            .iter()
            .flat_map(|check| check.findings.iter().cloned())
            .collect();
        Self {
            schema_version: self.schema_version,
            generated_at: self.generated_at.clone(),
            server_version: self.server_version.clone(),
            deployment: self.deployment.clone(),
            scope,
            report: HealthReport {
                window: self.report.window,
                checks,
                findings,
            },
        }
    }

    /// Pretty-printed JSON export of this envelope.
    pub fn to_json_pretty(&self, redact: &RedactOptions) -> String {
        let sanitized = self.redacted(redact);
        serde_json::to_string_pretty(&sanitized)
            .unwrap_or_else(|_| "{}".to_string())
            .replace("\r\n", "\n")
    }

    /// Clean GitHub-flavored Markdown export of this envelope.
    pub fn to_markdown(&self, redact: &RedactOptions) -> String {
        let env = self.redacted(redact);
        let mut out = String::new();
        out.push_str("# ClickHouse Health Report\n\n");
        out.push_str(&format!(
            "- **Overall status:** {:?} ({:?})\n",
            env.report.overall_status(),
            env.report.overall_severity()
        ));
        out.push_str(&format!("- **Generated at:** {}\n", env.generated_at));
        if let Some(ver) = &env.server_version {
            out.push_str(&format!("- **Server version:** {ver}\n"));
        }
        if let Some(dep) = &env.deployment {
            out.push_str(&format!("- **Deployment:** {dep}\n"));
        }
        let scope_db = env.scope.database.as_deref().unwrap_or("all databases");
        let scope_cluster = env.scope.cluster.as_deref().unwrap_or("local node");
        out.push_str(&format!("- **Scope:** {scope_db} ({scope_cluster})\n"));
        out.push_str(&format!(
            "- **Workload window:** {}h (limit {} rows/collector)\n\n",
            env.report.window.workload_hours, env.report.window.rows_per_collector
        ));

        out.push_str("## Checks Summary\n\n");
        out.push_str("| Rule | Status | Severity | Summary |\n");
        out.push_str("| --- | --- | --- | --- |\n");
        for check in &env.report.checks {
            let detail = if check.summary.is_empty() {
                check.reason.as_deref().unwrap_or("—")
            } else {
                check.summary.as_str()
            };
            out.push_str(&format!(
                "| `{}` | {:?} | {:?} | {} |\n",
                escape_md_cell(&check.rule_id),
                check.status,
                check.severity,
                escape_md_cell(detail)
            ));
        }
        out.push('\n');

        if env.report.findings.is_empty() {
            out.push_str("## Findings\n\nNo warning or critical findings.\n");
        } else {
            out.push_str(&format!("## Findings ({})\n\n", env.report.findings.len()));
            for (idx, finding) in env.report.findings.iter().enumerate() {
                out.push_str(&format!(
                    "### {}. [{}] `{}` — {}\n\n",
                    idx + 1,
                    severity_badge(finding.severity),
                    finding.rule_id,
                    finding.target
                ));
                out.push_str(&format!("- **Measured:** {}\n", finding.measured));
                out.push_str(&format!("- **Threshold:** {}\n", finding.threshold));
                out.push_str(&format!(
                    "- **Category:** {:?} | **Confidence:** {:?} | **Remediation risk:** {:?}\n\n",
                    finding.category, finding.confidence, finding.remediation_risk
                ));
                if let Some(table) = &finding.evidence
                    && !table.columns.is_empty()
                {
                    out.push_str("| ");
                    out.push_str(
                        &table
                            .columns
                            .iter()
                            .map(|c| escape_md_cell(c))
                            .collect::<Vec<_>>()
                            .join(" | "),
                    );
                    out.push_str(" |\n| ");
                    out.push_str(&vec!["---"; table.columns.len()].join(" | "));
                    out.push_str(" |\n");
                    for row in &table.rows {
                        out.push_str("| ");
                        out.push_str(
                            &row.iter()
                                .map(|c| escape_md_cell(c))
                                .collect::<Vec<_>>()
                                .join(" | "),
                        );
                        out.push_str(" |\n");
                    }
                    out.push('\n');
                }
                out.push_str(&format!("**Remediation:** {}\n\n", finding.remediation));
                if !finding.sql.is_empty() {
                    out.push_str("```sql\n");
                    out.push_str(&finding.sql);
                    out.push_str("\n```\n\n");
                }
                if !finding.docs.is_empty() {
                    out.push_str(&format!("Docs: {}\n\n", finding.docs));
                }
            }
        }

        out
    }

    /// Clean, self-contained semantic HTML5 report export.
    pub fn to_html(&self, redact: &RedactOptions) -> String {
        let env = self.redacted(redact);
        let mut out = String::new();
        out.push_str("<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n");
        out.push_str("<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n");
        out.push_str("<title>ClickHouse Health Report</title>\n");
        out.push_str("<style>\n");
        out.push_str(":root{color-scheme:light dark;--bg:#ffffff;--fg:#17191c;--muted:#5b626c;--card:#f6f7f9;--border:#dcdfe4;--ok:#157f3b;--warn:#b25e09;--crit:#c62828;--code:#eef1f5}\n");
        out.push_str("@media (prefers-color-scheme:dark){:root{--bg:#121417;--fg:#e8ecf1;--muted:#9aa3af;--card:#1b1f24;--border:#2d333b;--ok:#3fb950;--warn:#d29922;--crit:#f85149;--code:#22272e}}\n");
        out.push_str("body{font-family:system-ui,-apple-system,sans-serif;background:var(--bg);color:var(--fg);max-width:1040px;margin:0 auto;padding:24px;line-height:1.5}\n");
        out.push_str("header,section,article{margin-bottom:24px}article{background:var(--card);border:1px solid var(--border);border-radius:8px;padding:16px;margin-bottom:16px}\n");
        out.push_str("table{width:100%;border-collapse:collapse;margin:12px 0;font-size:0.92rem}th,td{border:1px solid var(--border);padding:8px 10px;text-align:left}th{background:var(--card)}\n");
        out.push_str("pre{background:var(--code);padding:12px;border-radius:6px;overflow-x:auto;font-size:0.86rem}code{font-family:ui-monospace,SFMono-Regular,Menlo,monospace}\n");
        out.push_str(".badge{display:inline-block;padding:2px 8px;border-radius:999px;font-weight:600;font-size:0.8rem}\n");
        out.push_str(".sev-critical{color:var(--crit);border:1px solid var(--crit)}.sev-warning{color:var(--warn);border:1px solid var(--warn)}.sev-healthy{color:var(--ok);border:1px solid var(--ok)}.sev-unknown{color:var(--muted);border:1px solid var(--border)}\n");
        out.push_str(".meta{color:var(--muted);font-size:0.9rem}\n");
        out.push_str("</style>\n</head>\n<body>\n");

        let overall_sev = env.report.overall_severity();
        out.push_str("<header>\n<h1>ClickHouse Health Report</h1>\n");
        out.push_str(&format!(
            "<p><span class=\"badge {}\">{:?} / {:?}</span></p>\n",
            severity_css_class(overall_sev),
            env.report.overall_status(),
            overall_sev
        ));
        out.push_str(&format!(
            "<p class=\"meta\">Generated: {} &middot; Version: {} &middot; Deployment: {} &middot; Database: {} &middot; Cluster: {}</p>\n",
            escape_html(&env.generated_at),
            escape_html(env.server_version.as_deref().unwrap_or("unknown")),
            escape_html(env.deployment.as_deref().unwrap_or("unknown")),
            escape_html(env.scope.database.as_deref().unwrap_or("all")),
            escape_html(env.scope.cluster.as_deref().unwrap_or("local"))
        ));
        out.push_str("</header>\n");

        out.push_str("<section>\n<h2>Checks Summary</h2>\n<table>\n<thead><tr><th>Rule</th><th>Status</th><th>Severity</th><th>Summary</th></tr></thead>\n<tbody>\n");
        for check in &env.report.checks {
            let summary = if check.summary.is_empty() {
                check.reason.as_deref().unwrap_or("—")
            } else {
                check.summary.as_str()
            };
            out.push_str(&format!(
                "<tr><td><code>{}</code></td><td>{}</td><td><span class=\"badge {}\">{:?}</span></td><td>{}</td></tr>\n",
                escape_html(&check.rule_id),
                escape_html(&format!("{:?}", check.status)),
                severity_css_class(check.severity),
                check.severity,
                escape_html(summary)
            ));
        }
        out.push_str("</tbody>\n</table>\n</section>\n");

        out.push_str("<section>\n");
        out.push_str(&format!(
            "<h2>Findings ({})</h2>\n",
            env.report.findings.len()
        ));
        if env.report.findings.is_empty() {
            out.push_str("<p>No warning or critical findings.</p>\n");
        } else {
            for finding in &env.report.findings {
                out.push_str("<article>\n");
                out.push_str(&format!(
                    "<h3><span class=\"badge {}\">{}</span> <code>{}</code> &mdash; {}</h3>\n",
                    severity_css_class(finding.severity),
                    severity_badge(finding.severity),
                    escape_html(&finding.rule_id),
                    escape_html(&finding.target)
                ));
                out.push_str(&format!(
                    "<p><strong>Measured:</strong> {} &middot; <strong>Threshold:</strong> {}</p>\n",
                    escape_html(&finding.measured),
                    escape_html(&finding.threshold)
                ));
                out.push_str(&format!(
                    "<p class=\"meta\">Category: {:?} &middot; Confidence: {:?} &middot; Remediation risk: {:?}</p>\n",
                    finding.category, finding.confidence, finding.remediation_risk
                ));
                if let Some(ev) = &finding.evidence
                    && !ev.columns.is_empty()
                {
                    out.push_str("<table>\n<thead><tr>");
                    for col in &ev.columns {
                        out.push_str(&format!("<th>{}</th>", escape_html(col)));
                    }
                    out.push_str("</tr></thead>\n<tbody>\n");
                    for row in &ev.rows {
                        out.push_str("<tr>");
                        for cell in row {
                            out.push_str(&format!("<td>{}</td>", escape_html(cell)));
                        }
                        out.push_str("</tr>\n");
                    }
                    out.push_str("</tbody>\n</table>\n");
                }
                out.push_str(&format!(
                    "<p><strong>Remediation:</strong> {}</p>\n",
                    escape_html(&finding.remediation)
                ));
                if !finding.sql.is_empty() {
                    out.push_str(&format!(
                        "<pre><code>{}</code></pre>\n",
                        escape_html(&finding.sql)
                    ));
                }
                if !finding.docs.is_empty() {
                    out.push_str(&format!(
                        "<p class=\"meta\">Reference: <a href=\"{}\">{}</a></p>\n",
                        escape_html(&finding.docs),
                        escape_html(&finding.docs)
                    ));
                }
                out.push_str("</article>\n");
            }
        }
        out.push_str("</section>\n</body>\n</html>\n");
        out
    }
}

/// Pair of baseline + current findings for a target whose severity shifted.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FindingDelta {
    pub baseline: HealthFinding,
    pub current: HealthFinding,
}

/// Structured diff between two [`HealthReport`] runs, keyed by `(rule_id, target)`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct HealthReportDiff {
    pub resolved: Vec<HealthFinding>,
    pub new_findings: Vec<HealthFinding>,
    pub worsened: Vec<FindingDelta>,
    pub improved: Vec<FindingDelta>,
    pub unchanged: Vec<HealthFinding>,
}

/// Compare a baseline [`HealthReport`] against a newer [`HealthReport`].
pub fn compare_reports(baseline: &HealthReport, current: &HealthReport) -> HealthReportDiff {
    let mut base_map: HashMap<(String, String), &HealthFinding> = HashMap::new();
    for f in &baseline.findings {
        base_map.insert((f.rule_id.clone(), f.target.clone()), f);
    }

    let mut curr_map: HashMap<(String, String), &HealthFinding> = HashMap::new();
    for f in &current.findings {
        curr_map.insert((f.rule_id.clone(), f.target.clone()), f);
    }

    let mut diff = HealthReportDiff::default();

    for f in &baseline.findings {
        let key = (f.rule_id.clone(), f.target.clone());
        if !curr_map.contains_key(&key) {
            diff.resolved.push(f.clone());
        }
    }

    for f in &current.findings {
        let key = (f.rule_id.clone(), f.target.clone());
        match base_map.get(&key) {
            None => diff.new_findings.push(f.clone()),
            Some(prev) => {
                if f.severity > prev.severity {
                    diff.worsened.push(FindingDelta {
                        baseline: (*prev).clone(),
                        current: f.clone(),
                    });
                } else if f.severity < prev.severity {
                    diff.improved.push(FindingDelta {
                        baseline: (*prev).clone(),
                        current: f.clone(),
                    });
                } else {
                    diff.unchanged.push(f.clone());
                }
            }
        }
    }

    diff
}

fn severity_badge(sev: Severity) -> &'static str {
    match sev {
        Severity::Critical => "CRITICAL",
        Severity::Warning => "WARNING",
        Severity::Healthy => "HEALTHY",
        Severity::Unknown => "UNKNOWN",
    }
}

fn severity_css_class(sev: Severity) -> &'static str {
    match sev {
        Severity::Critical => "sev-critical",
        Severity::Warning => "sev-warning",
        Severity::Healthy => "sev-healthy",
        Severity::Unknown => "sev-unknown",
    }
}

fn escape_md_cell(s: &str) -> String {
    s.replace('\r', "").replace('\n', " ").replace('|', "\\|")
}

fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            other => out.push(other),
        }
    }
    out
}

fn redact_finding(mut finding: HealthFinding, redact: &RedactOptions) -> HealthFinding {
    if redact.redact_sql_literals {
        finding.sql = redact_sql_literals_in_text(&finding.sql);
        finding.remediation = redact_sql_literals_in_text(&finding.remediation);
        finding.target = redact_sql_literals_in_text(&finding.target);
        finding.measured = redact_sql_literals_in_text(&finding.measured);
    }
    if redact.redact_identifiers {
        finding.target = "<redacted>".to_string();
        finding.sql = redact_backtick_identifiers(&finding.sql);
        finding.remediation = redact_backtick_identifiers(&finding.remediation);
    }
    if let Some(ev) = finding.evidence.take() {
        finding.evidence = Some(redact_evidence(ev, redact));
    }
    finding
}

fn redact_evidence(mut ev: EvidenceTable, redact: &RedactOptions) -> EvidenceTable {
    let ident_cols: Vec<bool> = ev
        .columns
        .iter()
        .map(|col| {
            matches!(
                col.to_ascii_lowercase().as_str(),
                "database" | "table" | "replica" | "disk" | "path" | "user" | "column"
            )
        })
        .collect();
    let sql_cols: Vec<bool> = ev
        .columns
        .iter()
        .map(|col| {
            matches!(
                col.to_ascii_lowercase().as_str(),
                "query" | "command" | "sample query"
            )
        })
        .collect();

    for row in &mut ev.rows {
        for (idx, cell) in row.iter_mut().enumerate() {
            if redact.redact_identifiers && ident_cols.get(idx).copied().unwrap_or(false) {
                *cell = "<redacted>".to_string();
                continue;
            }
            if redact.redact_sql_literals && sql_cols.get(idx).copied().unwrap_or(false) {
                *cell = redact_sql_literals_in_text(cell);
            }
            if redact.redact_identifiers && sql_cols.get(idx).copied().unwrap_or(false) {
                *cell = redact_backtick_identifiers(cell);
            }
        }
    }
    ev
}

/// Replace single-quoted SQL string literals (`'...'`) and standalone numeric
/// literals outside words with `?`.
pub fn redact_sql_literals_in_text(input: &str) -> String {
    let chars: Vec<char> = input.chars().collect();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < chars.len() {
        let ch = chars[i];
        if ch == '\'' {
            out.push_str("'?'");
            i += 1;
            while i < chars.len() {
                if chars[i] == '\\' && i + 1 < chars.len() {
                    i += 2;
                    continue;
                }
                if chars[i] == '\'' {
                    if i + 1 < chars.len() && chars[i + 1] == '\'' {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }
        let prev_is_ident = i > 0 && (chars[i - 1].is_ascii_alphanumeric() || chars[i - 1] == '_');
        if ch.is_ascii_digit() && !prev_is_ident {
            let mut j = i + 1;
            while j < chars.len() && (chars[j].is_ascii_digit() || chars[j] == '.') {
                j += 1;
            }
            let next_is_ident =
                j < chars.len() && (chars[j].is_ascii_alphabetic() || chars[j] == '_');
            if !next_is_ident {
                out.push('?');
                i = j;
                continue;
            }
        }
        out.push(ch);
        i += 1;
    }
    out
}

fn redact_backtick_identifiers(input: &str) -> String {
    let chars: Vec<char> = input.chars().collect();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i] == '`' {
            out.push_str("`<redacted>`");
            i += 1;
            while i < chars.len() {
                if chars[i] == '\\' && i + 1 < chars.len() {
                    i += 2;
                    continue;
                }
                if chars[i] == '`' {
                    if i + 1 < chars.len() && chars[i + 1] == '`' {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

#[allow(dead_code)]
fn _status_is_inspected(status: CheckStatus) -> bool {
    matches!(
        status,
        CheckStatus::Ok | CheckStatus::Warning | CheckStatus::Critical
    )
}

#[cfg(test)]
mod tests {
    use super::super::{
        FindingConfidence, HealthCategory, RULE_LOW_DISK_SPACE, RULE_TOO_MANY_PARTS,
        RemediationRisk, ScanWindow,
    };
    use super::*;

    fn sample_finding(rule_id: &str, target: &str, severity: Severity) -> HealthFinding {
        HealthFinding {
            rule_id: rule_id.to_string(),
            revision: 1,
            category: HealthCategory::Storage,
            confidence: FindingConfidence::High,
            remediation_risk: RemediationRisk::Moderate,
            i18n_key: "clickhouse.health.too_many_parts".to_string(),
            applicable_engines: vec!["ClickHouse".to_string()],
            required_privileges: vec!["SELECT ON system.parts".to_string()],
            target: target.to_string(),
            severity,
            measured: "260 active parts".to_string(),
            threshold: ">= 250 parts".to_string(),
            evidence: Some(EvidenceTable {
                columns: vec!["database".into(), "table".into(), "query".into()],
                rows: vec![vec![
                    "secret_db".into(),
                    "secret_tbl".into(),
                    "SELECT * FROM `secret_db`.`secret_tbl` WHERE email = 'alice@example.com' AND id = 42".into(),
                ]],
            }),
            sql: "SELECT * FROM `secret_db`.`secret_tbl` WHERE token = 'top-secret'".to_string(),
            remediation: "OPTIMIZE TABLE `secret_db`.`secret_tbl` PARTITION ID '202612'".to_string(),
            docs: "https://clickhouse.com/docs".to_string(),
        }
    }

    fn report_with(findings: Vec<HealthFinding>) -> HealthReport {
        let sev = findings
            .iter()
            .fold(Severity::Healthy, |acc, f| acc.worst(f.severity));
        let status = match sev {
            Severity::Critical => CheckStatus::Critical,
            Severity::Warning => CheckStatus::Warning,
            _ => CheckStatus::Ok,
        };
        HealthReport {
            window: ScanWindow {
                workload_hours: 24,
                rows_per_collector: 200,
            },
            checks: vec![RuleResult {
                rule_id: RULE_TOO_MANY_PARTS.to_string(),
                title: "Too many active parts".to_string(),
                category: HealthCategory::Storage,
                revision: 1,
                i18n_key: "clickhouse.health.too_many_parts".to_string(),
                status,
                severity: sev,
                summary: "test summary".to_string(),
                reason: None,
                findings: findings.clone(),
            }],
            findings,
        }
    }

    #[test]
    fn envelope_exports_json_markdown_and_html_with_redaction() {
        let report = report_with(vec![sample_finding(
            RULE_TOO_MANY_PARTS,
            "`secret_db`.`secret_tbl`[202612]",
            Severity::Critical,
        )]);
        let env = ReportEnvelope::new(
            report,
            Some("26.9.3".to_string()),
            Some("Self-hosted".to_string()),
            ReportScope {
                database: Some("secret_db".to_string()),
                cluster: None,
            },
        );
        let redact = RedactOptions {
            redact_sql_literals: true,
            redact_identifiers: true,
        };

        let json = env.to_json_pretty(&redact);
        assert!(json.contains("\"schema_version\": 1"));
        assert!(!json.contains("secret_db"), "{json}");
        assert!(!json.contains("secret_tbl"), "{json}");
        assert!(!json.contains("alice@example.com"), "{json}");
        assert!(!json.contains("top-secret"), "{json}");

        let md = env.to_markdown(&redact);
        assert!(md.contains("# ClickHouse Health Report"));
        assert!(!md.contains("secret_db"), "{md}");
        assert!(!md.contains("alice@example.com"), "{md}");

        let html = env.to_html(&redact);
        assert!(html.starts_with("<!DOCTYPE html>"));
        assert!(html.contains("<table"));
        assert!(!html.contains("secret_db"), "{html}");
        assert!(!html.contains("alice@example.com"), "{html}");
    }

    #[test]
    fn compare_reports_classifies_resolved_new_worsened_improved_unchanged() {
        let baseline = report_with(vec![
            sample_finding(RULE_TOO_MANY_PARTS, "t_resolved", Severity::Warning),
            sample_finding(RULE_TOO_MANY_PARTS, "t_worsened", Severity::Warning),
            sample_finding(RULE_TOO_MANY_PARTS, "t_improved", Severity::Critical),
            sample_finding(RULE_LOW_DISK_SPACE, "default", Severity::Warning),
        ]);
        let current = report_with(vec![
            sample_finding(RULE_TOO_MANY_PARTS, "t_new", Severity::Critical),
            sample_finding(RULE_TOO_MANY_PARTS, "t_worsened", Severity::Critical),
            sample_finding(RULE_TOO_MANY_PARTS, "t_improved", Severity::Warning),
            sample_finding(RULE_LOW_DISK_SPACE, "default", Severity::Warning),
        ]);

        let diff = compare_reports(&baseline, &current);
        assert_eq!(diff.resolved.len(), 1);
        assert_eq!(diff.resolved[0].target, "t_resolved");
        assert_eq!(diff.new_findings.len(), 1);
        assert_eq!(diff.new_findings[0].target, "t_new");
        assert_eq!(diff.worsened.len(), 1);
        assert_eq!(diff.worsened[0].current.target, "t_worsened");
        assert_eq!(diff.improved.len(), 1);
        assert_eq!(diff.improved[0].current.target, "t_improved");
        assert_eq!(diff.unchanged.len(), 1);
        assert_eq!(diff.unchanged[0].target, "default");
    }
}
