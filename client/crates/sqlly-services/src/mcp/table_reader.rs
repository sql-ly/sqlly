//! Which tables a statement names, as the engine that runs it reads it. For
//! the lists that keep agents away from tables ([`super::table_policy`]).
//!
//! What cannot be read or named is an error, never an empty answer.

use std::collections::{HashMap, HashSet};
use std::ops::ControlFlow;

use sqlly_core::{ConnectionKind, DatabaseType};
use sqlly_intel::query::safety::reads_duckdb_files;
use sqlparser::ast::InTarget;
use sqlparser::ast::{
    AccessExpr, Expr, FunctionArg, FunctionArgExpr, FunctionArguments, Ident, JoinOperator,
    ObjectName, Query, Select, SetExpr, Statement, TableFactor, Value, Visit, Visitor,
    visit_relations,
};
use sqlparser::dialect::{self, Dialect, GenericDialect};
use sqlparser::parser::Parser;
use sqlparser::tokenizer::{Token, Tokenizer};

/// Statements longer than this are refused rather than read.
const MAX_BYTES: usize = 2_000_000;
/// The syntax tree of a long chain (`a OR b OR …`) is as deep as the chain,
/// and is read and dropped by recursion.
const ROOMY_STACK: usize = 512 * 1024 * 1024;
const SHORT: usize = 8_000;

/// A table as a statement names it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct Named {
    /// From the left. A part that was left out (`hr..salaries`) is empty.
    pub parts: Vec<String>,
    /// `*` in the last part stands for more tables (BigQuery).
    pub wildcard: bool,
    /// It may be something else, so only a deny rule counts for it: an array
    /// of a table, or a name with a dot in it read as two.
    pub only_deny: bool,
}

impl Named {
    pub fn text(&self) -> String {
        self.parts.join(".")
    }
}

#[derive(Debug, Default, PartialEq)]
pub(super) struct Reads {
    pub tables: Vec<Named>,
    /// It changes the database or schema that a name without one is in.
    pub moves: bool,
    /// The databases that it goes to with `USE`.
    pub used: Vec<String>,
    /// It asks the server about its objects (`SHOW`, `DESCRIBE`). These are
    /// all words in it; which of them is a table is not known.
    pub about: Option<Vec<String>>,
    /// The names in a statement that changes objects or rights, where the
    /// parser does not say which of them are tables.
    pub mentions: Vec<String>,
}

/// Why a statement is refused, and what to write instead.
pub(super) type Unread = String;

fn dialects(engine: DatabaseType) -> Vec<&'static dyn Dialect> {
    vec![match engine.connection_kind() {
        ConnectionKind::Tds => &dialect::MsSqlDialect {},
        ConnectionKind::PostgresWire => &dialect::PostgreSqlDialect {},
        ConnectionKind::MySqlWire => &dialect::MySqlDialect {},
        ConnectionKind::SqliteFile | ConnectionKind::HranaHttp => &dialect::SQLiteDialect {},
        ConnectionKind::DuckDbFile => &dialect::DuckDbDialect,
        ConnectionKind::OracleNet => &dialect::OracleDialect,
        ConnectionKind::SnowflakeHttp => &dialect::SnowflakeDialect,
        ConnectionKind::BigQueryHttp => &dialect::BigQueryDialect,
        ConnectionKind::DatabricksHttp => &dialect::DatabricksDialect,
        ConnectionKind::RedshiftWire => &dialect::RedshiftSqlDialect {},
        ConnectionKind::ClickHouseHttp => &dialect::ClickHouseDialect {},
        ConnectionKind::LanceLocal
        | ConnectionKind::Drda
        | ConnectionKind::Odbc
        | ConnectionKind::HttpApi
        | ConnectionKind::Proprietary
        | ConnectionKind::KustoHttp
        | ConnectionKind::AnalysisServicesHttp
        | ConnectionKind::DocStore
        | ConnectionKind::Resp => &GenericDialect,
    }]
}

const PLAIN: &str = "Write it in a plainer way, with each table as schema.table after FROM, JOIN, \
                     INTO, UPDATE or DELETE FROM";

/// The tables that `sql` names on `engine`.
pub(super) fn read(engine: DatabaseType, sql: &str) -> Result<Reads, Unread> {
    roomy(sql, || read_here(engine, sql, false, false))
}

/// The same on a connection where AI may read files: these are no tables of
/// the database, so the lists have nothing to say about them.
pub(super) fn read_beside_files(engine: DatabaseType, sql: &str) -> Result<Reads, Unread> {
    let files = engine.connection_kind() == ConnectionKind::DuckDbFile;
    roomy(sql, || read_here(engine, sql, false, files))
}

/// The same for the text of a view, as the server prints it.
pub(super) fn read_view(engine: DatabaseType, text: &str) -> Result<Reads, Unread> {
    roomy(text, || read_here(engine, text, true, false))
}

fn roomy(sql: &str, read: impl FnOnce() -> Result<Reads, Unread> + Send) -> Result<Reads, Unread> {
    if sql.len() > MAX_BYTES {
        return Err("it is too long. Send a shorter one".into());
    }
    if sql.len() < SHORT {
        return read();
    }
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .stack_size(ROOMY_STACK)
            .spawn_scoped(scope, read)
            .ok()
            .and_then(|thread| thread.join().ok())
            .unwrap_or_else(|| Err("it is too long. Send a shorter one".into()))
    })
}

