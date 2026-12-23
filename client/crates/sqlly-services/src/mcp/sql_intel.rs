//! Multi-dialect SQL linter & translator (`lint_sql` / `translate_sql`).
//!
//! Pure, deterministic analysis and rewriting over `sqlly-lang` and
//! `sqlly-intel` — safe on both native and `wasm32` targets (model-engine
//! validation is gated to native with `#[cfg(not(target_arch = "wasm32"))]`).

use regex::Regex;
use serde::{Deserialize, Serialize};
use sqlly_intel::query::safety::{
    StatementKindHint, changes_schema_for, classify_select_only_for, find_dangerous_artifact_for,
    statement_kind_hint_for,
};
use sqlly_lang::kql::sql_to_kql::{Verdict as KqlVerdict, translate_tsql};
use sqlly_lang::sqlformat::{SqlFormattingPreferences, format_sql};
use sqlly_lang::sqlmodel::Dialect;
use sqlly_lang::sqlparse::parse;

#[cfg(not(target_arch = "wasm32"))]
use sqlly_intel::modelengine::validate::{
    Diagnostic, EngineMode, IssueClass, ResolutionContext, Severity, position_diagnostics,
    validate_model, validate_tree,
};
#[cfg(not(target_arch = "wasm32"))]
use sqlly_lang::sqlmodel::{
    ColumnDef, Fidelity, IncompleteRegions, ModelSnapshot, ObjectBody, ObjectFragment, ObjectKind,
    ObjectRef, Provenance, SqlName, TableBody,
};
#[cfg(not(target_arch = "wasm32"))]
use std::collections::BTreeSet;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LintIssue {
    pub severity: String,
    pub code: String,
    pub class: String,
    pub line: usize,
    pub column: usize,
    pub message: String,
    pub dialect_note: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LintReport {
    pub dialect: String,
    pub valid: bool,
    pub statement_kind: String,
    pub is_read_only: bool,
    pub changes_schema: bool,
    pub issues: Vec<LintIssue>,
    pub formatted_sql: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranslationReport {
    pub source_dialect: String,
    pub target_dialect: String,
    pub translated_sql: String,
    pub notes: Vec<String>,
    pub warnings: Vec<String>,
}

/// Parse a user-supplied dialect name into a [`Dialect`] parser family.
pub fn parse_dialect_name(name: &str) -> Option<Dialect> {
    match name.trim().to_ascii_lowercase().as_str() {
        "postgres" | "postgresql" | "pg" | "pgsql" | "cockroach" | "cockroachdb" | "duckdb"
        | "clickhouse" | "yugabyte" | "yugabytedb" => Some(Dialect::Postgres),
        "sqlserver" | "sql_server" | "sql-server" | "mssql" | "tsql" | "t-sql" | "azuresql"
        | "azure_sql" | "azure-sql" => Some(Dialect::SqlServer),
        "mysql" | "mariadb" | "tidb" => Some(Dialect::MySql),
        "sqlite" | "sqlite3" | "libsql" => Some(Dialect::Sqlite),
        "oracle" | "plsql" | "pl/sql" => Some(Dialect::Oracle),
        _ => None,
    }
}

pub fn dialect_label(dialect: Dialect) -> &'static str {
    match dialect {
        Dialect::Postgres => "postgres",
        Dialect::SqlServer => "sqlserver",
        Dialect::MySql => "mysql",
        Dialect::Sqlite => "sqlite",
        Dialect::Oracle => "oracle",
    }
}

fn line_col(text: &str, offset: usize) -> (usize, usize) {
    let clamped = offset.min(text.len());
    let before = &text[..clamped];
    let line = before.bytes().filter(|b| *b == b'\n').count() + 1;
    let line_start = before.rfind('\n').map(|i| i + 1).unwrap_or(0);
    let column = text[line_start..clamped].chars().count() + 1;
    (line, column)
}

/// Parse, validate, safety-classify, and lint `sql` for `dialect`.
///
/// `catalog_tables` is an optional list of `(schema, table_name, columns)`
/// entries from the connected database; on native builds, when non-empty,
/// referenced tables and columns are validated through `sqlly-intel`'s
/// `validate_model`.
pub fn lint_sql_text(
    sql: &str,
    dialect: Dialect,
    catalog_tables: &[(String, String, Vec<String>)],
) -> LintReport {
    let db_type = dialect.default_database_type();
    let trimmed = sql.trim();

    let mut issues: Vec<LintIssue> = Vec::new();

    if trimmed.is_empty() {
        issues.push(LintIssue {
            severity: "error".into(),
            code: "LINT000".into(),
            class: "Syntax".into(),
            line: 1,
            column: 1,
            message: "SQL input is empty.".into(),
            dialect_note: None,
        });
        return LintReport {
            dialect: dialect_label(dialect).into(),
            valid: false,
            statement_kind: "other".into(),
            is_read_only: true,
            changes_schema: false,
            issues,
            formatted_sql: None,
        };
    }

    let select_only = classify_select_only_for(db_type, sql);
    let changes_schema = changes_schema_for(db_type, sql);
    let statement_kind = match statement_kind_hint_for(db_type, sql) {
        StatementKindHint::Select => "select",
        StatementKindHint::Dml => "dml",
        StatementKindHint::Ddl => "ddl",
        StatementKindHint::Other => "other",
    };

    if let Some(artifact) = find_dangerous_artifact_for(db_type, sql) {
        let (line, column) = line_col(sql, artifact.span.start);
        issues.push(LintIssue {
            severity: "error".into(),
            code: "LINT901".into(),
            class: "Safety".into(),
            line,
            column,
            message: format!(
                "Statement references dangerous server-side artifact `{}`.",
                artifact.name
            ),
            dialect_note: None,
        });
    }

    let tree = parse(sql, dialect);

    #[cfg(not(target_arch = "wasm32"))]
    {
        let mode = EngineMode::Fixed;
        let mut diags = validate_tree(&tree, &mode);
        if !catalog_tables.is_empty() {
            let snapshot = build_catalog_snapshot(dialect, catalog_tables);
            let default_ns = default_namespace_for(dialect, catalog_tables);
            let ctx = ResolutionContext {
                snapshot: &snapshot,
                default_catalog: None,
                default_namespace: default_ns.as_ref(),
                mode: &mode,
            };
            let (model_diags, _resolutions) = validate_model(&tree, &ctx);
            diags.extend(model_diags);
        }
        position_diagnostics(sql, &mut diags);
        for d in diags {
            issues.push(diagnostic_to_lint_issue(d));
        }
    }

    #[cfg(target_arch = "wasm32")]
    {
        let _ = catalog_tables;
        if let sqlly_lang::sqlmodel::Fidelity::Recovered { actions } = tree.fidelity() {
            for action in actions {
                let (line, column) = line_col(sql, action.span.start);
                issues.push(LintIssue {
                    severity: "error".into(),
                    code: "SQM1009".into(),
                    class: "Syntax".into(),
                    line,
                    column,
                    message: format!("syntax recovered: {}", action.assumption),
                    dialect_note: None,
                });
            }
        }
    }

    // Practical SQL lint rules over comment/literal-stripped code.
    add_practical_lint_rules(sql, &mut issues);

    let has_error = issues.iter().any(|i| i.severity == "error");
    let has_syntax_error = issues
        .iter()
        .any(|i| i.severity == "error" && i.class == "Syntax");

    let formatted_sql = if has_syntax_error {
        None
    } else {
        let formatted = format_sql(sql, &SqlFormattingPreferences::default(), None);
        if formatted.trim().is_empty() {
            None
        } else {
            Some(formatted)
        }
    };

    LintReport {
        dialect: dialect_label(dialect).into(),
        valid: !has_error,
        statement_kind: statement_kind.into(),
        is_read_only: select_only.select_only,
        changes_schema,
        issues,
        formatted_sql,
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn build_catalog_snapshot(
    dialect: Dialect,
    catalog_tables: &[(String, String, Vec<String>)],
) -> ModelSnapshot {
    let mut fragments = Vec::with_capacity(catalog_tables.len());
    for (schema, table, cols) in catalog_tables {
        let namespace = if schema.trim().is_empty() {
            None
        } else {
            Some(SqlName::new(schema.trim(), dialect, false))
        };
        let reference = ObjectRef {
            catalog: None,
            namespace,
            name: SqlName::new(table.trim(), dialect, false),
        };
        let columns: Vec<ColumnDef> = cols
            .iter()
            .enumerate()
            .map(|(ordinal, col)| ColumnDef {
                name: SqlName::new(col.trim(), dialect, false),
                ty: None,
                nullable: Some(true),
                default: None,
                identity: false,
                generated: None,
                collation: None,
                ordinal,
            })
            .collect();
        fragments.push(ObjectFragment {
            reference,
            kind: ObjectKind::Table,
            dialect,
            body: ObjectBody::Table(TableBody {
                columns,
                ..TableBody::default()
            }),
            provenance: Provenance::Database {
                profile: "mcp-catalog".into(),
            },
            fidelity: Fidelity::Exact,
            references: Vec::new(),
        });
    }
    let (snapshot, _) = ModelSnapshot::default().apply(
        1,
        fragments,
        &BTreeSet::new(),
        IncompleteRegions::default(),
    );
    snapshot
}

#[cfg(not(target_arch = "wasm32"))]
fn default_namespace_for(
    dialect: Dialect,
    catalog_tables: &[(String, String, Vec<String>)],
) -> Option<SqlName> {
    if let Some((schema, _, _)) = catalog_tables.iter().find(|(s, _, _)| !s.trim().is_empty()) {
        return Some(SqlName::new(schema.trim(), dialect, false));
    }
    match dialect {
        Dialect::Postgres => Some(SqlName::new("public", dialect, false)),
        Dialect::SqlServer => Some(SqlName::new("dbo", dialect, false)),
        _ => None,
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn diagnostic_to_lint_issue(d: Diagnostic) -> LintIssue {
    let severity = match d.severity {
        Severity::Error => "error",
        Severity::Warning => "warning",
        Severity::Hint => "hint",
    };
    let class = match d.class {
        IssueClass::Syntax => "Syntax",
        IssueClass::UnresolvedObject => "UnresolvedObject",
        IssueClass::UnresolvedColumn => "UnresolvedColumn",
        IssueClass::AmbiguousReference => "AmbiguousReference",
        IssueClass::TypeMismatch => "TypeMismatch",
        IssueClass::TypeRisk => "TypeRisk",
        IssueClass::ArityMismatch => "ArityMismatch",
        IssueClass::CapabilityViolation => "CapabilityViolation",
        IssueClass::ScopeInconsistency => "ScopeInconsistency",
        IssueClass::Incomplete => "Incomplete",
    };
    LintIssue {
        severity: severity.into(),
        code: d.code,
        class: class.into(),
        line: d.line as usize,
        column: d.column as usize,
        message: d.message,
        dialect_note: d.dialect_note,
    }
}

fn add_practical_lint_rules(sql: &str, issues: &mut Vec<LintIssue>) {
    let masked = mask_strings_and_comments(sql);
    let upper = masked.to_ascii_uppercase();

    // Check each semicolon-separated statement independently.
    let mut offset = 0usize;
    for chunk in upper.split(';') {
        let trimmed = chunk.trim();
        if !trimmed.is_empty() {
            let leading_ws = chunk.len() - chunk.trim_start().len();
            let stmt_offset = offset + leading_ws;
            let (line, column) = line_col(sql, stmt_offset);

            if starts_with_word(trimmed, "UPDATE") && !contains_word(trimmed, "WHERE") {
                issues.push(LintIssue {
                    severity: "warning".into(),
                    code: "LINT001".into(),
                    class: "Safety".into(),
                    line,
                    column,
                    message: "UPDATE statement has no WHERE clause and will modify every row in the table.".into(),
                    dialect_note: None,
                });
            }

            if starts_with_word(trimmed, "DELETE") && !contains_word(trimmed, "WHERE") {
                issues.push(LintIssue {
                    severity: "warning".into(),
                    code: "LINT002".into(),
                    class: "Safety".into(),
                    line,
                    column,
                    message: "DELETE statement has no WHERE clause and will remove every row in the table.".into(),
                    dialect_note: None,
                });
            }

            if (starts_with_word(trimmed, "DROP") || starts_with_word(trimmed, "TRUNCATE"))
                && !issues.iter().any(|i| i.code == "LINT004" && i.line == line)
            {
                issues.push(LintIssue {
                    severity: "warning".into(),
                    code: "LINT004".into(),
                    class: "Safety".into(),
                    line,
                    column,
                    message: "Destructive DDL/TRUNCATE statement detected; verify target environment before running.".into(),
                    dialect_note: None,
                });
            }

            // Advisory for `SELECT *` (ignoring `COUNT(*)`).
            if let Some(star_pos) = find_select_star(chunk) {
                let (sline, scol) = line_col(sql, offset + star_pos);
                issues.push(LintIssue {
                    severity: "hint".into(),
                    code: "LINT003".into(),
                    class: "Style".into(),
                    line: sline,
                    column: scol,
                    message: "Avoid `SELECT *` in production queries; list explicit columns for schema stability and lower I/O.".into(),
                    dialect_note: None,
                });
            }
        }
        offset += chunk.len() + 1;
    }
}

fn starts_with_word(upper_trimmed: &str, word: &str) -> bool {
    upper_trimmed
        .strip_prefix(word)
        .is_some_and(|rest| rest.is_empty() || !rest.as_bytes()[0].is_ascii_alphanumeric())
}

fn contains_word(upper: &str, word: &str) -> bool {
    let bytes = upper.as_bytes();
    let wlen = word.len();
    let mut start = 0;
    while let Some(pos) = upper[start..].find(word) {
        let abs = start + pos;
        let before_ok =
            abs == 0 || !(bytes[abs - 1].is_ascii_alphanumeric() || bytes[abs - 1] == b'_');
        let after = abs + wlen;
        let after_ok =
            after >= bytes.len() || !(bytes[after].is_ascii_alphanumeric() || bytes[after] == b'_');
        if before_ok && after_ok {
            return true;
        }
        start = abs + wlen;
    }
    false
}

fn find_select_star(upper_chunk: &str) -> Option<usize> {
    let re = Regex::new(r"\bSELECT\s+(?:DISTINCT\s+)?(?:TOP\s+\(?\d+\)?\s+)?\*").ok()?;
    re.find(upper_chunk).map(|m| m.start())
}

/// Replace single-quoted string literals and `--` / `/* */` comments with
/// spaces of the exact same byte length so byte offsets stay aligned with `sql`.
fn mask_strings_and_comments(sql: &str) -> String {
    let bytes = sql.as_bytes();
    let mut out = bytes.to_vec();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\'' {
            out[i] = b' ';
            i += 1;
            while i < bytes.len() {
                let b = bytes[i];
                out[i] = if b == b'\n' { b'\n' } else { b' ' };
                i += 1;
                if b == b'\'' {
                    if i < bytes.len() && bytes[i] == b'\'' {
                        out[i] = b' ';
                        i += 1;
                    } else {
                        break;
                    }
                }
            }
        } else if bytes[i] == b'-' && i + 1 < bytes.len() && bytes[i + 1] == b'-' {
            while i < bytes.len() && bytes[i] != b'\n' {
                out[i] = b' ';
                i += 1;
            }
        } else if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            out[i] = b' ';
            out[i + 1] = b' ';
            i += 2;
            while i < bytes.len() {
                if bytes[i] == b'*' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                    out[i] = b' ';
                    out[i + 1] = b' ';
                    i += 2;
                    break;
                }
                if bytes[i] != b'\n' {
                    out[i] = b' ';
                }
                i += 1;
            }
        } else {
            i += 1;
        }
    }
    String::from_utf8(out).unwrap_or_else(|_| sql.to_string())
}

// ---------------------------------------------------------------------------
// Translation
// ---------------------------------------------------------------------------

/// Translate SQL to KQL using `sqlly_lang::kql::sql_to_kql::translate_tsql`.
pub fn translate_sql_to_kql(sql: &str) -> TranslationReport {
    let result = translate_tsql(sql);
    let mut notes = Vec::new();
    let mut warnings = Vec::new();

    match result.verdict {
        KqlVerdict::Verified => {
            notes.push("Translated deterministically via SQLLY SQL-to-KQL translator.".into());
        }
        KqlVerdict::TranslatedWithCaveats => {
            notes.push("Translated via SQLLY SQL-to-KQL translator with caveats.".into());
        }
        KqlVerdict::Unsupported => {
            warnings.push("Input is outside the supported SQL-to-KQL SELECT subset.".into());
        }
    }

    for caveat in &result.caveats {
        warnings.push(format!(
            "{:?} (bytes {}..{})",
            caveat.kind, caveat.sql_range.start, caveat.sql_range.end
        ));
    }

    TranslationReport {
        source_dialect: "sql".into(),
        target_dialect: "kql".into(),
        translated_sql: result.kql.unwrap_or_default(),
        notes,
        warnings,
    }
}

/// Name-based translation entrypoint that also supports `"kql"` as target.
pub fn translate_sql_by_name(
    sql: &str,
    source_name: &str,
    target_name: &str,
) -> Result<TranslationReport, String> {
    if target_name.trim().eq_ignore_ascii_case("kql")
        || target_name.trim().eq_ignore_ascii_case("kusto")
    {
        return Ok(translate_sql_to_kql(sql));
    }
    let source = parse_dialect_name(source_name)
        .ok_or_else(|| format!("Unknown source SQL dialect: `{source_name}`"))?;
    let target = parse_dialect_name(target_name)
        .ok_or_else(|| format!("Unknown target SQL dialect: `{target_name}`"))?;
    Ok(translate_sql_text(sql, source, target))
}

/// Translate SQL from `source` dialect to `target` dialect, recording every
/// rewrite in `notes` and any manual-review items in `warnings`.
pub fn translate_sql_text(sql: &str, source: Dialect, target: Dialect) -> TranslationReport {
    let mut notes = Vec::new();
    let mut warnings = Vec::new();

    if source == target {
        return TranslationReport {
            source_dialect: dialect_label(source).into(),
            target_dialect: dialect_label(target).into(),
            translated_sql: sql.to_string(),
            notes: vec!["Source and target dialects are identical; no rewrites applied.".into()],
            warnings,
        };
    }

    // Split into code and protected segments (string literals + comments) so
    // rewrites never corrupt user data or comments.
    let mut segments = split_protected_segments(sql);

    // 1. Identifier quoting
    rewrite_identifier_quotes(&mut segments, source, target, &mut notes);

    // 2. PostgreSQL `::type` casts -> `CAST(expr AS type)`
    if source == Dialect::Postgres && target != Dialect::Postgres {
        rewrite_pg_casts(&mut segments, &mut notes);
    }

    // 3. Current timestamp functions (`GETDATE()` / `NOW()` / `CURRENT_TIMESTAMP`)
    rewrite_current_timestamp(&mut segments, target, &mut notes);

    // 5. Null coalescing (`ISNULL` / `IFNULL` / `NVL` -> `COALESCE`)
    rewrite_null_coalescing(&mut segments, source, target, &mut notes);

    // 6. String aggregation (`GROUP_CONCAT` / `STRING_AGG` / `LISTAGG`)
    rewrite_string_agg(&mut segments, target, &mut notes, &mut warnings);

    // 7. Auto-increment / identity DDL types (`SERIAL`, `AUTO_INCREMENT`, `IDENTITY(1,1)`, `AUTOINCREMENT`)
    rewrite_auto_increment(&mut segments, target, &mut notes);

    // 8. Boolean types (`BOOLEAN` / `BIT` / `TINYINT(1)`) and literals (`TRUE` / `FALSE` -> `1` / `0` for T-SQL)
    rewrite_booleans(&mut segments, target, &mut notes);

    // Reassemble before structural row-limit rewrites (`LIMIT N` <-> `TOP N` <-> `FETCH FIRST N ROWS ONLY`).
    let mut out = join_segments(&segments);
    out = rewrite_row_limits(&out, source, target, &mut notes, &mut warnings);

    // Advisory warnings for constructs that often need manual review.
    let upper_masked = mask_strings_and_comments(&out).to_ascii_uppercase();
    if contains_word(&upper_masked, "RETURNING")
        && matches!(target, Dialect::MySql | Dialect::SqlServer)
    {
        warnings.push(format!(
            "`RETURNING` is not supported in {}; consider `OUTPUT INSERTED.*` (SQL Server) or a follow-up `SELECT` (MySQL).",
            dialect_label(target)
        ));
    }

    TranslationReport {
        source_dialect: dialect_label(source).into(),
        target_dialect: dialect_label(target).into(),
        translated_sql: out,
        notes,
        warnings,
    }
}

#[derive(Debug, Clone)]
enum Segment {
    Code(String),
    Protected(String),
}

fn split_protected_segments(sql: &str) -> Vec<Segment> {
    let bytes = sql.as_bytes();
    let mut out = Vec::new();
    let mut code_start = 0;
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == b'\'' {
            if i > code_start {
                out.push(Segment::Code(sql[code_start..i].to_string()));
            }
            let start = i;
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\'' {
                    i += 1;
                    if i < bytes.len() && bytes[i] == b'\'' {
                        i += 1;
                    } else {
                        break;
                    }
                } else {
                    i += 1;
                }
            }
            out.push(Segment::Protected(sql[start..i].to_string()));
            code_start = i;
        } else if bytes[i] == b'-' && i + 1 < bytes.len() && bytes[i + 1] == b'-' {
            if i > code_start {
                out.push(Segment::Code(sql[code_start..i].to_string()));
            }
            let start = i;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            out.push(Segment::Protected(sql[start..i].to_string()));
            code_start = i;
        } else if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            if i > code_start {
                out.push(Segment::Code(sql[code_start..i].to_string()));
            }
            let start = i;
            i += 2;
            while i < bytes.len() {
                if bytes[i] == b'*' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                    i += 2;
                    break;
                }
                i += 1;
            }
            out.push(Segment::Protected(sql[start..i].to_string()));
            code_start = i;
        } else {
            i += 1;
        }
    }

    if code_start < sql.len() {
        out.push(Segment::Code(sql[code_start..].to_string()));
    }
    out
}

