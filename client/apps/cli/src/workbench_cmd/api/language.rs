//! Completion, checks and formatting: the language server's engine, answering
//! over HTTP. Positions are the editor's: lines from 0, UTF-16 columns from 0.

use std::path::Path;

use serde_json::{Value, json};
use sqlly_core::DatabaseType;
use sqlly_intel::intellisense::CompletionCatalog;
use sqlly_intel::style_rules::{
    Effective, FormatCheck, LintInput, Rule, Severity, check_format, discover, lint,
};
use sqlly_lang::sqlformat::SqlDialect;
use sqlly_lang::sqlmodel::Dialect;
use sqlly_lsp::{
    FormattingOptions, Position, Range, completion_kind_to_lsp, format_document_for_server,
    offset_to_position, position_to_offset,
};
use sqlly_services::mcp::local_api::EditorSchema;
use sqlly_services::mcp::sql_intel::{lint_sql_text, parse_dialect_name};
use sqlly_services::{
    CompletionRequest, DefaultIntellisense, IntelliSenseRuleConfig, IntellisenseService,
    ProcedureInfo,
};

/// Engines whose text is not SQL are left out: nothing here can read it.
pub fn speaks_sql(engine: DatabaseType) -> bool {
    engine.speaks_sql()
}

pub fn dialects() -> Value {
    DatabaseType::ALL
        .into_iter()
        .filter(|engine| speaks_sql(*engine))
        .map(|engine| json!({ "id": format!("{engine:?}"), "name": engine.display_name() }))
        .collect()
}

/// `PostgreSQL`, `postgres`, `sql-server` and `tsql` all name an engine.
pub fn engine_named(name: &str) -> Option<DatabaseType> {
    let fold = |text: &str| -> String {
        text.chars()
            .filter(char::is_ascii_alphanumeric)
            .collect::<String>()
            .to_ascii_lowercase()
    };
    let wanted = fold(name);
    DatabaseType::ALL
        .into_iter()
        .find(|engine| {
            fold(&format!("{engine:?}")) == wanted || fold(engine.display_name()) == wanted
        })
        .or_else(|| parse_dialect_name(name).map(|dialect| dialect.default_database_type()))
}

pub fn complete(
    sql: &str,
    position: Position,
    manual: bool,
    engine: DatabaseType,
    schema: Option<&EditorSchema>,
) -> Vec<Value> {
    let nothing = CompletionCatalog::default();
    let mut catalog = &nothing;
    let mut procedures: &[ProcedureInfo] = &[];
    if let Some(schema) = schema {
        catalog = &schema.state.catalog;
        procedures = &schema.state.procedures;
    }
    let rules = IntelliSenseRuleConfig::default();
    let cursor = position_to_offset(sql, position);
    let mut request = if manual {
        CompletionRequest::manual(sql, cursor, catalog, procedures, &rules)
    } else {
        CompletionRequest::auto(sql, cursor, catalog, procedures, &rules)
    };
    request.database_type = Some(engine);
    // With table rules the model is emptied, and an empty one knows less than none.
    request.model = schema
        .filter(|schema| schema.scope.tables.is_empty())
        .map(|schema| &schema.state.snapshot);
    let response = DefaultIntellisense.complete_enriched_response(&request);
    if !response.should_render {
        return Vec::new();
    }
    let range = |(start, end): (usize, usize)| Range {
        start: offset_to_position(sql, start),
        end: offset_to_position(sql, end),
    };
    let default_range = range((response.replace_start, response.replace_end));
    response
        .items
        .iter()
        .map(|item| {
            json!({
                "label": item.label,
                "insert_text": item.insert_text,
                "kind": completion_kind_to_lsp(item.kind) as i32,
                "detail": item.detail,
                "range": item.replace_span.map_or(default_range, range),
            })
        })
        .collect()
}