fn read_here(engine: DatabaseType, sql: &str, is_view: bool, files: bool) -> Result<Reads, Unread> {
    let kind = engine.connection_kind();
    if kind == ConnectionKind::MySqlWire
        && ["/*!", "/*m!", "/*M!", "/*t!", "/*T!"]
            .iter()
            .any(|own| sql.contains(own))
    {
        return Err("it has a comment that the server runs. Leave the comment out".into());
    }
    if has_a_disputed_line_end(sql) {
        return Err("a comment in it ends in an unusual line break. Leave the comment out".into());
    }
    if nests_a_comment(sql) {
        return Err("it has a comment in a comment. Leave the comments out".into());
    }
    let first = first_word(sql);
    let asks = ["show", "desc", "describe", "pragma", "list"].contains(&first.as_str());
    let mut parsed = None;
    for dialect in dialects(engine) {
        if let Ok(statements) = Parser::parse_sql(dialect, sql) {
            parsed = Some(statements);
        } else {
            parsed = rewritten(kind, dialect, sql, is_view).and_then(|tokens| {
                Parser::new(dialect)
                    .with_tokens(tokens)
                    .parse_statements()
                    .ok()
            });
        }
    }
    let Some(statements) = parsed else {
        // The parsers know few of these, and none of them reads rows.
        if asks && !sql.trim_end().trim_end_matches(';').contains(';') {
            return Ok(about(sql));
        }
        return Err(format!("it could not be read. {PLAIN}"));
    };
    if asks || matches!(statements.as_slice(), [Statement::ExplainTable { .. }]) {
        return if statements.len() == 1 {
            Ok(about(sql))
        } else {
            Err("it asks about an object and does something else as well. \
                 Send one statement at a time"
                .into())
        };
    }
    let mut reader = Reader {
        engine: kind,
        files,
        frames: Vec::new(),
        skip: HashSet::new(),
        apart: HashSet::new(),
        arrays: HashSet::new(),
        seen: HashSet::new(),
        reads: Reads::default(),
        shows_statistics: shows_statistics(kind, sql),
        names_objects: false,
    };
    for statement in &statements {
        if let ControlFlow::Break(why) = statement.visit(&mut reader) {
            return Err(why);
        }
    }
    if reader.names_objects {
        reader.reads.mentions = mentions(sql);
    }
    if is_view
        && kind == ConnectionKind::ClickHouseHttp
        && let Some(parts) = dialects(engine)
            .first()
            .and_then(|own| target_of_view(*own, sql))
    {
        reader.push(Named {
            parts,
            wildcard: false,
            only_deny: false,
        });
    }
    Ok(reader.reads)
}

/// The same statement for the parser where it does not know the engine's own
/// syntax. Every name that may be a table must stay in it.
fn rewritten(
    kind: ConnectionKind,
    dialect: &dyn Dialect,
    sql: &str,
    is_view: bool,
) -> Option<Vec<Token>> {
    let tokens = Tokenizer::new(dialect, sql).tokenize().ok()?;
    let mut tokens: Vec<Token> = tokens
        .into_iter()
        .filter(|token| !matches!(token, Token::Whitespace(_)))
        .collect();
    let mut shorter = false;
    if is_view && let Some(query) = query_of_view(&tokens) {
        tokens = query;
        shorter = true;
    }
    match kind {
        ConnectionKind::Tds => Some(plain_tsql(&tokens)),
        ConnectionKind::MySqlWire => Some(plain_mysql(&tokens)),
        ConnectionKind::ClickHouseHttp => Some(plain_clickhouse(tokens)),
        _ => shorter.then_some(tokens),
    }
}

/// The table that holds the rows of a ClickHouse view:
/// `CREATE MATERIALIZED VIEW … TO <table> … AS`. Not `TO INNER UUID '…'`,
/// which is a table of the view's own.
fn target_of_view(dialect: &dyn Dialect, sql: &str) -> Option<Vec<String>> {
    let tokens = Tokenizer::new(dialect, sql).tokenize().ok()?;
    let tokens: Vec<Token> = tokens
        .into_iter()
        .filter(|token| !matches!(token, Token::Whitespace(_)))
        .collect();
    // Past the word after it, which is a name even if it is `to`.
    let mut at = tokens.iter().position(|own| is_word(Some(own), "view"))? + 2;
    while !is_word(tokens.get(at), "to") || tokens.get(at - 1) == Some(&Token::Period) {
        if is_word(tokens.get(at), "as") && tokens.get(at - 1) != Some(&Token::Period) {
            return None;
        }
        at = match tokens.get(at)? {
            Token::LParen => closes(&tokens, at)?,
            _ => at + 1,
        };
    }
    if is_word(tokens.get(at + 1), "inner") && is_word(tokens.get(at + 2), "uuid") {
        return None;
    }
    let mut parts = Vec::new();
    while let Some(Token::Word(word)) = tokens.get(at + 1) {
        parts.push(word.value.clone());
        if tokens.get(at + 2) != Some(&Token::Period) {
            break;
        }
        at += 2;
    }
    Some(parts).filter(|parts| !parts.is_empty())
}

/// `CREATE VIEW … AS <query>` without what engines write around the query:
/// `WITH SCHEMABINDING`, `FORCE EDITIONABLE`, `WITH CHECK OPTION`.
fn query_of_view(tokens: &[Token]) -> Option<Vec<Token>> {
    if !is_word(tokens.first(), "create") && !is_word(tokens.first(), "alter") {
        return None;
    }
    let mut at = tokens.iter().position(|own| is_word(Some(own), "view"))?;
    while !is_word(tokens.get(at), "as") {
        at = match tokens.get(at)? {
            Token::LParen => closes(tokens, at)?,
            _ => at + 1,
        };
    }
    let mut query = &tokens[at + 1..];
    while let [rest @ .., Token::SemiColon] = query {
        query = rest;
    }
    const ENDS: [&[&str]; 7] = [
        &["with", "check", "option"],
        &["with", "cascaded", "check", "option"],
        &["with", "local", "check", "option"],
        &["with", "read", "only"],
        &["with", "no", "schema", "binding"],
        &["with", "data"],
        &["with", "no", "data"],
    ];
    for end in ENDS {
        if let Some(start) = query.len().checked_sub(end.len())
            && end
                .iter()
                .zip(&query[start..])
                .all(|(own, token)| is_word(Some(token), own))
        {
            query = &query[..start];
            break;
        }
    }
    Some(query.to_vec())
}

fn is_word(token: Option<&Token>, own: &str) -> bool {
    matches!(token, Some(Token::Word(word))
        if word.quote_style.is_none() && word.value.eq_ignore_ascii_case(own))
}

/// The end of the brackets that open at `at`: the index after the last one.
fn closes(tokens: &[Token], at: usize) -> Option<usize> {
    let mut depth = 0_usize;
    for (index, token) in tokens.iter().enumerate().skip(at) {
        match token {
            Token::LParen | Token::LBracket | Token::LBrace => depth += 1,
            Token::RParen | Token::RBracket | Token::RBrace => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(index + 1);
                }
            }
            _ => {}
        }
    }
    None
}