fn join_segments(segments: &[Segment]) -> String {
    let mut out = String::new();
    for seg in segments {
        match seg {
            Segment::Code(s) | Segment::Protected(s) => out.push_str(s),
        }
    }
    out
}

fn apply_code_regex(
    segments: &mut [Segment],
    pattern: &str,
    replacement: &str,
    note: &str,
    notes: &mut Vec<String>,
) {
    let Ok(re) = Regex::new(pattern) else {
        return;
    };
    let mut changed = false;
    for seg in segments.iter_mut() {
        if let Segment::Code(text) = seg {
            let replaced = re.replace_all(text, replacement);
            if replaced != *text {
                *text = replaced.into_owned();
                changed = true;
            }
        }
    }
    if changed {
        notes.push(note.to_string());
    }
}

fn rewrite_identifier_quotes(
    segments: &mut [Segment],
    source: Dialect,
    target: Dialect,
    notes: &mut Vec<String>,
) {
    let (open, close, style_name) = match target {
        Dialect::SqlServer => ('[', ']', "bracket `[ident]`"),
        Dialect::MySql => ('`', '`', "backtick `` `ident` ``"),
        Dialect::Postgres | Dialect::Sqlite | Dialect::Oracle => {
            ('"', '"', "double-quote `\"ident\"`")
        }
    };

    let mut changed = false;
    for seg in segments.iter_mut() {
        let Segment::Code(text) = seg else {
            continue;
        };
        let mut out = String::with_capacity(text.len());
        let chars: Vec<char> = text.chars().collect();
        let mut i = 0;
        while i < chars.len() {
            let ch = chars[i];
            let matched = match (source, ch) {
                (Dialect::SqlServer, '[') => Some(']'),
                (Dialect::MySql, '`') => Some('`'),
                (Dialect::Postgres | Dialect::Sqlite | Dialect::Oracle, '"') => Some('"'),
                // Also recognize common cross-dialect quotes even if mixed in input.
                (_, '`') if target != Dialect::MySql => Some('`'),
                (_, '[') if target != Dialect::SqlServer && source == Dialect::SqlServer => {
                    Some(']')
                }
                _ => None,
            };
            if let Some(end_ch) = matched
                && let Some(rel_end) = chars[i + 1..].iter().position(|&c| c == end_ch)
            {
                let ident: String = chars[i + 1..i + 1 + rel_end].iter().collect();
                if !ident.is_empty() && !ident.contains('\n') {
                    out.push(open);
                    out.push_str(&ident);
                    out.push(close);
                    if open != ch || close != end_ch {
                        changed = true;
                    }
                    i += rel_end + 2;
                    continue;
                }
            }
            out.push(ch);
            i += 1;
        }
        *text = out;
    }

    if changed {
        notes.push(format!(
            "Converted identifier quotes to {style_name} style."
        ));
    }
}

