//! Anonymized MCP audit trace export, replay benchmarking, token estimation,
//! Markdown reporting, and CI regression threshold checks.
//!
//! Pure, deterministic, and `wasm32`-safe.

use crate::mcp::audit::{AuditOutcome, AuditRecord};
use chrono::Utc;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::sync::OnceLock;

/// Schema version emitted on [`ReplaySuite`] exports.
pub const REPLAY_SUITE_VERSION: u32 = 1;

/// Exported suite of anonymized, replayable MCP tool calls.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplaySuite {
    pub version: u32,
    pub exported_at: String,
    pub source_records: usize,
    pub cases: Vec<ReplayCase>,
}

/// A single anonymized MCP tool call suitable for deterministic replay in CI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplayCase {
    pub id: String,
    pub tool: String,
    pub connection: Option<String>,
    pub database: Option<String>,
    pub arguments: Value,
    pub expected_outcome: String,
    pub baseline_duration_ms: Option<u64>,
    pub tags: Vec<String>,
}

/// Result of executing one [`ReplayCase`] against a target database/server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplayCaseResult {
    pub id: String,
    pub tool: String,
    pub passed: bool,
    pub outcome: String,
    pub duration_ms: u64,
    pub response_bytes: usize,
    pub estimated_tokens: usize,
    pub baseline_duration_ms: Option<u64>,
    pub latency_delta_ms: Option<i64>,
    pub error: Option<String>,
}

/// Aggregate latency, token, and pass/fail metrics for a replay run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplaySummary {
    pub total_cases: usize,
    pub passed: usize,
    pub failed: usize,
    pub p50_ms: u64,
    pub p95_ms: u64,
    pub max_ms: u64,
    pub total_response_bytes: usize,
    pub total_estimated_tokens: usize,
    pub results: Vec<ReplayCaseResult>,
}

/// Export an anonymized, CI-replayable benchmark suite from MCP audit records.
///
/// - Filters to replayable read-only tool calls (skipping write/proposal tools
///   such as `propose_write`, `open_in_app`, and rate-limit refusal noise).
/// - Anonymizes connection names via `connection_alias_map` or deterministic
///   `conn_1`, `conn_2`, ... placeholders.
/// - Strips literals, comments, emails, and secret-like tokens from SQL text.
/// - Reconstructs clean JSON `arguments` for each tool.
pub fn export_anonymized_trace(
    records: &[AuditRecord],
    connection_alias_map: &BTreeMap<String, String>,
    max_cases: usize,
) -> ReplaySuite {
    let mut cases = Vec::new();
    let mut auto_aliases: BTreeMap<String, String> = BTreeMap::new();
    let reserved_aliases: BTreeSet<&str> =
        connection_alias_map.values().map(String::as_str).collect();
    let mut next_conn_index: usize = 1;

    for record in records {
        if cases.len() >= max_cases {
            break;
        }

        let Some(expected_outcome) = replayable_outcome(record) else {
            continue;
        };

        let connection = anonymize_connection(
            record,
            connection_alias_map,
            &reserved_aliases,
            &mut auto_aliases,
            &mut next_conn_index,
        );

        let database = record
            .database
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);

        let sanitized_sql = record
            .sql_redacted
            .as_deref()
            .map(sanitize_sql)
            .filter(|s| !s.is_empty());

        let arguments = build_tool_arguments(
            &record.tool,
            connection.as_deref(),
            database.as_deref(),
            sanitized_sql.as_deref(),
        );

        let tags = build_case_tags(&record.tool, expected_outcome, sanitized_sql.is_some());

        let id = format!("case_{:04}", cases.len() + 1);
        cases.push(ReplayCase {
            id,
            tool: record.tool.clone(),
            connection,
            database,
            arguments,
            expected_outcome: expected_outcome.to_string(),
            baseline_duration_ms: record.duration_ms,
            tags,
        });
    }

    ReplaySuite {
        version: REPLAY_SUITE_VERSION,
        exported_at: Utc::now().to_rfc3339(),
        source_records: records.len(),
        cases,
    }
}

/// Estimate LLM token count deterministically using `ceil(chars / 4)`.
pub fn estimate_tokens(text: &str) -> usize {
    text.chars().count().div_ceil(4)
}