/// `OPTION (…)` at the end of a statement, and `GROUPING SETS ((a), ())`.
fn plain_tsql(tokens: &[Token]) -> Vec<Token> {
    let mut plain = Vec::with_capacity(tokens.len());
    let mut at = 0;
    // Where the grouping sets that are open end.
    let mut sets = 0;
    while let Some(token) = tokens.get(at) {
        let opens = |at: usize| tokens.get(at) == Some(&Token::LParen);
        if is_word(Some(token), "option")
            && opens(at + 1)
            && let Some(end) = closes(tokens, at + 1)
            && matches!(tokens.get(end), None | Some(Token::SemiColon))
            && !tokens[at..end]
                .iter()
                .any(|own| is_word(Some(own), "select"))
        {
            at = end;
            continue;
        }
        if is_word(Some(token), "grouping") && is_word(tokens.get(at + 1), "sets") && opens(at + 2)
        {
            sets = closes(tokens, at + 2).unwrap_or(0);
            plain.push(Token::make_word("grouping_sets", None));
            at += 2;
            continue;
        }
        plain.push(token.clone());
        if at < sets && *token == Token::LParen && tokens.get(at + 1) == Some(&Token::RParen) {
            plain.push(Token::make_word("NULL", None));
        }
        at += 1;
    }
    plain
}

/// `CAST(a AS CHAR(7) CHARSET utf8mb4)`, as the server prints it in a view.
/// Only where the bracket closes behind it, so no other name can go.
fn plain_mysql(tokens: &[Token]) -> Vec<Token> {
    let mut plain = Vec::with_capacity(tokens.len());
    let mut at = 0;
    while let Some(token) = tokens.get(at) {
        plain.push(token.clone());
        at += 1;
        if !is_word(Some(token), "as") || !is_word(tokens.get(at), "char") {
            continue;
        }
        let mut end = at + 1;
        if tokens.get(end) == Some(&Token::LParen) {
            end = closes(tokens, end).unwrap_or(end);
        }
        let named = if is_word(tokens.get(end), "charset") {
            end + 1
        } else if is_word(tokens.get(end), "character") && is_word(tokens.get(end + 1), "set") {
            end + 2
        } else {
            continue;
        };
        if matches!(tokens.get(named), Some(Token::Word(_)))
            && tokens.get(named + 1) == Some(&Token::RParen)
        {
            plain.extend_from_slice(&tokens[at..end]);
            at = named + 1;
        }
    }
    plain
}

/// `WITH 5 AS x`, and `a ? b : c`.
fn plain_clickhouse(tokens: Vec<Token>) -> Vec<Token> {
    let mut plain = Vec::with_capacity(tokens.len());
    // How many `?` are open, for each open bracket and outside of them.
    let mut asked = vec![0_usize];
    for token in tokens {
        let open = asked.len() - 1;
        match token {
            // No operand is lost, and what the result is does not matter.
            Token::Question => {
                asked[open] += 1;
                plain.push(Token::make_word("AND", None));
            }
            Token::Placeholder(own) if own.starts_with('?') => {
                asked[open] += 1;
                plain.push(Token::make_word("AND", None));
                if own.len() > 1 {
                    plain.push(Token::Number(own[1..].to_string(), false));
                }
            }
            Token::Colon if asked[open] > 0 => {
                asked[open] -= 1;
                plain.push(Token::make_word("OR", None));
            }
            token => {
                match token {
                    Token::LParen | Token::LBracket | Token::LBrace => asked.push(0),
                    Token::RParen | Token::RBracket | Token::RBrace if open > 0 => {
                        asked.pop();
                    }
                    _ => {}
                }
                plain.push(token);
            }
        }
    }
    let mut at = 0;
    while at < plain.len() {
        if is_word(plain.get(at), "with")
            && let Some((end, queries)) = with_queries(&plain, at + 1)
        {
            plain.splice(at + 1..end, queries);
        }
        at += 1;
    }
    plain
}

/// The items after a `WITH` up to its `SELECT`, each `expression AS name` as
/// a query of its own. That gets a name that no statement can have: a table
/// called `name` is still that table.
fn with_queries(tokens: &[Token], start: usize) -> Option<(usize, Vec<Token>)> {
    let mut queries = Vec::new();
    let mut changed = false;
    let mut from = start;
    let mut at = start;
    loop {
        let token = tokens.get(at)?;
        let ends = is_word(Some(token), "select");
        if !ends && *token != Token::Comma {
            match token {
                Token::LParen | Token::LBracket | Token::LBrace => at = closes(tokens, at)?,
                Token::RParen | Token::RBracket | Token::RBrace | Token::SemiColon => return None,
                _ => at += 1,
            }
            continue;
        }
        match &tokens[from..at] {
            [Token::Word(_), own, Token::LParen, ..] if is_word(Some(own), "as") => {
                queries.extend_from_slice(&tokens[from..at]);
            }
            [value @ .., own, Token::Word(_)] if is_word(Some(own), "as") && !value.is_empty() => {
                changed = true;
                queries.push(Token::make_word(&format!("value {at}"), Some('`')));
                queries.extend([Token::make_word("AS", None), Token::LParen]);
                queries.push(Token::make_word("SELECT", None));
                queries.extend_from_slice(value);
                queries.push(Token::RParen);
            }
            _ => return None,
        }
        if ends {
            return changed.then_some((at, queries));
        }
        queries.push(Token::Comma);
        at += 1;
        from = at;
    }
}

/// All names in the text, strings and comments included.
pub(super) fn mentions(sql: &str) -> Vec<String> {
    let plain: String = sql
        .chars()
        .filter(|c| !matches!(c, '"' | '`' | '[' | ']'))
        .collect();
    let mut seen = HashSet::new();
    plain
        .split(|c: char| !(c.is_alphanumeric() || matches!(c, '_' | '$' | '#' | '.')))
        .map(|chain| chain.trim_matches('.'))
        .filter(|chain| !chain.is_empty() && seen.insert(chain.to_string()))
        .map(str::to_string)
        .collect()
}

fn first_word(sql: &str) -> String {
    let mut rest = sql.trim_start();
    loop {
        let after = if rest.starts_with("--") {
            rest.split_once('\n').map(|(_, after)| after)
        } else if rest.starts_with("/*") {
            rest.split_once("*/").map(|(_, after)| after)
        } else {
            break;
        };
        rest = after.unwrap_or("").trim_start();
    }
    let word = |c: char| !c.is_ascii_alphabetic();
    rest.split(word).next().unwrap_or("").to_ascii_lowercase()
}

fn about(sql: &str) -> Reads {
    let words = sql
        .split(|c: char| !(c.is_alphanumeric() || matches!(c, '_' | '$' | '#')))
        .filter(|word| !word.is_empty())
        .map(str::to_string)
        .collect();
    Reads {
        about: Some(words),
        ..Reads::default()
    }
}