fn rewrite_pg_casts(segments: &mut [Segment], notes: &mut Vec<String>) {
    apply_code_regex(
        segments,
        r"(?i)([A-Za-z0-9_.\x22`\]]+)::([A-Za-z_][A-Za-z0-9_]*(?:\s*\([^)]*\))?)",
        "CAST($1 AS $2)",
        "Converted PostgreSQL `::type` casts to ANSI `CAST(... AS type)`.",
        notes,
    );
}

fn rewrite_current_timestamp(segments: &mut [Segment], target: Dialect, notes: &mut Vec<String>) {
    match target {
        Dialect::SqlServer => {
            apply_code_regex(
                segments,
                r"(?i)\bNOW\s*\(\s*\)",
                "GETDATE()",
                "Converted `NOW()` to SQL Server `GETDATE()`.",
                notes,
            );
        }
        Dialect::Postgres | Dialect::MySql => {
            apply_code_regex(
                segments,
                r"(?i)\b(?:GETDATE|SYSDATETIME)\s*\(\s*\)",
                "NOW()",
                "Converted `GETDATE()`/`SYSDATETIME()` to `NOW()`.",
                notes,
            );
        }
        Dialect::Sqlite | Dialect::Oracle => {
            apply_code_regex(
                segments,
                r"(?i)\b(?:GETDATE|SYSDATETIME|NOW)\s*\(\s*\)",
                "CURRENT_TIMESTAMP",
                "Converted `NOW()`/`GETDATE()` to ANSI `CURRENT_TIMESTAMP`.",
                notes,
            );
        }
    }
}