/// Compute aggregate pass/fail counts, exact nearest-rank latency percentiles
/// (`p50_ms`, `p95_ms`, `max_ms`), response byte totals, and token totals.
pub fn summarize_replay(results: Vec<ReplayCaseResult>) -> ReplaySummary {
    let total_cases = results.len();
    let passed = results.iter().filter(|r| r.passed).count();
    let failed = total_cases.saturating_sub(passed);
    let total_response_bytes = results.iter().map(|r| r.response_bytes).sum();
    let total_estimated_tokens = results.iter().map(|r| r.estimated_tokens).sum();

    let mut durations: Vec<u64> = results.iter().map(|r| r.duration_ms).collect();
    durations.sort_unstable();

    let (p50_ms, p95_ms, max_ms) = if durations.is_empty() {
        (0, 0, 0)
    } else {
        (
            percentile_sorted(&durations, 50),
            percentile_sorted(&durations, 95),
            *durations.last().unwrap_or(&0),
        )
    };

    ReplaySummary {
        total_cases,
        passed,
        failed,
        p50_ms,
        p95_ms,
        max_ms,
        total_response_bytes,
        total_estimated_tokens,
        results,
    }
}

/// Format a [`ReplaySummary`] as a human-readable Markdown report.
pub fn format_replay_report_markdown(summary: &ReplaySummary) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "# MCP Replay & Benchmark Report\n");

    let pass_rate = if summary.total_cases == 0 {
        100.0
    } else {
        (summary.passed as f64 / summary.total_cases as f64) * 100.0
    };

    let _ = writeln!(
        out,
        "- **Cases:** {} total ({} passed, {} failed, {:.1}% pass rate)",
        summary.total_cases, summary.passed, summary.failed, pass_rate
    );
    let _ = writeln!(
        out,
        "- **Latency:** p50 {} ms | p95 {} ms | max {} ms",
        summary.p50_ms, summary.p95_ms, summary.max_ms
    );
    let _ = writeln!(
        out,
        "- **Payload:** {} bytes (~{} tokens)",
        summary.total_response_bytes, summary.total_estimated_tokens
    );

    if !summary.results.is_empty() {
        let _ = writeln!(out, "\n## Case Results\n");
        let _ = writeln!(
            out,
            "| Case | Tool | Status | Outcome | Duration (ms) | Delta (ms) | Bytes | Est. Tokens |"
        );
        let _ = writeln!(out, "| --- | --- | --- | --- | ---: | ---: | ---: | ---: |");
        for item in &summary.results {
            let status = if item.passed { "PASS" } else { "FAIL" };
            let delta = match item.latency_delta_ms {
                Some(d) if d > 0 => format!("+{d}"),
                Some(d) => format!("{d}"),
                None => "—".to_string(),
            };
            let _ = writeln!(
                out,
                "| {} | {} | {} | {} | {} | {} | {} | {} |",
                escape_md_cell(&item.id),
                escape_md_cell(&item.tool),
                status,
                escape_md_cell(&item.outcome),
                item.duration_ms,
                delta,
                item.response_bytes,
                item.estimated_tokens,
            );
        }
    }

    let failures: Vec<&ReplayCaseResult> = summary.results.iter().filter(|r| !r.passed).collect();
    if !failures.is_empty() {
        let _ = writeln!(out, "\n## Failures\n");
        for item in failures {
            let detail = item
                .error
                .as_deref()
                .unwrap_or("case did not match expected outcome");
            let _ = writeln!(
                out,
                "- `{}` (`{}` / {}): {}",
                item.id, item.tool, item.outcome, detail
            );
        }
    }

    out
}

/// Check a [`ReplaySummary`] against CI regression thresholds.
///
/// Returns `Ok(())` when every configured threshold is satisfied, or `Err(violations)`
/// listing every exceeded threshold.
pub fn check_regression_thresholds(
    summary: &ReplaySummary,
    max_p95_ms: Option<u64>,
    max_failures: usize,
) -> Result<(), Vec<String>> {
    let mut violations = Vec::new();

    if summary.failed > max_failures {
        violations.push(format!(
            "replay failures {} exceeded max_failures threshold {}",
            summary.failed, max_failures
        ));
    }

    if let Some(limit_ms) = max_p95_ms
        && summary.p95_ms > limit_ms
    {
        violations.push(format!(
            "p95 latency {}ms exceeded max_p95_ms threshold {}ms",
            summary.p95_ms, limit_ms
        ));
    }

    if violations.is_empty() {
        Ok(())
    } else {
        Err(violations)
    }
}