/// A line comment ends at a lone `\r`, U+2028 or U+2029 on some engines only.
fn has_a_disputed_line_end(sql: &str) -> bool {
    sql.split('\n').any(|line| {
        let line = line.strip_suffix('\r').unwrap_or(line);
        let end = line.rfind(['\r', '\u{2028}', '\u{2029}']);
        end.is_some_and(|end| {
            ["--", "#", "//"]
                .iter()
                .any(|own| line[..end].contains(own))
        })
    })
}

/// Engines differ in where such a comment ends. A string may look like one,
/// which is rare enough to refuse.
fn nests_a_comment(sql: &str) -> bool {
    let mut rest = sql;
    while let Some((_, after)) = rest.split_once("/*") {
        let (inside, outside) = after.split_once("*/").unwrap_or((after, ""));
        if inside.contains("/*") {
            return true;
        }
        rest = outside;
    }
    false
}

/// Oracle's list of columns has the smallest and largest value of each, and
/// ClickHouse's list of parts the values that a table is divided by.
fn shows_statistics(kind: ConnectionKind, sql: &str) -> bool {
    let sql = sql.to_ascii_lowercase();
    if kind == ConnectionKind::ClickHouseHttp {
        let mut words = sql.split(|c: char| !c.is_alphanumeric() && c != '_');
        // The name and the path of a part begin with the value.
        let parts = [
            "partition",
            "part_name",
            "path",
            "min_",
            "max_",
            "merged_from",
        ];
        return parts.iter().any(|own| sql.contains(own))
            || words.any(|own| matches!(own, "name" | "columns"))
            || sql.replace("count(*)", "").contains('*');
    }
    sql.contains("low_value") || sql.contains("high_value") || sql.contains('*')
}

/// Catalog views with values that the server took from tables. `own` is the
/// name from the left.
fn holds_values(kind: ConnectionKind, own: &[String], shows_statistics: bool) -> bool {
    let mut parts = own.iter().rev().map(|part| part.to_ascii_lowercase());
    let name = parts.next().unwrap_or_default();
    let schema = parts.next().unwrap_or_default();
    match kind {
        ConnectionKind::PostgresWire | ConnectionKind::RedshiftWire => matches!(
            name.as_str(),
            "pg_stats"
                | "pg_statistic"
                | "pg_stats_ext"
                | "pg_stats_ext_exprs"
                | "pg_statistic_ext_data"
        ),
        ConnectionKind::MySqlWire => matches!(
            name.as_str(),
            "column_statistics"
                | "column_stats"
                | "data_locks"
                | "innodb_ft_index_cache"
                | "innodb_ft_index_table"
                | "innodb_locks"
        ),
        ConnectionKind::ClickHouseHttp => {
            let is_list = name.ends_with("parts") || name.ends_with("parts_columns");
            schema == "system" && shows_statistics && (is_list || name == "part_log")
        }
        ConnectionKind::BigQueryHttp => schema == "information_schema" && name == "partitions",
        ConnectionKind::SqliteFile | ConnectionKind::HranaHttp => {
            matches!(name.as_str(), "sqlite_stat3" | "sqlite_stat4")
        }
        ConnectionKind::OracleNet => {
            let own = ["all_", "dba_", "user_", "cdb_"]
                .iter()
                .find_map(|start| name.strip_prefix(start));
            own.is_some_and(|own| {
                own.ends_with("histograms")
                    || own.ends_with("col_statistics")
                    || shows_statistics && matches!(own, "tab_columns" | "tab_cols")
            })
        }
        _ => false,
    }
}

/// The refusal for a catalog view with values of tables, by its name.
pub(super) fn statistics(engine: DatabaseType, name: &str) -> Option<String> {
    let trim = |c: char| matches!(c, '"' | '`' | '[' | ']') || c.is_whitespace();
    let parts: Vec<String> = name
        .split('.')
        .map(|part| part.trim_matches(trim).to_string())
        .collect();
    let last = parts.last()?;
    holds_values(engine.connection_kind(), &parts, true).then(|| of_all_tables(last))
}

/// The same for the short names in a statement on ClickHouse's `system`.
pub(super) fn statistics_in_system(sql: &str, tables: &[Named]) -> Option<String> {
    let kind = ConnectionKind::ClickHouseHttp;
    let shows = shows_statistics(kind, sql);
    tables.iter().find_map(|table| {
        let [name] = table.parts.as_slice() else {
            return None;
        };
        let own = ["system".to_string(), name.clone()];
        holds_values(kind, &own, shows).then(|| of_all_tables(name))
    })
}

fn of_all_tables(name: &str) -> String {
    format!("`{name}` holds values from all tables. Use profile_table on a table that you may read")
}

/// Functions in place of a table that read only their arguments.
fn is_harmless_table_function(name: &str) -> bool {
    matches!(
        name,
        "unnest"
            | "generate_series"
            | "generate_subscripts"
            | "range"
            | "flatten"
            | "split_to_table"
            | "strtok_split_to_table"
            | "generator"
            | "numbers"
            | "numbers_mt"
            | "zeros"
            | "openjson"
            | "string_split"
            | "string_to_table"
            | "json_each"
            | "json_tree"
            | "json_each_text"
            | "jsonb_each"
            | "jsonb_each_text"
            | "json_array_elements"
            | "json_array_elements_text"
            | "jsonb_array_elements"
            | "jsonb_array_elements_text"
            | "json_object_keys"
            | "jsonb_object_keys"
            | "json_to_record"
            | "jsonb_to_record"
            | "json_to_recordset"
            | "jsonb_to_recordset"
            | "jsonb_path_query"
            | "json_table"
            | "xmltable"
            | "xmlsequence"
            | "regexp_split_to_table"
            | "regexp_matches"
            | "explode"
            | "explode_outer"
            | "posexplode"
            | "posexplode_outer"
            | "inline"
            | "inline_outer"
            | "stack"
            | "json_tuple"
            | "values"
    )
}

/// SQL Server's own functions about the server and its objects.
fn is_tsql_system_function(name: &str) -> bool {
    matches!(
        name,
        "dm_db_database_page_allocations"
            | "dm_db_index_operational_stats"
            | "dm_db_index_physical_stats"
            | "dm_db_missing_index_columns"
            | "dm_db_stats_properties"
            | "dm_exec_cursors"
            | "dm_exec_input_buffer"
            | "dm_exec_plan_attributes"
            | "dm_exec_query_plan"
            | "dm_exec_query_statistics_xml"
            | "dm_exec_sql_text"
            | "dm_exec_text_query_plan"
            | "dm_io_virtual_file_stats"
            | "dm_os_volume_stats"
            | "dm_sql_referenced_entities"
            | "dm_sql_referencing_entities"
            | "fn_helpcollations"
            | "fn_my_permissions"
            | "fn_virtualfilestats"
    )
}