fn rewrite_null_coalescing(
    segments: &mut [Segment],
    source: Dialect,
    target: Dialect,
    notes: &mut Vec<String>,
) {
    if source == Dialect::SqlServer && target != Dialect::SqlServer {
        apply_code_regex(
            segments,
            r"(?i)\bISNULL\s*\(",
            "COALESCE(",
            "Converted SQL Server `ISNULL(...)` to ANSI `COALESCE(...)`.",
            notes,
        );
    }
    if matches!(source, Dialect::MySql | Dialect::Sqlite)
        && !matches!(target, Dialect::MySql | Dialect::Sqlite)
    {
        apply_code_regex(
            segments,
            r"(?i)\bIFNULL\s*\(",
            "COALESCE(",
            "Converted `IFNULL(...)` to ANSI `COALESCE(...)`.",
            notes,
        );
    }
    if source == Dialect::Oracle && target != Dialect::Oracle {
        apply_code_regex(
            segments,
            r"(?i)\bNVL\s*\(",
            "COALESCE(",
            "Converted Oracle `NVL(...)` to ANSI `COALESCE(...)`.",
            notes,
        );
    }
}

fn rewrite_string_agg(
    segments: &mut [Segment],
    target: Dialect,
    notes: &mut Vec<String>,
    warnings: &mut Vec<String>,
) {
    let before = notes.len();
    match target {
        Dialect::Postgres | Dialect::SqlServer => {
            apply_code_regex(
                segments,
                r"(?i)\bGROUP_CONCAT\s*\(",
                "STRING_AGG(",
                "Renamed `GROUP_CONCAT(...)` to `STRING_AGG(...)`.",
                notes,
            );
        }
        Dialect::MySql | Dialect::Sqlite => {
            apply_code_regex(
                segments,
                r"(?i)\bSTRING_AGG\s*\(",
                "GROUP_CONCAT(",
                "Renamed `STRING_AGG(...)` to `GROUP_CONCAT(...)`.",
                notes,
            );
        }
        Dialect::Oracle => {
            apply_code_regex(
                segments,
                r"(?i)\b(?:STRING_AGG|GROUP_CONCAT)\s*\(",
                "LISTAGG(",
                "Renamed string aggregation function to Oracle `LISTAGG(...)`.",
                notes,
            );
        }
    }
    if notes.len() > before {
        warnings.push(
            "Verify string-aggregation delimiter and `ORDER BY` / `WITHIN GROUP` syntax for the target dialect.".into(),
        );
    }
}