/// The team's style for the SQL file `file`: `Ok(None)` when no style file
/// covers it, an error when the style file cannot be read.
pub fn team_style(file: Option<&Path>) -> Result<Option<Effective>, String> {
    let Some(file) = file else {
        return Ok(None);
    };
    let Some(path) = discover::find(file) else {
        return Ok(None);
    };
    let style = discover::load(&path).map_err(|error| format!("{}: {error}", path.display()))?;
    let relative = discover::relative(&path, file);
    Ok((!style.excludes(&relative)).then(|| style.for_path(&relative)))
}

/// The formatter's and linter's name for an engine.
fn style_dialect(engine: DatabaseType) -> SqlDialect {
    match engine {
        DatabaseType::ClickHouse => SqlDialect::ClickHouse,
        DatabaseType::Snowflake => SqlDialect::Snowflake,
        DatabaseType::BigQuery => SqlDialect::Bigquery,
        DatabaseType::Redshift => SqlDialect::Redshift,
        DatabaseType::Databricks => SqlDialect::Databricks,
        other => match other.family() {
            Dialect::SqlServer => SqlDialect::Tsql,
            Dialect::Postgres => SqlDialect::Postgresql,
            Dialect::MySql => SqlDialect::Mysql,
            Dialect::Oracle => SqlDialect::Oracle,
            Dialect::Sqlite => SqlDialect::Sqlite,
        },
    }
}

/// What the team's rules say about `sql`. Names are left to the checks that
/// know the connection, as in SQLly's own editor.
fn style_diagnostics(sql: &str, engine: DatabaseType, style: &Effective) -> Vec<Value> {
    let mut rules = style.rules.clone();
    for rule in Rule::ALL.iter().filter(|rule| rule.needs_schema()) {
        rules.set_level(*rule, None);
    }
    let dialect = match style.dialect {
        SqlDialect::AutoDetect => style_dialect(engine),
        named => named,
    };
    let report = lint(LintInput {
        text: sql,
        dialect,
        rules: &rules,
        schema: None,
    });
    let mut starts = vec![0];
    starts.extend(sql.match_indices('\n').map(|(at, _)| at + 1));
    let position = |offset: usize| {
        let line = starts.partition_point(|start| *start <= offset) - 1;
        let before = sql.get(starts[line]..offset).unwrap_or_default();
        Position {
            line: line as u32,
            character: before.encode_utf16().count() as u32,
        }
    };
    report
        .findings
        .iter()
        .map(|finding| {
            json!({
                "severity": match finding.severity {
                    Severity::Error => "error",
                    Severity::Warning => "warning",
                    Severity::Info => "hint",
                },
                "code": finding.rule.id(),
                "class": "Style",
                "message": finding.message(),
                "note": null,
                "range": Range {
                    start: position(finding.start),
                    end: position(finding.end),
                },
            })
        })
        .collect()
}

/// [`diagnose`] and the team's rules for the file the text belongs to.
pub fn diagnose_file(
    sql: &str,
    engine: DatabaseType,
    schema: Option<&EditorSchema>,
    file: Option<&Path>,
) -> Value {
    let mut found = diagnose(sql, engine, schema);
    let more = match team_style(file) {
        Ok(None) => return found,
        Ok(Some(style)) => style_diagnostics(sql, engine, &style),
        // Shown on the first line: the file would otherwise look clean.
        Err(problem) => vec![json!({
            "severity": "warning",
            "code": "style-file",
            "class": "Style",
            "message": format!("The team style file cannot be used. {problem}"),
            "note": null,
            "range": Range {
                start: offset_to_position(sql, 0),
                end: offset_to_position(sql, sql.find('\n').unwrap_or(sql.len())),
            },
        })],
    };
    if let Some(all) = found["diagnostics"].as_array_mut() {
        all.extend(more);
    }
    found
}