/// `FROM orders (NOLOCK)`, the old way to write a hint.
fn are_tsql_hints(args: &[FunctionArg]) -> bool {
    let hint = |arg: &FunctionArg| {
        matches!(arg, FunctionArg::Unnamed(FunctionArgExpr::Expr(Expr::Identifier(own)))
            if matches!(own.value.to_ascii_lowercase().as_str(),
                "nolock" | "readuncommitted" | "readcommitted" | "readpast" | "repeatableread"
                    | "serializable" | "holdlock" | "updlock" | "rowlock" | "paglock" | "tablock"
                    | "tablockx" | "xlock" | "nowait" | "snapshot"))
    };
    !args.is_empty() && args.iter().all(hint)
}

/// `o.data.nodes('/a')` of SQL Server takes the parts of an XML column. A
/// function of the database can be called `nodes` too, but not with a path.
fn takes_xml_apart(own: &[&Ident], args: &[FunctionArg]) -> bool {
    let path = match args {
        [FunctionArg::Unnamed(FunctionArgExpr::Expr(Expr::Value(value)))] => match &value.value {
            Value::SingleQuotedString(path) | Value::NationalStringLiteral(path) => path.trim(),
            _ => return false,
        },
        _ => return false,
    };
    own.len() > 1
        && own.last().is_some_and(|own| own.value == "nodes")
        && path.starts_with(['/', '.', '('])
}

/// Functions in a select list that read a table named in a string.
fn reads_a_named_table(name: &str) -> bool {
    name.ends_with("_to_xml")
        || name.ends_with("_to_xmlschema")
        || name.ends_with("_xml_and_xmlschema")
        || name.starts_with("joinget")
        || name.starts_with("dblink")
        // ClickHouse's `IN` as a function.
        || matches!(name, "in" | "notin" | "globalin" | "globalnotin" | "nullin" | "notnullin" | "globalnullin" | "globalnotnullin")
        || matches!(
            name,
            "result_scan" | "identifier" | "external_query" | "openquery" | "openrowset"
                | "query_table"
        )
}

/// Functions of one engine in a select list that run a query given as a text,
/// or read what a text names. `own` is the full name, from the left.
fn reads_what_a_text_says(
    engine: ConnectionKind,
    own: &[&Ident],
    args: &FunctionArguments,
) -> bool {
    let Some((name, before)) = own.split_last() else {
        return false;
    };
    let name = name.value.to_lowercase();
    let is_in = |schema: &str| {
        let last = before.last();
        last.is_some_and(|own| own.value.eq_ignore_ascii_case(schema))
    };
    match engine {
        ConnectionKind::PostgresWire => match name.as_str() {
            "bt_page_items" | "connectby" | "get_raw_page" | "ts_stat" | "xpath_table" => true,
            // With three arguments none is a query.
            "ts_rewrite" => !matches!(args, FunctionArguments::List(list) if list.args.len() == 3),
            "resolve" => is_in("graphql"),
            "scan" => is_in("crdb_internal"),
            _ => ["crosstab", "pg_logical_slot_", "pgr_"]
                .iter()
                .any(|own| name.starts_with(own)),
        },
        // A dictionary is filled from a table, whose name is not in the query.
        ConnectionKind::ClickHouseHttp => name.starts_with("dict"),
        ConnectionKind::SnowflakeHttp => name == "search_preview",
        ConnectionKind::OracleNet => {
            matches!(name.as_str(), "dburitype" | "xdburitype")
                || before.iter().any(|package| is_text_package(package))
                || matches!(name.as_str(), "xmlquery" | "xmlexists" | "xmltable")
                    && opens_an_address(&args.to_string())
        }
        _ => false,
    }
}

/// Whether Oracle's own package of this name takes queries or addresses as text.
fn is_text_package(package: &Ident) -> bool {
    let package = package.value.to_lowercase();
    package.starts_with("dbms_xdb")
        || matches!(
            package.as_str(),
            "ctx_doc"
                | "ctx_query"
                | "dbms_cloud_ai"
                | "dbms_hybrid_vector"
                | "dbms_search"
                | "dbms_xmlgen"
                | "dbms_xmlquery"
                | "dbms_xquery"
                | "urifactory"
        )
}

/// The package in `package.function(…).method()`, which the parser reads as
/// parts of a value and not as the name of the function.
fn text_package_in_front<'a>(root: &'a Expr, chain: &'a [AccessExpr]) -> Option<&'a Ident> {
    let mut parts: Vec<&Ident> = match root {
        Expr::Identifier(own) => vec![own],
        Expr::CompoundIdentifier(own) => own.iter().collect(),
        _ => return None,
    };
    for part in chain {
        match part {
            AccessExpr::Dot(Expr::Identifier(own)) => parts.push(own),
            AccessExpr::Dot(Expr::Function(_)) => {
                return parts.into_iter().find(|own| is_text_package(own));
            }
            _ => return None,
        }
    }
    None
}

/// Whether an XQuery of Oracle opens something by its address, which can be a
/// table: `doc(…)`, `collection(…)`, `view(…)`. A step of a path that has such
/// a name is not followed by a bracket.
fn opens_an_address(xquery: &str) -> bool {
    let xquery = xquery.to_lowercase();
    ["doc", "collection", "view"].iter().any(|function| {
        xquery
            .match_indices(function)
            .any(|(at, _)| xquery[at + function.len()..].trim_start().starts_with('('))
    })
}

struct Cte {
    at: usize,
    /// Its own name inside it is itself, and not a table of that name.
    recurses: bool,
}

#[derive(Default)]
struct Frame {
    ctes: HashMap<String, Cte>,
    bodies: HashMap<*const Query, usize>,
    /// The definition that is being read.
    inside: Option<usize>,
    /// What the sources so far are called.
    sources: HashSet<String>,
    /// What all of them are called, for a query in an expression.
    all_sources: HashSet<String>,
    /// It is a table of the `FROM` around it, and does not see the others.
    apart: bool,
}

struct Reader {
    engine: ConnectionKind,
    /// DuckDB's functions that read a file are fine.
    files: bool,
    frames: Vec<Frame>,
    /// Names that are not tables: functions, and aliases of a table to change.
    skip: HashSet<*const ObjectName>,
    /// Queries in a `FROM` that do not see the sources beside them.
    apart: HashSet<*const Query>,
    /// Names of arrays.
    arrays: HashSet<*const ObjectName>,
    seen: HashSet<Named>,
    reads: Reads,
    shows_statistics: bool,
    names_objects: bool,
}