fn rewrite_auto_increment(segments: &mut [Segment], target: Dialect, notes: &mut Vec<String>) {
    match target {
        Dialect::SqlServer => {
            apply_code_regex(
                segments,
                r"(?i)\bBIGSERIAL\b",
                "BIGINT IDENTITY(1,1)",
                "Converted `BIGSERIAL` to SQL Server `BIGINT IDENTITY(1,1)`.",
                notes,
            );
            apply_code_regex(
                segments,
                r"(?i)\bSERIAL\b",
                "INT IDENTITY(1,1)",
                "Converted `SERIAL` to SQL Server `INT IDENTITY(1,1)`.",
                notes,
            );
            apply_code_regex(
                segments,
                r"(?i)\bAUTO_?INCREMENT\b",
                "IDENTITY(1,1)",
                "Converted `AUTO_INCREMENT`/`AUTOINCREMENT` to SQL Server `IDENTITY(1,1)`.",
                notes,
            );
        }
        Dialect::MySql => {
            apply_code_regex(
                segments,
                r"(?i)\bBIGSERIAL\b",
                "BIGINT AUTO_INCREMENT",
                "Converted `BIGSERIAL` to MySQL `BIGINT AUTO_INCREMENT`.",
                notes,
            );
            apply_code_regex(
                segments,
                r"(?i)\bSERIAL\b",
                "INT AUTO_INCREMENT",
                "Converted `SERIAL` to MySQL `INT AUTO_INCREMENT`.",
                notes,
            );
            apply_code_regex(
                segments,
                r"(?i)\bIDENTITY\s*\(\s*\d+\s*,\s*\d+\s*\)",
                "AUTO_INCREMENT",
                "Converted `IDENTITY(1,1)` to MySQL `AUTO_INCREMENT`.",
                notes,
            );
            apply_code_regex(
                segments,
                r"(?i)\bAUTOINCREMENT\b",
                "AUTO_INCREMENT",
                "Converted SQLite `AUTOINCREMENT` to MySQL `AUTO_INCREMENT`.",
                notes,
            );
        }
        Dialect::Postgres => {
            apply_code_regex(
                segments,
                r"(?i)\bBIGINT\s+(?:IDENTITY\s*\(\s*\d+\s*,\s*\d+\s*\)|AUTO_?INCREMENT)\b",
                "BIGSERIAL",
                "Converted auto-increment BIGINT column to PostgreSQL `BIGSERIAL`.",
                notes,
            );
            apply_code_regex(
                segments,
                r"(?i)\b(?:INT|INTEGER)\s+(?:IDENTITY\s*\(\s*\d+\s*,\s*\d+\s*\)|AUTO_?INCREMENT)\b",
                "SERIAL",
                "Converted auto-increment INT column to PostgreSQL `SERIAL`.",
                notes,
            );
        }
        Dialect::Sqlite => {
            apply_code_regex(
                segments,
                r"(?i)\b(?:BIGSERIAL|SERIAL)\b",
                "INTEGER PRIMARY KEY AUTOINCREMENT",
                "Converted `SERIAL` to SQLite `INTEGER PRIMARY KEY AUTOINCREMENT`.",
                notes,
            );
            apply_code_regex(
                segments,
                r"(?i)\b(?:AUTO_INCREMENT|IDENTITY\s*\(\s*\d+\s*,\s*\d+\s*\))\b",
                "AUTOINCREMENT",
                "Converted auto-increment modifier to SQLite `AUTOINCREMENT`.",
                notes,
            );
        }
        Dialect::Oracle => {
            apply_code_regex(
                segments,
                r"(?i)\b(?:BIGSERIAL|SERIAL)\b",
                "NUMBER GENERATED BY DEFAULT AS IDENTITY",
                "Converted `SERIAL` to Oracle `GENERATED BY DEFAULT AS IDENTITY`.",
                notes,
            );
            apply_code_regex(
                segments,
                r"(?i)\b(?:AUTO_?INCREMENT|IDENTITY\s*\(\s*\d+\s*,\s*\d+\s*\))\b",
                "GENERATED BY DEFAULT AS IDENTITY",
                "Converted auto-increment modifier to Oracle `GENERATED BY DEFAULT AS IDENTITY`.",
                notes,
            );
        }
    }
}