fn diagnose(sql: &str, engine: DatabaseType, schema: Option<&EditorSchema>) -> Value {
    let family = engine.family();
    if sql.trim().is_empty() {
        return json!({ "checked_as": null, "read_only": true, "diagnostics": [] });
    }
    let tables = schema.map(EditorSchema::tables).unwrap_or_default();
    let report = lint_sql_text(sql, family, &tables);
    // Checked with a related engine's grammar, a complaint may only mean that
    // the grammar does not know this engine's syntax.
    let approximate = engine != family.default_database_type();
    let diagnostics: Vec<Value> = report
        .issues
        .iter()
        .map(|issue| {
            let severity = match issue.severity.as_str() {
                "error" if approximate && issue.class != "Safety" => "warning",
                other => other,
            };
            json!({
                "severity": severity,
                "code": issue.code,
                "class": issue.class,
                "message": issue.message,
                "note": issue.dialect_note,
                "range": word_at(sql, issue.line, issue.column),
            })
        })
        .collect();
    json!({
        "checked_as": report.dialect,
        "read_only": report.is_read_only,
        "diagnostics": diagnostics,
    })
}

/// The word at a 1-based line and character, as an editor range.
fn word_at(sql: &str, line: usize, column: usize) -> Range {
    let line_start = match line.saturating_sub(1) {
        0 => 0,
        nth => sql
            .match_indices('\n')
            .nth(nth - 1)
            .map_or(sql.len(), |(at, _)| at + 1),
    };
    let start = sql[line_start..]
        .char_indices()
        .nth(column.saturating_sub(1))
        .map_or(sql.len(), |(at, _)| line_start + at);
    let rest = &sql[start..];
    let word = rest
        .find(|c: char| !c.is_alphanumeric() && c != '_')
        .unwrap_or(rest.len());
    let one = rest.chars().next().map_or(0, char::len_utf8);
    Range {
        start: offset_to_position(sql, start),
        end: offset_to_position(sql, start + word.max(one)),
    }
}