fn idents(name: &ObjectName) -> Option<Vec<&Ident>> {
    name.0.iter().map(|part| part.as_ident()).collect()
}

impl Reader {
    /// What makes two names of `WITH` queries one name on the engine.
    fn key(&self, ident: &Ident) -> String {
        let quoted = ident.quote_style.is_some();
        match self.engine {
            ConnectionKind::ClickHouseHttp => ident.value.clone(),
            ConnectionKind::PostgresWire if quoted => ident.value.clone(),
            ConnectionKind::OracleNet | ConnectionKind::SnowflakeHttp if quoted => {
                ident.value.clone()
            }
            ConnectionKind::OracleNet | ConnectionKind::SnowflakeHttp => ident.value.to_uppercase(),
            _ => ident.value.to_lowercase(),
        }
    }

    /// Whether a query of `WITH` can read itself without `RECURSIVE`.
    fn recurses_without_a_word(&self) -> bool {
        matches!(
            self.engine,
            ConnectionKind::Tds
                | ConnectionKind::OracleNet
                | ConnectionKind::SqliteFile
                | ConnectionKind::HranaHttp
                | ConnectionKind::SnowflakeHttp
        )
    }

    fn frame(&self, query: &Query) -> Frame {
        let mut frame = Frame::default();
        let Some(with) = &query.with else {
            return frame;
        };
        let may = with.recursive || self.recurses_without_a_word();
        for (at, cte) in with.cte_tables.iter().enumerate() {
            let key = self.key(&cte.alias.name);
            // `… UNION ALL …`, with the first part reading something else.
            let recurses = may
                && matches!(&*cte.query.body, SetExpr::SetOperation { left, .. } if {
                    let itself = |name: &ObjectName| match idents(name).as_deref() {
                        Some([own]) if self.key(own) == key => ControlFlow::Break(()),
                        _ => ControlFlow::Continue(()),
                    };
                    visit_relations(&**left, itself).is_continue()
                });
            frame.bodies.insert(&raw const *cte.query, at);
            frame.ctes.insert(key, Cte { at, recurses });
        }
        frame
    }

    /// Whether `name` is a query of a `WITH` that can be seen from here.
    fn is_cte(&self, name: &Ident) -> bool {
        let key = self.key(name);
        self.frames.iter().rev().any(|frame| {
            frame.ctes.get(&key).is_some_and(|cte| match frame.inside {
                None => true,
                Some(now) => cte.at < now || cte.at == now && cte.recurses,
            })
        })
    }

    /// Whether `name` starts with the name of a source before it, and so is
    /// an array of that source.
    fn is_array(&self, name: &ObjectName) -> bool {
        let engine = matches!(
            self.engine,
            ConnectionKind::BigQueryHttp | ConnectionKind::RedshiftWire
        );
        let Some(first) = idents(name).filter(|own| own.len() > 1).map(|own| own[0]) else {
            return false;
        };
        let first = first.value.to_lowercase();
        let mut is_own = true;
        // A derived table does not see the sources around it.
        let mut hidden = false;
        for frame in self.frames.iter().rev().filter(|_| engine) {
            if hidden {
                hidden = frame.apart;
                continue;
            }
            let seen = if is_own {
                &frame.sources
            } else {
                &frame.all_sources
            };
            if seen.contains(&first) {
                return true;
            }
            is_own = false;
            hidden = frame.apart;
        }
        false
    }

    fn source(&mut self, name: &Ident) {
        if let Some(frame) = self.frames.last_mut() {
            frame.sources.insert(name.value.to_lowercase());
        }
    }

    fn push(&mut self, named: Named) {
        if self.seen.insert(named.clone()) {
            self.reads.tables.push(named);
        }
    }

    fn table(&mut self, own: &[&Ident], array: bool) -> ControlFlow<Unread> {
        let Some(last) = own.last() else {
            return ControlFlow::Continue(());
        };
        if own.len() == 1 && self.is_cte(last) {
            return ControlFlow::Continue(());
        }
        let bigquery = self.engine == ConnectionKind::BigQueryHttp;
        let mut parts: Vec<String> = own.iter().map(|part| part.value.clone()).collect();
        let written = parts.join(".");
        if bigquery {
            // `project.dataset.table` in one pair of quotes.
            parts = written.split('.').map(str::to_string).collect();
            if let Some(last) = parts.last_mut()
                && let Some(end) = last.find(['$', '@'])
            {
                last.truncate(end);
            }
        }
        let name = parts.last().map(String::as_str).unwrap_or_default();
        if self.engine == ConnectionKind::Tds && name.starts_with(['#', '@']) {
            return ControlFlow::Continue(());
        }
        if own.len() == 1 && name.eq_ignore_ascii_case("dual") {
            return ControlFlow::Continue(());
        }
        if name.is_empty() || name.starts_with('@') || name.contains('/') && own.len() > 1 {
            return ControlFlow::Break(format!("`{written}` is not a plain table name. {PLAIN}"));
        }
        if self.engine == ConnectionKind::ClickHouseHttp && name.starts_with(".inner") {
            return ControlFlow::Break(format!(
                "`{written}` holds the rows of a view. Read the view itself"
            ));
        }
        if holds_values(self.engine, &parts, self.shows_statistics) {
            return ControlFlow::Break(of_all_tables(name));
        }
        let wildcard = bigquery && name.contains('*');
        if !bigquery && name.contains('.') {
            self.push(Named {
                parts: written.split('.').map(str::to_string).collect(),
                wildcard,
                only_deny: true,
            });
        }
        self.push(Named {
            parts,
            wildcard,
            only_deny: array,
        });
        ControlFlow::Continue(())
    }

    fn function(&mut self, name: &ObjectName) -> ControlFlow<Unread> {
        self.skip.insert(name);
        let own = idents(name).unwrap_or_default();
        let known = match own.as_slice() {
            [name] => Some(name),
            [schema, name] if ["pg_catalog", "sys"].contains(&&*schema.value.to_lowercase()) => {
                Some(name)
            }
            _ => None,
        };
        if known.is_some_and(|own| {
            is_harmless_table_function(&own.value.to_lowercase())
                || self.files && reads_duckdb_files(&own.value)
        }) {
            return ControlFlow::Continue(());
        }
        if self.engine == ConnectionKind::Tds
            && let [schema, name] = own.as_slice()
            && schema.value.eq_ignore_ascii_case("sys")
            && is_tsql_system_function(&name.value.to_lowercase())
        {
            // The lists can name it like a table.
            return self.table(&own, false);
        }
        ControlFlow::Break(format!(
            "which tables the function `{name}` reads is not known. Read the table itself, as \
             schema.table"
        ))
    }