fn rewrite_booleans(segments: &mut [Segment], target: Dialect, notes: &mut Vec<String>) {
    match target {
        Dialect::SqlServer => {
            apply_code_regex(
                segments,
                r"(?i)\b(?:BOOLEAN|TINYINT\s*\(\s*1\s*\))\b",
                "BIT",
                "Converted boolean column type to SQL Server `BIT`.",
                notes,
            );
            apply_code_regex(
                segments,
                r"(?i)\bTRUE\b",
                "1",
                "Converted boolean literal `TRUE` to `1` for T-SQL.",
                notes,
            );
            apply_code_regex(
                segments,
                r"(?i)\bFALSE\b",
                "0",
                "Converted boolean literal `FALSE` to `0` for T-SQL.",
                notes,
            );
        }
        Dialect::MySql => {
            apply_code_regex(
                segments,
                r"(?i)\b(?:BOOLEAN|BIT)\b",
                "TINYINT(1)",
                "Converted boolean column type to MySQL `TINYINT(1)`.",
                notes,
            );
        }
        Dialect::Postgres => {
            apply_code_regex(
                segments,
                r"(?i)\b(?:BIT|TINYINT\s*\(\s*1\s*\))\b",
                "BOOLEAN",
                "Converted `BIT`/`TINYINT(1)` to PostgreSQL `BOOLEAN`.",
                notes,
            );
        }
        Dialect::Sqlite => {
            apply_code_regex(
                segments,
                r"(?i)\b(?:BOOLEAN|BIT|TINYINT\s*\(\s*1\s*\))\b",
                "INTEGER",
                "Converted boolean column type to SQLite `INTEGER`.",
                notes,
            );
        }
        Dialect::Oracle => {
            apply_code_regex(
                segments,
                r"(?i)\b(?:BOOLEAN|BIT|TINYINT\s*\(\s*1\s*\))\b",
                "NUMBER(1)",
                "Converted boolean column type to Oracle `NUMBER(1)`.",
                notes,
            );
        }
    }
}

