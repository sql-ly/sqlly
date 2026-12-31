//! Pure prompt builders for handing query-history context to the AI Ask lane.

use sqlly_ai::catalog::WrittenLanguage;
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
        engine: Option<DatabaseType>,
        sql: &str,
        values: &[&str],
        digest: &str,
    ) -> Self {
        let digest = sqlly_services::masking::without_values(digest, values);
        let rules =
            <crate::masking_rules::MaskingRules as crate::preferences::MaskingRulesFile>::load();
        Self(sqlly_services::masking::mask_quoted_values(
            engine, &rules, masking, sql, &digest,
        ))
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
    /// `engine` is the one that sent `message`, if that is known.
    pub fn new(
        masking: &MaskingOverrides,
        engine: Option<DatabaseType>,
        sql: &str,
        message: &str,
    ) -> Self {
        let rules =
            <crate::masking_rules::MaskingRules as crate::preferences::MaskingRulesFile>::load();
        Self(match engine {
            Some(engine) => {
                sqlly_services::masking::mask_error_values_on(engine, &rules, masking, sql, message)
            }
            None => sqlly_services::masking::mask_error_values(&rules, masking, sql, message),
        })
    }

    /// [`Self::new`] for a run on `engine`. A KQL query reads every column of
    /// its tables without the `*` that says so in SQL.
    pub fn on(
        engine: Option<DatabaseType>,
        masking: &MaskingOverrides,
        sql: &str,
        message: &str,
    ) -> Self {
        let is_kql = engine.map_or_else(|| !starts_like_sql(sql), DatabaseType::is_kql);
        if !is_kql {
            return Self::new(masking, engine, sql, message);
        }
        let engine = engine.unwrap_or(DatabaseType::Kusto);
        let rules =
            <crate::masking_rules::MaskingRules as crate::preferences::MaskingRulesFile>::load();
        Self(sqlly_services::masking::mask_error_values_on(
            engine, &rules, masking, sql, message,
        ))
    }
}