    /// Tables that the parser knows and does not report as such.
    fn unreported(&mut self, statement: &Statement) -> ControlFlow<Unread> {
        use sqlparser::ast::{CopySource, CreateTableLikeKind, GrantObjects, ObjectType};
        let mut names: Vec<&ObjectName> = Vec::new();
        match statement {
            Statement::Copy {
                source: CopySource::Table { table_name, .. },
                ..
            } => names.push(table_name),
            Statement::Drop {
                object_type:
                    ObjectType::Table
                    | ObjectType::ForeignTable
                    | ObjectType::View
                    | ObjectType::MaterializedView,
                names: own,
                ..
            } => names.extend(own),
            Statement::RenameTable(renames) => {
                for rename in renames {
                    names.extend([&rename.old_name, &rename.new_name]);
                }
            }
            Statement::Vacuum(vacuum) => names.extend(&vacuum.table_name),
            Statement::CreateTable(table) => {
                names.extend(&table.clone);
                match &table.like {
                    Some(
                        CreateTableLikeKind::Parenthesized(like) | CreateTableLikeKind::Plain(like),
                    ) => names.push(&like.name),
                    None => {}
                }
            }
            Statement::Grant(grant) => {
                if let Some(GrantObjects::Tables(own)) = &grant.objects {
                    names.extend(own);
                }
            }
            _ => {}
        }
        for name in names {
            let own = idents(name).unwrap_or_default();
            self.table(&own, false)?;
        }
        ControlFlow::Continue(())
    }

    /// `TABLE salaries` in place of a SELECT.
    fn body(&mut self, body: &SetExpr) -> ControlFlow<Unread> {
        let mut open = vec![body];
        while let Some(body) = open.pop() {
            match body {
                SetExpr::SetOperation { left, right, .. } => open.extend([&**left, &**right]),
                SetExpr::Table(table) => {
                    let schema = table.schema_name.as_ref();
                    let own: Vec<&Ident> = schema
                        .into_iter()
                        .chain(table.table_name.as_ref())
                        .collect();
                    self.table(&own, false)?;
                }
                _ => {}
            }
        }
        ControlFlow::Continue(())
    }

    /// `UPDATE o SET … FROM orders o` names the table by its alias.
    fn changes(&mut self, target: &ObjectName, from: &[&TableFactor]) {
        let own = idents(target).unwrap_or_default();
        let [own] = own.as_slice() else {
            return;
        };
        let is_alias = from.iter().any(|factor| {
            matches!(factor, TableFactor::Table { alias: Some(alias), .. }
                if alias.name.value.eq_ignore_ascii_case(&own.value))
        });
        if is_alias {
            self.skip.insert(target);
        }
    }
}

fn factors(tables: &[sqlparser::ast::TableWithJoins]) -> Vec<&TableFactor> {
    let all = tables.iter().flat_map(|table| {
        std::iter::once(&table.relation).chain(table.joins.iter().map(|join| &join.relation))
    });
    all.collect()
}

/// What the rest of a statement calls this source, in lower case.
fn called(factor: &TableFactor) -> Option<String> {
    let TableFactor::Table { name, alias, .. } = factor else {
        return None;
    };
    let last = idents(name).and_then(|own| own.last().copied());
    let name = alias.as_ref().map(|alias| &alias.name).or(last)?;
    Some(name.value.to_lowercase())
}

impl Visitor for Reader {
    type Break = Unread;

