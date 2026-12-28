//! Pure prompt builders for handing query-history context to the AI Ask lane.

use sqlly_core::{DatabaseType, MaskingOverrides, statement_outline};

/// A prompt the app wrote for the AI drawer. Only this module makes one, so a
/// caller cannot hand the drawer text that still has masked values in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AiPrompt(String);

impl AiPrompt {
    /// A question about SQL the user selected in the editor, sent as it is.
    pub fn about_selection(question: String) -> Self {
        Self(question)
    }

    /// `digest` of a plan of the statements `sql`, without the masked values
    /// it may quote. `values` are the parameter values the plan recorded: they
    /// can come from any column, so none of them is kept.
    pub fn plan_digest(
        masking: &MaskingOverrides,
        sql: &str,
        values: &[&str],
        digest: &str,
    ) -> Self {
        let digest = sqlly_services::masking::without_values(digest, values);
        Self(MaskedText::new(masking, sql, &digest).0)
    }

    /// The same prompt without `values`.
    pub fn without_values(self, values: &[&str]) -> Self {
        Self(sqlly_services::masking::without_values(&self.0, values))
    }
}

impl std::fmt::Display for AiPrompt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::ops::Deref for AiPrompt {
    type Target = str;

    fn deref(&self) -> &str {
        &self.0
    }
}

/// What a database said about running `sql`, without the masked values it may
/// quote: the only form of an error that a prompt accepts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaskedText(String);

impl MaskedText {
    pub fn new(masking: &MaskingOverrides, sql: &str, message: &str) -> Self {
        let rules =
            <crate::masking_rules::MaskingRules as crate::preferences::MaskingRulesFile>::load();
        Self(sqlly_services::masking::mask_error_values(
            &rules, masking, sql, message,
        ))
    }
}

impl std::ops::Deref for MaskedText {
    type Target = str;

    fn deref(&self) -> &str {
        &self.0
    }
}

pub struct HistoryAnalysisInput<'a> {
    pub sql: &'a str,
    /// `None` when not known; the statement is then left out.
    pub engine: Option<DatabaseType>,
    pub server: &'a str,
    pub database: Option<&'a str>,
    pub timestamp: &'a str,
    pub duration_ms: Option<u64>,
    pub outcome: &'a str,
    pub rows_affected: Option<u64>,
    pub error_text: Option<&'a MaskedText>,
    pub plan_digest: Option<&'a AiPrompt>,
}

pub const MAX_SQL_CHARS: usize = 4_000;

pub fn build_history_analysis_prompt(input: &HistoryAnalysisInput<'_>) -> AiPrompt {
    let redacted = statement_outline(input.sql, input.engine).unwrap_or_else(|| {
        "-- Not included: its values could not be removed with certainty.".to_string()
    });
    let (sql_body, truncated) = truncate_sql(&redacted);
    let mut lines = vec![
        "Analyze this query run and suggest improvements. Explain likely causes of slowness or failure and propose a rewrite or index if warranted.".to_string(),
        String::new(),
        format!("Server: {}", input.server),
    ];
    if let Some(database) = input.database.filter(|db| !db.is_empty()) {
        lines.push(format!("Database: {database}"));
    }
    lines.push(format!("Ran at: {}", input.timestamp));
    if let Some(ms) = input.duration_ms {
        lines.push(format!("Elapsed: {ms} ms"));
    }
    lines.push(format!("Outcome: {}", input.outcome));
    if let Some(rows) = input.rows_affected {
        lines.push(format!("Rows affected: {rows}"));
    }
    if let Some(error) = input.error_text.filter(|text| !text.is_empty()) {
        lines.push(String::new());
        lines.push(format!("Error: {}", &**error));
    }
    if let Some(digest) = input.plan_digest.filter(|text| !text.is_empty()) {
        lines.push(String::new());
        lines.push("Execution plan digest:".to_string());
        lines.push(digest.to_string());
    }
    lines.push(String::new());
    lines.push("```sql".to_string());
    lines.push(sql_body);
    if truncated {
        lines.push("(truncated)".to_string());
    }
    lines.push("```".to_string());
    AiPrompt(lines.join("\n"))
}