fn replayable_outcome(record: &AuditRecord) -> Option<&'static str> {
    if !is_replayable_read_only_tool(&record.tool) {
        return None;
    }
    if record.proposal_id.is_some() || record.approval.is_some() {
        return None;
    }
    match &record.outcome {
        AuditOutcome::Ok => Some("ok"),
        AuditOutcome::Refused(reason) => {
            if is_noise_refusal(reason) {
                None
            } else {
                Some("refused")
            }
        }
        AuditOutcome::Error(_) => Some("error"),
    }
}

fn is_replayable_read_only_tool(tool: &str) -> bool {
    let normalized = tool.trim().to_ascii_lowercase();
    if normalized.is_empty() {
        return false;
    }
    if matches!(
        normalized.as_str(),
        "propose_write"
            | "open_in_app"
            | "approve_proposal"
            | "reject_proposal"
            | "execute_proposal"
            | "break_glass"
            | "request_break_glass"
    ) {
        return false;
    }
    if normalized.starts_with("propose_")
        || normalized.starts_with("write_")
        || normalized.starts_with("execute_write")
    {
        return false;
    }
    true
}

fn is_noise_refusal(reason: &str) -> bool {
    let lower = reason.to_ascii_lowercase();
    lower.contains("rate limit")
        || lower.contains("rate_limit")
        || lower.contains("too many requests")
        || lower.contains("throttl")
        || lower.contains("quota exceeded")
}

fn anonymize_connection(
    record: &AuditRecord,
    alias_map: &BTreeMap<String, String>,
    reserved_aliases: &BTreeSet<&str>,
    auto_aliases: &mut BTreeMap<String, String>,
    next_conn_index: &mut usize,
) -> Option<String> {
    let raw_key = record
        .connection_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| record.connection_id.map(|id| id.to_string()))?;

    if let Some(mapped) = alias_map.get(&raw_key) {
        return Some(mapped.clone());
    }
    if let Some(existing) = auto_aliases.get(&raw_key) {
        return Some(existing.clone());
    }

    loop {
        let candidate = format!("conn_{}", *next_conn_index);
        *next_conn_index += 1;
        if !reserved_aliases.contains(candidate.as_str()) {
            auto_aliases.insert(raw_key, candidate.clone());
            return Some(candidate);
        }
    }
}

fn build_tool_arguments(
    tool: &str,
    connection: Option<&str>,
    database: Option<&str>,
    sanitized_sql: Option<&str>,
) -> Value {
    let mut args = Map::new();
    if tool != "list_connections" {
        if let Some(conn) = connection {
            args.insert("connection".to_string(), Value::String(conn.to_string()));
        }
        if tool != "list_databases"
            && let Some(db) = database
        {
            args.insert("database".to_string(), Value::String(db.to_string()));
        }
    }
    if let Some(sql) = sanitized_sql {
        args.insert("sql".to_string(), Value::String(sql.to_string()));
    }
    Value::Object(args)
}

fn build_case_tags(tool: &str, outcome: &str, has_sql: bool) -> Vec<String> {
    let mut tags = Vec::new();
    let category = if tool.starts_with("resource:")
        || matches!(
            tool,
            "list_connections"
                | "list_databases"
                | "list_schemas"
                | "list_tables"
                | "describe_table"
                | "inspect_indexes"
                | "get_object_ddl"
                | "get_sample_rows"
        ) {
        "metadata"
    } else if matches!(
        tool,
        "explain_query"
            | "explain"
            | "analyze_query"
            | "profile_table"
            | "impact_analysis"
            | "ddl_impact"
            | "plan_advisor"
            | "lineage"
    ) {
        "analysis"
    } else {
        "query"
    };
    tags.push(category.to_string());
    tags.push(outcome.to_string());
    if has_sql {
        tags.push("has_sql".to_string());
    }
    tags
}

/// Strip comments, string/hex/numeric literals, email addresses, and common
/// secret tokens from a SQL preview so exported traces contain no sensitive data.
fn sanitize_sql(input: &str) -> String {
    let stripped = strip_sql_comments_and_literals(input);
    let redacted = redact_secrets_and_emails(&stripped);
    collapse_whitespace(&redacted)
}