    fn pre_visit_statement(&mut self, statement: &Statement) -> ControlFlow<Unread> {
        use sqlparser::ast::{FromTable, UpdateTableFromKind};
        self.names_objects |= !matches!(
            statement,
            Statement::Query(_)
                | Statement::Insert(_)
                | Statement::Update(_)
                | Statement::Delete(_)
                | Statement::Merge(_)
                | Statement::Set(_)
                | Statement::Use(_)
                | Statement::Explain { .. }
                | Statement::Declare { .. }
                | Statement::If(_)
                | Statement::While(_)
                | Statement::Case(_)
                | Statement::Print(_)
                | Statement::StartTransaction { .. }
                | Statement::Commit { .. }
                | Statement::Rollback { .. }
        );
        self.unreported(statement)?;
        match statement {
            Statement::Use(goes) => {
                use sqlparser::ast::Use;
                self.reads.moves = true;
                let name = match goes {
                    Use::Catalog(name) | Use::Database(name) | Use::Object(name) => Some(name),
                    // `USE SCHEMA other.sales`
                    Use::Schema(name) if name.0.len() > 1 => Some(name),
                    _ => None,
                };
                if let Some(first) = name.and_then(idents).and_then(|own| own.first().copied()) {
                    self.reads.used.push(first.value.clone());
                }
            }
            Statement::AlterSession { .. } => self.reads.moves = true,
            Statement::Set(_) => {
                let text = statement.to_string().to_ascii_lowercase();
                let moves = [
                    "path",
                    "schema",
                    "catalog",
                    "database",
                    "role",
                    "authorization",
                ];
                self.reads.moves |= moves.iter().any(|own| text.contains(own));
            }
            Statement::Execute { .. } | Statement::Call(_) | Statement::Prepare { .. } => {
                return ControlFlow::Break(
                    "which tables a procedure or a prepared statement uses is not known. Write \
                     the statement itself, with its tables as schema.table, or ask the user to \
                     run it in SQLLY or to take the table list off this connection"
                        .into(),
                );
            }
            Statement::Update(update) => {
                if let TableFactor::Table { name, .. } = &update.table.relation
                    && let Some(
                        UpdateTableFromKind::BeforeSet(from) | UpdateTableFromKind::AfterSet(from),
                    ) = &update.from
                {
                    self.changes(name, &factors(from));
                }
            }
            Statement::Delete(delete) => {
                let (FromTable::WithFromKeyword(from) | FromTable::WithoutKeyword(from)) =
                    &delete.from;
                let mut all = factors(from);
                all.extend(factors(delete.using.as_deref().unwrap_or_default()));
                for target in &delete.tables {
                    self.changes(target, &all);
                }
                if let Some(TableFactor::Table {
                    name, alias: None, ..
                }) = from.first().map(|table| &table.relation)
                    && delete.using.is_some()
                {
                    self.changes(name, &all);
                }
            }
            _ => {}
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<Unread> {
        if let Some(frame) = self.frames.last_mut()
            && let Some(at) = frame.bodies.get(&(&raw const *query))
        {
            frame.inside = Some(*at);
        }
        let mut frame = self.frame(query);
        frame.apart = self.apart.contains(&(&raw const *query));
        self.frames.push(frame);
        // Its body comes after its `WITH`, so all of that is visible.
        self.body(&query.body)
    }

    fn post_visit_query(&mut self, query: &Query) -> ControlFlow<Unread> {
        self.frames.pop();
        if let Some(frame) = self.frames.last_mut()
            && frame.bodies.contains_key(&(&raw const *query))
        {
            frame.inside = None;
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_select(&mut self, select: &Select) -> ControlFlow<Unread> {
        // The other half of a UNION has its own sources.
        if let Some(frame) = self.frames.last_mut() {
            frame.sources.clear();
            frame.all_sources = factors(&select.from)
                .into_iter()
                .filter_map(called)
                .collect();
        }
        // ClickHouse: `ARRAY JOIN tags AS t, numbers AS n` names columns.
        let mut arrays = false;
        for from in &select.from {
            let mut columns = Vec::new();
            if arrays {
                columns.push(&from.relation);
            }
            for join in &from.joins {
                if matches!(
                    join.join_operator,
                    JoinOperator::ArrayJoin
                        | JoinOperator::LeftArrayJoin
                        | JoinOperator::InnerArrayJoin
                ) {
                    arrays = true;
                    columns.push(&join.relation);
                }
            }
            for column in columns {
                if let TableFactor::Table { name, args, .. } = column {
                    if args.is_some() {
                        self.skip.insert(name);
                    } else {
                        self.arrays.insert(name);
                    }
                }
            }
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<Unread> {
        let alias = match factor {
            TableFactor::Table {
                name, args, alias, ..
            } => {
                if let Some(args) = args {
                    let own = idents(name).unwrap_or_default();
                    let tsql = self.engine == ConnectionKind::Tds;
                    if tsql && takes_xml_apart(&own, &args.args) {
                        self.skip.insert(name);
                    } else if !self.skip.contains(&(&raw const *name))
                        && !(tsql && are_tsql_hints(&args.args))
                    {
                        self.function(name)?;
                    }
                } else if self.is_array(name) {
                    self.arrays.insert(name);
                }
                let last = idents(name).and_then(|own| own.last().copied());
                alias.as_ref().map(|alias| &alias.name).or(last)
            }
            TableFactor::Function { name, alias, .. } => {
                self.function(name)?;
                alias.as_ref().map(|alias| &alias.name)
            }
            TableFactor::TableFunction { expr, alias, .. } => {
                match expr {
                    Expr::Function(function) => self.function(&function.name)?,
                    // Oracle: the rows of a nested table.
                    Expr::Identifier(_) | Expr::CompoundIdentifier(_)
                        if self.engine == ConnectionKind::OracleNet => {}
                    _ => {
                        return ControlFlow::Break(format!(
                            "`TABLE({expr})` may be any table. Name the table itself, as \
                             schema.table"
                        ));
                    }
                }
                alias.as_ref().map(|alias| &alias.name)
            }
            TableFactor::Derived {
                lateral,
                subquery,
                alias,
                ..
            } => {
                if !lateral {
                    self.apart.insert(&raw const **subquery);
                }
                alias.as_ref().map(|alias| &alias.name)
            }
            TableFactor::XmlTable {
                row_expression,
                columns,
                ..
            } if self.engine == ConnectionKind::OracleNet
                && (opens_an_address(&row_expression.to_string())
                    || columns.iter().any(|own| opens_an_address(&own.to_string()))) =>
            {
                return ControlFlow::Break(format!(
                    "the XQuery in `XMLTABLE` may open any table. {PLAIN}"
                ));
            }
            TableFactor::UNNEST { alias, .. }
            | TableFactor::JsonTable { alias, .. }
            | TableFactor::OpenJsonTable { alias, .. }
            | TableFactor::XmlTable { alias, .. }
            | TableFactor::NestedJoin { alias, .. }
            | TableFactor::Pivot { alias, .. }
            | TableFactor::Unpivot { alias, .. }
            | TableFactor::MatchRecognize { alias, .. } => alias.as_ref().map(|alias| &alias.name),
            _ => {
                return ControlFlow::Break(format!("`{factor}` may read any table. {PLAIN}"));
            }
        };
        if let Some(alias) = alias {
            self.source(alias);
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_relation(&mut self, name: &ObjectName) -> ControlFlow<Unread> {
        if self.skip.contains(&(&raw const *name)) {
            return ControlFlow::Continue(());
        }
        let Some(own) = idents(name) else {
            // `IDENTIFIER('hr.salaries')`
            return ControlFlow::Break(format!("`{name}` may be any table. {PLAIN}"));
        };
        let array = self.arrays.contains(&(&raw const *name));
        self.table(&own, array)
    }

    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<Unread> {
        match expr {
            Expr::Function(function) => {
                let own = idents(&function.name).and_then(|own| own.last().copied());
                let all = idents(&function.name).unwrap_or_default();
                if own.is_some_and(|own| reads_a_named_table(&own.value.to_lowercase()))
                    || reads_what_a_text_says(self.engine, &all, &function.args)
                {
                    self.function(&function.name)?;
                }
            }
            Expr::CompoundFieldAccess { root, access_chain }
                if self.engine == ConnectionKind::OracleNet =>
            {
                if let Some(package) = text_package_in_front(root, access_chain) {
                    self.function(&ObjectName::from(vec![package.clone()]))?;
                }
            }
            Expr::In {
                target:
                    InTarget::Table {
                        name,
                        args: Some(_),
                    },
                ..
            } => self.function(name)?,
            // `id IN salaries`, which may also be a column.
            Expr::In {
                target: InTarget::List(list),
                ..
            } if self.engine == ConnectionKind::ClickHouseHttp => match list.as_slice() {
                [Expr::Identifier(own)] => self.table(&[own], true)?,
                [Expr::CompoundIdentifier(own)] => {
                    self.table(&own.iter().collect::<Vec<_>>(), true)?;
                }
                _ => {}
            },
            _ => {}
        }
        ControlFlow::Continue(())
    }
}