pub fn build_history_range_prompt(entries: &[HistoryAnalysisInput<'_>]) -> AiPrompt {
    let total = entries.len();
    let shown = entries.len().min(10);
    let mut lines = vec![
        "Analyze these recent query runs together: spot repeated slow patterns, shared tables, and failures.".to_string(),
        String::new(),
    ];
    for (index, entry) in entries.iter().take(10).enumerate() {
        lines.push(format!("## Run {}", index + 1));
        lines.push(build_history_analysis_prompt(entry).0);
        lines.push(String::new());
    }
    if total > shown {
        lines.push(format!("({total} runs total; showing first {shown})"));
    }
    AiPrompt(lines.join("\n"))
}

fn truncate_sql(sql: &str) -> (String, bool) {
    let char_count = sql.chars().count();
    if char_count <= MAX_SQL_CHARS {
        return (sql.to_string(), false);
    }
    let truncated: String = sql.chars().take(MAX_SQL_CHARS).collect();
    (truncated, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_input(sql: &str) -> HistoryAnalysisInput<'_> {
        HistoryAnalysisInput {
            sql,
            engine: Some(DatabaseType::Postgres),
            server: "localhost",
            database: Some("app"),
            timestamp: "2026-08-30T12:00:00Z",
            duration_ms: Some(42),
            outcome: "failed",
            rows_affected: Some(7),
            error_text: None,
            plan_digest: None,
        }
    }

    #[test]
    fn prompt_redacts_literals_and_bounds_sql() {
        let prompt =
            build_history_analysis_prompt(&sample_input("SELECT * FROM t WHERE x = 'secret'"));
        assert!(!prompt.contains("'secret'"));
        assert!(prompt.contains("redacted"));
        let long_sql = "SELECT ".to_string() + &"x".repeat(10_000);
        let long_prompt = build_history_analysis_prompt(&HistoryAnalysisInput {
            sql: &long_sql,
            engine: Some(DatabaseType::Postgres),
            server: "srv",
            database: None,
            timestamp: "t",
            duration_ms: None,
            outcome: "unknown",
            rows_affected: None,
            error_text: None,
            plan_digest: None,
        });
        assert!(long_prompt.contains("(truncated)"));
    }

    #[test]
    fn a_run_is_described_without_the_values_of_its_statement() {
        let sql = "SELECT total FROM orders WHERE card = 4711 AND name = $$ann$$";
        let mut input = sample_input(sql);
        for prompt in [
            build_history_analysis_prompt(&input),
            build_history_range_prompt(&[sample_input(sql)]),
        ] {
            assert!(prompt.contains("SELECT total FROM orders WHERE card ="));
            assert!(
                !prompt.contains("4711") && !prompt.contains("ann"),
                "{prompt}"
            );
        }
        input.engine = None;
        let prompt = build_history_analysis_prompt(&input);
        assert!(!prompt.contains("orders"), "{prompt}");
    }

    #[test]
    fn prompt_omits_missing_metadata() {
        let prompt = build_history_analysis_prompt(&HistoryAnalysisInput {
            sql: "SELECT 1",
            engine: Some(DatabaseType::Postgres),
            server: "srv",
            database: None,
            timestamp: "t",
            duration_ms: None,
            outcome: "succeeded",
            rows_affected: None,
            error_text: None,
            plan_digest: None,
        });
        assert!(!prompt.contains("Database:"));
        assert!(!prompt.contains("Elapsed:"));
        assert!(!prompt.contains("Rows affected:"));
    }

    #[test]
    fn range_prompt_caps_at_ten_entries() {
        let sqls: Vec<String> = (0..12).map(|i| format!("SELECT {i}")).collect();
        let entries: Vec<_> = sqls
            .iter()
            .map(|sql| HistoryAnalysisInput {
                sql,
                engine: Some(DatabaseType::Postgres),
                server: "srv",
                database: None,
                timestamp: "t",
                duration_ms: None,
                outcome: "unknown",
                rows_affected: None,
                error_text: None,
                plan_digest: None,
            })
            .collect();
        let prompt = build_history_range_prompt(&entries);
        assert_eq!(prompt.matches("## Run ").count(), 10);
        assert!(prompt.contains("(12 runs total; showing first 10)"));
    }
}