fn rewrite_row_limits(
    sql: &str,
    _source: Dialect,
    target: Dialect,
    notes: &mut Vec<String>,
    warnings: &mut Vec<String>,
) -> String {
    let mut out = sql.to_string();

    // First apply `ILIKE` on the full string (handles string literal right-hand side).
    if target != Dialect::Postgres {
        let masked_upper = mask_strings_and_comments(&out).to_ascii_uppercase();
        if contains_word(&masked_upper, "ILIKE")
            && let Ok(re) = Regex::new(
                r"(?i)([A-Za-z_\x22`\[][A-Za-z0-9_.\x22`\[\]]*)\s+ILIKE\s+('(?:''|[^'])*'|[A-Za-z_\x22`\[][A-Za-z0-9_.\x22`\[\]]*)",
            )
        {
            let replaced = re.replace_all(&out, "LOWER($1) LIKE LOWER($2)");
            if replaced != out {
                out = replaced.into_owned();
                if !notes.iter().any(|n| n.contains("ILIKE")) {
                    notes.push(
                        "Rewrote PostgreSQL `ILIKE` to portable `LOWER(...) LIKE LOWER(...)`."
                            .into(),
                    );
                }
            }
        }
    }

    match target {
        Dialect::SqlServer => {
            // `SELECT ... LIMIT N` -> `SELECT TOP N ...` (only when no OFFSET).
            if let Ok(re_offset) = Regex::new(r"(?i)\bLIMIT\s+\d+\s+OFFSET\s+\d+")
                && re_offset.is_match(&out)
            {
                warnings.push(
                    "`LIMIT ... OFFSET ...` requires `ORDER BY ... OFFSET M ROWS FETCH NEXT N ROWS ONLY` in SQL Server.".into(),
                );
            } else if let Ok(re_limit) = Regex::new(r"(?is)\bLIMIT\s+(\d+)\s*(;?\s*)$")
                && let Some(caps) = re_limit.captures(&out)
            {
                let n = caps[1].to_string();
                let tail = caps[2].to_string();
                let without_limit = re_limit.replace(&out, "").trim_end().to_string();
                if let Ok(re_select) = Regex::new(r"(?i)\bSELECT\s+(DISTINCT\s+)?")
                    && re_select.is_match(&without_limit)
                {
                    let rewritten = re_select.replace(&without_limit, |c: &regex::Captures| {
                        let distinct = c.get(1).map(|m| m.as_str()).unwrap_or("");
                        format!("SELECT {distinct}TOP {n} ")
                    });
                    out = format!("{rewritten}{tail}");
                    notes.push(format!(
                        "Converted `LIMIT {n}` to SQL Server `SELECT TOP {n}`."
                    ));
                }
            }
        }
        Dialect::Postgres | Dialect::MySql | Dialect::Sqlite => {
            // `SELECT [DISTINCT] TOP (N) ...` -> `SELECT [DISTINCT] ... LIMIT N`
            if let Ok(re_top) = Regex::new(r"(?i)\bSELECT\s+(DISTINCT\s+)?TOP\s+\(?(\d+)\)?\s+")
                && let Some(caps) = re_top.captures(&out)
            {
                let distinct = caps.get(1).map(|m| m.as_str()).unwrap_or("").to_string();
                let n = caps[2].to_string();
                let without_top = re_top
                    .replace(&out, format!("SELECT {distinct}").as_str())
                    .into_owned();
                let trimmed = without_top.trim_end();
                let (body, semi) = match trimmed.strip_suffix(';') {
                    Some(b) => (b.trim_end(), ";"),
                    None => (trimmed, ""),
                };
                out = format!("{body} LIMIT {n}{semi}");
                notes.push(format!("Converted SQL Server `TOP {n}` to `LIMIT {n}`."));
            }
            if let Ok(re_fetch) = Regex::new(r"(?i)\bFETCH\s+FIRST\s+(\d+)\s+ROWS?\s+ONLY\b")
                && re_fetch.is_match(&out)
            {
                out = re_fetch.replace_all(&out, "LIMIT $1").into_owned();
                notes.push("Converted `FETCH FIRST N ROWS ONLY` to `LIMIT N`.".into());
            }
        }
        Dialect::Oracle => {
            if let Ok(re_limit) = Regex::new(r"(?i)\bLIMIT\s+(\d+)\b")
                && re_limit.is_match(&out)
            {
                out = re_limit
                    .replace_all(&out, "FETCH FIRST $1 ROWS ONLY")
                    .into_owned();
                notes.push("Converted `LIMIT N` to Oracle `FETCH FIRST N ROWS ONLY`.".into());
            }
            if let Ok(re_top) = Regex::new(r"(?i)\bSELECT\s+(DISTINCT\s+)?TOP\s+\(?(\d+)\)?\s+")
                && let Some(caps) = re_top.captures(&out)
            {
                let distinct = caps.get(1).map(|m| m.as_str()).unwrap_or("").to_string();
                let n = caps[2].to_string();
                let without_top = re_top
                    .replace(&out, format!("SELECT {distinct}").as_str())
                    .into_owned();
                let trimmed = without_top.trim_end();
                let (body, semi) = match trimmed.strip_suffix(';') {
                    Some(b) => (b.trim_end(), ";"),
                    None => (trimmed, ""),
                };
                out = format!("{body} FETCH FIRST {n} ROWS ONLY{semi}");
                notes.push(format!(
                    "Converted `TOP {n}` to Oracle `FETCH FIRST {n} ROWS ONLY`."
                ));
            }
        }
    }

    out
}

/// Render a [`LintReport`] as concise GitHub-flavored Markdown.
pub fn format_lint_markdown(report: &LintReport) -> String {
    let mut out = format!(
        "# SQL Lint Report (`{}`)\n\n- **Valid:** {}\n- **Statement kind:** `{}`\n- **Read-only:** {}\n- **Changes schema:** {}\n",
        report.dialect,
        if report.valid { "yes" } else { "no" },
        report.statement_kind,
        if report.is_read_only { "yes" } else { "no" },
        if report.changes_schema { "yes" } else { "no" },
    );

    out.push_str(&format!("\n## Issues ({})\n\n", report.issues.len()));
    if report.issues.is_empty() {
        out.push_str("_No issues found._\n");
    } else {
        for issue in &report.issues {
            out.push_str(&format!(
                "- **[{}]** `{}` ({}) at {}:{}: {}",
                issue.severity.to_ascii_uppercase(),
                issue.code,
                issue.class,
                issue.line,
                issue.column,
                issue.message
            ));
            if let Some(note) = &issue.dialect_note {
                out.push_str(&format!(" _({note})_"));
            }
            out.push('\n');
        }
    }

    if let Some(formatted) = &report.formatted_sql {
        out.push_str(&format!("\n## Formatted SQL\n\n```sql\n{formatted}\n```\n"));
    }

    out
}