/// The team's layout for the file when it has one, else the default layout
/// with the editor's own indent. An error when the team's cannot be read:
/// any other layout may be the wrong one.
pub fn format(
    sql: &str,
    engine: Option<DatabaseType>,
    options: &FormattingOptions,
    file: Option<&Path>,
) -> Result<Value, String> {
    let answer = |text: Option<String>, note: Option<String>| {
        json!({
            "changed": text.is_some(),
            "sql": text.as_deref().unwrap_or(sql),
            "note": note,
        })
    };
    let team = team_style(file)
        .map_err(|problem| format!("The team style file cannot be used. {problem}"))?;
    if let Some(mut prefs) = team.and_then(|style| style.format) {
        if let (SqlDialect::AutoDetect, Some(engine)) = (prefs.dialect, engine) {
            prefs.dialect = style_dialect(engine);
        }
        return Ok(match check_format(sql, &prefs) {
            FormatCheck::Same | FormatCheck::Ignored => answer(None, None),
            FormatCheck::Differs(text) => answer(Some(text), None),
            FormatCheck::Declined(why) => answer(None, Some(why)),
        });
    }
    let edit = format_document_for_server(sql, engine, options).pop();
    Ok(answer(edit.map(|edit| edit.new_text), None))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engines_are_found_by_every_usual_name() {
        for (name, engine) in [
            ("PostgreSQL", DatabaseType::Postgres),
            ("postgres", DatabaseType::Postgres),
            ("tsql", DatabaseType::SqlServer),
            ("sql-server", DatabaseType::SqlServer),
            ("MariaDb", DatabaseType::MariaDb),
            ("duckdb", DatabaseType::DuckDb),
        ] {
            assert_eq!(engine_named(name), Some(engine), "{name}");
        }
        assert_eq!(engine_named("cobol"), None);
        for dialect in dialects().as_array().unwrap() {
            assert!(engine_named(dialect["id"].as_str().unwrap()).is_some());
        }
    }

    #[test]
    fn a_word_is_found_behind_characters_wider_than_a_byte() {
        // 😀 is one character, two UTF-16 units and four bytes.
        let range = word_at("SELECT 1;\r\nSELECT '😀', wrong_name FROM t", 2, 13);
        assert_eq!((range.start.line, range.start.character), (1, 13));
        assert_eq!(range.end.character, 23);
        // Past the end stays inside the text.
        assert_eq!(word_at("SELECT", 9, 9), word_at("SELECT", 1, 7));
    }

    #[test]
    fn keywords_complete_without_a_connection() {
        let sql = "SEL";
        let items = complete(
            sql,
            offset_to_position(sql, 3),
            true,
            DatabaseType::Postgres,
            None,
        );
        assert!(items.iter().any(|item| {
            item["label"]
                .as_str()
                .is_some_and(|label| label.eq_ignore_ascii_case("select"))
        }));
    }

    #[test]
    fn a_related_grammar_warns_instead_of_failing() {
        let broken = "CREATE TABLE t (id INT, id INT)";
        let severities = |engine| -> Vec<String> {
            diagnose(broken, engine, None)["diagnostics"]
                .as_array()
                .unwrap()
                .iter()
                .map(|found| found["severity"].as_str().unwrap().to_string())
                .collect()
        };
        assert!(severities(DatabaseType::Postgres).contains(&"error".to_string()));
        assert!(!severities(DatabaseType::DuckDb).contains(&"error".to_string()));
    }

    #[test]
    fn formatting_reports_whether_it_changed_anything() {
        let once = format(
            "select a,b from t where a=1",
            Some(DatabaseType::Postgres),
            &FormattingOptions::default(),
            None,
        )
        .unwrap();
        assert_eq!(once["changed"], true);
        let twice = format(
            once["sql"].as_str().unwrap(),
            Some(DatabaseType::Postgres),
            &FormattingOptions::default(),
            None,
        )
        .unwrap();
        assert_eq!(twice["changed"], false);
    }

    #[test]
    fn the_team_style_beside_a_file_is_used() {
        let folder = tempfile::tempdir().unwrap();
        // Stops the search here, whatever lies above the temporary folder.
        std::fs::create_dir(folder.path().join(".git")).unwrap();
        let style = folder.path().join(".sqlly-style.yml");
        let file = folder.path().join("reports").join("a.sql");
        let postgres = DatabaseType::Postgres;
        let codes = |sql: &str, file: Option<&Path>| -> Vec<String> {
            diagnose_file(sql, postgres, None, file)["diagnostics"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|found| found["class"] == "Style")
                .map(|found| found["code"].as_str().unwrap().to_string())
                .collect()
        };
        let options = FormattingOptions::default();
        // One finding, behind a character wider than a byte.
        let sql = "SELECT '😀', a b FROM t";
        assert!(codes(sql, Some(&file)).is_empty());

        std::fs::write(
            &style,
            "rules:\n  column-alias-as: error\nformat:\n  indentWidth: 7\n",
        )
        .unwrap();
        assert!(codes(sql, None).is_empty());
        assert!(codes(sql, Some(&file)).contains(&"column-alias-as".to_string()));
        let found = diagnose_file(sql, postgres, None, Some(&file));
        let alias = found["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .find(|found| found["code"] == "column-alias-as")
            .unwrap();
        assert_eq!(alias["severity"], "error");
        let start = alias["range"]["start"]["character"].as_u64().unwrap();
        assert_eq!(start, 15, "{alias}");
        // The team's layout wins over the editor's indent.
        let mut prefs = team_style(Some(&file)).unwrap().unwrap().format.unwrap();
        assert_eq!(prefs.indent_width(), 7);
        prefs.dialect = SqlDialect::Postgresql;
        let long = "select a, b from t where a = 1 and b in (select c from d where e = 2)";
        let laid_out = format(long, Some(postgres), &options, Some(&file)).unwrap();
        let FormatCheck::Differs(expected) = check_format(long, &prefs) else {
            panic!("the team's layout changes this text");
        };
        assert_eq!(laid_out["sql"], expected);

        std::fs::write(&style, "rules:\n  no-such-rule: error\n").unwrap();
        assert_eq!(codes(sql, Some(&file)), ["style-file"]);
        assert!(format(long, Some(postgres), &options, Some(&file)).is_err());
    }
}
