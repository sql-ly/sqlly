use serde::{Deserialize, Serialize};
use sqlly_core::DatabaseType;
use sqlly_lang::tokenizer::{Token, TokenKind, tokenize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueryParameterSet {
    pub parameters: Vec<QueryParameter>,
    pub diagnostics: Vec<QueryParameterDiagnostic>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueryParameter {
    pub name: String,
    pub occurrences: Vec<ParameterOccurrence>,
    pub inferred_type: QueryParameterType,
    pub default_hint: Option<ParameterDefaultHint>,
    pub lookup_hint: Option<ParameterLookupHint>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParameterOccurrence {
    pub span: ParameterSourceSpan,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParameterSourceSpan {
    pub start: usize,
    pub end: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum QueryParameterType {
    Boolean,
    Integer,
    Decimal,
    Date,
    DateTime,
    Text,
    #[default]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParameterDefaultHint {
    pub expression: String,
    pub span: ParameterSourceSpan,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParameterLookupHint {
    pub schema: Option<String>,
    pub table: String,
    pub value_column: String,
    pub display_column: String,
    pub span: ParameterSourceSpan,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueryParameterDiagnostic {
    pub message: String,
    pub span: Option<ParameterSourceSpan>,
}

pub fn detect_query_parameters(sql: &str) -> QueryParameterSet {
    detect_query_parameters_for(sql, DatabaseType::SqlServer)
}

/// Engine-aware query parameter detection:
/// - **BigQuery**: `@named_param` (excluding `@@system_var`).
/// - **Snowflake**: `:named_param` (excluding `::cast` and `col:field` /
///   `arr[0]:field` semi-structured paths) and `$named_var` (excluding `$$…$$`
///   dollar-quoted strings and `$1` positional references).
/// - **Databricks**: `:named_param` (excluding `::cast` and `v:field` paths)
///   and `${named_var}`.
/// - **Oracle**: `:named_bind` (see [`crate::oracle::binds::oracle_placeholder_spans`]).
/// - **All other engines**: T-SQL `@named_param` detection with `DECLARE`
///   filtering and type inference.
pub fn detect_query_parameters_for(sql: &str, db_type: DatabaseType) -> QueryParameterSet {
    if matches!(
        db_type,
        DatabaseType::BigQuery | DatabaseType::Snowflake | DatabaseType::Databricks
    ) {
        return detect_warehouse_parameters(sql, db_type);
    }
    if db_type == DatabaseType::Oracle {
        return detect_oracle_parameters(sql);
    }
    let tokens = significant_tokens(sql);
    let declared = declared_assigned_parameters(&tokens);
    let declarations = declared_parameter_types(&tokens);
    let hints = comment_hints(sql);
    let mut by_name = std::collections::BTreeMap::<String, QueryParameter>::new();

    for token in tokens {
        if token.kind != TokenKind::Identifier || !is_parameter_token(token.text) {
            continue;
        }
        let name = normalize_parameter(token.text);
        if declared.contains(&name) {
            continue;
        }
        let entry = by_name
            .entry(name.clone())
            .or_insert_with(|| QueryParameter {
                inferred_type: declarations
                    .get(&name)
                    .cloned()
                    .unwrap_or(QueryParameterType::Unknown),
                default_hint: hints.defaults.get(&name).cloned(),
                lookup_hint: hints.lookups.get(&name).cloned(),
                name,
                occurrences: Vec::new(),
            });
        entry.occurrences.push(ParameterOccurrence {
            span: ParameterSourceSpan {
                start: token.start,
                end: token.end,
            },
        });
    }

    QueryParameterSet {
        parameters: by_name.into_values().collect(),
        diagnostics: hints.diagnostics,
    }
}

struct ScannedParam {
    name: String,
    span: ParameterSourceSpan,
}

fn detect_warehouse_parameters(sql: &str, db_type: DatabaseType) -> QueryParameterSet {
    let (params, line_comments) = scan_warehouse_sql(sql, db_type);
    let hints = warehouse_comment_hints(sql, db_type, &line_comments);
    let mut by_name = std::collections::BTreeMap::<String, QueryParameter>::new();

    for param in params {
        let entry = by_name
            .entry(param.name.clone())
            .or_insert_with(|| QueryParameter {
                inferred_type: QueryParameterType::Unknown,
                default_hint: hints.defaults.get(&param.name).cloned(),
                lookup_hint: hints.lookups.get(&param.name).cloned(),
                name: param.name,
                occurrences: Vec::new(),
            });
        entry
            .occurrences
            .push(ParameterOccurrence { span: param.span });
    }

    QueryParameterSet {
        parameters: by_name.into_values().collect(),
        diagnostics: hints.diagnostics,
    }
}

fn warehouse_comment_hints(
    sql: &str,
    db_type: DatabaseType,
    line_comments: &[ParameterSourceSpan],
) -> ParsedHints {
    let mut hints = ParsedHints::default();
    for &span in line_comments {
        let raw = &sql[span.start..span.end];
        let Some(rest) = raw.strip_prefix("--") else {
            continue;
        };
        let line_start = sql[..span.start].rfind('\n').map_or(0, |idx| idx + 1);
        let before = &sql[line_start..span.start];
        let comment = rest.trim();
        if let Some((name, expression)) = parse_default_hint(comment) {
            hints
                .defaults
                .insert(name, ParameterDefaultHint { expression, span });
        }
        let (before_params, _) = scan_warehouse_sql(before, db_type);
        if let Some(parameter_name) = before_params.last().map(|p| p.name.clone()) {
            match parse_lookup_hint(comment, span) {
                Ok(Some(lookup)) => {
                    hints.lookups.insert(parameter_name, lookup);
                }
                Ok(None) => {}
                Err(message) => hints.diagnostics.push(QueryParameterDiagnostic {
                    message,
                    span: Some(span),
                }),
            }
        }
    }
    hints
}

fn is_param_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

fn is_param_ident_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn scan_warehouse_sql(
    sql: &str,
    db_type: DatabaseType,
) -> (Vec<ScannedParam>, Vec<ParameterSourceSpan>) {
    let bytes = sql.as_bytes();
    let is_bigquery = db_type == DatabaseType::BigQuery;
    let is_snowflake = db_type == DatabaseType::Snowflake;
    let is_databricks = db_type == DatabaseType::Databricks;

    let mut params = Vec::new();
    let mut line_comments = Vec::new();
    let mut i = 0;

    while i < bytes.len() {
        let ch = bytes[i];

        // Line comment: `-- ...`
        if ch == b'-' && bytes.get(i + 1) == Some(&b'-') {
            let start = i;
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            line_comments.push(ParameterSourceSpan { start, end: i });
            continue;
        }

        // BigQuery `#` line comment
        if is_bigquery && ch == b'#' {
            i += 1;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }

        // Snowflake `//` line comment
        if is_snowflake && ch == b'/' && bytes.get(i + 1) == Some(&b'/') {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }

        // Block comment: `/* ... */`
        if ch == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i += 2;
            while i + 1 < bytes.len() {
                if bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    i += 2;
                    break;
                }
                i += 1;
            }
            if i + 1 == bytes.len() {
                i = bytes.len();
            }
            continue;
        }

        // Dollar-quoted string `$$...$$` (Snowflake, Databricks)
        if (is_snowflake || is_databricks) && ch == b'$' && bytes.get(i + 1) == Some(&b'$') {
            i += 2;
            let mut closed = false;
            while i + 1 < bytes.len() {
                if bytes[i] == b'$' && bytes[i + 1] == b'$' {
                    i += 2;
                    closed = true;
                    break;
                }
                i += 1;
            }
            if !closed {
                i = bytes.len();
            }
            continue;
        }

        // Raw strings: BigQuery (`r'…'`, `R'…'`, `r"…"`, `rb'…'`, `br'…'`, plus
        // triple-quoted raw strings) and Databricks (`r'…'`, `R'…'`, `r"…"`).
        if (is_bigquery || is_databricks)
            && (i == 0 || !is_param_ident_continue(bytes[i - 1]))
            && let Some((quote_pos, quote)) = raw_string_prefix(bytes, i, is_bigquery)
        {
            if is_bigquery
                && ((quote == b'\'' && bytes[quote_pos..].starts_with(b"'''"))
                    || (quote == b'"' && bytes[quote_pos..].starts_with(b"\"\"\"")))
            {
                let delim = if quote == b'\'' {
                    b"'''".as_slice()
                } else {
                    b"\"\"\"".as_slice()
                };
                i = quote_pos + 3;
                while i < bytes.len() {
                    if bytes[i..].starts_with(delim) {
                        i += 3;
                        break;
                    }
                    i += 1;
                }
            } else {
                i = quote_pos + 1;
                while i < bytes.len() {
                    if bytes[i] == quote {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
            }
            continue;
        }

        // BigQuery triple-quoted strings `'''…'''` / `"""…"""`
        if is_bigquery
            && ((ch == b'\'' && bytes[i..].starts_with(b"'''"))
                || (ch == b'"' && bytes[i..].starts_with(b"\"\"\"")))
        {
            let delim = if ch == b'\'' {
                b"'''".as_slice()
            } else {
                b"\"\"\"".as_slice()
            };
            i += 3;
            while i < bytes.len() {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(bytes.len());
                    continue;
                }
                if bytes[i..].starts_with(delim) {
                    i += 3;
                    break;
                }
                i += 1;
            }
            continue;
        }

        // Single-quoted string literal `'…'` (with `\'` and `''` escaping)
        if ch == b'\'' {
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(bytes.len());
                    continue;
                }
                if bytes[i] == b'\'' {
                    if !is_bigquery && bytes.get(i + 1) == Some(&b'\'') {
                        i += 2;
                    } else {
                        i += 1;
                        break;
                    }
                } else {
                    i += 1;
                }
            }
            continue;
        }

        // Double-quoted string literal (BigQuery / Databricks) or quoted identifier (Snowflake)
        if ch == b'"' {
            i += 1;
            while i < bytes.len() {
                if (is_bigquery || is_databricks) && bytes[i] == b'\\' {
                    i = (i + 2).min(bytes.len());
                    continue;
                }
                if bytes[i] == b'"' {
                    if !is_bigquery && bytes.get(i + 1) == Some(&b'"') {
                        i += 2;
                    } else {
                        i += 1;
                        break;
                    }
                } else {
                    i += 1;
                }
            }
            continue;
        }

        // Backtick-quoted identifier (BigQuery / Databricks)
        if (is_bigquery || is_databricks) && ch == b'`' {
            i += 1;
            while i < bytes.len() {
                if is_bigquery && bytes[i] == b'\\' {
                    i = (i + 2).min(bytes.len());
                    continue;
                }
                if bytes[i] == b'`' {
                    if is_databricks && bytes.get(i + 1) == Some(&b'`') {
                        i += 2;
                    } else {
                        i += 1;
                        break;
                    }
                } else {
                    i += 1;
                }
            }
            continue;
        }

        // BigQuery `@named_param` (not `@@system_var`)
        if is_bigquery && ch == b'@' {
            if bytes.get(i + 1) == Some(&b'@') {
                i += 2;
                while i < bytes.len() && is_param_ident_continue(bytes[i]) {
                    i += 1;
                }
                continue;
            }
            let prev_blocks =
                i > 0 && (is_param_ident_continue(bytes[i - 1]) || bytes[i - 1] == b'@');
            if !prev_blocks && bytes.get(i + 1).is_some_and(|&b| is_param_ident_start(b)) {
                let start = i;
                i += 2;
                while i < bytes.len() && is_param_ident_continue(bytes[i]) {
                    i += 1;
                }
                params.push(ScannedParam {
                    name: sql[start + 1..i].to_ascii_lowercase(),
                    span: ParameterSourceSpan { start, end: i },
                });
                continue;
            }
        }

        // Snowflake & Databricks `:named_param`
        // Exclude `::cast` and `col:field` / `arr[0]:field` / `fn():field` / `"col":field` paths.
        if (is_snowflake || is_databricks) && ch == b':' {
            if bytes.get(i + 1) == Some(&b':') {
                i += 2;
                continue;
            }
            let prev_blocks = i > 0
                && (is_param_ident_continue(bytes[i - 1])
                    || matches!(bytes[i - 1], b':' | b']' | b')' | b'"' | b'`'));
            if !prev_blocks && bytes.get(i + 1).is_some_and(|&b| is_param_ident_start(b)) {
                let start = i;
                i += 2;
                while i < bytes.len() && is_param_ident_continue(bytes[i]) {
                    i += 1;
                }
                params.push(ScannedParam {
                    name: sql[start + 1..i].to_ascii_lowercase(),
                    span: ParameterSourceSpan { start, end: i },
                });
                continue;
            }
        }

        // Snowflake `$named_var` (not `$$` dollar quotes, not `$1`, not `SYSTEM$TYPEOF`)
        if is_snowflake && ch == b'$' {
            let prev_blocks =
                i > 0 && (is_param_ident_continue(bytes[i - 1]) || bytes[i - 1] == b'$');
            if !prev_blocks && bytes.get(i + 1).is_some_and(|&b| is_param_ident_start(b)) {
                let start = i;
                i += 2;
                while i < bytes.len() && is_param_ident_continue(bytes[i]) {
                    i += 1;
                }
                params.push(ScannedParam {
                    name: sql[start + 1..i].to_ascii_lowercase(),
                    span: ParameterSourceSpan { start, end: i },
                });
                continue;
            }
        }

        // Databricks `${named_var}`
        if is_databricks
            && ch == b'$'
            && bytes.get(i + 1) == Some(&b'{')
            && bytes.get(i + 2).is_some_and(|&b| is_param_ident_start(b))
        {
            let start = i;
            let mut j = i + 3;
            while j < bytes.len() && is_param_ident_continue(bytes[j]) {
                j += 1;
            }
            if bytes.get(j) == Some(&b'}') {
                let name = sql[start + 2..j].to_ascii_lowercase();
                i = j + 1;
                params.push(ScannedParam {
                    name,
                    span: ParameterSourceSpan { start, end: i },
                });
                continue;
            }
        }

        i += 1;
    }

    (params, line_comments)
}

fn raw_string_prefix(bytes: &[u8], start: usize, allow_rb: bool) -> Option<(usize, u8)> {
    let b0 = *bytes.get(start)?;
    let b1 = *bytes.get(start + 1)?;
    if matches!(b0, b'r' | b'R') && matches!(b1, b'\'' | b'"') {
        return Some((start + 1, b1));
    }
    if allow_rb {
        let b2 = *bytes.get(start + 2)?;
        let is_rb = (matches!(b0, b'r' | b'R') && matches!(b1, b'b' | b'B'))
            || (matches!(b0, b'b' | b'B') && matches!(b1, b'r' | b'R'));
        if is_rb && matches!(b2, b'\'' | b'"') {
            return Some((start + 2, b2));
        }
    }
    None
}

fn significant_tokens(sql: &str) -> Vec<Token<'_>> {
    tokenize(sql)
        .into_iter()
        .filter(|token| {
            !matches!(
                token.kind,
                TokenKind::Whitespace | TokenKind::Comment | TokenKind::StringLiteral
            )
        })
        .collect()
}

fn declared_assigned_parameters(tokens: &[Token<'_>]) -> std::collections::BTreeSet<String> {
    let mut locals = std::collections::BTreeSet::new();
    let mut index = 0;
    while index < tokens.len() {
        if !token_eq(tokens[index], "DECLARE") {
            index += 1;
            continue;
        }
        index += 1;
        while index < tokens.len() && tokens[index].text != ";" {
            if is_parameter_token(tokens[index].text) {
                let name = normalize_parameter(tokens[index].text);
                let end = find_segment_end(tokens, index + 1);
                if tokens[index + 1..end].iter().any(|token| token.text == "=") {
                    locals.insert(name);
                }
                index = end;
            }
            index += 1;
        }
    }
    locals
}

fn declared_parameter_types(
    tokens: &[Token<'_>],
) -> std::collections::BTreeMap<String, QueryParameterType> {
    let mut types = std::collections::BTreeMap::new();
    let mut index = 0;
    while index < tokens.len() {
        if !token_eq(tokens[index], "DECLARE") {
            index += 1;
            continue;
        }
        index += 1;
        while index < tokens.len() && tokens[index].text != ";" {
            if is_parameter_token(tokens[index].text) {
                let name = normalize_parameter(tokens[index].text);
                if let Some(data_type) = tokens
                    .get(index + 1)
                    .map(|token| parameter_type_from_sql(token.text))
                {
                    types.insert(name, data_type);
                }
            }
            index += 1;
        }
    }
    types
}

#[derive(Default)]
struct ParsedHints {
    defaults: std::collections::BTreeMap<String, ParameterDefaultHint>,
    lookups: std::collections::BTreeMap<String, ParameterLookupHint>,
    diagnostics: Vec<QueryParameterDiagnostic>,
}

fn comment_hints(sql: &str) -> ParsedHints {
    let mut hints = ParsedHints::default();
    // Walk real `--` comment tokens instead of scanning raw lines: `--` inside
    // a string literal is data (it used to hijack the line and swallow the
    // actual hint), a `--` inside a block comment is not a hint source, and
    // token offsets stay correct on CRLF files where a manual line counter
    // drifts.
    for token in tokenize(sql) {
        if token.kind != TokenKind::Comment || !token.text.starts_with("--") {
            continue;
        }
        let line_start = sql[..token.start].rfind('\n').map_or(0, |index| index + 1);
        let before = &sql[line_start..token.start];
        let comment = token.text[2..].trim();
        let span = ParameterSourceSpan {
            start: token.start,
            end: token.end,
        };
        if let Some((name, expression)) = parse_default_hint(comment) {
            hints
                .defaults
                .insert(name, ParameterDefaultHint { expression, span });
        }
        if let Some(parameter_name) = last_parameter_on_line(before) {
            match parse_lookup_hint(comment, span) {
                Ok(Some(lookup)) => {
                    hints.lookups.insert(parameter_name, lookup);
                }
                Ok(None) => {}
                Err(message) => hints.diagnostics.push(QueryParameterDiagnostic {
                    message,
                    span: Some(span),
                }),
            }
        }
    }
    hints
}

fn parse_default_hint(comment: &str) -> Option<(String, String)> {
    let (name, expression) = comment.split_once('=')?;
    let name = name.trim();
    let name = name
        .strip_prefix("${")
        .and_then(|inner| inner.strip_suffix('}'))
        .unwrap_or_else(|| name.trim_start_matches(['@', ':', '$']));
    if name.is_empty() || name.contains(char::is_whitespace) || name.starts_with('{') {
        return None;
    }
    Some((name.to_ascii_lowercase(), expression.trim().to_string()))
}

fn parse_lookup_hint(
    comment: &str,
    span: ParameterSourceSpan,
) -> Result<Option<ParameterLookupHint>, String> {
    let Some(open) = comment.find('{') else {
        return Ok(None);
    };
    let Some(close) = comment[open + 1..].find('}').map(|idx| open + 1 + idx) else {
        return Err("lookup hint is missing closing }".to_string());
    };
    let target = comment[open + 1..close].trim();
    let rest = comment[close + 1..].trim();
    let Some(col_open) = rest.find('{') else {
        return Err("lookup hint is missing value column".to_string());
    };
    let Some(col_close) = rest[col_open + 1..].find('}').map(|idx| col_open + 1 + idx) else {
        return Err("lookup hint value column is missing closing }".to_string());
    };
    let value_column = rest[col_open + 1..col_close].trim().to_string();
    if value_column.is_empty() {
        return Err("lookup hint value column is empty".to_string());
    }
    let display_column = if let Some(pipe) = rest[col_close + 1..]
        .find('|')
        .map(|idx| col_close + 1 + idx)
    {
        let after_pipe = rest[pipe + 1..].trim();
        if after_pipe.starts_with('{') && after_pipe.ends_with('}') && after_pipe.len() > 2 {
            after_pipe[1..after_pipe.len() - 1].trim().to_string()
        } else {
            value_column.clone()
        }
    } else {
        value_column.clone()
    };
    let parts: Vec<_> = target
        .split('.')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect();
    let (schema, table) = match parts.as_slice() {
        [table] => (None, (*table).to_string()),
        [schema, table] => (Some((*schema).to_string()), (*table).to_string()),
        _ => return Err("lookup hint target must be {table} or {schema}.{table}".to_string()),
    };
    Ok(Some(ParameterLookupHint {
        schema,
        table,
        value_column,
        display_column,
        span,
    }))
}

fn last_parameter_on_line(line: &str) -> Option<String> {
    let mut last = None;
    for token in tokenize(line) {
        if token.kind == TokenKind::Identifier && is_parameter_token(token.text) {
            last = Some(normalize_parameter(token.text));
        }
    }
    last
}

fn parameter_type_from_sql(sql_type: &str) -> QueryParameterType {
    match sql_type.to_ascii_uppercase().as_str() {
        "BIT" => QueryParameterType::Boolean,
        "BIGINT" | "INT" | "SMALLINT" | "TINYINT" => QueryParameterType::Integer,
        "DECIMAL" | "FLOAT" | "MONEY" | "NUMERIC" | "REAL" | "SMALLMONEY" => {
            QueryParameterType::Decimal
        }
        "DATE" => QueryParameterType::Date,
        "DATETIME" | "DATETIME2" | "DATETIMEOFFSET" | "SMALLDATETIME" | "TIME" => {
            QueryParameterType::DateTime
        }
        "CHAR" | "NCHAR" | "NTEXT" | "NVARCHAR" | "TEXT" | "VARCHAR" => QueryParameterType::Text,
        _ => QueryParameterType::Unknown,
    }
}

fn find_segment_end(tokens: &[Token<'_>], start: usize) -> usize {
    tokens[start..]
        .iter()
        .position(|token| token.text == "," || token.text == ";")
        .map_or(tokens.len(), |offset| start + offset)
}

fn is_parameter_token(text: &str) -> bool {
    text.starts_with('@') && !text.starts_with("@@") && text.len() > 1
}

fn normalize_parameter(text: &str) -> String {
    text.trim_start_matches('@').to_ascii_lowercase()
}

fn token_eq(token: Token<'_>, keyword: &str) -> bool {
    token.text.eq_ignore_ascii_case(keyword)
}

/// Named Oracle binds with their `-- name = default` comment hints.
fn detect_oracle_parameters(sql: &str) -> QueryParameterSet {
    let hints = comment_hints(sql);
    let mut by_name = std::collections::BTreeMap::<String, QueryParameter>::new();
    for span in crate::oracle::binds::oracle_placeholder_spans(sql) {
        let Some(name) = sql[span.start..span.end].strip_prefix(':') else {
            continue;
        };
        let key = name.to_ascii_lowercase();
        by_name
            .entry(key.clone())
            .or_insert_with(|| QueryParameter {
                inferred_type: QueryParameterType::Unknown,
                default_hint: hints.defaults.get(&key).cloned(),
                lookup_hint: hints.lookups.get(&key).cloned(),
                name: key,
                occurrences: Vec::new(),
            })
            .occurrences
            .push(ParameterOccurrence { span });
    }
    QueryParameterSet {
        parameters: by_name.into_values().collect(),
        diagnostics: hints.diagnostics,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::oracle::binds::oracle_placeholder_spans;

    #[test]
    fn detects_external_parameters_and_spans() {
        let set = detect_query_parameters(
            "SELECT * FROM dbo.Orders WHERE CustomerId = @customerId AND Region = @region",
        );
        assert_eq!(
            set.parameters
                .iter()
                .map(|p| p.name.as_str())
                .collect::<Vec<_>>(),
            vec!["customerid", "region"]
        );
        assert_eq!(set.parameters[0].occurrences.len(), 1);
        assert!(set.diagnostics.is_empty());
    }

    #[test]
    fn excludes_declared_assigned_local_variables() {
        let set = detect_query_parameters("DECLARE @local int = 1; SELECT @local, @external");
        assert_eq!(
            set.parameters
                .iter()
                .map(|p| p.name.as_str())
                .collect::<Vec<_>>(),
            vec!["external"]
        );
    }

    #[test]
    fn parses_default_and_lookup_hints() {
        let set = detect_query_parameters(
            "SELECT * FROM dbo.Orders WHERE CreatedAt >= @yesterday -- yesterday = dateadd(day,-1,getdate())\n  AND CustomerId = @customer -- {dbo.Customers} {CustomerId}|{Name}",
        );
        let yesterday = set
            .parameters
            .iter()
            .find(|p| p.name == "yesterday")
            .unwrap();
        assert_eq!(
            yesterday.default_hint.as_ref().unwrap().expression,
            "dateadd(day,-1,getdate())"
        );
        let customer = set
            .parameters
            .iter()
            .find(|p| p.name == "customer")
            .unwrap();
        let lookup = customer.lookup_hint.as_ref().unwrap();
        assert_eq!(lookup.schema.as_deref(), Some("dbo"));
        assert_eq!(lookup.table, "Customers");
        assert_eq!(lookup.value_column, "CustomerId");
        assert_eq!(lookup.display_column, "Name");
    }

    #[test]
    fn string_literals_cannot_hijack_hint_comments() {
        // The `--` inside the string is data; the real comment after it must
        // still parse as a lookup hint for @id.
        let set = detect_query_parameters(
            "SELECT * FROM t WHERE note = '--not a comment' AND id = @id -- {dbo.T} {Id}|{Name}",
        );
        let id = set.parameters.iter().find(|p| p.name == "id").unwrap();
        let lookup = id.lookup_hint.as_ref().unwrap();
        assert_eq!(lookup.schema.as_deref(), Some("dbo"));
        assert_eq!(lookup.table, "T");
        assert_eq!(lookup.display_column, "Name");

        // A `--` inside a block comment is not a line-comment hint source.
        let set = detect_query_parameters("/* -- fake = 1 */ SELECT @fake");
        assert!(set.parameters[0].default_hint.is_none());
    }

    #[test]
    fn ignores_comments_strings_and_system_variables() {
        let set = detect_query_parameters("-- @comment\nSELECT '@string', @@spid, @real");
        assert_eq!(set.parameters.len(), 1);
        assert_eq!(set.parameters[0].name, "real");
    }

    #[test]
    fn bigquery_detects_named_params_and_ignores_system_vars_and_literals() {
        let sql = r#"
            # @in_hash_comment
            SELECT
                @@project_id,
                '@in_single',
                "@in_double",
                r'@in_raw\',
                '''@in_triple''',
                `@in_backtick`,
                @start_date,
                @region -- region = 'US'
            FROM d.t
            WHERE region = @region
        "#;
        let set = detect_query_parameters_for(sql, DatabaseType::BigQuery);
        let names: Vec<&str> = set.parameters.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, vec!["region", "start_date"]);
        let region = set.parameters.iter().find(|p| p.name == "region").unwrap();
        assert_eq!(region.occurrences.len(), 2);
        assert_eq!(region.default_hint.as_ref().unwrap().expression, "'US'");
        for occ in &region.occurrences {
            assert_eq!(&sql[occ.span.start..occ.span.end], "@region");
        }
    }

    #[test]
    fn snowflake_detects_colon_and_dollar_params_while_ignoring_paths_casts_and_dollar_quotes() {
        let sql = r#"
            // $in_slash_comment :also_comment
            SELECT
                payload:user_id::STRING,
                arr[0]:nested_key,
                parse_json(x):field,
                "col":quoted_path,
                SYSTEM$TYPEOF(x),
                $1,
                $$:in_dollar_quote $also_dollar_quote$$,
                ':in_single_quote\' $still_quote',
                :start_date,
                $tenant_id
            FROM events
            WHERE dt >= :start_date AND tenant = $tenant_id
        "#;
        let set = detect_query_parameters_for(sql, DatabaseType::Snowflake);
        let names: Vec<&str> = set.parameters.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, vec!["start_date", "tenant_id"]);
        let start = set
            .parameters
            .iter()
            .find(|p| p.name == "start_date")
            .unwrap();
        assert_eq!(start.occurrences.len(), 2);
        assert_eq!(
            &sql[start.occurrences[0].span.start..start.occurrences[0].span.end],
            ":start_date"
        );
        let tenant = set
            .parameters
            .iter()
            .find(|p| p.name == "tenant_id")
            .unwrap();
        assert_eq!(tenant.occurrences.len(), 2);
        assert_eq!(
            &sql[tenant.occurrences[0].span.start..tenant.occurrences[0].span.end],
            "$tenant_id"
        );
    }

    #[test]
    fn databricks_detects_colon_and_brace_params_while_ignoring_casts_paths_and_literals() {
        let sql = r#"
            -- :in_comment ${in_comment}
            SELECT
                val::INT,
                variant_col:field,
                arr[0]:elem,
                `:in_backtick`,
                r':in_raw\',
                $$:in_dollar ${in_dollar}$$,
                ':in_string ${in_string}',
                :min_amount,
                ${target_env}
            FROM main.sales.orders
            WHERE amount >= :min_amount AND env = ${target_env}
        "#;
        let set = detect_query_parameters_for(sql, DatabaseType::Databricks);
        let names: Vec<&str> = set.parameters.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, vec!["min_amount", "target_env"]);
        let min_amount = set
            .parameters
            .iter()
            .find(|p| p.name == "min_amount")
            .unwrap();
        assert_eq!(min_amount.occurrences.len(), 2);
        assert_eq!(
            &sql[min_amount.occurrences[0].span.start..min_amount.occurrences[0].span.end],
            ":min_amount"
        );
        let env = set
            .parameters
            .iter()
            .find(|p| p.name == "target_env")
            .unwrap();
        assert_eq!(env.occurrences.len(), 2);
        assert_eq!(
            &sql[env.occurrences[0].span.start..env.occurrences[0].span.end],
            "${target_env}"
        );
    }

    fn oracle_names(sql: &str) -> Vec<&str> {
        oracle_placeholder_spans(sql)
            .iter()
            .map(|s| &sql[s.start..s.end])
            .collect()
    }

    #[test]
    fn oracle_binds_become_named_parameters() {
        let sql = "SELECT * FROM &owner..emp WHERE id = :Emp_Id AND x = :emp_id -- emp_id = 7\n";
        let set = detect_query_parameters_for(sql, DatabaseType::Oracle);
        assert_eq!(set.parameters.len(), 1);
        assert_eq!(set.parameters[0].name, "emp_id");
        assert_eq!(set.parameters[0].occurrences.len(), 2);
        assert_eq!(
            set.parameters[0].default_hint.as_ref().unwrap().expression,
            "7"
        );
    }

    #[test]
    fn oracle_finds_binds_in_sql_and_anonymous_blocks() {
        for (sql, expected) in [
            ("SELECT :a, :b FROM dual WHERE c=:a", vec![":a", ":b", ":a"]),
            ("BEGIN p(:x, y => :y#1); END;\n/", vec![":x", ":y#1"]),
            ("DECLARE n NUMBER := :n; BEGIN NULL; END;", vec![":n"]),
            ("INSERT INTO t (a, b) VALUES (:a, :b)", vec![":a", ":b"]),
            ("INSERT INTO t VALUES (?, ?2)", vec!["?", "?2"]),
            ("PROMPT don't\nSELECT :a FROM dual;", vec![":a"]),
            ("SELECT JSON_OBJECT('k':v, 'n' : :n) FROM t", vec![":n"]),
            (
                "CREATE TRIGGER t BEFORE INSERT ON x BEGIN :new.a := 1; END;\n/\nSELECT :a FROM dual;",
                vec![":a"],
            ),
        ] {
            assert_eq!(oracle_names(sql), expected, "{sql}");
        }
    }

    #[test]
    fn oracle_leaves_everything_else_alone() {
        for sql in [
            "CREATE OR REPLACE EDITIONABLE TRIGGER t BEFORE UPDATE ON x REFERENCING NEW AS n FOR EACH ROW BEGIN :n.a := :OLD.a; END;",
            "-- header\nCREATE OR REPLACE PROCEDURE p IS BEGIN EXECUTE IMMEDIATE 'x' USING :v; END;\n/",
            "CREATE PACKAGE BODY p AS PROCEDURE a IS BEGIN q(:v); END; END;",
            "BEGIN x := 1; y:=2; <<lbl>> NULL; END;",
            "BEGIN :out := f(1); q(:out); END;",
            "BEGIN SELECT a, b INTO :a, :b FROM t; END;",
            "SELECT '12:30:ss :x', q'[it's :y]', q'{:z}' FROM dual /* :c */ -- :d",
            "PROMPT value of :x\nREM :y\nSELECT 1 FROM dual;",
            "SELECT \"a :b\" FROM &tbl WHERE x = &&y",
        ] {
            assert_eq!(oracle_names(sql), Vec::<&str>::new(), "{sql}");
        }
    }
}