/// Render a [`TranslationReport`] as concise GitHub-flavored Markdown.
pub fn format_translation_markdown(report: &TranslationReport) -> String {
    let mut out = format!(
        "# SQL Translation (`{}` → `{}`)\n\n```sql\n{}\n```\n",
        report.source_dialect, report.target_dialect, report.translated_sql
    );

    if !report.notes.is_empty() {
        out.push_str("\n## Applied Transformations\n\n");
        for note in &report.notes {
            out.push_str(&format!("- {note}\n"));
        }
    }

    if !report.warnings.is_empty() {
        out.push_str("\n## Warnings / Manual Review\n\n");
        for warning in &report.warnings {
            out.push_str(&format!("- {warning}\n"));
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_dialect_name_handles_aliases() {
        assert_eq!(parse_dialect_name("postgresql"), Some(Dialect::Postgres));
        assert_eq!(parse_dialect_name("t-sql"), Some(Dialect::SqlServer));
        assert_eq!(parse_dialect_name("MariaDB"), Some(Dialect::MySql));
        assert_eq!(parse_dialect_name("sqlite3"), Some(Dialect::Sqlite));
        assert_eq!(parse_dialect_name("oracle"), Some(Dialect::Oracle));
        assert_eq!(parse_dialect_name("unknown_db"), None);
    }

    #[test]
    fn lint_flags_update_delete_without_where_and_select_star() {
        let upd = lint_sql_text("UPDATE users SET active = 0", Dialect::Postgres, &[]);
        assert!(!upd.is_read_only);
        assert_eq!(upd.statement_kind, "dml");
        assert!(upd.issues.iter().any(|i| i.code == "LINT001"));

        let del = lint_sql_text("DELETE FROM sessions", Dialect::Postgres, &[]);
        assert!(del.issues.iter().any(|i| i.code == "LINT002"));

        let sel = lint_sql_text("SELECT * FROM users WHERE id = 1", Dialect::Postgres, &[]);
        assert!(sel.valid);
        assert!(sel.is_read_only);
        assert!(sel.issues.iter().any(|i| i.code == "LINT003"));
        assert!(sel.formatted_sql.is_some());
    }

    #[test]
    fn lint_validates_against_catalog_tables_on_native() {
        let catalog = vec![(
            "public".to_string(),
            "orders".to_string(),
            vec!["id".to_string(), "total".to_string()],
        )];
        let good = lint_sql_text(
            "SELECT o.id, o.total FROM public.orders o WHERE o.total > 10",
            Dialect::Postgres,
            &catalog,
        );
        assert!(good.valid, "unexpected issues: {:?}", good.issues);

        let bad = lint_sql_text(
            "SELECT id FROM public.does_not_exist",
            Dialect::Postgres,
            &catalog,
        );
        assert!(!bad.valid);
        assert!(
            bad.issues.iter().any(|i| i.class == "UnresolvedObject"),
            "expected UnresolvedObject in {:?}",
            bad.issues
        );
    }

    #[test]
    fn lint_flags_dangerous_artifacts() {
        let report = lint_sql_text("EXEC xp_cmdshell 'whoami'", Dialect::SqlServer, &[]);
        assert!(!report.valid);
        assert!(report.issues.iter().any(|i| i.code == "LINT901"));
    }

    #[test]
    fn translate_postgres_to_sqlserver_rewrites_quotes_limit_ilike_now_casts_bools() {
        let sql = r#"SELECT "id", amount::numeric(10,2), NOW() FROM "users" WHERE "email" ILIKE '%@acme.com' AND active = TRUE LIMIT 25;"#;
        let rep = translate_sql_text(sql, Dialect::Postgres, Dialect::SqlServer);
        assert!(rep.translated_sql.contains("[id]"));
        assert!(rep.translated_sql.contains("[users]"));
        assert!(rep.translated_sql.contains("CAST(amount AS numeric(10,2))"));
        assert!(rep.translated_sql.contains("GETDATE()"));
        assert!(
            rep.translated_sql
                .contains("LOWER([email]) LIKE LOWER('%@acme.com')")
        );
        assert!(rep.translated_sql.contains("active = 1"));
        assert!(rep.translated_sql.contains("SELECT TOP 25 "));
        assert!(!rep.translated_sql.contains("LIMIT 25"));
        assert!(!rep.notes.is_empty());
    }

    #[test]
    fn translate_sqlserver_to_postgres_rewrites_top_isnull_identity_and_preserves_strings() {
        let sql = "SELECT TOP 10 [id], ISNULL([name], 'GETDATE()') FROM [dbo].[items];";
        let rep = translate_sql_text(sql, Dialect::SqlServer, Dialect::Postgres);
        assert!(rep.translated_sql.contains("\"id\""));
        assert!(
            rep.translated_sql
                .contains("COALESCE(\"name\", 'GETDATE()')")
        );
        assert!(rep.translated_sql.contains("LIMIT 10;"));
        assert!(!rep.translated_sql.contains("TOP 10"));
        // String literal `'GETDATE()'` must NOT be rewritten to `'NOW()'`.
        assert!(rep.translated_sql.contains("'GETDATE()'"));
    }

    #[test]
    fn translate_ddl_auto_increment_and_booleans_across_dialects() {
        let pg_ddl = "CREATE TABLE events (id SERIAL PRIMARY KEY, active BOOLEAN);";
        let mysql = translate_sql_text(pg_ddl, Dialect::Postgres, Dialect::MySql);
        assert!(mysql.translated_sql.contains("INT AUTO_INCREMENT"));
        assert!(mysql.translated_sql.contains("TINYINT(1)"));

        let mssql = translate_sql_text(pg_ddl, Dialect::Postgres, Dialect::SqlServer);
        assert!(mssql.translated_sql.contains("INT IDENTITY(1,1)"));
        assert!(mssql.translated_sql.contains("BIT"));
    }

    #[test]
    fn translate_to_kql_uses_sql_to_kql_engine() {
        let rep = translate_sql_by_name(
            "SELECT TOP 5 EventId, Message FROM Events WHERE Level = 'Error'",
            "sqlserver",
            "kql",
        )
        .unwrap();
        assert_eq!(rep.target_dialect, "kql");
        assert!(rep.translated_sql.contains("Events"));
        assert!(rep.translated_sql.contains("take 5"));
    }

    #[test]
    fn markdown_formatters_render_cleanly() {
        let lint = lint_sql_text("SELECT * FROM users", Dialect::Postgres, &[]);
        let lint_md = format_lint_markdown(&lint).replace("\r\n", "\n");
        assert!(lint_md.contains("# SQL Lint Report (`postgres`)"));
        assert!(lint_md.contains("LINT003"));

        let tr = translate_sql_text(
            "SELECT TOP 5 [id] FROM [users]",
            Dialect::SqlServer,
            Dialect::Postgres,
        );
        let tr_md = format_translation_markdown(&tr).replace("\r\n", "\n");
        assert!(tr_md.contains("# SQL Translation (`sqlserver` → `postgres`)"));
        assert!(tr_md.contains("## Applied Transformations"));
    }
}