/// Without its engine, a text counts as SQL only if it opens like it: a name
/// alone is a whole KQL query.
fn starts_like_sql(text: &str) -> bool {
    const OPENS: [&str; 9] = [
        "select", "with", "insert", "update", "delete", "merge", "create", "alter", "exec",
    ];
    let text = text.trim_start();
    let word = text
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .next();
    let behind = word.map_or("", |word| &text[word.len()..]);
    // `update | take 5` reads a table of that name.
    word.is_some_and(|word| OPENS.iter().any(|own| own.eq_ignore_ascii_case(word)))
        && !behind.trim_start().is_empty()
        && !behind.trim_start().starts_with(['|', '(', ';'])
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
    let language = input
        .engine
        .map_or_else(Default::default, WrittenLanguage::of);
    let mut lines = vec![
        match language {
            WrittenLanguage::Sql => "Analyze this query run and suggest improvements. Explain likely causes of slowness or failure and propose a rewrite or index if warranted.".to_string(),
            WrittenLanguage::Kql => "Analyze this query run and suggest improvements. Explain likely causes of slowness or failure and propose a rewrite in KQL if warranted, never in SQL.".to_string(),
            WrittenLanguage::Dax => "Analyze this DAX query run on a semantic model and suggest improvements. Explain likely causes of slowness or failure and propose a rewrite in DAX if warranted, never in SQL. A model has no indexes.".to_string(),
        },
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
    lines.push(format!("```{}", language.fence()));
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

    /// The error of a statement that names no masked column can still quote a
    /// row or a key with one.
    #[test]
    fn an_error_that_quotes_a_key_goes_out_without_it() {
        let none = MaskingOverrides::default();
        let error = "Msg 2627, Level 14, State 1, Line 1\nViolation of UNIQUE KEY constraint 'UQ_people'. Cannot insert duplicate key in object 'dbo.people'. The duplicate key value is (078-05-1120).";
        let sql = "UPDATE people SET city = 'Oslo'";
        for engine in [Some(DatabaseType::SqlServer), None] {
            let told = MaskedText::new(&none, engine, sql, error);
            assert!(!told.contains("1120"), "{}", &*told);
            assert!(told.contains("UQ_people") && told.contains("dbo.people"));
        }
        let missing = "Msg 207, Level 16, State 1, Line 1\nInvalid column name 'ctiy'.";
        let told = MaskedText::new(&none, Some(DatabaseType::SqlServer), sql, missing);
        assert_eq!(&*told, missing);
    }

    /// What Explain Last Error and the prompt about a run say of an error.
    #[test]
    fn an_error_about_a_file_goes_out_without_its_values() {
        let none = MaskingOverrides::default();
        let duckdb = Some(DatabaseType::DuckDb);
        let line = "Conversion Error: CSV Error on Line: 2\nOriginal Line: 7,\"harmless\n\nharmless text\",ann@example.com\nError when converting column \"note\". Could not convert string \"harmless text\" to 'INTEGER'";
        let value = "Conversion Error: Could not convert string 'harmless text' to INT32";
        for sql in [
            "SELECT CAST(note AS INTEGER) FROM '/x/fp.csv'",
            "SELECT CAST(note AS INTEGER) FROM read_csv('/x/fp.csv')",
            // The file was read earlier in the script.
            "CREATE TEMP TABLE t AS SELECT * FROM '/x/fp.csv'; SELECT CAST(note AS INTEGER) FROM t",
        ] {
            for error in [line, value] {
                for engine in [duckdb, None] {
                    let told = MaskedText::new(&none, engine, sql, error);
                    let input = HistoryAnalysisInput {
                        engine,
                        error_text: Some(&told),
                        ..sample_input(sql)
                    };
                    let prompt = build_history_analysis_prompt(&input).to_string();
                    for text in [&*told, &*prompt] {
                        assert!(text.contains("Conversion Error"), "{sql}: {text}");
                        assert!(!text.contains("harmless"), "{engine:?} {sql}: {text}");
                        assert!(!text.contains("example.com"), "{engine:?} {sql}: {text}");
                    }
                }
            }
        }
        // A view of a file: the statement does not say so, the error does.
        let told = MaskedText::new(&none, duckdb, "SELECT note FROM v", line);
        assert!(
            !told.contains("harmless") && !told.contains("example.com"),
            "{}",
            &*told
        );
        for (engine, sql) in [
            (duckdb, "SELECT CAST(note AS INTEGER) FROM notes"),
            (
                Some(DatabaseType::Postgres),
                "SELECT CAST(note AS INTEGER) FROM x.csv",
            ),
        ] {
            assert_eq!(&*MaskedText::new(&none, engine, sql, value), value, "{sql}");
        }
    }

    /// No rule names what is in a file that DuckDB reads in place of a table.
    #[test]
    fn a_plan_of_a_file_goes_out_without_its_values() {
        let digest = "Filter: note='harmless text'";
        let none = MaskingOverrides::default();
        let duckdb = Some(DatabaseType::DuckDb);
        for (engine, sql, shown) in [
            (duckdb, "SELECT id FROM 'x.csv'", false),
            (duckdb, "SELECT id FROM x.csv", false),
            (duckdb, "SELECT id FROM read_csv('x.csv')", false),
            (duckdb, "SELECT id FROM notes", true),
            (Some(DatabaseType::Postgres), "SELECT id FROM x.csv", true),
            (None, "SELECT id FROM notes", false),
        ] {
            let told = AiPrompt::plan_digest(&none, engine, sql, &[], digest);
            assert_eq!(told.contains("harmless"), shown, "{engine:?} {sql}");
        }
    }

    /// Quoted values are hidden unless it is known what a statement reads.
    #[test]
    fn what_a_statement_may_read_goes_out_without_its_values() {
        let none = MaskingOverrides::default();
        let engine = Some(DatabaseType::Postgres);
        let row = "Failing row contains (7, harmless text)";
        let key = "Index Cond: note = 'harmless text', Key (note)=(harmless text)";
        for (sql, shown) in [
            ("SELECT id FROM people WHERE city = pick_fn(1)", false),
            ("TABLE people", false),
            ("SELECT p FROM people p", false),
            ("SELECT id FROM people WHERE city = 'Oslo'", true),
        ] {
            for digest in [row, key] {
                let told = AiPrompt::plan_digest(&none, engine, sql, &[], digest);
                assert_eq!(told.contains("harmless"), shown, "{sql}: {}", &*told);
            }
            let error = "invalid input syntax for type integer: \"harmless text\"";
            let told = MaskedText::new(&none, engine, sql, error);
            assert_eq!(told.contains("harmless"), shown, "{sql}: {}", &*told);
        }
    }

    /// `(a)=(b)` in a plan is a comparison, not a key.
    #[test]
    fn a_plan_keeps_its_comparisons() {
        let digest = "Hash Match: (a.id)=(b.id), then a Clustered Index Scan";
        let none = MaskingOverrides::default();
        let sql = "SELECT a.id FROM a JOIN b ON a.id = b.id";
        let told = AiPrompt::plan_digest(&none, Some(DatabaseType::SqlServer), sql, &[], digest);
        assert_eq!(&*told, digest);
    }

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
    fn an_error_of_a_kql_query_hides_what_the_query_does_not_say() {
        let masking = MaskingOverrides {
            include: vec![sqlly_core::MaskRule {
                pattern: "email".into(),
                scope: sqlly_core::RuleScope::ColumnName,
            }],
            exclude: Vec::new(),
        };
        let (kql, error) = ("users | where id > 1", "Cannot read 'ann@x.example'");
        for engine in [Some(DatabaseType::Kusto), None] {
            for kql in [kql, "OwnFunction(1)", "users", "update | take 5"] {
                let text = MaskedText::on(engine, &masking, kql, error);
                assert!(!text.contains("ann@"), "{engine:?} {kql}: {}", &*text);
            }
        }
        let sql = "SELECT id FROM users";
        let text = MaskedText::on(Some(DatabaseType::Postgres), &masking, sql, error);
        assert_eq!(&*text, error);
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
    fn a_run_on_a_semantic_model_is_described_as_dax() {
        let mut input = sample_input("EVALUATE FILTER('Sales', 'Sales'[City] = \"Oslo\")");
        input.engine = Some(DatabaseType::AnalysisServices);
        let prompt = build_history_analysis_prompt(&input);
        assert!(prompt.contains("```dax") && !prompt.contains("```sql"));
        assert!(prompt.contains("rewrite in DAX"), "{prompt}");
        // A string in DAX looks like a name in SQL, so nothing of it goes out.
        assert!(!prompt.contains("Oslo"), "{prompt}");
        input.sql = "T | where a == 'x'";
        input.engine = Some(DatabaseType::Kusto);
        assert!(build_history_analysis_prompt(&input).contains("```kql"));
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