fn strip_sql_comments_and_literals(input: &str) -> String {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0;

    while i < len {
        // Line comment: -- ...
        if bytes[i] == b'-' && i + 1 < len && bytes[i + 1] == b'-' {
            out.push(' ');
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }

        // Block comment: /* ... */
        if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            out.push(' ');
            i += 2;
            while i + 1 < len && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(len);
            continue;
        }

        // Single-quoted string literal (handles '' and \' escapes)
        if bytes[i] == b'\'' {
            out.push_str("'?'");
            i += 1;
            while i < len {
                if bytes[i] == b'\\' && i + 1 < len {
                    i += 2;
                    continue;
                }
                if bytes[i] == b'\'' {
                    i += 1;
                    if i < len && bytes[i] == b'\'' {
                        i += 1;
                        continue;
                    }
                    break;
                }
                i += 1;
            }
            continue;
        }

        // Hex literal: 0x... (when not part of an identifier)
        let prev_is_ident = out
            .bytes()
            .last()
            .is_some_and(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'$');
        if !prev_is_ident
            && bytes[i] == b'0'
            && i + 2 < len
            && (bytes[i + 1] == b'x' || bytes[i + 1] == b'X')
            && bytes[i + 2].is_ascii_hexdigit()
        {
            let mut j = i + 2;
            while j < len && bytes[j].is_ascii_hexdigit() {
                j += 1;
            }
            let next_is_ident = j < len && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_');
            if !next_is_ident {
                out.push('?');
                i = j;
                continue;
            }
        }

        // Numeric literal (integer or decimal, not embedded in an identifier)
        if !prev_is_ident && bytes[i].is_ascii_digit() {
            let mut j = i + 1;
            while j < len && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if j < len && bytes[j] == b'.' && j + 1 < len && bytes[j + 1].is_ascii_digit() {
                j += 1;
                while j < len && bytes[j].is_ascii_digit() {
                    j += 1;
                }
            }
            let next_is_ident = j < len && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_');
            if !next_is_ident {
                out.push('?');
                i = j;
                continue;
            }
        }

        // Preserve UTF-8 character safely
        let ch = input[i..].chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

fn redact_secrets_and_emails(input: &str) -> String {
    static EMAIL_RE: OnceLock<Regex> = OnceLock::new();
    static SECRET_KV_RE: OnceLock<Regex> = OnceLock::new();
    static BEARER_RE: OnceLock<Regex> = OnceLock::new();
    static TOKEN_PREFIX_RE: OnceLock<Regex> = OnceLock::new();

    let email_re = EMAIL_RE.get_or_init(|| {
        Regex::new(r"[A-Za-z0-9._%+\-]+@[A-Za-z0-9.\-]+\.[A-Za-z]{2,}").expect("valid email regex")
    });
    let secret_kv_re = SECRET_KV_RE.get_or_init(|| {
        Regex::new(r"(?i)\b(password|passwd|pwd|secret|token|api_key|apikey|access_key)\s*([:=])\s*[^\s,;)]+")
            .expect("valid secret kv regex")
    });
    let bearer_re = BEARER_RE.get_or_init(|| {
        Regex::new(r"(?i)\bBearer\s+[A-Za-z0-9._\-+/=]+").expect("valid bearer regex")
    });
    let token_prefix_re = TOKEN_PREFIX_RE.get_or_init(|| {
        Regex::new(r"\b(?:sk-[A-Za-z0-9_\-]{8,}|ghp_[A-Za-z0-9]{12,}|AKIA[0-9A-Z]{16}|eyJ[A-Za-z0-9_\-]+\.[A-Za-z0-9_\-]+\.[A-Za-z0-9_\-]+)\b")
            .expect("valid token prefix regex")
    });

    let step1 = secret_kv_re.replace_all(input, "$1$2<redacted>");
    let step2 = bearer_re.replace_all(&step1, "Bearer <redacted>");
    let step3 = token_prefix_re.replace_all(&step2, "<redacted>");
    email_re
        .replace_all(&step3, "<redacted_email>")
        .into_owned()
}

fn collapse_whitespace(input: &str) -> String {
    input.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn percentile_sorted(sorted: &[u64], pct: usize) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let rank = (pct * sorted.len()).div_ceil(100);
    let idx = rank.saturating_sub(1).min(sorted.len() - 1);
    sorted[idx]
}

fn escape_md_cell(text: &str) -> String {
    text.replace('|', "\\|").replace(['\r', '\n'], " ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::audit::AuditApproval;
    use uuid::Uuid;

    fn make_record(
        tool: &str,
        connection_name: Option<&str>,
        database: Option<&str>,
        sql: Option<&str>,
        duration_ms: Option<u64>,
        outcome: AuditOutcome,
    ) -> AuditRecord {
        AuditRecord {
            ts: Utc::now(),
            tool: tool.to_string(),
            connection_id: None,
            connection_name: connection_name.map(ToOwned::to_owned),
            database: database.map(ToOwned::to_owned),
            sql_hash: None,
            sql_redacted: sql.map(ToOwned::to_owned),
            duration_ms,
            rows: Some(10),
            outcome,
            proposal_id: None,
            approval: None,
            note: None,
            agent: None,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn make_result(
        id: &str,
        tool: &str,
        passed: bool,
        duration_ms: u64,
        response_bytes: usize,
        estimated_tokens: usize,
        baseline_duration_ms: Option<u64>,
        error: Option<&str>,
    ) -> ReplayCaseResult {
        let latency_delta_ms = baseline_duration_ms.map(|b| duration_ms as i64 - b as i64);
        ReplayCaseResult {
            id: id.to_string(),
            tool: tool.to_string(),
            passed,
            outcome: if passed { "ok" } else { "error" }.to_string(),
            duration_ms,
            response_bytes,
            estimated_tokens,
            baseline_duration_ms,
            latency_delta_ms,
            error: error.map(ToOwned::to_owned),
        }
    }

    #[test]
    fn export_filters_non_replayable_tools_and_rate_limit_noise() {
        let mut proposal_rec = make_record(
            "run_query",
            Some("prod"),
            Some("app"),
            Some("SELECT 1"),
            Some(5),
            AuditOutcome::Ok,
        );
        proposal_rec.proposal_id = Some(Uuid::new_v4());
        proposal_rec.approval = Some(AuditApproval::Pending);

        let records = vec![
            make_record(
                "list_connections",
                None,
                None,
                None,
                Some(2),
                AuditOutcome::Ok,
            ),
            make_record(
                "propose_write",
                Some("prod"),
                Some("app"),
                Some("DELETE FROM users"),
                Some(4),
                AuditOutcome::Ok,
            ),
            make_record(
                "open_in_app",
                Some("prod"),
                Some("app"),
                Some("SELECT * FROM orders"),
                Some(1),
                AuditOutcome::Ok,
            ),
            make_record(
                "run_query",
                Some("prod"),
                Some("app"),
                Some("SELECT * FROM orders"),
                Some(3),
                AuditOutcome::Refused("rate limit exceeded".into()),
            ),
            make_record(
                "run_query",
                Some("prod"),
                Some("app"),
                Some("SELECT * FROM secret_table"),
                Some(6),
                AuditOutcome::Refused("table denied by policy".into()),
            ),
            proposal_rec,
        ];

        let suite = export_anonymized_trace(&records, &BTreeMap::new(), 100);
        assert_eq!(suite.version, REPLAY_SUITE_VERSION);
        assert_eq!(suite.source_records, records.len());
        assert_eq!(suite.cases.len(), 2);

        assert_eq!(suite.cases[0].id, "case_0001");
        assert_eq!(suite.cases[0].tool, "list_connections");
        assert_eq!(suite.cases[0].expected_outcome, "ok");
        assert_eq!(suite.cases[0].connection, None);

        assert_eq!(suite.cases[1].id, "case_0002");
        assert_eq!(suite.cases[1].tool, "run_query");
        assert_eq!(suite.cases[1].expected_outcome, "refused");
        assert_eq!(suite.cases[1].connection.as_deref(), Some("conn_1"));
    }

    #[test]
    fn export_anonymizes_connections_deterministically_and_honors_alias_map() {
        let mut alias_map = BTreeMap::new();
        alias_map.insert("prod-primary".to_string(), "ci_postgres".to_string());
        alias_map.insert("reserved".to_string(), "conn_1".to_string());

        let records = vec![
            make_record(
                "list_tables",
                Some("prod-primary"),
                Some("app"),
                None,
                Some(10),
                AuditOutcome::Ok,
            ),
            make_record(
                "list_tables",
                Some("analytics-eu"),
                Some("warehouse"),
                None,
                Some(12),
                AuditOutcome::Ok,
            ),
            make_record(
                "describe_table",
                Some("analytics-eu"),
                Some("warehouse"),
                None,
                Some(8),
                AuditOutcome::Ok,
            ),
            make_record(
                "list_tables",
                Some("staging-db"),
                Some("app"),
                None,
                Some(9),
                AuditOutcome::Ok,
            ),
        ];

        let suite = export_anonymized_trace(&records, &alias_map, 10);
        assert_eq!(suite.cases.len(), 4);
        assert_eq!(suite.cases[0].connection.as_deref(), Some("ci_postgres"));
        // conn_1 is reserved by alias_map values, so first auto-alias skips to conn_2.
        assert_eq!(suite.cases[1].connection.as_deref(), Some("conn_2"));
        assert_eq!(suite.cases[2].connection.as_deref(), Some("conn_2"));
        assert_eq!(suite.cases[3].connection.as_deref(), Some("conn_3"));

        // Verify reconstructed arguments reflect anonymized connection.
        assert_eq!(suite.cases[0].arguments["connection"], "ci_postgres");
        assert_eq!(suite.cases[0].arguments["database"], "app");
        assert_eq!(suite.cases[1].arguments["connection"], "conn_2");
    }

    #[test]
    fn export_sanitizes_sql_literals_comments_emails_and_secrets() {
        // Put together here so the made-up token does not trip secret scanners.
        let sql = format!(
            "SELECT id, col2 FROM users -- contact alice@example.com\n\
                   WHERE email = 'bob@corp.io' AND age > 42 AND balance = 19.95 \
                   AND hash = 0xDEADBEEF /* password=supersecret */ \
                   AND note = 'it''s private' AND token=sk-{}",
            "abc1234567890"
        );
        let records = vec![make_record(
            "run_query",
            Some("prod"),
            Some("main"),
            Some(&sql),
            Some(15),
            AuditOutcome::Ok,
        )];

        let suite = export_anonymized_trace(&records, &BTreeMap::new(), 10);
        assert_eq!(suite.cases.len(), 1);
        let sanitized = suite.cases[0].arguments["sql"].as_str().unwrap();

        assert!(!sanitized.contains("alice@example.com"));
        assert!(!sanitized.contains("bob@corp.io"));
        assert!(!sanitized.contains("42"));
        assert!(!sanitized.contains("19.95"));
        assert!(!sanitized.contains("0xDEADBEEF"));
        assert!(!sanitized.contains("supersecret"));
        assert!(!sanitized.contains("private"));
        assert!(!sanitized.contains("sk-abc1234567890"));

        // Identifiers with digits are preserved.
        assert!(sanitized.contains("col2"));
        assert!(sanitized.contains("email = '?'"));
        assert!(sanitized.contains("age > ?"));
        assert!(sanitized.contains("balance = ?"));
        assert!(sanitized.contains("hash = ?"));
        assert!(sanitized.contains("token=<redacted>"));
    }

    #[test]
    fn export_respects_max_cases_cap() {
        let records: Vec<AuditRecord> = (0..10)
            .map(|i| {
                make_record(
                    "list_tables",
                    Some("dev"),
                    Some("db"),
                    None,
                    Some(i),
                    AuditOutcome::Ok,
                )
            })
            .collect();

        let suite = export_anonymized_trace(&records, &BTreeMap::new(), 3);
        assert_eq!(suite.source_records, 10);
        assert_eq!(suite.cases.len(), 3);
        assert_eq!(suite.cases[2].id, "case_0003");

        let empty = export_anonymized_trace(&records, &BTreeMap::new(), 0);
        assert!(empty.cases.is_empty());
    }

    #[test]
    fn estimate_tokens_rounds_up_chars_div_4() {
        assert_eq!(estimate_tokens(""), 0);
        assert_eq!(estimate_tokens("a"), 1);
        assert_eq!(estimate_tokens("abcd"), 1);
        assert_eq!(estimate_tokens("abcde"), 2);
        assert_eq!(estimate_tokens("12345678"), 2);
        assert_eq!(estimate_tokens("123456789"), 3);
        // Unicode scalar values count as chars, not UTF-8 bytes.
        assert_eq!(estimate_tokens("αβγδ"), 1);
        assert_eq!(estimate_tokens("αβγδε"), 2);
    }

    #[test]
    fn summarize_replay_computes_exact_percentiles_and_totals() {
        let results: Vec<ReplayCaseResult> = (1..=20)
            .map(|i| {
                make_result(
                    &format!("case_{i:04}"),
                    "run_query",
                    i != 20,
                    i * 10,
                    100,
                    25,
                    Some(i * 10 - 5),
                    if i == 20 { Some("timeout") } else { None },
                )
            })
            .collect();

        let summary = summarize_replay(results);
        assert_eq!(summary.total_cases, 20);
        assert_eq!(summary.passed, 19);
        assert_eq!(summary.failed, 1);
        // 20 sorted values: 10, 20, ..., 200.
        // p50 -> rank 10 -> 100ms; p95 -> rank 19 -> 190ms; max -> 200ms.
        assert_eq!(summary.p50_ms, 100);
        assert_eq!(summary.p95_ms, 190);
        assert_eq!(summary.max_ms, 200);
        assert_eq!(summary.total_response_bytes, 2_000);
        assert_eq!(summary.total_estimated_tokens, 500);
    }

    #[test]
    fn summarize_replay_handles_empty_results() {
        let summary = summarize_replay(Vec::new());
        assert_eq!(summary.total_cases, 0);
        assert_eq!(summary.passed, 0);
        assert_eq!(summary.failed, 0);
        assert_eq!(summary.p50_ms, 0);
        assert_eq!(summary.p95_ms, 0);
        assert_eq!(summary.max_ms, 0);
        assert_eq!(summary.total_response_bytes, 0);
        assert_eq!(summary.total_estimated_tokens, 0);
    }

    #[test]
    fn regression_threshold_checks_pass_and_report_all_violations() {
        let summary = summarize_replay(vec![
            make_result("case_0001", "run_query", true, 50, 200, 50, Some(40), None),
            make_result(
                "case_0002",
                "run_query",
                false,
                250,
                100,
                25,
                Some(80),
                Some("mismatch"),
            ),
        ]);

        assert_eq!(check_regression_thresholds(&summary, Some(300), 1), Ok(()));
        assert_eq!(check_regression_thresholds(&summary, None, 1), Ok(()));

        let err = check_regression_thresholds(&summary, Some(200), 0).unwrap_err();
        assert_eq!(err.len(), 2);
        assert!(err[0].contains("failures"));
        assert!(err[1].contains("p95 latency"));
    }

    #[test]
    fn markdown_report_includes_metrics_table_and_failures() {
        let summary = summarize_replay(vec![
            make_result(
                "case_0001",
                "list_tables",
                true,
                12,
                512,
                128,
                Some(10),
                None,
            ),
            make_result(
                "case_0002",
                "run_query",
                false,
                45,
                64,
                16,
                Some(50),
                Some("syntax error"),
            ),
        ]);

        let md = format_replay_report_markdown(&summary).replace("\r\n", "\n");
        assert!(md.contains("# MCP Replay & Benchmark Report"));
        assert!(md.contains("2 total (1 passed, 1 failed, 50.0% pass rate)"));
        assert!(md.contains("| case_0001 | list_tables | PASS | ok | 12 | +2 | 512 | 128 |"));
        assert!(md.contains("| case_0002 | run_query | FAIL | error | 45 | -5 | 64 | 16 |"));
        assert!(md.contains("## Failures"));
        assert!(md.contains("syntax error"));
    }

    #[test]
    fn suite_and_summary_round_trip_json() {
        let records = vec![make_record(
            "run_query",
            Some("local"),
            Some("app"),
            Some("SELECT * FROM items WHERE id = 7"),
            Some(14),
            AuditOutcome::Ok,
        )];
        let suite = export_anonymized_trace(&records, &BTreeMap::new(), 5);
        let suite_json = serde_json::to_string_pretty(&suite).unwrap();
        let suite_parsed: ReplaySuite = serde_json::from_str(&suite_json).unwrap();
        assert_eq!(suite_parsed, suite);

        let summary = summarize_replay(vec![make_result(
            "case_0001",
            "run_query",
            true,
            15,
            300,
            75,
            Some(14),
            None,
        )]);
        let summary_json = serde_json::to_string_pretty(&summary).unwrap();
        let summary_parsed: ReplaySummary = serde_json::from_str(&summary_json).unwrap();
        assert_eq!(summary_parsed, summary);
    }
}
