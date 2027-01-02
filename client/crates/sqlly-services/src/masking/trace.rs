//! Which columns of a result may go to an AI provider, decided from the
//! statement alone.
//!
//! The rule fails closed. A column is let through only when every part of its
//! expression is a constant, a count, a known function, or a source column
//! that no mask covers. Whatever cannot be followed is held back: an
//! expression or function not listed here, a whole row used as a value, `*`
//! where its columns lose their names, or a statement that does not parse.
//!
//! [`Traced::tables`] fails closed on its own: a table anywhere in the
//! statement that the tracer did not come across makes it `None`. So every
//! part is visited, also when an earlier one already settled the answer.

use super::code::names_of_several_words;
use std::collections::HashSet;
use std::ops::ControlFlow;
use std::rc::Rc;
use std::sync::LazyLock;

use sqlparser::ast::{
    AccessExpr, BinaryOperator, Cte, Expr, ForClause, FromTable, Function, FunctionArg,
    FunctionArgExpr, FunctionArgumentClause, FunctionArguments, Ident, InTarget, Join,
    JoinConstraint, JoinOperator, JsonPathElem, ObjectName, OutputClause, Query, Select,
    SelectItem, SelectItemQualifiedWildcardKind, SetExpr, SetQuantifier, Statement, Subscript,
    TableAlias, TableFactor, TableObject, TableWithJoins, UpdateTableFromKind, Value, Visit,
    Visitor, WildcardAdditionalOptions, visit_relations,
};
use sqlparser::dialect::{
    BigQueryDialect, ClickHouseDialect, DatabricksDialect, Dialect, DuckDbDialect, GenericDialect,
    MsSqlDialect, MySqlDialect, OracleDialect, PostgreSqlDialect, SQLiteDialect, SnowflakeDialect,
    SparkSqlDialect,
};
use sqlparser::parser::Parser;
use sqlparser::tokenizer::{Token, Tokenizer};
use unicode_normalization::char::is_combining_mark;

use super::dax::Dax;
use super::{
    Lexeme, MaskingRules, Names, Reading, brackets_differ, could_apply, exemption_matches,
    has_table_rule, identifiers, in_either_form, inside_masked_field, is_masked_field,
    is_model_regex, lexemes, lexemes_as, mentions_masked_column, names_in_sql, pattern_matches,
    regex_inner, rule_matches, runs_comments, same_name, should_mask_column_of, should_mask_field,
    should_mask_in, should_mask_result, should_mask_result_in, with_regex,
};
use sqlly_core::{ConnectionKind, DatabaseType, MaskRule, MaskingOverrides, RuleScope};
use sqlly_intel::query::safety::{FileReads, duckdb_file_reads, duckdb_may_be_file};

/// What [`columns_for_ai`] found out about a statement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Traced {
    /// Per result column: hold it back, assuming a table read has a mask.
    pub hidden: Vec<bool>,
    /// Per result column: its own name is masked, which holds in any case.
    pub named: Vec<bool>,
    /// The tables read (schema, name), or `None` when that is not certain.
    pub tables: Option<Vec<(Option<String>, String)>>,
}

impl Traced {
    /// The columns to hold back, once `may_be_masked` said whether a table
    /// read has a masked column. Ask it about [`Self::tables`] and answer
    /// `true` when a table's columns are not known.
    pub fn hide(self, may_be_masked: bool) -> Vec<bool> {
        if may_be_masked || self.tables.is_none() {
            self.hidden
        } else {
            self.named
        }
    }
}

/// Statements larger than this are not followed.
pub(super) const MAX_TOKENS: usize = 5_000;
/// Nor is a longer text: a window asks while it is drawn.
pub(super) const MAX_BYTES: usize = 1_000_000;
const MAX_STEPS: usize = 200_000;
const MAX_DEPTH: usize = 100;

/// Which of `columns`, the result of `sql`, must not reach an AI provider.
/// The user's own grid does not use this: it goes by the names it shows.
pub fn columns_for_ai(
    rules: &MaskingRules,
    overrides: &MaskingOverrides,
    sql: &str,
    columns: &[String],
) -> Traced {
    trace(
        Engine::UNKNOWN,
        rules,
        overrides,
        sql,
        columns,
        For::Ai,
        &[],
    )
}

/// [`columns_for_ai`] where the `engine` that ran `sql` may be known. Without
/// it, a statement that engines read differently is held back as a whole, and
/// a column counts as a field of a document store as well.
pub fn columns_for_ai_from(
    engine: Option<DatabaseType>,
    rules: &MaskingRules,
    overrides: &MaskingOverrides,
    sql: &str,
    columns: &[String],
) -> Traced {
    trace_fields(engine, rules, overrides, sql, columns, For::Ai)
}

/// [`columns_for_ai`] on an `engine`, for a caller that finds out whether the
/// tables read have a masked column. So a second name of a key, which may be a
/// masked one, is held back with any rule.
pub fn columns_for_ai_on(
    engine: DatabaseType,
    rules: &MaskingRules,
    overrides: &MaskingOverrides,
    sql: &str,
    columns: &[String],
) -> Traced {
    let engine = Engine {
        ran: Some(engine),
        keys: Some(engine),
    };
    trace(engine, rules, overrides, sql, columns, For::Ai, &[])
}

/// [`columns_for_ai_from`] for what a person sees, who may read the files that
/// their own query names: `sales.csv` is a table like any other.
pub fn columns_for_people_from(
    engine: Option<DatabaseType>,
    rules: &MaskingRules,
    overrides: &MaskingOverrides,
    sql: &str,
    columns: &[String],
) -> Traced {
    trace_fields(engine, rules, overrides, sql, columns, For::People)
}

/// [`trace`], where a column of an engine that is not known may also be a field
/// of a document store.
fn trace_fields(
    engine: Option<DatabaseType>,
    rules: &MaskingRules,
    overrides: &MaskingOverrides,
    sql: &str,
    columns: &[String],
    shown_to: For,
) -> Traced {
    let known = Engine {
        ran: engine,
        keys: None,
    };
    let mut traced = trace(known, rules, overrides, sql, columns, shown_to, &[]);
    if engine.is_none() && traced.hidden.contains(&false) {
        let words = identifiers(sql);
        for (at, name) in columns.iter().enumerate() {
            traced.hidden[at] |= inside_masked_field(overrides, name, |field| {
                should_mask_field(rules, overrides, field, None, Some(&words))
            });
            traced.named[at] |= is_masked_field(rules, overrides, name);
        }
    }
    traced
}

/// [`columns_for_ai`] of a statement on `engine`: for one that speaks SQL the
/// same, for a document store every column, because its commands are not
/// followed, and for a semantic model by what its DAX names. When the engine is not known, see [`columns_for_ai_from`].
pub fn columns_for_ai_of(
    engine: Option<DatabaseType>,
    rules: &MaskingRules,
    overrides: &MaskingOverrides,
    sql: &str,
    columns: &[String],
) -> Traced {
    if engine.is_none_or(|engine| engine.is_document_store() || engine.is_dax()) {
        columns_for_ai_from(engine, rules, overrides, sql, columns)
    } else {
        columns_for_ai(rules, overrides, sql, columns)
    }
}

/// [`columns_for_ai`] where `columns` are not in the order of the select list
/// (the keys of JSON rows), so that only their names can tell.
pub fn columns_for_ai_by_name(
    engine: DatabaseType,
    rules: &MaskingRules,
    overrides: &MaskingOverrides,
    sql: &str,
    columns: &[String],
) -> Traced {
    let engine = Engine {
        ran: Some(engine),
        keys: None,
    };
    trace(engine, rules, overrides, sql, columns, For::AiByName, &[])
}

/// What is known of the engine that ran a statement.
#[derive(Clone, Copy)]
struct Engine {
    ran: Option<DatabaseType>,
    /// The same, for the caller of [`columns_for_ai_on`] only.
    keys: Option<DatabaseType>,
}

impl Engine {
    const UNKNOWN: Self = Self {
        ran: None,
        keys: None,
    };
}

/// Who sees the result that is traced.
#[derive(Clone, Copy, PartialEq, Eq)]
enum For {
    Ai,
    /// See [`columns_for_ai_by_name`].
    AiByName,
    People,
}

/// How `engine` itself reads a statement, or `None` when no dialect is its own.
fn own_dialect(engine: DatabaseType) -> Option<&'static dyn Dialect> {
    Some(match engine.connection_kind() {
        ConnectionKind::Tds => &MsSqlDialect {},
        ConnectionKind::PostgresWire => &PostgreSqlDialect {},
        ConnectionKind::MySqlWire => &MySqlDialect {},
        ConnectionKind::SqliteFile | ConnectionKind::HranaHttp => &SQLiteDialect {},
        ConnectionKind::DuckDbFile => &DuckDbDialect,
        ConnectionKind::OracleNet => &OracleDialect,
        ConnectionKind::SnowflakeHttp => &SnowflakeDialect,
        ConnectionKind::BigQueryHttp => &BigQueryDialect,
        ConnectionKind::DatabricksHttp => &DatabricksDialect,
        ConnectionKind::RedshiftWire => &sqlparser::dialect::RedshiftSqlDialect {},
        ConnectionKind::ClickHouseHttp => &ClickHouseDialect {},
        // DataFusion parses with it.
        ConnectionKind::LanceLocal => &GenericDialect,
        _ => return None,
    })
}

/// The different token lists of [`every_reading`], or `None` when one is too
/// long to follow.
fn tokens_of_every_reading(sql: &str) -> Option<Vec<Vec<Lexeme>>> {
    let mut readings = Vec::new();
    for reading in every_reading(sql) {
        let tokens = lexemes_as(sql, reading);
        if tokens.len() > MAX_TOKENS {
            return None;
        }
        if !readings.contains(&tokens) {
            readings.push(tokens);
        }
    }
    Some(readings)
}

/// Every way in which engines could read `sql`, the plain one first.
fn every_reading(sql: &str) -> Vec<Reading> {
    let mut all = Reading::all(sql, brackets_differ(sql));
    let mut also = |other: fn(&mut Reading)| {
        let mut more = all.clone();
        more.iter_mut().for_each(other);
        all.extend(more);
    };
    if sql.contains("//") {
        also(|reading| reading.slash_comments = true);
    }
    if sql.matches("/*").nth(1).is_some() {
        also(|reading| reading.nested_comments = true);
    }
    all
}

/// The result of a query that gives no masked column a new name. `words`: the
/// names in it, for the rules about a table.
fn masked_by_name(
    rules: &MaskingRules,
    overrides: &MaskingOverrides,
    columns: &[String],
    words: &[String],
) -> Traced {
    let masked = |name: &str| {
        let hides = |name: &str| should_mask_result(rules, overrides, name, None, Some(words));
        hides(name) || names_before_kusto(name).is_none_or(|all| all.into_iter().any(hides))
    };
    let hidden: Vec<bool> = columns.iter().map(|name| masked(name)).collect();
    Traced {
        named: hidden.clone(),
        hidden,
        tables: Some(Vec::new()),
    }
}

/// What a column of this name may have been called. A Kusto join adds a number
/// from 1 to a name that is taken (`phone1` becomes `phone11`), a union of
/// tables where its types differ the type (`email_string`), and either can
/// happen again. `None` for a name with more of these than are looked at.
fn names_before_kusto(name: &str) -> Option<Vec<&str>> {
    const TYPES: &str = "bool datetime decimal dynamic guid int long real string timespan";
    const MOST: usize = 64;
    let mut names = Vec::new();
    let mut rest = name;
    loop {
        let typed = rest.rsplit_once('_').filter(|(_, own)| in_list(TYPES, own));
        let shorter = rest.strip_suffix(|c: char| c.is_ascii_digit());
        rest = match shorter.or(typed.map(|(own, _)| own)) {
            None | Some("") => return Some(names),
            Some(_) if names.len() == MOST => return None,
            Some(own) => own,
        };
        names.push(rest);
    }
}

/// `words` and what each may have been called before. `None` as in
/// [`names_before_kusto`].
fn with_names_before_kusto(words: &[String]) -> Option<Vec<String>> {
    let mut all = words.to_vec();
    for word in words {
        all.extend(names_before_kusto(word)?.into_iter().map(str::to_string));
    }
    Some(all)
}

/// [`trace`] on a Kusto connection. `None` unless every part of `sql` is one
/// that is known here to be harmless: the service reads much that no list of
/// refused forms would be complete for.
fn trace_kusto(
    rules: &MaskingRules,
    overrides: &MaskingOverrides,
    sql: &str,
    columns: &[String],
) -> Option<Traced> {
    let kusto = Kusto::plain(sql).filter(|own| !own.hides_a_name && names_places_plainly(sql))?;
    if has_table_rule(rules, overrides) && kusto.reads_unnamed_tables(sql) {
        return None;
    }
    let mut words = kusto.names.clone();
    if kusto.has_index || kusto.names_tables_in_strings() {
        words.extend(kusto.strings.iter().cloned());
    }
    words.extend(kusto.fields_cut_out());
    let all = with_names_before_kusto(&words)?;
    if mentions_masked_column(Names::Other, rules, overrides, &all) {
        return None;
    }
    Some(masked_by_name(rules, overrides, columns, &words))
}

/// What a KQL query names.
pub struct KqlNames {
    /// Every name and every string, since both can be a table.
    pub names: Vec<String>,
    /// A cluster, workspace or the like, or a database other than its own.
    pub elsewhere: Option<String>,
}

/// What a KQL query on `database` names. `None` when it may read a table that
/// it does not name.
pub fn names_in_kql(sql: &str, database: Option<&str>) -> Option<KqlNames> {
    // `arg_max(at, *)` names no table, so the `*` is no reason to refuse.
    let no_star = |token: &Lexeme| match token {
        Lexeme::Mark('*') => Lexeme::Mark(','),
        other => other.clone(),
    };
    let kusto = Kusto::plain_text(sql).filter(|own| {
        let tokens: Vec<Lexeme> = own.tokens.iter().map(no_star).collect();
        Kusto::calls_kusto_only(&tokens) && !own.reads_tables_by_pattern()
    })?;
    let places = places_named(sql)?;
    let elsewhere = places.into_iter().find_map(|(function, name)| {
        let of_tables = "table external_table materialized_view stored_query_result";
        let own = in_list(of_tables, &function)
            || function == "database"
                && database.is_some_and(|own| own.eq_ignore_ascii_case(&name));
        (!own).then_some(name)
    });
    Some(KqlNames {
        names: [kusto.names, kusto.strings].concat(),
        elsewhere,
    })
}

/// The names that text which may be KQL has in quotes: `['users']` or
/// `table('users')`. Empty for other text.
/// `is_kql`: it ran on Kusto; `None` when that is not known.
pub(super) fn quoted_kql_names(is_kql: Option<bool>, sql: &str) -> Vec<String> {
    let calls = || {
        let lower = sql.to_lowercase();
        let opens = ["table(", "table (", "materialized_view("];
        opens.iter().any(|own| lower.contains(own))
    };
    if sql.len() > MAX_BYTES || !sql.contains(['\'', '"', '`', '~']) || is_kql == Some(false) {
        return Vec::new();
    }
    let surely = is_kql == Some(true) || sql.trim_start().starts_with('[') || calls();
    if !surely && !may_be_kql(sql) {
        return Vec::new();
    }
    let Some(kusto) = Kusto::read(sql, surely) else {
        return Vec::new();
    };
    if kusto.names_tables_in_strings() {
        [kusto.names, kusto.strings].concat()
    } else {
        kusto.names
    }
}

/// The functions that take the name of a table, or of where one is.
const TAKES_A_PLACE: &str = "\
    table external_table materialized_view stored_query_result cluster database \
    workspace app resource adx arg entity_group";

/// Whether each of those is given its name as one plain string. A name that is
/// worked out can be any.
fn names_places_plainly(sql: &str) -> bool {
    places_named(sql).is_some()
}

/// Each of those that `sql` calls, in lower case, and the name it is given.
/// `None` when one is not one plain string.
fn places_named(sql: &str) -> Option<Vec<(String, String)>> {
    use sqlly_lang::kql::lexer::{TokenKind, lex};
    let sql = &*sqlly_lang::kql::directives::normalize(sql);
    let tokens = lex(sql).into_iter().filter(|token| !token.kind.is_trivia());
    let tokens: Vec<_> = tokens.collect();
    let kind = |at: usize| tokens.get(at).map(|token| token.kind);
    let mut places = Vec::new();
    for (at, token) in tokens.iter().enumerate() {
        let function = token.text(sql).to_ascii_lowercase();
        if token.kind != TokenKind::Ident
            || kind(at + 1) != Some(TokenKind::LParen)
            || !in_list(TAKES_A_PLACE, &function)
        {
            continue;
        }
        let name = tokens.get(at + 2)?;
        if name.kind != TokenKind::String
            || !matches!(kind(at + 3), Some(TokenKind::RParen | TokenKind::Comma))
        {
            return None;
        }
        let name = name.text(sql).trim_matches(['\'', '"']);
        places.push((function, name.to_string()));
    }
    Some(places)
}

/// Whether `sql`, as SQLLY sends it, is KQL without anything unusual.
fn is_plain_kql(sql: &str) -> bool {
    sqlly_lang::kql::strict::is_plain(&sqlly_lang::kql::directives::normalize(sql))
}

/// Whether `sql` may be KQL. That has every column of its tables until it
/// picks some, so what it names does not tell what it reads.
pub(super) fn may_be_kql(sql: &str) -> bool {
    if !sql.contains('|') {
        return false;
    }
    let tokens = lexemes(sql);
    let pipe = |at: usize| tokens.get(at) == Some(&Lexeme::Mark('|'));
    // `a || b` is SQL.
    (0..tokens.len()).any(|at| pipe(at) && !pipe(at + 1) && !(at > 0 && pipe(at - 1)))
}

/// Whether a line comment may end at a break that only some engines know: a
/// lone `\r`, U+2028 or U+2029. What follows would be read as a comment here
/// and run there. Also true for a string with both in it, which is rare.
fn has_a_disputed_line_end(sql: &str) -> bool {
    sql.split('\n').any(|line| {
        let line = line.strip_suffix('\r').unwrap_or(line);
        line.rfind(['\r', '\u{2028}', '\u{2029}'])
            .is_some_and(|end| {
                ["--", "//", "#"]
                    .iter()
                    .any(|own| line[..end].contains(own))
            })
    })
}

/// Whether PostgreSQL's parser takes the start of a comment for a part of an
/// operator (`>--`), which the engine itself does not.
fn hides_a_comment_in_an_operator(sql: &str) -> bool {
    let tokens = Tokenizer::new(&PostgreSqlDialect {}, sql).tokenize();
    tokens.is_ok_and(|tokens| {
        tokens.iter().any(|token| match token {
            Token::CustomBinaryOperator(own) => own.contains("--") || own.contains("/*"),
            _ => false,
        })
    })
}

/// Whether `sql` may have a string of a form that only some engines know and
/// no [`Reading`] does: `$q$…$q$`, `'''…'''`, `"""…"""` or `q'[…]'`.
fn has_other_strings(sql: &str) -> bool {
    static OPENS: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r#"\$(?:[^\W\d]\w*)?\$|'''|"""|(?i:\bn?q)'"#).expect("a valid pattern")
    });
    OPENS.is_match(sql)
}

fn trace(
    engine: Engine,
    rules: &MaskingRules,
    overrides: &MaskingOverrides,
    sql: &str,
    columns: &[String],
    shown_to: For,
    cells: &[String],
) -> Traced {
    let by_name = shown_to == For::AiByName;
    if columns.is_empty() {
        // Nothing to hold back, as after a refused or failed statement.
        return Traced {
            hidden: Vec::new(),
            named: Vec::new(),
            tables: None,
        };
    }
    let nothing = vec![false; columns.len()];
    if !rules.enabled || (rules.patterns.is_empty() && overrides.include.is_empty()) {
        return Traced {
            hidden: nothing.clone(),
            named: nothing,
            tables: Some(Vec::new()),
        };
    }
    let on_a_model = engine.ran.is_some_and(DatabaseType::is_dax);
    let dax = (on_a_model && sql.len() <= MAX_BYTES).then(|| Dax::read(sql));
    let dax = dax.flatten();
    let kind = match &dax {
        Some(dax) if dax.certain => Names::Model,
        _ => Names::Other,
    };
    let of_documents = engine.ran.is_some_and(DatabaseType::is_document_store);
    let named: Vec<bool> = columns
        .iter()
        .map(|name| {
            should_mask_in(kind, rules, overrides, name, None)
                || of_documents && is_masked_field(rules, overrides, name)
        })
        .collect();
    let untraced = Traced {
        hidden: vec![true; columns.len()],
        named: named.clone(),
        tables: None,
    };
    // A command of a document store can give a field any name.
    if of_documents || sql.len() > MAX_BYTES || has_a_disputed_line_end(sql) {
        return untraced;
    }
    // An engine that is not known may be DuckDB.
    let mut files = if engine.ran.is_none_or(is_duckdb) && shown_to != For::People {
        duckdb_file_reads(sql)
    } else {
        FileReads::default()
    };
    files.names.retain(|name| !is_a_cell(cells, name));
    if engine.ran.is_some_and(DatabaseType::is_kql) {
        return trace_kusto(rules, overrides, sql, columns).unwrap_or(untraced);
    }
    if let Some(dax) = dax {
        let mut all = overrides.include.iter().chain(&rules.patterns);
        let counted = dax.names_except(|table, name| {
            let mut exempt = overrides.exclude.iter();
            exempt.any(|rule| exemption_matches(rule, name, Some(table), kind))
        });
        if !dax.followed
            || all.any(is_model_regex)
            || mentions_masked_column(kind, rules, overrides, &counted)
        {
            return untraced;
        }
        let masked = |name: &String| {
            let words = Some(dax.names.as_slice());
            should_mask_result_in(kind, rules, overrides, name, None, words)
        };
        let hidden: Vec<bool> = columns.iter().map(masked).collect();
        return Traced {
            named: hidden.clone(),
            hidden,
            tables: Some(Vec::new()),
        };
    }
    if on_a_model || engine.ran.is_none() && Dax::read(sql).is_some() {
        // MDX or a metadata query, which nothing here follows. Without the
        // engine, `EVALUATE x` may also have called a procedure `evaluate`.
        return untraced;
    }
    let words = identifiers(sql);
    // An engine that reads a comment or a string differently runs another
    // statement, so what is asked here is asked about each of them.
    let Some(readings) = tokens_of_every_reading(sql) else {
        return untraced;
    };
    let tokens = &readings[0];
    // The metadata queries of Analysis Services, in either spelling.
    let reads_system = tokens.iter().enumerate().any(|(at, token)| match token {
        Lexeme::Name(name, true) => name.to_ascii_lowercase().starts_with("$system"),
        Lexeme::Mark('$') => tokens.get(at + 1).is_some_and(|next| next.is("system")),
        _ => false,
    });
    // The parser skips a comment that MySQL, MariaDB and TiDB run.
    if runs_comments(sql) || reads_system {
        return untraced;
    }
    let nests = nests_comments(sql)
        || sql.matches("/*").nth(1).is_some()
            && Reading::all(sql, brackets_differ(sql))
                .into_iter()
                .any(|reading| {
                    let nested_comments = true;
                    let nested = Reading {
                        nested_comments,
                        ..reading
                    };
                    lexemes_as(sql, reading) != lexemes_as(sql, nested)
                });
    if !starts_like_sql(tokens) {
        // KQL, a Redis command or a statement about the server. None of them
        // renames a column without naming it, apart from the calls and
        // operators refused here.
        let about_the_server = describes_the_server(tokens);
        // It must not be anything else to an engine that ends a comment or a
        // string elsewhere.
        let other = |tokens: &[Lexeme]| {
            starts_like_sql(tokens) || about_the_server && !describes_the_server(tokens)
        };
        // `SUMMARIZE 'a.csv'`
        if files.any() || nests || readings.iter().any(|own| other(own)) {
            return untraced;
        }
        if engine.ran.is_none() && tokens.contains(&Lexeme::Mark('|')) && !is_plain_kql(sql) {
            // It may have run on Kusto.
            return untraced;
        }
        let kusto = (!about_the_server)
            .then(|| Kusto::read(sql, false))
            .flatten();
        let table_rule = has_table_rule(rules, overrides);
        let mentions = |words: &[String]| mentions_masked_column(kind, rules, overrides, words);
        // It may have run on Kusto, so as much counts as in [`trace_kusto`].
        let mentions_in_kql =
            |words: &[String]| with_names_before_kusto(words).is_none_or(|all| mentions(&all));
        let named_there = match &kusto {
            // `union *` reads tables it does not name.
            Some(kusto) if table_rule && kusto.reads_unnamed_tables(sql) => true,
            Some(kusto) if kusto.has_index || kusto.names_tables_in_strings() => {
                // `table('users') | project email`: a rule needs both names.
                // `words` has every string whole; here some come apart, too.
                let tables = kusto.table_strings().filter(|_| !kusto.has_index);
                let mut all = match tables {
                    Some(tables) => tables
                        .iter()
                        .flat_map(|name| whole_and_words(name))
                        .collect(),
                    None => [quoted(sql), kusto.strings.clone()].concat(),
                };
                all.extend(words.iter().chain(&kusto.names).cloned());
                all.extend(kusto.fields_cut_out());
                mentions_in_kql(&all)
            }
            Some(kusto) => mentions_in_kql(&[kusto.names.clone(), kusto.fields_cut_out()].concat()),
            // The pattern of a LIKE only picks rows.
            None if about_the_server => mentions(&words) || mentions(&quoted(&no_patterns(sql))),
            None => mentions(&[quoted(sql), words.clone()].concat()),
        };
        if named_there
            || kusto.is_some_and(|kusto| kusto.hides_a_name || !calls_are_known(&kusto.tokens))
            || !about_the_server && !(is_kql_or_redis(tokens) && calls_are_known(tokens))
        {
            return untraced;
        }
        return masked_by_name(rules, overrides, columns, &words);
    }

    if readings.iter().any(|own| nests_statements(own)) {
        return untraced;
    }
    // A dialect that does not know a statement is left out below. When it is
    // the engine's own, the others may have read another statement.
    let read_by_its_engine = || {
        let own = engine.ran.and_then(own_dialect);
        own.is_some_and(|dialect| Parser::parse_sql(dialect, sql).is_ok())
    };
    let odd_operator = hides_a_comment_in_an_operator(sql);
    // These dialects read the operator or the comment in another way than
    // their engines do.
    let misread = match engine.ran.map(DatabaseType::connection_kind) {
        Some(ConnectionKind::PostgresWire) => odd_operator,
        Some(ConnectionKind::RedshiftWire) => odd_operator || nests,
        _ => false,
    };
    let differs = readings.len() > 1 || nests || odd_operator || has_other_strings(sql);
    if misread || differs && !read_by_its_engine() {
        return untraced;
    }
    let dialects: [&dyn Dialect; 13] = [
        &GenericDialect,
        &PostgreSqlDialect {},
        &MsSqlDialect {},
        &MySqlDialect {},
        &OracleDialect,
        &SQLiteDialect {},
        &DuckDbDialect,
        &SnowflakeDialect,
        &BigQueryDialect,
        &DatabricksDialect,
        &SparkSqlDialect,
        &ClickHouseDialect {},
        &sqlparser::dialect::RedshiftSqlDialect {},
    ];
    // The dialects read quotes and operators differently, so a column goes
    // through only when every one that accepts the statement agrees.
    let mut result: Option<Traced> = None;
    for dialect in dialects {
        let Ok(statements) = Parser::parse_sql(dialect, sql) else {
            continue;
        };
        // `"Users"` and `users` are one name to some engines and two to
        // others, so a query that has both is followed in both ways.
        for exact in [false, true] {
            let mut tracer = Tracer {
                engine: engine.ran,
                keys: engine.keys,
                rules,
                overrides,
                by_name,
                hides_files: shown_to != For::People,
                cells,
                splits_names: dialect.is::<BigQueryDialect>() && read_by_its_engine(),
                tables: Vec::new(),
                visited: HashSet::new(),
                sources: HashSet::new(),
                certain: true,
                steps: 0,
                depth: 0,
                exact,
                spelled_twice: false,
            };
            let mut hidden = tracer.statements(&statements, columns);
            // It reads a file where the tracer saw none.
            let met = |name: &Vec<String>| tracer.sources.contains(&whole_name(name));
            if !files.names.iter().all(met) || files.otherwise && tracer.certain {
                hidden = tracer.give_up(vec![true; columns.len()]);
            }
            let hidden: Vec<bool> = hidden.iter().zip(&named).map(|(a, b)| *a || *b).collect();
            let missed = visit_relations(&statements, |name| {
                if tracer.visited.contains(&std::ptr::from_ref(name)) {
                    ControlFlow::Continue(())
                } else {
                    ControlFlow::Break(())
                }
            });
            let certain = tracer.certain && missed.is_continue();
            let tables = certain.then(|| std::mem::take(&mut tracer.tables));
            result = Some(match result {
                None => Traced {
                    hidden,
                    named: named.clone(),
                    tables,
                },
                Some(before) => Traced {
                    hidden: before
                        .hidden
                        .iter()
                        .zip(&hidden)
                        .map(|(a, b)| *a || *b)
                        .collect(),
                    named: before.named,
                    tables: before.tables.zip(tables).map(|(mut all, more)| {
                        all.extend(more);
                        all
                    }),
                },
            });
            if !tracer.spelled_twice {
                break;
            }
        }
    }
    result.unwrap_or(untraced)
}

/// What a statement can read, next to the columns it names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reads {
    /// Nothing else, apart from what a `*` stands for.
    Named,
    /// All columns of a table, through its row (`SELECT u FROM users u`).
    Rows,
    /// Not known: it calls something not listed here (a function of the
    /// user's own, `COLUMNS('^pass')`), or SQLly could not follow it.
    Unknown,
}

/// What `sql` can read. Looks at every part of it, also those that only pick
/// or sort rows, which [`columns_for_ai`] leaves out.
pub fn what_it_reads(
    engine: DatabaseType,
    rules: &MaskingRules,
    overrides: &MaskingOverrides,
    sql: &str,
) -> Reads {
    let no_rules = rules.patterns.is_empty() && overrides.include.is_empty();
    if !rules.enabled || no_rules || engine.is_command_engine() {
        return Reads::Named;
    }
    // `find()` reads whole documents and names no field.
    if engine.is_document_store() || sql.len() > MAX_BYTES || has_a_disputed_line_end(sql) {
        return Reads::Unknown;
    }
    if engine.is_kql() {
        return match Kusto::plain(sql) {
            Some(own) if !own.reads_unnamed_tables(sql) => Reads::Rows,
            _ => Reads::Unknown,
        };
    }
    if engine.is_dax() {
        // A table without its columns stands for all of them. Nothing here
        // follows MDX or a metadata query.
        return match Dax::read(sql) {
            Some(own) if own.followed => Reads::Rows,
            _ => Reads::Unknown,
        };
    }
    // No rule names what is in a file.
    if is_duckdb(engine) && duckdb_file_reads(sql).any() {
        return Reads::Unknown;
    }
    // Parsing one of these, or freeing its tree, could use up the stack.
    let Some(all_tokens) = tokens_of_every_reading(sql) else {
        return Reads::Unknown;
    };
    if all_tokens.iter().any(|own| nests_statements(own)) {
        return Reads::Unknown;
    }
    // MySQL runs what is in `/*! … */`, and Redshift nests comments.
    let misread = runs_comments(sql)
        || hides_a_comment_in_an_operator(sql)
        || engine.connection_kind() == ConnectionKind::RedshiftWire && nests_comments(sql);
    if misread {
        return Reads::Unknown;
    }
    let dialects: Vec<&dyn Dialect> = match own_dialect(engine) {
        Some(own) => vec![own],
        None => vec![
            &GenericDialect,
            &PostgreSqlDialect {},
            &MsSqlDialect {},
            &MySqlDialect {},
            &OracleDialect,
        ],
    };
    let mut found = None;
    for dialect in dialects {
        let Ok(statements) = Parser::parse_sql(dialect, sql) else {
            continue;
        };
        let mut parts = Parts::default();
        if statements.visit(&mut parts).is_break() {
            return Reads::Unknown;
        }
        let rows = parts.rows || !parts.sources.is_disjoint(&parts.names);
        if rows || found.is_none() {
            found = Some(if rows { Reads::Rows } else { Reads::Named });
        }
    }
    found.unwrap_or(Reads::Unknown)
}

/// The parts of a statement that can read more than they name. Breaks at one
/// that is not known.
#[derive(Default)]
struct Parts {
    /// Names and aliases of the tables, in lower case.
    sources: HashSet<String>,
    /// Names that stand alone, in lower case.
    names: HashSet<String>,
    rows: bool,
}

impl Parts {
    /// `users u(a, b)` reads columns under names of its own.
    fn renames_columns(&mut self, alias: Option<&TableAlias>) {
        self.rows |= alias.is_some_and(|alias| !alias.columns.is_empty());
    }
}

/// Whether `name` is a catalog column that quotes values of other tables.
fn is_statistics(name: &Ident) -> bool {
    in_list(STATISTICS, &name.value.to_ascii_lowercase())
}

impl Visitor for Parts {
    type Break = ();

    fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<()> {
        // `TABLE users`, also as a part of a UNION
        let mut bodies = vec![query.body.as_ref()];
        while let Some(body) = bodies.pop() {
            match body {
                SetExpr::Table(_) => self.rows = true,
                SetExpr::SetOperation { left, right, .. } => bodies.extend([&**left, &**right]),
                _ => {}
            }
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_select(&mut self, select: &Select) -> ControlFlow<()> {
        // DuckDB's `FROM users`
        self.rows |= select.projection.is_empty();
        ControlFlow::Continue(())
    }

    fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<()> {
        let known = |name: &ObjectName| {
            function_name(name).is_some_and(|name| is_known_table_function(&name))
        };
        match factor {
            TableFactor::Table {
                name, alias, args, ..
            } => {
                if args.is_some() && !known(name) {
                    return ControlFlow::Break(());
                }
                self.renames_columns(alias.as_ref());
                self.sources
                    .insert(table_name(alias.as_ref(), name).to_lowercase());
            }
            // `(users u JOIN logs l ON …) AS j(a, b)`
            TableFactor::NestedJoin { alias, .. } => {
                self.renames_columns(alias.as_ref());
                if let Some(alias) = alias {
                    self.sources.insert(alias.name.value.to_lowercase());
                }
            }
            TableFactor::Function { name, .. } if !known(name) => return ControlFlow::Break(()),
            TableFactor::TableFunction { .. } => return ControlFlow::Break(()),
            _ => {}
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
        let known = match expr {
            Expr::Function(function) => function_name(&function.name)
                .is_some_and(|name| is_count(&name) || is_known_function(&name)),
            Expr::Identifier(name) => {
                self.names.insert(name.value.to_lowercase());
                !name.value.starts_with(['@', '#', '$']) && !is_statistics(name)
            }
            Expr::CompoundIdentifier(path) => {
                // PostgreSQL reads `u.row_to_json` as `row_to_json(u)`.
                self.rows |= path
                    .last()
                    .is_some_and(|last| takes_a_row(&last.value.to_ascii_lowercase()));
                !path.iter().any(is_statistics)
            }
            Expr::Value(value) => !matches!(value.value, Value::Placeholder(_)),
            // An operator of the user's own calls a function.
            Expr::BinaryOp { op, .. } => !matches!(
                op,
                BinaryOperator::Custom(_) | BinaryOperator::PGCustomBinaryOperator(_)
            ),
            _ => true,
        };
        if known {
            ControlFlow::Continue(())
        } else {
            ControlFlow::Break(())
        }
    }
}

/// Which columns of a chart or transform to hold back. Its `settings` name
/// the columns it reads, and may hold statements. `expressions` are computed
/// over tables called `tables`. `engine` is the one that named the columns.
pub fn settings_columns(
    engine: Option<DatabaseType>,
    rules: &MaskingRules,
    overrides: &MaskingOverrides,
    settings: &[String],
    expressions: &[String],
    tables: &[String],
    columns: &[String],
) -> Vec<bool> {
    let hidden: Vec<bool> = columns
        .iter()
        .map(|name| {
            earlier_names(name)
                .into_iter()
                .any(|name| should_mask_column_of(engine, rules, overrides, name, None, Some(&[])))
        })
        .collect();
    if !rules.enabled {
        return hidden;
    }
    let mut texts = settings.iter().chain(expressions);
    if texts.any(|text| text.len() > MAX_BYTES) {
        return vec![true; columns.len()];
    }
    for text in settings {
        let words = identifiers(text);
        let statement = ["select", "from"]
            .iter()
            .all(|own| words.iter().any(|word| word.eq_ignore_ascii_case(own)));
        let all = if statement {
            let traced = trace(
                Engine::UNKNOWN,
                rules,
                overrides,
                text,
                columns,
                For::Ai,
                tables,
            );
            traced.hidden.contains(&true)
        } else {
            let whole = std::slice::from_ref(text);
            let mentions =
                |words: &[String]| mentions_masked_column(Names::Other, rules, overrides, words);
            mentions(&words) || mentions(whole)
        };
        if all {
            return vec![true; columns.len()];
        }
    }
    let names: Vec<String> = tables
        .iter()
        .map(|table| format!("\"{}\"", table.replace('"', "")))
        .collect();
    let value = ["value".to_string()];
    for expression in expressions {
        let sql = format!("SELECT ({expression}) AS value FROM {}", names.join(", "));
        if trace(
            Engine::UNKNOWN,
            rules,
            overrides,
            &sql,
            &value,
            For::Ai,
            tables,
        )
        .hidden[0]
        {
            return vec![true; columns.len()];
        }
    }
    hidden
}

/// Whether a mask covers `column` of `table`. A rule may write the table with
/// or without its schema, whatever the statement does.
pub fn table_column_is_masked(
    rules: &MaskingRules,
    overrides: &MaskingOverrides,
    schema: Option<&str>,
    table: &str,
    column: &str,
) -> bool {
    let table: Vec<String> = schema
        .into_iter()
        .chain([table])
        .map(str::to_string)
        .collect();
    rules.enabled && masked_in_table(rules, overrides, &table, column)
}

/// A table's name with its schema and without.
fn names_of(table: &[String]) -> Vec<String> {
    (0..table.len()).map(|at| table[at..].join(".")).collect()
}

fn masked_in_table(
    rules: &MaskingRules,
    overrides: &MaskingOverrides,
    table: &[String],
    column: &str,
) -> bool {
    let names = names_of(table);
    let any = |test: &dyn Fn(Option<&str>) -> bool| names.iter().any(|name| test(Some(name)));
    let shown =
        |rule: &MaskRule| any(&|table| exemption_matches(rule, column, table, Names::Other));
    let hides = |rule: &MaskRule| {
        any(&|table| rule_matches(rule, column, table)) || names_schema(rule, table, column)
    };
    !overrides.exclude.iter().any(shown)
        && overrides.include.iter().chain(&rules.patterns).any(hides)
}

/// `public.users.email` where the statement says only `users`.
fn names_schema(rule: &MaskRule, table: &[String], column: &str) -> bool {
    let Some(last) = table
        .last()
        .filter(|_| rule.scope == RuleScope::TableDotColumn)
    else {
        return false;
    };
    match regex_inner(&rule.pattern) {
        Some(inner) => {
            // A half that does not stand alone could match.
            let is_match = |whole: &str, text: &str| {
                with_regex(whole.to_string(), true, |whole| {
                    whole.is_some_and(|whole| whole.is_match(text))
                })
            };
            let matches = |half: String, whole: String, text: &str| {
                in_either_form(&whole, text, is_match)
                    || with_regex(half, false, |half| half.is_none())
            };
            // `^public\.users\.email$`, from its end; `^a$|^b$` is two patterns.
            inner.split("|^").any(|inner| {
                let mut halves = inner.rsplitn(3, "\\.");
                let (Some(own), Some(name), Some(_)) =
                    (halves.next(), halves.next(), halves.next())
                else {
                    return false;
                };
                inner.matches("\\.").count() > table.len()
                    && matches(name.to_string(), format!("^(?:{name})$"), last)
                    && matches(own.to_string(), format!("^(?:{own})"), column)
            })
        }
        None => {
            let known = table.join(".");
            let dots = rule.pattern.match_indices('.');
            dots.map(|(at, _)| &rule.pattern[at + 1..])
                .filter(|rest| rest.contains('.') && rest.matches('.').count() >= table.len())
                .any(|rest| pattern_matches(rest, &format!("{known}.{column}")))
        }
    }
}

/// What stands between quotes, whole and as words.
fn quoted(text: &str) -> Vec<String> {
    let mut found = Vec::new();
    for quote in ['\'', '"', '`'] {
        for part in text.split(quote).skip(1) {
            found.extend(whole_and_words(part));
        }
    }
    found
}

fn whole_and_words(text: &str) -> Vec<String> {
    let words = text.split(|c: char| !(c.is_alphanumeric() || c == '_' || is_combining_mark(c)));
    std::iter::once(text.trim())
        .chain(words.filter(|word| !word.is_empty()))
        .map(str::to_string)
        .collect()
}

/// `sql` without the strings that follow a LIKE.
fn no_patterns(sql: &str) -> String {
    static PATTERN: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"(?i)\b(i?like\s+)'[^'\\\s]*'([^']|$)").expect("a valid pattern")
    });
    PATTERN.replace_all(sql, "${1}''${2}").into_owned()
}

/// A Kusto query, read by Kusto's own rules for strings and comments.
struct Kusto {
    /// The query without its strings and comments.
    tokens: Vec<Lexeme>,
    /// Every name in it, with those written as `['a name']`.
    names: Vec<String>,
    /// Its strings as Kusto reads them: side by side they are one.
    strings: Vec<String>,
    /// An index such as `bag[key]` makes a name of a string elsewhere.
    has_index: bool,
    /// Whether a name may be put together or written with escapes, so that
    /// the query does not say it.
    hides_a_name: bool,
}

impl Kusto {
    /// A query for a Kusto connection. `None` unless each part of it is one
    /// that is known here.
    fn plain(sql: &str) -> Option<Self> {
        Self::plain_text(sql).filter(|own| Self::calls_kusto_only(&own.tokens))
    }

    /// As [`Self::plain`], whatever it calls.
    fn plain_text(sql: &str) -> Option<Self> {
        if sql.len() > MAX_BYTES || !is_plain_kql(sql) {
            return None;
        }
        let sent = sqlly_lang::kql::directives::normalize(sql);
        let own = Self::read(&sent, true)?;
        (own.tokens.len() <= MAX_TOKENS).then_some(own)
    }

    /// `None` when `sql` is something else. `surely`: it ran on Kusto.
    fn read(sql: &str, surely: bool) -> Option<Self> {
        const OPERATORS: &str = "\
            where filter project extend summarize take limit top sort order count distinct join \
            lookup union parse mv sample render serialize as make reduce scan getschema";
        let chars: Vec<char> = sql.chars().collect();
        let starts = |at: usize, text: &str| {
            let text = text.chars();
            text.enumerate().all(|(n, c)| chars.get(at + n) == Some(&c))
        };
        let mut code = String::new();
        let mut names = Vec::new();
        let mut strings: Vec<String> = Vec::new();
        // Whether only spaces and comments followed the last string.
        let mut beside = false;
        let mut brackets = 0_usize;
        let mut has_index = false;
        let mut escapes = false;
        let mut escaped_name = false;
        let mut calls_in_index = false;
        let mut at = 0;
        while let Some(&c) = chars.get(at) {
            if starts(at, "//") {
                while chars.get(at).is_some_and(|c| *c != '\n') {
                    at += 1;
                }
                continue;
            }
            let fence = ["```", "~~~"].into_iter().find(|own| starts(at, own));
            if fence.is_some() || matches!(c, '\'' | '"') {
                let verbatim = at > 0 && chars[at - 1] == '@'
                    || at > 1 && chars[at - 1].eq_ignore_ascii_case(&'h') && chars[at - 2] == '@';
                let own = c.to_string();
                let close = fence.unwrap_or(&own);
                at += close.len();
                let mut text = String::new();
                while !starts(at, close) {
                    if fence.is_none() && !verbatim && chars.get(at) == Some(&'\\') {
                        at += 1;
                        // `\u0061` is an `a`.
                        let next = *chars.get(at)?;
                        let marked = matches!(next, 'u' | 'U' | 'x') || next.is_ascii_digit();
                        escapes |= marked;
                        escaped_name |= marked && brackets > 0;
                        if let Some((c, length)) = escaped(&chars[at..]) {
                            text.push(c);
                            at += length;
                            continue;
                        }
                    }
                    // A string without an end is not Kusto.
                    text.push(*chars.get(at)?);
                    at += 1;
                }
                at += close.len();
                match strings.last_mut().filter(|_| beside) {
                    Some(before) => {
                        before.push_str(&text);
                        text.clone_from(before);
                    }
                    None => strings.push(text.clone()),
                }
                beside = true;
                if brackets > 0 {
                    names.extend(whole_and_words(&text));
                }
                code.push_str(" '' ");
                continue;
            }
            // `@` and `h` belong to the string behind them.
            beside &= c.is_whitespace() || matches!(c, '@' | 'h' | 'H');
            match c {
                '[' => {
                    brackets += 1;
                    let next = chars[at + 1..].iter().find(|c| !c.is_whitespace());
                    has_index |= !next.is_some_and(|c| {
                        matches!(c, '\'' | '"' | '@' | '-' | ']') || c.is_ascii_digit()
                    });
                }
                ']' => brackets = brackets.saturating_sub(1),
                '(' => calls_in_index |= brackets > 0,
                _ => {}
            }
            // None of these opens a comment, a string or a name in Kusto.
            match c {
                '[' | ']' | '$' | '`' => code.push(' '),
                '-' | '/' => code.extend([c, ' ']),
                _ => code.push(c),
            }
            at += 1;
        }
        let tokens = lexemes(&code);
        let piped = tokens.windows(2).any(|pair| {
            matches!(pair, [Lexeme::Mark('|'), Lexeme::Name(name, false)]
                if in_list(OPERATORS, &name.to_ascii_lowercase()))
        });
        if !surely && (!piped || is_redis(&tokens)) {
            return None;
        }
        names.extend(names_in_sql(&code));
        let mut kusto = Self {
            tokens,
            names,
            strings,
            has_index,
            hides_a_name: false,
        };
        let by_string = has_index || kusto.names_tables_in_strings();
        let put_together = has_index || kusto.table_strings().is_none();
        kusto.hides_a_name = escaped_name
            || escapes && by_string
            || has_index && calls_in_index
            || put_together && kusto.puts_strings_together();
        Some(kusto)
    }

    /// Whether it calls a function that can make a name out of others.
    fn puts_strings_together(&self) -> bool {
        const CALLS: &str = "\
            strcat replace_string replace_regex replace substring split extract extract_all \
            translate reverse format repeat concat concat_ws trim";
        self.tokens.windows(2).any(|pair| {
            matches!(pair, [Lexeme::Name(name, false), Lexeme::Mark('(')]
                if in_list(CALLS, &name.to_ascii_lowercase()))
        })
    }

    /// The strings that name a table or a place, or `None` when one of the
    /// calls gets something else than strings.
    fn table_strings(&self) -> Option<Vec<String>> {
        let mut found = Vec::new();
        let mut strings = self.strings.iter();
        let mut inside = false;
        let mut before: Option<&Lexeme> = None;
        for token in &self.tokens {
            match token {
                Lexeme::Mark('\'') => {
                    let text = strings.next()?;
                    if inside {
                        found.push(text.clone());
                    }
                }
                Lexeme::Mark('(') if inside => return None,
                Lexeme::Mark('(') => {
                    inside = matches!(before, Some(Lexeme::Name(name, false))
                        if in_list(TAKES_A_PLACE, &name.to_ascii_lowercase()));
                }
                Lexeme::Mark(')') => inside = false,
                Lexeme::Mark(',') => {}
                _ if inside => return None,
                _ => {}
            }
            before = Some(token);
        }
        Some(found)
    }

    /// Whether it may read tables that it does not name in full: `union us*`,
    /// `table('us*')`, or a `search` through all of them.
    fn reads_unnamed_tables(&self, sql: &str) -> bool {
        self.reads_tables_by_pattern() || self.names_tables_in_strings() && sql.contains('*')
    }

    /// As [`Self::reads_unnamed_tables`], for what is refused and not hidden:
    /// a `*` that cannot stand for tables, as in `arg_max(at, *)`, is fine.
    fn reads_tables_by_pattern(&self) -> bool {
        let after_dot =
            |pair: &[Lexeme]| pair[0] == Lexeme::Mark('.') && pair[1] == Lexeme::Mark('*');
        let quoted = || {
            self.names
                .iter()
                .chain(&self.strings)
                .any(|own| own.contains('*'))
        };
        let takes_names =
            || self.names_tables_in_strings() || self.tokens.iter().any(|own| own.is("union"));
        self.searches_tables() || self.tokens.windows(2).any(after_dot) || takes_names() && quoted()
    }

    /// Whether it has a `search`, or a `union` with a `*` in it.
    fn searches_tables(&self) -> bool {
        // For each open bracket, and outside of them, whether a `union` lists
        // its tables there. That list ends at a `|` on its own level.
        let mut unions = vec![false];
        let mut before: Option<&Lexeme> = None;
        for token in &self.tokens {
            let starts = matches!(before, None | Some(Lexeme::Mark(';' | '(' | '=' | '{')));
            if token.is("search") && starts || unions.contains(&true) && *token == Lexeme::Mark('*')
            {
                return true;
            }
            let own = unions.len() - 1;
            match token {
                Lexeme::Mark('(' | '{' | '[') => unions.push(false),
                Lexeme::Mark(')' | '}' | ']') if own > 0 => unions.truncate(own),
                Lexeme::Mark(';' | '|') => unions[own] = false,
                token if token.is("union") => unions[own] = true,
                _ => {}
            }
            before = Some(token);
        }
        false
    }

    /// Whether every function it calls is one of Kusto. Another could be
    /// stored in the database, and return anything.
    fn calls_kusto_only(tokens: &[Lexeme]) -> bool {
        const FUNCTIONS: &str = "\
            abs acos asin atan atan2 avg boolean case date base64_decode_tostring base64_encode_tostring ceiling \
            coalesce cos count countif dayofweek exp floor gettype hash hash_md5 hash_sha256 ltrim \
            log log10 log2 max min now parse_csv parse_ipv4 parse_path parse_url parse_version pi \
            pow radians rand repeat replace reverse round rtrim sign sin sqrt startofday stdev \
            stdevif strcat_array strcat_delim substring sum tan translate trim trim_end trim_start \
            typeof url_decode url_encode variance zip \
            array_concat array_index_of array_slice array_sum bin_at current_database dcount_hll \
            format_bytes hll hll_merge ingestion_time ipv4_is_in_range ipv4_is_match \
            ipv4_is_private isascii isfinite isinf isnan isutf8 make_list_if make_set_if new_guid \
            notempty notnull row_cumsum row_rank_dense row_rank_min series_decompose \
            series_decompose_anomalies series_fill_const series_fill_linear series_fit_line \
            series_outliers set_difference set_has_element set_intersect set_union stdevp strcmp \
            unixtime_microseconds_todatetime unixtime_milliseconds_todatetime \
            unixtime_nanoseconds_todatetime unixtime_seconds_todatetime varianceif variancep \
            week_of_year";
        // Case matters: `Count()` is another function than `count()`.
        calls_are_in(tokens, |name| {
            in_list(KQL_WORDS, name) || in_list(FUNCTIONS, name)
        })
    }

    /// Whether it calls a function that takes the name of a table, or of
    /// where one is, as a string.
    fn names_tables_in_strings(&self) -> bool {
        self.calls_one_of(TAKES_A_PLACE)
    }

    fn calls_one_of(&self, names: &str) -> bool {
        self.tokens.windows(2).any(|pair| {
            matches!(pair, [Lexeme::Name(name, false), Lexeme::Mark('(')]
                if in_list(names, &name.to_ascii_lowercase()))
        })
    }

    /// Whether it cuts a part out of a text, which may have fields.
    fn takes_text_apart(&self) -> bool {
        // `mv-expand` makes rows of a list.
        let parses = |pair: &[Lexeme]| {
            pair[0] == Lexeme::Mark('|') && (pair[1].is("parse") || pair[1].is("mv"))
        };
        self.calls_one_of("extract extract_all split replace replace_string replace_regex trim trim_start trim_end strcat")
            || self.calls_one_of("substring") && self.calls_one_of("indexof strlen")
            || self.tokens.windows(2).any(parses)
    }

    /// Every word of its strings, since a text function can name the field it
    /// reads.
    fn fields_cut_out(&self) -> Vec<String> {
        if !self.takes_text_apart() {
            return Vec::new();
        }
        let words = self.strings.iter().flat_map(|own| {
            own.split(|c: char| !(c.is_alphanumeric() || c == '_' || is_combining_mark(c)))
        });
        let words = words.filter(|word| !word.is_empty());
        let longer = self
            .strings
            .iter()
            .flat_map(|own| names_of_several_words(own));
        words.chain(longer).map(str::to_string).collect()
    }
}

/// The character that a Kusto string means by the escape behind a `\`, and how
/// long that is: `\u0061`, `\U00000061`, `\x61` or `\141`. `None` when the next
/// character stands for itself.
fn escaped(rest: &[char]) -> Option<(char, usize)> {
    let number = |from: usize, most: usize, radix: u32| {
        let digits: String = rest
            .iter()
            .skip(from)
            .take(most)
            .take_while(|c| c.is_digit(radix))
            .collect();
        let value = u32::from_str_radix(&digits, radix).ok()?;
        Some((char::from_u32(value)?, from + digits.len()))
    };
    match rest.first()? {
        'u' => number(1, 4, 16),
        'U' => number(1, 8, 16),
        'x' => number(1, 2, 16),
        '0'..='7' => number(0, 3, 8),
        _ => None,
    }
}

/// Whether statements stand in one another so that parsing them could use up
/// the stack. The parser's own limit is meant for a larger one.
fn nests_statements(tokens: &[Lexeme]) -> bool {
    const MAX_BLOCKS: usize = 8;
    let count = |words: &[&str]| {
        let named = |token: &&Lexeme| words.iter().any(|word| token.is(word));
        tokens.iter().filter(named).count()
    };
    let begins = |at: usize| match at.checked_sub(1).map(|before| &tokens[before]) {
        None | Some(Lexeme::Mark(';' | ')')) => true,
        Some(Lexeme::Mark(mark)) => mark.is_ascii_digit(),
        Some(before) => !before.is("select") && !before.is("distinct"),
    };
    // Elsewhere it is an expression, for which the parser finds more stack.
    let first = |at: usize| match at.checked_sub(1).map(|before| &tokens[before]) {
        None | Some(Lexeme::Mark(';')) => true,
        Some(before) => before.is("begin") || before.is("explain"),
    };
    let starts = |word: &str| {
        let mut all = tokens.iter().enumerate();
        all.any(|(at, token)| token.is(word) && first(at))
    };
    let words = ["if", "while", "create", "loop", "repeat"];
    let blocks = tokens
        .iter()
        .enumerate()
        .filter(|(at, token)| words.iter().any(|word| token.is(word)) && begins(*at));
    // A CASE statement can stand in any of them; elsewhere it is an expression.
    let holds_cases = starts("case") || words.iter().any(|word| starts(word));
    count(&["begin", "explain", "describe", "prepare"]) > 1
        || count(&["match_recognize"]) > 0
        || starts("desc") && count(&["desc", "explain", "describe"]) > 1
        || holds_cases && count(&["case"]) > MAX_BLOCKS
        || blocks.count() > MAX_BLOCKS
}

/// Whether `sql` has a comment in a comment, which PostgreSQL and SQL Server
/// end later than others. Strings are not told apart, so a Kusto query with
/// two `/*` in its strings counts, too.
fn nests_comments(sql: &str) -> bool {
    let mut rest = sql.as_bytes();
    let mut depth = 0;
    while let Some((_, after)) = rest.split_first() {
        rest = match rest {
            [b'/', b'*', after @ ..] => {
                depth += 1;
                after
            }
            [b'*', b'/', after @ ..] if depth > 0 => {
                depth -= 1;
                after
            }
            _ => after,
        };
        if depth == 2 {
            return true;
        }
    }
    false
}

/// One statement whose result is about the server and not from a table.
fn describes_the_server(tokens: &[Lexeme]) -> bool {
    const FIRST: &[&str] = &["explain", "show", "describe", "desc", "pragma"];
    let several = tokens
        .iter()
        .position(|token| *token == Lexeme::Mark(';'))
        .is_some_and(|at| tokens[at..].iter().any(|token| *token != Lexeme::Mark(';')));
    // `SHOW STATISTICS` and DuckDB's `storage_info` quote values of the table.
    let quotes_values = tokens.iter().any(|token| match token {
        Lexeme::Name(name, _) => {
            let name = name.to_ascii_lowercase();
            name.contains("storage")
                || name.contains("histogram")
                || name.contains("stat") && name != "status"
        }
        Lexeme::Mark(_) => false,
    });
    !several
        && !quotes_values
        && tokens
            .first()
            .is_some_and(|token| FIRST.iter().any(|word| token.is(word)))
}

/// Whether text without a SELECT is a Kusto query (`table | where …`) or a
/// Redis command that reads. Anything else may be the name of a procedure.
fn is_kql_or_redis(tokens: &[Lexeme]) -> bool {
    tokens.contains(&Lexeme::Mark('|')) || is_redis(tokens)
}

fn is_redis(tokens: &[Lexeme]) -> bool {
    const REDIS: &str = "\
        get mget getrange strlen exists type ttl pttl keys scan dbsize hget hmget hgetall hkeys \
        hvals hlen hscan hexists lrange lindex llen smembers scard sismember srandmember sscan \
        zrange zrevrange zrangebyscore zscore zcard zrank zscan xrange xrevrange xlen xinfo bitcount \
        pfcount geopos json ft info client slowlog memory object ping time latency";
    matches!(tokens.first(), Some(Lexeme::Name(name, false))
        if in_list(REDIS, &name.to_ascii_lowercase()))
}

fn starts_like_sql(tokens: &[Lexeme]) -> bool {
    const FIRST: &str = "\
        select with from values table insert update delete merge replace exec execute call do begin \
        declare if set create alter drop use copy unload match pivot unpivot optional unwind fetch";
    let first = tokens
        .iter()
        .find(|token| !matches!(token, Lexeme::Mark('(' | ';')));
    // Any text with a SELECT in it is SQL, too.
    match first {
        None => true,
        Some(_) if describes_the_server(tokens) => false,
        Some(token) => {
            FIRST.split(' ').any(|word| token.is(word))
                || tokens.iter().any(|token| token.is("select"))
        }
    }
}

/// Whether text that is not SQL calls only functions listed here and uses no
/// operator that turns columns into values.
fn calls_are_known(tokens: &[Lexeme]) -> bool {
    calls_are_in(tokens, |name| {
        let name = &name.to_ascii_lowercase();
        in_list(KQL_WORDS, name) || is_count(name) || is_known_function(name)
    })
}

/// [`calls_are_known`] with the functions that `is_listed` knows.
fn calls_are_in(tokens: &[Lexeme], is_listed: impl Fn(&str) -> bool) -> bool {
    const REFUSED: &[&str] = &[
        "evaluate",
        "invoke",
        "externaldata",
        "external_table",
        "find",
        "pack_all",
        "narrow",
        "macro",
    ];
    tokens.iter().enumerate().all(|(at, token)| {
        let Lexeme::Name(name, quoted) = token else {
            // `x = arg_max(time, *)` can give each column a new name.
            return *token != Lexeme::Mark('*')
                || tokens.get(at + 1) != Some(&Lexeme::Mark(')'))
                || star_keeps_names(&tokens[..at]);
        };
        let call = !quoted && tokens.get(at + 1) == Some(&Lexeme::Mark('('));
        let known = |list: &[&str]| list.iter().any(|own| own.eq_ignore_ascii_case(name));
        !(!quoted && known(REFUSED)) && (!call || is_listed(name))
    })
}

/// Whether the `*` behind `before` is the last argument of an `arg_max` or
/// `arg_min` whose result gets no name. Every column then keeps its own.
fn star_keeps_names(before: &[Lexeme]) -> bool {
    let mut depth = 0_usize;
    let open = before.iter().rposition(|token| {
        match token {
            Lexeme::Mark(')') => depth += 1,
            Lexeme::Mark('(') if depth == 0 => return true,
            Lexeme::Mark('(') => depth -= 1,
            _ => {}
        }
        false
    });
    let Some([first @ .., Lexeme::Name(function, false)]) = open.map(|at| &before[..at]) else {
        return false;
    };
    matches!(function.as_str(), "arg_max" | "arg_min")
        && first
            .last()
            .is_some_and(|token| token.is("summarize") || *token == Lexeme::Mark(','))
}

/// Catalog columns that hold sample values of a column.
const STATISTICS: &str = "\
    most_common_vals most_common_elems histogram_bounds range_bounds_histogram stavalues1 \
    stavalues2 stavalues3 stavalues4 stavalues5 low_value high_value endpoint_value \
    endpoint_actual_value range_high_key";

fn in_list(words: &str, name: &str) -> bool {
    words.split(' ').any(|word| word == name)
}

/// Words of KQL that a bracket can follow, and its functions of named values.
const KQL_WORDS: &str = "\
    and or not in has_any has_all between by on with where extend project summarize join lookup \
    union inner leftouter rightouter fullouter innerunique leftanti leftsemi rightanti rightsemi \
    kind print datatable materialize database cluster table ago bin startofday startofweek \
    startofmonth startofyear endofday endofweek endofmonth endofyear datetime timespan time tostring \
    toint tolong todouble toreal todecimal tobool todatetime totimespan todynamic dynamic parse_json \
    isempty isnotempty isnull isnotnull iff iif dcount dcountif sumif avgif minif maxif countof \
    make_list make_set make_datetime percentile percentiles arg_max arg_min take_any any strcat \
    strlen split extract extract_all bag_keys bag_pack pack array_length row_number serialize prev \
    next series_stats format_datetime format_timespan datetime_diff datetime_add hourofday dayofweek \
    dayofmonth dayofyear monthofyear getyear getmonth indexof replace_string replace_regex tolower \
    toupper real long int double bool decimal guid string";

/// Functions whose value depends only on their arguments (or on neither data
/// nor arguments). One that can read a table on its own does not belong here.
fn is_known_function(name: &str) -> bool {
    const KNOWN: &str = "\
        abs acos age any_value anylast arbitrary argmax argmin array array_agg array_append \
        array_cat array_concat array_contains array_distinct array_join array_length array_lower \
        array_max array_min array_position array_remove array_size array_slice array_sort \
        array_to_string array_upper ascii asin atan atan2 avg bin binary bit_and bit_count \
        bit_length bit_or bit_xor bool_and bool_or btrim cast cbrt ceil ceiling char char_length \
        character_length charindex chr coalesce concat concat_ws contains convert corr cos cosh \
        cot covar_pop covar_samp crc32 cume_dist curdate current_database current_date \
        current_schema current_time current_timestamp current_user curtime database date date_add \
        date_bin date_diff date_format date_part date_sub date_trunc dateadd datediff \
        datefromparts datename datepart datetime2 datetime_add datetime_diff datetime_sub \
        datetime_trunc day dayname dayofmonth dayofweek dayofyear db_name decimal decode degrees \
        dense_rank difference div endswith eomonth epoch every exp extract field find_in_set first \
        first_value float floor format format_date format_datetime format_timestamp formatrow \
        from_unixtime gen_random_uuid getdate getutcdate greatest group_concat grouping \
        grouping_id hash hex hour if ifnull iif initcap instr isdate isjson isnull isnumeric \
        json_agg json_array json_array_length json_arrayagg json_build_array json_build_object \
        json_contains json_extract json_extract_path json_extract_path_text json_extract_scalar \
        json_extract_string json_group_array json_group_object json_keys json_length json_object \
        json_object_agg json_objectagg json_query json_serialize json_strip_nulls json_type \
        json_typeof json_unquote json_valid json_value jsonb_agg jsonb_array_length \
        jsonb_build_array jsonb_build_object jsonb_extract_path jsonb_extract_path_text \
        jsonb_object_agg jsonb_pretty jsonb_set jsonb_strip_nulls jsonb_typeof jsonextract \
        jsonextractstring julianday kurtosis lag last last_day last_value lcase lead least left \
        len length list list_agg list_value listagg ln locate log log10 log2 lower lpad ltrim \
        make_date make_interval make_time make_timestamp makedate map map_keys map_values max \
        max_by md5 mean median mid min min_by minute mod mode month monthname months_between nchar \
        newid now nth_value ntile nullif nullifzero numeric nvarchar nvl nvl2 object_construct \
        octet_length parse_json patindex percent_rank percentile_cont percentile_disc pi position \
        pow power printf quantile quarter quote_ident quote_literal quotename radians rand random \
        rank regexp_contains regexp_count regexp_extract regexp_extract_all regexp_instr \
        regexp_like regexp_match regexp_matches regexp_replace regexp_split_to_array regexp_substr \
        regr_slope repeat replace replicate reverse right round row_number row_to_json rpad rtrim \
        safe_cast safe_divide schema_name sec_to_time second session_user sha1 sha2 sha256 sign \
        sin sinh skewness soundex space split split_part sqrt st_area st_asgeojson st_astext \
        st_buffer st_centroid st_contains st_distance st_dwithin st_envelope st_geomfromtext \
        st_intersects st_isvalid st_length st_makepoint st_point st_srid st_transform st_within \
        st_x st_y starts_with startswith stddev stddev_pop stddev_samp stdev stdevp str str_split \
        str_to_date strftime string_agg string_split string_to_array strpos strptime struct stuff \
        substr substring sum sysdate sysdatetime systimestamp sysutcdatetime tan tanh time \
        time_add time_bucket time_diff time_format time_to_sec time_trunc timediff timestamp \
        timestamp_add timestamp_diff timestamp_micros timestamp_millis timestamp_seconds \
        timestamp_sub timestamp_trunc timestampadd timestampdiff to_base64 to_char to_date to_hex \
        to_json to_json_string to_jsonb to_number to_timestamp to_unixtime to_varchar todate \
        todatetime tomonth tostartofday tostartofhour tostartofmonth tostring toyear translate \
        trim trunc truncate try_cast try_convert try_to_date try_to_number tuple typeof ucase uniq \
        uniqexact unix_timestamp upper user uuid uuid_generate_v4 var_pop var_samp varbinary \
        varchar variance version week weekday weekofyear width_bucket year zeroifnull";
    in_list(KNOWN, name)
}

/// Whether the tracer knows what the function `name`, in lower case, reads.
/// One it does not know may look anything up.
pub(crate) fn is_followed_function(name: &str) -> bool {
    is_known_function(name) || is_count(name)
}

/// Counts say nothing about any one value, whatever they count.
fn is_count(name: &str) -> bool {
    matches!(
        name,
        "count" | "count_big" | "countif" | "count_if" | "approx_count_distinct" | "regr_count"
    )
}

/// Functions that PostgreSQL also reads as `row.function`.
fn takes_a_row(name: &str) -> bool {
    matches!(
        name,
        "row_to_json"
            | "to_json"
            | "to_jsonb"
            | "json_agg"
            | "jsonb_agg"
            | "array_agg"
            | "concat"
            | "hstore"
            | "record_out"
            | "record_send"
            | "quote_literal"
            | "quote_nullable"
            | "any_value"
            | "row"
    )
}

/// Table functions whose rows come from their arguments only.
fn is_known_table_function(name: &str) -> bool {
    matches!(
        name,
        "generate_series"
            | "range"
            | "unnest"
            | "flatten"
            | "numbers"
            | "string_split"
            | "json_each"
            | "json_tree"
            | "jsonb_each"
            | "json_each_text"
            | "jsonb_each_text"
            | "json_array_elements"
            | "jsonb_array_elements"
            | "json_array_elements_text"
            | "jsonb_array_elements_text"
            | "json_object_keys"
            | "jsonb_object_keys"
            | "regexp_split_to_table"
            | "openjson"
    )
}

/// What a column of a select list is called.
#[derive(Debug, Clone, PartialEq)]
enum Name {
    /// This, whichever engine it is.
    Sure(String),
    /// This to some engines. Others use the text of the expression.
    Likely(String),
    /// Whatever the engine makes up.
    Unknown,
}

#[derive(Debug, Clone, PartialEq)]
enum Col {
    /// One column: its name and whether it may be shown.
    One(Name, bool),
    /// All columns of a source, under their own names.
    Star(Rc<Rel>),
}

#[derive(Debug, Clone, PartialEq)]
enum Rel {
    /// A table or view, by its name parts.
    Table(Vec<String>),
    /// A subquery or common table expression.
    Query(Vec<Col>),
    /// Something else: rows made of its arguments, if those may be shown.
    Made(bool),
}

#[derive(Clone)]
struct Source {
    /// What a qualifier has to say, `None` for select-list aliases.
    name: Option<String>,
    rel: Rc<Rel>,
}

#[derive(Clone, Default)]
struct Env {
    ctes: Vec<(Ident, Rc<Rel>)>,
    /// Innermost last.
    scopes: Vec<Vec<Source>>,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Found {
    Shown,
    Hidden,
    Absent,
}

struct Tracer<'a> {
    /// `None` when it is not known.
    engine: Option<DatabaseType>,
    /// See [`Engine::keys`].
    keys: Option<DatabaseType>,
    rules: &'a MaskingRules,
    overrides: &'a MaskingOverrides,
    /// The result columns are matched by name alone.
    by_name: bool,
    /// Nothing that may come from a file is shown.
    hides_files: bool,
    /// Cells of a notebook that the statement reads by name.
    cells: &'a [String],
    /// This dialect makes two parts of `"a.b"`, and that of the engine, which
    /// is asked as well, does not.
    splits_names: bool,
    tables: Vec<(Option<String>, String)>,
    /// Where the statement names each table or common table expression that
    /// was looked at.
    visited: HashSet<*const ObjectName>,
    /// The names in place of a table, as [`whole_name`] writes them.
    sources: HashSet<String>,
    /// Everything read was understood.
    certain: bool,
    steps: usize,
    depth: usize,
    /// `"Users"` and `users` are two names.
    exact: bool,
    /// Whether that made a difference.
    spelled_twice: bool,
}

pub(super) fn is_duckdb(engine: DatabaseType) -> bool {
    engine.connection_kind() == ConnectionKind::DuckDbFile
}

fn is_a_cell(cells: &[String], name: &[String]) -> bool {
    let name = whole_name(name);
    cells.iter().any(|cell| cell.to_lowercase() == name)
}

fn whole_name(parts: &[String]) -> String {
    parts.join(".").to_lowercase()
}

fn unfollowed() -> Vec<Col> {
    vec![Col::Star(Rc::new(Rel::Made(false)))]
}

fn same(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

/// Whether PostgreSQL may take one name for the other: it keeps 63 bytes.
fn alike(a: &str, b: &str) -> bool {
    let kept = |name: &str| name[..name.floor_char_boundary(63)].to_lowercase();
    same(a, b) || kept(a) == kept(b)
}

/// Whether every column of `rel` is known, and one is called `name` on every
/// engine.
fn surely_has(rel: &Rel, name: &str) -> bool {
    let own = |col: &Col| matches!(col, Col::One(Name::Sure(own), _) if same(own, name));
    match rel {
        Rel::Query(cols) => {
            cols.iter().all(|col| matches!(col, Col::One(..))) && cols.iter().any(own)
        }
        _ => false,
    }
}

/// Whether a join is ClickHouse's `ARRAY JOIN`, which names columns.
fn joins_arrays(join: &Join) -> bool {
    matches!(
        join.join_operator,
        JoinOperator::ArrayJoin | JoinOperator::LeftArrayJoin | JoinOperator::InnerArrayJoin
    )
}

/// Whether some engine may take the two for one name that are not the
/// [`same`]: `n` with an accent of its own for `ñ`, or `İ` for `i`. Which one a
/// statement means is then not known.
fn may_be_same(a: &str, b: &str) -> bool {
    !same(a, b) && same_name(a, b)
}

fn parts(name: &ObjectName) -> Option<Vec<String>> {
    name.0
        .iter()
        .map(|part| part.as_ident().map(|ident| ident.value.clone()))
        .collect()
}

/// `name` without what engines add to a repeated column (`email_1`, `email:1`).
fn without_counter(name: &str) -> &str {
    let base = name.trim_end_matches(|c: char| c.is_ascii_digit());
    match base.strip_suffix(['_', ':']) {
        Some(stem) if base.len() < name.len() && !stem.is_empty() => stem,
        _ => name,
    }
}

/// `name`, and what the column may have been called before engines numbered it,
/// maybe more than once (`email_1_1`), or put its table in front (`u.email`).
fn earlier_names(name: &str) -> Vec<&str> {
    let mut names = vec![name];
    let mut now = name;
    while without_counter(now) != now {
        now = without_counter(now);
        // Of a name that is nothing but counters, only the end matters.
        if names.len() > 8 {
            names.pop();
        }
        names.push(now);
    }
    let bare = names.iter().filter_map(|name| name.rsplit_once('.'));
    let bare: Vec<&str> = bare.map(|(_, name)| name).collect();
    names.extend(bare);
    names
}

/// Whether an engine may have made `name` up for a column that has none: from
/// the text of its expression, or as `f0_`, `_c0`, `Name_exp_1` or nothing.
fn may_be_made_up(name: &str) -> bool {
    const STEMS: &str = "f _c _col col column expr name_exp_ cast try_cast safe_cast";
    let plain = |c: char| c.is_alphanumeric() || matches!(c, '_' | '$' | '#' | '.');
    if !name.chars().all(plain) {
        return true;
    }
    let own = name.rsplit('.').next().unwrap_or(name).to_ascii_lowercase();
    let stem = own.trim_end_matches('_');
    let stem = stem.trim_end_matches(|c: char| c.is_ascii_digit());
    stem.is_empty() || in_list(STEMS, stem)
}

/// Whether `name` looks like the text of an expression, as the column of a
/// view has it when nobody named it.
fn is_an_expression(name: &str) -> bool {
    const MARKS: &[char] = &[
        '(', ')', '|', '+', '*', '<', '>', '=', '\'', '"', '[', ']', '{', '}',
    ];
    let case = name.get(..5).is_some_and(|own| same(own, "case "));
    case || name.contains(MARKS) || name.contains("::")
}

/// The name Oracle gives a column that both sides of a join have
/// (`QCSJ_C000000000300000`). It does not tell which column that is.
fn is_a_join_name(name: &str) -> bool {
    let digits = |rest: &str| !rest.is_empty() && rest.bytes().all(|c| c.is_ascii_digit());
    let start = name.get(..6).is_some_and(|own| same(own, "qcsj_c"));
    start && digits(&name[6..])
}

impl Tracer<'_> {
    fn give_up<T>(&mut self, value: T) -> T {
        self.certain = false;
        value
    }

    fn statements(&mut self, statements: &[Statement], columns: &[String]) -> Vec<bool> {
        let mut hidden: Option<Vec<bool>> = None;
        for statement in statements {
            let outputs = match statement {
                Statement::Query(query) => self.query(query, &Env::default()),
                Statement::Use(_) | Statement::Set(_) => continue,
                _ if statements.len() == 1 => self.written(statement),
                // It may fill a table that a later statement reads.
                _ => return self.give_up(vec![true; columns.len()]),
            };
            // Which statement a result belongs to is not known.
            if let Some(found) = self.assign(&outputs, columns) {
                hidden = Some(match hidden {
                    Some(before) => before.iter().zip(&found).map(|(a, b)| *a || *b).collect(),
                    None => found,
                });
            }
        }
        match hidden {
            Some(hidden) => hidden,
            None => self.give_up(vec![true; columns.len()]),
        }
    }

    /// Match the select list to the columns that came back; `None` when they
    /// cannot be its result.
    fn assign(&mut self, outputs: &[Col], columns: &[String]) -> Option<Vec<bool>> {
        if self.by_name {
            let all = Rel::Query(outputs.to_vec());
            let hidden = |name: &String| self.lookup(&all, name) != Found::Shown;
            return Some(columns.iter().map(hidden).collect());
        }
        let star = |col: &Col| matches!(col, Col::Star(_));
        let Some(first) = outputs.iter().position(star) else {
            return (outputs.len() == columns.len()).then(|| {
                let shown = |col: &Col| matches!(col, Col::One(_, true));
                outputs.iter().map(|col| !shown(col)).collect()
            });
        };
        let last = outputs.iter().rposition(star).unwrap_or(first);
        let after = outputs.len() - last - 1;
        if columns.len() < first + after {
            return None;
        }
        let middle = Rel::Query(outputs[first..=last].to_vec());
        let end = columns.len() - after;
        Some(
            columns
                .iter()
                .enumerate()
                .map(|(at, name)| {
                    let one = |col: &Col| !matches!(col, Col::One(_, true));
                    if at < first {
                        one(&outputs[at])
                    } else if at >= end {
                        one(&outputs[last + 1 + at - end])
                    } else {
                        self.lookup(&middle, name) != Found::Shown
                    }
                })
                .collect(),
        )
    }

    /// What `INSERT`, `UPDATE` or `DELETE` gives back of the rows it changed.
    fn written(&mut self, statement: &Statement) -> Vec<Col> {
        let mut env = Env::default();
        env.scopes.push(Vec::new());
        let (returning, output, harmless) = match statement {
            Statement::Insert(insert) => {
                let TableObject::TableName(name) = &insert.table else {
                    return self.give_up(unfollowed());
                };
                let Some(table) = parts(name) else {
                    return self.give_up(unfollowed());
                };
                self.visited.insert(name);
                let alias = insert.table_alias.as_ref().map(|a| a.alias.value.clone());
                self.changed_table(table, alias, &mut env);
                let source = insert.source.as_ref().is_none_or(|source| {
                    let cols = self.query(source, &Env::default());
                    cols.iter().all(|col| matches!(col, Col::One(_, true)))
                });
                let harmless = source && insert.on.is_none() && insert.assignments.is_empty();
                (&insert.returning, &insert.output, harmless)
            }
            Statement::Update(update) => {
                self.changed(std::slice::from_ref(&update.table), &mut env);
                match &update.from {
                    Some(
                        UpdateTableFromKind::BeforeSet(from) | UpdateTableFromKind::AfterSet(from),
                    ) => from.iter().for_each(|from| self.from(from, &mut env)),
                    None => {}
                }
                let values = update.assignments.iter().map(|a| &a.value);
                let harmless = self.exprs(values, &env);
                (&update.returning, &update.output, harmless)
            }
            Statement::Delete(delete) => {
                let (FromTable::WithFromKeyword(from) | FromTable::WithoutKeyword(from)) =
                    &delete.from;
                self.changed(from, &mut env);
                for using in delete.using.iter().flatten() {
                    self.from(using, &mut env);
                }
                (&delete.returning, &delete.output, true)
            }
            _ => return self.give_up(unfollowed()),
        };
        let items = match (returning, output) {
            (Some(items), None) => items,
            (
                None,
                Some(
                    OutputClause::Output { select_items, .. }
                    | OutputClause::Returning { select_items, .. },
                ),
            ) => select_items,
            _ => return self.give_up(unfollowed()),
        };
        // The new values may come from a masked column.
        if harmless {
            self.projection(items, &env, false)
        } else {
            self.give_up(unfollowed())
        }
    }

    /// The tables a statement writes, also under the names for their rows
    /// before and after.
    fn changed(&mut self, tables: &[TableWithJoins], env: &mut Env) {
        for table in tables {
            self.from(table, env);
            if let TableFactor::Table { name, .. } = &table.relation
                && let Some(name) = parts(name)
            {
                self.changed_table(name, None, env);
            }
        }
    }

    fn changed_table(&mut self, table: Vec<String>, alias: Option<String>, env: &mut Env) {
        let last = table.last().cloned().unwrap_or_default();
        let schema = table.len().checked_sub(2).map(|at| table[at].clone());
        self.certain &= table.len() <= 2;
        self.tables.push((schema, last.clone()));
        let rel = Rc::new(Rel::Table(table));
        if let Some(scope) = env.scopes.last_mut() {
            let names = ["inserted", "deleted", "old", "new"].map(str::to_string);
            for name in alias.into_iter().chain([last]).chain(names) {
                scope.push(Source {
                    name: Some(name),
                    rel: rel.clone(),
                });
            }
        }
    }

    fn query(&mut self, query: &Query, outer: &Env) -> Vec<Col> {
        self.depth += 1;
        self.steps += 1;
        let out = if self.depth > MAX_DEPTH || self.steps > MAX_STEPS {
            self.give_up(unfollowed())
        } else {
            self.query_body(query, outer)
        };
        self.depth -= 1;
        out
    }

    fn query_body(&mut self, query: &Query, outer: &Env) -> Vec<Col> {
        let mut env = outer.clone();
        for cte in query.with.iter().flat_map(|with| &with.cte_tables) {
            let rel = self.cte(cte, &env);
            env.ctes.push((cte.alias.name.clone(), Rc::new(rel)));
        }
        let out = self.set(&query.body, &env);
        let plain = matches!(query.for_clause, None | Some(ForClause::Browse))
            && query.format_clause.is_none()
            && query.pipe_operators.is_empty();
        if plain {
            out
        } else {
            self.give_up(unfollowed())
        }
    }

    fn cte(&mut self, cte: &Cte, env: &Env) -> Rel {
        let known = self.tables.len();
        let first = self.query(&cte.query, env);
        let mut now = self.renamed(Rel::Query(first), Some(&cte.alias));
        let own = &cte.alias.name.value;
        let itself = |(schema, table): &(Option<String>, String)| {
            schema.is_none() && (alike(table, own) || may_be_same(table, own))
        };
        if !self.tables[known..].iter().any(itself) {
            return now;
        }
        // It reads itself, and may move a value to another column each time.
        for _ in 0..16 {
            let mut inner = env.clone();
            inner
                .ctes
                .push((cte.alias.name.clone(), Rc::new(now.clone())));
            let again = self.query(&cte.query, &inner);
            let again = self.renamed(Rel::Query(again), Some(&cte.alias));
            let next = match (&now, again) {
                (Rel::Query(a), Rel::Query(b)) => Rel::Query(both(a, &b)),
                _ => Rel::Made(false),
            };
            if next == now {
                return now;
            }
            now = next;
        }
        self.give_up(Rel::Made(false))
    }

    /// `rel` under an alias, whose column list renames by position.
    fn renamed(&mut self, rel: Rel, alias: Option<&TableAlias>) -> Rel {
        let names = alias.map(|alias| alias.columns.as_slice()).unwrap_or(&[]);
        if names.is_empty() {
            return rel;
        }
        match rel {
            Rel::Query(cols) if cols.iter().all(|col| matches!(col, Col::One(..))) => {
                let renamed = cols.into_iter().enumerate().map(|(at, col)| match col {
                    Col::One(name, shown) => {
                        let own = names.get(at).map(|n| Name::Sure(n.name.value.clone()));
                        Col::One(own.unwrap_or(name), shown)
                    }
                    star => star,
                });
                Rel::Query(renamed.collect())
            }
            Rel::Made(shown) => Rel::Made(shown),
            _ => Rel::Made(false),
        }
    }

    fn set(&mut self, body: &SetExpr, env: &Env) -> Vec<Col> {
        self.depth += 1;
        let out = match body {
            _ if self.depth > MAX_DEPTH => self.give_up(unfollowed()),
            SetExpr::Select(select) => self.select(select, env),
            SetExpr::Query(query) => self.query(query, env),
            SetExpr::SetOperation {
                left,
                right,
                set_quantifier,
                ..
            } => {
                let (left, right) = (self.set(left, env), self.set(right, env));
                match set_quantifier {
                    SetQuantifier::ByName
                    | SetQuantifier::AllByName
                    | SetQuantifier::DistinctByName => unfollowed(),
                    _ => both(&left, &right),
                }
            }
            SetExpr::Values(values) => {
                let width = values.rows.first().map_or(0, |row| row.content.len());
                let mut shown = vec![true; width];
                for row in &values.rows {
                    for (at, value) in row.content.iter().enumerate() {
                        let ok = self.expr(value, env);
                        if let Some(shown) = shown.get_mut(at) {
                            *shown &= ok;
                        }
                    }
                }
                shown
                    .into_iter()
                    .map(|ok| Col::One(Name::Unknown, ok))
                    .collect()
            }
            _ => self.give_up(unfollowed()),
        };
        self.depth -= 1;
        out
    }

    fn select(&mut self, select: &Select, outer: &Env) -> Vec<Col> {
        let mut env = outer.clone();
        env.scopes.push(Vec::new());
        let mut arrays = false;
        for from in &select.from {
            // `ARRAY JOIN tags AS t, addresses AS a`
            self.factor(&from.relation, arrays, &mut env);
            self.joins(from, &mut env);
            arrays |= from.joins.iter().any(joins_arrays);
        }
        if select.into.is_some() || !select.lateral_views.is_empty() {
            return self.give_up(unfollowed());
        }
        if select.value_table_mode.is_some() || select.exclude.is_some() {
            return self.give_up(unfollowed());
        }
        let joined = select.from.iter().flat_map(|from| &from.joins);
        let merges = joined
            .into_iter()
            .any(|join| merges_columns(&join.join_operator));
        self.projection(&select.projection, &env, !merges)
    }

    /// The columns of a select list. `in_order`: `*` gives the columns of the
    /// sources one after the other.
    fn projection(&mut self, items: &[SelectItem], env: &Env, in_order: bool) -> Vec<Col> {
        let mut out: Vec<Col> = Vec::new();
        for item in items {
            // Some engines let an item use the aliases before it.
            let aliases: Vec<Col> = out
                .iter()
                .filter(|col| matches!(col, Col::One(Name::Sure(_) | Name::Likely(_), _)))
                .cloned()
                .collect();
            let mut here = env.clone();
            if let Some(scope) = here.scopes.last_mut() {
                scope.push(Source {
                    name: None,
                    rel: Rc::new(Rel::Query(aliases)),
                });
            }
            match item {
                SelectItem::UnnamedExpr(expr) => {
                    let shown = self.expr(expr, &here);
                    out.push(Col::One(implied_name(expr, &here), shown));
                }
                SelectItem::ExprWithAlias { expr, alias } => {
                    let shown = self.expr(expr, &here);
                    out.push(Col::One(Name::Sure(alias.value.clone()), shown));
                }
                SelectItem::ExprWithAliases { expr, aliases } => {
                    let shown = self.expr(expr, &here);
                    let named = aliases
                        .iter()
                        .map(|a| Col::One(Name::Sure(a.value.clone()), shown));
                    out.extend(named);
                }
                SelectItem::Wildcard(options) => match env.scopes.last() {
                    Some(sources) if keeps_names(options) && !sources.is_empty() => {
                        for source in sources {
                            star(&source.rel, in_order && !leaves_out(options), &mut out);
                        }
                    }
                    _ => out.extend(self.give_up(unfollowed())),
                },
                SelectItem::QualifiedWildcard(kind, options) => {
                    let source = match kind {
                        SelectItemQualifiedWildcardKind::ObjectName(name) => {
                            parts(name).and_then(|name| Some((find(env, &name)?, name)))
                        }
                        SelectItemQualifiedWildcardKind::Expr(_) => None,
                    };
                    match source {
                        Some((rel, name)) if keeps_names(options) => {
                            // SQLite gives the columns of each source of the
                            // name: the ones after them are elsewhere.
                            let mut scopes = env.scopes.iter();
                            let twice = scopes.any(|scope| named(scope, &name).count() > 1);
                            if twice && matches!(&*rel, Rel::Query(_)) {
                                return self.give_up(unfollowed());
                            }
                            star(&rel, !leaves_out(options), &mut out);
                        }
                        _ => out.extend(self.give_up(unfollowed())),
                    }
                }
            }
        }
        out
    }

    fn from(&mut self, from: &TableWithJoins, env: &mut Env) {
        self.factor(&from.relation, false, env);
        self.joins(from, env);
    }

    fn joins(&mut self, from: &TableWithJoins, env: &mut Env) {
        self.steps += 1;
        for join in &from.joins {
            self.factor(&join.relation, joins_arrays(join), env);
        }
    }

    /// Add a source to the innermost scope. `array`: its name is a column.
    fn factor(&mut self, factor: &TableFactor, array: bool, env: &mut Env) {
        if let TableFactor::Table { name, .. } = factor {
            self.visited.insert(name);
        }
        let (name, rel) = match factor {
            TableFactor::Table {
                name,
                alias,
                args: None,
                json_path: None,
                with_ordinality: false,
                ..
            } => {
                let full = parts(name).unwrap_or_default();
                let last = full.last().cloned().unwrap_or_default();
                // What an earlier statement put into a temporary table or a
                // variable is not known.
                if last.is_empty() || last.starts_with(['#', '@']) {
                    return self.unknown_source(alias.as_ref(), env);
                }
                self.sources.insert(whole_name(&full));
                let written = name.0.last().and_then(|part| part.as_ident());
                let quoted = written.is_some_and(|ident| ident.quote_style.is_some());
                let unclear = |(cte, _): &(Ident, Rc<Rel>)| may_be_same(&cte.value, &last);
                if full.len() == 1 && env.ctes.iter().any(unclear) {
                    return self.unknown_source(alias.as_ref(), env);
                }
                let mut ctes = env.ctes.iter().rev();
                let mut cte = ctes.find(|(cte, _)| same(&cte.value, &last));
                if let Some((own, _)) = cte
                    && full.len() == 1
                {
                    let differs = |a: &Ident, b: &str, quoted: bool| {
                        a.value != b && (quoted || a.quote_style.is_some())
                    };
                    // Which of two it is depends on the engine.
                    let several = ctes.any(|(other, _)| {
                        same(&other.value, &last)
                            && differs(other, &own.value, own.quote_style.is_some())
                    });
                    if several {
                        return self.unknown_source(alias.as_ref(), env);
                    }
                    if differs(own, &last, quoted) {
                        self.spelled_twice = true;
                        cte = cte.filter(|_| !self.exact);
                    }
                }
                let rel = match cte {
                    Some((_, rel)) if full.len() == 1 => (**rel).clone(),
                    None if full.len() == 1
                        && env.ctes.iter().any(|(cte, _)| {
                            !same(&cte.value, &last) && alike(&cte.value, &last)
                        }) =>
                    {
                        self.give_up(Rel::Made(false))
                    }
                    _ if self.may_be_file(name, &full)
                        && !(self.splits_names
                            && env
                                .ctes
                                .iter()
                                .any(|(cte, _)| same(&cte.value, &full.join(".")))) =>
                    {
                        return self.unknown_source(alias.as_ref(), env);
                    }
                    _ => {
                        let schema = full.len().checked_sub(2).map(|at| full[at].clone());
                        // Another database's table is not in the metadata.
                        self.certain &= full.len() <= 2;
                        self.tables.push((schema, last.clone()));
                        Rel::Table(full.clone())
                    }
                };
                let own = alias.as_ref().map_or(last, |a| a.name.value.clone());
                // `FROM users u, u.addresses a`: the rows of an array, unless
                // `u` is a schema as well.
                let array = array || (1..full.len()).any(|at| find(env, &full[..at]).is_some());
                let rel = match array {
                    true if self.array(&full, env) => Rel::Query(vec![
                        Col::Star(Rc::new(rel)),
                        Col::Star(Rc::new(Rel::Made(true))),
                    ]),
                    true => Rel::Made(false),
                    false => rel,
                };
                (own, self.renamed(rel, alias.as_ref()))
            }
            TableFactor::Table {
                name,
                alias,
                args: Some(args),
                ..
            } => {
                let rel = self.table_function(name, &args.args, env);
                (table_name(alias.as_ref(), name), rel)
            }
            TableFactor::Function {
                name, args, alias, ..
            } => {
                let rel = self.table_function(name, args, env);
                (table_name(alias.as_ref(), name), rel)
            }
            TableFactor::Derived {
                subquery, alias, ..
            } => {
                let cols = self.query(subquery, env);
                let rel = self.renamed(Rel::Query(cols), alias.as_ref());
                let name = alias.as_ref().map(|a| a.name.value.clone());
                (name.unwrap_or_default(), rel)
            }
            TableFactor::UNNEST {
                alias, array_exprs, ..
            } => {
                let shown = self.exprs(array_exprs, env);
                let name = alias.as_ref().map(|a| a.name.value.clone());
                // BigQuery uses the alias itself as the element.
                let element = Col::One(name.clone().map_or(Name::Unknown, Name::Sure), shown);
                let rel = Rel::Query(vec![element, Col::Star(Rc::new(Rel::Made(shown)))]);
                (name.unwrap_or_default(), rel)
            }
            TableFactor::JsonTable {
                json_expr, alias, ..
            }
            | TableFactor::OpenJsonTable {
                json_expr, alias, ..
            } => {
                // `WITH (contact varchar(50) '$.email')`
                let named = self.names_masked(&factor.to_string());
                let rel = Rel::Made(self.expr(json_expr, env) && !named);
                let name = alias.as_ref().map(|a| a.name.value.clone());
                (name.unwrap_or_default(), rel)
            }
            TableFactor::NestedJoin {
                table_with_joins,
                alias: None,
            } => return self.from(table_with_joins, env),
            _ => return self.unknown_source(None, env),
        };
        if let Some(scope) = env.scopes.last_mut() {
            scope.push(Source {
                name: Some(name),
                rel: Rc::new(rel),
            });
        }
    }

    /// Whether the elements of the array `path` may be shown.
    fn array(&mut self, path: &[String], env: &Env) -> bool {
        let shown = self.names(path, env);
        // The metadata of its table does not tell what is in it.
        self.give_up(shown)
    }

    /// Whether `name` may be a file that is read in place of a table. Nothing
    /// tells which columns that has, as with `read_csv(…)`.
    fn may_be_file(&self, name: &ObjectName, parts: &[String]) -> bool {
        let is_text = name.0.iter().any(|part| {
            let own = part.as_ident();
            own.is_some_and(|own| own.quote_style == Some('\''))
        });
        match self.engine {
            _ if !self.hides_files => false,
            Some(engine) if !is_duckdb(engine) => false,
            _ => duckdb_may_be_file(parts, is_text) && (is_text || !is_a_cell(self.cells, parts)),
        }
    }

    fn unknown_source(&mut self, alias: Option<&TableAlias>, env: &mut Env) {
        self.certain = false;
        if let Some(scope) = env.scopes.last_mut() {
            scope.push(Source {
                name: Some(alias.map(|a| a.name.value.clone()).unwrap_or_default()),
                rel: Rc::new(Rel::Made(false)),
            });
        }
    }

    fn table_function(&mut self, name: &ObjectName, args: &[FunctionArg], env: &Env) -> Rel {
        match function_name(name) {
            Some(name) if is_known_table_function(&name) => Rel::Made(self.args(args, env)),
            _ => self.give_up(Rel::Made(false)),
        }
    }

    // ---- names --------------------------------------------------------------

    fn lookup(&mut self, rel: &Rel, name: &str) -> Found {
        self.steps += 1;
        if self.steps > MAX_STEPS {
            return self.give_up(Found::Hidden);
        }
        if is_a_join_name(name) {
            return Found::Hidden;
        }
        match rel {
            Rel::Table(table) => {
                // Optimizer statistics quote values of other tables.
                if in_list(STATISTICS, &name.to_ascii_lowercase()) {
                    return self.give_up(Found::Hidden);
                }
                // `"CAST(email AS CHAR)"` of a view. No rule names it, so the
                // columns of the view do not settle it either.
                if is_an_expression(name) && self.quotes_a_masked_column(name) {
                    return self.give_up(Found::Hidden);
                }
                let mut names = earlier_names(name).into_iter();
                if names.any(|name| self.table_masks(table, name)) {
                    Found::Hidden
                } else {
                    Found::Shown
                }
            }
            Rel::Made(false) => Found::Hidden,
            Rel::Made(true) if self.name_masked(name) => Found::Hidden,
            Rel::Made(true) => Found::Shown,
            Rel::Query(cols) => {
                let earlier = earlier_names(name);
                let mut found = Found::Absent;
                for col in cols {
                    let here = match col {
                        Col::One(Name::Sure(own) | Name::Likely(own), shown) => {
                            if !shown && earlier.iter().any(|name| alike(own, name)) {
                                Found::Hidden
                            } else if same(own, name) || same(own, without_counter(name)) {
                                Found::Shown
                            } else if earlier.iter().any(|name| may_be_same(own, name)) {
                                Found::Hidden
                            } else {
                                Found::Absent
                            }
                        }
                        Col::One(Name::Unknown, _) => Found::Absent,
                        Col::Star(rel) => self.lookup(rel, name),
                    };
                    found = worse(found, here);
                }
                // The engine names some columns itself, maybe like this one.
                let made_up = may_be_made_up(name);
                for col in cols {
                    match col {
                        Col::One(Name::Unknown, false) => return Found::Hidden,
                        Col::One(Name::Likely(_), false) if made_up => return Found::Hidden,
                        Col::One(Name::Unknown, true) if found == Found::Absent => {
                            found = Found::Shown;
                        }
                        _ => {}
                    }
                }
                found
            }
        }
    }

    /// Whether a word of the expression `text` is a masked column, as far as
    /// the connection has not exempted it.
    fn quotes_a_masked_column(&self, text: &str) -> bool {
        let mut words = text.split(|c: char| {
            !(c.is_alphanumeric() || matches!(c, '_' | '$') || is_combining_mark(c))
        });
        words.any(|word| {
            !word.is_empty()
                && should_mask_result(self.rules, self.overrides, word, None, Some(&[]))
        })
    }

    /// [`Self::lookup`] for a name that the statement says.
    fn read(&mut self, rel: &Rel, name: &str) -> Found {
        match self.lookup(rel, name) {
            Found::Shown if self.reads_a_key(rel, name) => Found::Hidden,
            found => found,
        }
    }

    /// Whether `name` is a second name of a key that a rule may cover: SQLite's
    /// `rowid` is the value of `id INTEGER PRIMARY KEY`. What the key is called
    /// is not known here.
    fn reads_a_key(&mut self, rel: &Rel, name: &str) -> bool {
        // Those are rows of LanceDB, whose `_rowid` is only a place.
        if self.by_name || !is_second_name_of_a_key(self.keys, name) {
            return false;
        }
        self.steps += 1;
        if self.steps > MAX_STEPS {
            return self.give_up(true);
        }
        match rel {
            Rel::Table(table) => {
                // `oid` is a number of PostgreSQL's own in its catalog.
                let catalog = |own: &String| own.to_ascii_lowercase().starts_with("pg_");
                if self.keys.is_none() && table.last().is_some_and(catalog) {
                    return false;
                }
                let names = names_of(table);
                let exempt = |rule: &MaskRule| {
                    let mut names = names.iter();
                    names.any(|table| exemption_matches(rule, name, Some(table), Names::Other))
                };
                let mut rules = self.overrides.include.iter().chain(&self.rules.patterns);
                !self.overrides.exclude.iter().any(exempt)
                    && rules.any(|rule| self.may_cover_a_key(rule, &names))
            }
            Rel::Made(_) => false,
            Rel::Query(cols) => {
                let own =
                    |col: &Col| matches!(col, Col::One(Name::Sure(own), _) if same(own, name));
                !cols.iter().any(own)
                    && cols.iter().any(|col| match col {
                        Col::Star(rel) => self.reads_a_key(rel, name),
                        Col::One(..) => false,
                    })
            }
        }
    }

    /// Whether `rule` may be for the key of the table called `names`.
    fn may_cover_a_key(&self, rule: &MaskRule, names: &[String]) -> bool {
        static DEFAULTS: LazyLock<MaskingRules> = LazyLock::new(MaskingRules::default);
        if rule.scope == RuleScope::ColumnName {
            // The rules that everybody has would hide every `rowid` where
            // nobody looks up whether the table has such a column.
            return self.keys.is_some() || !DEFAULTS.patterns.contains(rule);
        }
        if regex_inner(&rule.pattern).is_some() || !rule.pattern.contains('.') {
            return true;
        }
        let mut dots = rule.pattern.match_indices('.');
        dots.any(|(at, _)| {
            let table = &rule.pattern[..at];
            let without_schema = table.match_indices('.').map(|(at, _)| &table[at + 1..]);
            let mut patterns = std::iter::once(table).chain(without_schema);
            patterns.any(|pattern| names.iter().any(|name| pattern_matches(pattern, name)))
        })
    }

    fn table_masks(&self, table: &[String], column: &str) -> bool {
        masked_in_table(self.rules, self.overrides, table, column)
    }

    /// Whether a mask covers a column called `name` whose table is unknown.
    fn name_masked(&self, name: &str) -> bool {
        let mut rules = self.overrides.include.iter().chain(&self.rules.patterns);
        rules.any(|rule| rule_matches(rule, name, None) || could_apply(rule, name, Some(&[])))
    }

    fn column(&mut self, name: &str, env: &Env) -> bool {
        // A variable, a column by number, or what another notebook cell gives.
        if name.starts_with(['@', '#', '$']) || name.starts_with("{{") {
            return self.give_up(false);
        }
        let mut found = Found::Absent;
        for scope in env.scopes.iter().rev() {
            let mut certain = false;
            for source in scope {
                let here = self.read(&source.rel, name);
                // Only a name that every engine gives it. Otherwise the column
                // may be one of the query around this one.
                let own_column = surely_has(&source.rel, name);
                certain |= own_column && source.name.is_some();
                // The name of a table is its whole row, unless a column of a
                // subquery is called the same.
                let as_a_row = |own: &str| alike(own, name) || may_be_same(own, name);
                let is_row = source.name.as_deref().is_some_and(as_a_row);
                let unclear = |own: &str| may_be_same(own, name);
                let harmless = here != Found::Absent
                    && !source.name.as_deref().is_some_and(unclear)
                    && match &*source.rel {
                        Rel::Query(cols) => cols.iter().all(|col| matches!(col, Col::One(_, true))),
                        _ => false,
                    };
                if is_row && !own_column && !harmless {
                    return false;
                }
                found = worse(found, here);
            }
            if certain {
                break;
            }
        }
        found == Found::Shown
    }

    fn path(&mut self, path: &[Ident], env: &Env) -> bool {
        let names: Vec<String> = path.iter().map(|ident| ident.value.clone()).collect();
        self.names(&names, env)
    }

    /// Whether the column `alias.name` may be shown; `None` without a source
    /// of that name. A source without the column leaves it to one of the same
    /// name in the query around it.
    fn qualified(&mut self, qualifier: &[String], name: &str, env: &Env) -> Option<bool> {
        let mut any = false;
        for scope in env.scopes.iter().rev() {
            let Some(rel) = find_in(scope, qualifier) else {
                continue;
            };
            let here = self.read(&rel, name);
            if here == Found::Hidden || (here == Found::Absent && !any) {
                return Some(false);
            }
            any = true;
            if surely_has(&rel, name) {
                break;
            }
        }
        any.then_some(true)
    }

    fn names(&mut self, names: &[String], env: &Env) -> bool {
        let [first, rest @ ..] = names else {
            return false;
        };
        let Some(last) = rest.last() else {
            return self.column(first, env);
        };
        // `u.$2`
        if rest.iter().any(|name| name.starts_with(['@', '#', '$'])) {
            return self.give_up(false);
        }
        if let Some(shown) = self.qualified(&names[..names.len() - 1], last, env) {
            return shown && !takes_a_row(&last.to_ascii_lowercase());
        }
        // A field of a column: `alias.column.field` or `column.field`.
        let (column, fields) = match self.qualified(std::slice::from_ref(first), &rest[0], env) {
            Some(shown) => (shown, &rest[1..]),
            // `column` also knows a source by its shortened name.
            None => (self.column(first, env), rest),
        };
        column & !fields.iter().any(|field| self.masked_field(field))
    }

    // ---- values -------------------------------------------------------------

    // Everything below visits all parts, and only then says what they mean
    // together: a part left out could hold a table nobody asks about.

    fn exprs<'e>(&mut self, exprs: impl IntoIterator<Item = &'e Expr>, env: &Env) -> bool {
        let mut shown = true;
        for expr in exprs {
            shown &= self.expr(expr, env);
        }
        shown
    }

    /// Whether every column of a subquery may be shown.
    fn subquery(&mut self, query: &Query, env: &Env) -> bool {
        let cols = self.query(query, env);
        cols.iter().all(|col| matches!(col, Col::One(_, true)))
    }

    /// Whether the value of `expr` may be shown.
    fn expr(&mut self, expr: &Expr, env: &Env) -> bool {
        self.depth += 1;
        let shown = if self.depth > MAX_DEPTH {
            self.give_up(false)
        } else {
            self.expr_body(expr, env)
        };
        self.depth -= 1;
        shown
    }

    fn expr_body(&mut self, expr: &Expr, env: &Env) -> bool {
        match expr {
            Expr::Value(value) => match &value.value {
                Value::Placeholder(_) => self.give_up(false),
                Value::Number(..) | Value::Boolean(_) | Value::Null => true,
                text => !text.to_string().contains("{{") || self.give_up(false),
            },
            Expr::TypedString(_) => true,
            Expr::In { expr, target, .. } => {
                let within = match target {
                    InTarget::List(list) => self.exprs(list, env),
                    InTarget::Subquery(query) => self.subquery(query, env),
                    InTarget::Unnest(array) => self.expr(array, env),
                    InTarget::Table { .. } => self.give_up(false),
                };
                self.expr(expr, env) && within
            }
            Expr::AnyOp { left, right, .. } | Expr::AllOp { left, right, .. } => {
                self.exprs([&**left, &**right], env)
            }
            Expr::Identifier(name) => self.column(&name.value, env),
            Expr::CompoundIdentifier(path) => self.path(path, env),
            Expr::IsFalse(e)
            | Expr::IsNotFalse(e)
            | Expr::IsTrue(e)
            | Expr::IsNotTrue(e)
            | Expr::IsNull(e)
            | Expr::IsNotNull(e)
            | Expr::IsUnknown(e)
            | Expr::IsNotUnknown(e)
            | Expr::Nested(e)
            | Expr::UnaryOp { expr: e, .. }
            | Expr::Cast { expr: e, .. }
            | Expr::Extract { expr: e, .. }
            | Expr::Ceil { expr: e, .. }
            | Expr::Floor { expr: e, .. }
            | Expr::Collate { expr: e, .. }
            | Expr::Prefixed { value: e, .. }
            | Expr::Named { expr: e, .. }
            | Expr::Prior(e) => self.expr(e, env),
            Expr::Convert { expr, styles, .. } => {
                self.exprs(std::iter::once(&**expr).chain(styles), env)
            }
            Expr::IsDistinctFrom(a, b) | Expr::IsNotDistinctFrom(a, b) => {
                self.exprs([&**a, &**b], env)
            }
            Expr::BinaryOp { .. } => {
                // A long `a + b + c` nests to the left.
                let mut rest = expr;
                let mut shown = true;
                while let Expr::BinaryOp { left, op, right } = rest {
                    // `payload ->> 'email'`
                    let op = op.to_string();
                    let key = op.contains("->") || op.starts_with('#');
                    shown &= self.expr(right, env) && !(key && self.masked_path(right));
                    rest = left;
                }
                self.expr(rest, env) && shown
            }
            Expr::Between {
                expr, low, high, ..
            } => self.exprs([&**expr, &**low, &**high], env),
            Expr::Like { expr, pattern, .. }
            | Expr::ILike { expr, pattern, .. }
            | Expr::SimilarTo { expr, pattern, .. }
            | Expr::RLike { expr, pattern, .. } => self.exprs([&**expr, &**pattern], env),
            Expr::AtTimeZone {
                timestamp,
                time_zone,
            } => self.exprs([&**timestamp, &**time_zone], env),
            Expr::Position { expr, r#in } => self.exprs([&**expr, &**r#in], env),
            Expr::Substring {
                expr,
                substring_from,
                substring_for,
                ..
            } => {
                let bounds = substring_from.iter().chain(substring_for).map(|e| &**e);
                self.exprs(std::iter::once(&**expr).chain(bounds), env)
            }
            Expr::Trim {
                trim_what,
                expr,
                trim_characters,
                ..
            } => {
                let what = trim_what.iter().map(|e| &**e);
                let characters = trim_characters.iter().flatten();
                self.exprs(std::iter::once(&**expr).chain(what).chain(characters), env)
            }
            Expr::Case {
                operand,
                conditions,
                else_result,
                ..
            } => {
                let ends = operand.iter().chain(else_result).map(|e| &**e);
                let whens = conditions.iter().flat_map(|c| [&c.condition, &c.result]);
                self.exprs(ends.chain(whens), env)
            }
            Expr::Exists { subquery, .. } => {
                self.query(subquery, env);
                true
            }
            Expr::Subquery(query) => self.subquery(query, env),
            Expr::Tuple(items) => self.exprs(items, env),
            Expr::Array(array) => self.exprs(&array.elem, env),
            Expr::Interval(interval) => self.expr(&interval.value, env),
            Expr::JsonAccess { value, path } => {
                let mut shown = self.expr(value, env);
                for part in &path.path {
                    shown &= match part {
                        JsonPathElem::Dot { key, .. } => !self.masked_field(key),
                        JsonPathElem::Bracket { key } | JsonPathElem::ColonBracket { key } => {
                            self.expr(key, env) & !self.masked_path(key)
                        }
                    };
                }
                shown
            }
            Expr::CompoundFieldAccess { root, access_chain } => {
                let mut shown = self.expr(root, env);
                for access in access_chain {
                    shown &= match access {
                        AccessExpr::Dot(Expr::Identifier(field)) => {
                            !takes_a_row(&field.value.to_ascii_lowercase())
                                && !self.masked_field(&field.value)
                        }
                        AccessExpr::Subscript(Subscript::Index { index }) => {
                            self.expr(index, env) & !self.masked_path(index)
                        }
                        AccessExpr::Subscript(Subscript::Slice {
                            lower_bound,
                            upper_bound,
                            stride,
                        }) => self.exprs(lower_bound.iter().chain(upper_bound).chain(stride), env),
                        AccessExpr::Dot(_) => self.give_up(false),
                    };
                }
                shown
            }
            Expr::Function(function) => self.function(function, env),
            _ => self.give_up(false),
        }
    }

    /// Whether a field of a value is masked by its name. No metadata lists
    /// fields, so the table does not settle it.
    fn masked_field(&mut self, name: &str) -> bool {
        let masked = self.name_masked(name);
        self.certain &= !masked;
        masked
    }

    /// [`Self::masked_field`] for a constant (`'email'`, `'$.email'`).
    fn masked_path(&mut self, expr: &Expr) -> bool {
        let masked = self.masked_key(expr);
        self.certain &= !masked;
        masked
    }

    /// Whether a constant names a masked field.
    fn masked_key(&self, expr: &Expr) -> bool {
        let Expr::Value(value) = expr else {
            return false;
        };
        let text = match &value.value {
            Value::Number(..) | Value::Boolean(_) | Value::Null => return false,
            text => text.to_string(),
        };
        self.names_masked(&text)
    }

    /// Whether a word in `text` is the name of a masked column.
    fn names_masked(&self, text: &str) -> bool {
        let mut words = text.split(|c: char| {
            !(c.is_alphanumeric() || matches!(c, '_' | '-') || is_combining_mark(c))
        });
        words.any(|word| !word.is_empty() && self.name_masked(word))
    }

    fn args(&mut self, args: &[FunctionArg], env: &Env) -> bool {
        let mut shown = true;
        for arg in args {
            shown &= self.arg(arg, env);
        }
        shown
    }

    fn arg(&mut self, arg: &FunctionArg, env: &Env) -> bool {
        let (named, value) = match arg {
            FunctionArg::Named { arg, .. } | FunctionArg::Unnamed(arg) => (true, arg),
            FunctionArg::ExprNamed { name, arg, .. } => (self.expr(name, env), arg),
        };
        match value {
            FunctionArgExpr::Expr(expr) => self.expr(expr, env) && named,
            // A row as a value.
            _ => false,
        }
    }

    fn function(&mut self, function: &Function, env: &Env) -> bool {
        let Some(name) = function_name(&function.name) else {
            return self.give_up(false);
        };
        let count = is_count(&name);
        if !count && !is_known_function(&name) {
            return self.give_up(false);
        }
        let json = name.contains("json");
        let mut shown = true;
        for list in [&function.parameters, &function.args] {
            match list {
                FunctionArguments::None => {}
                FunctionArguments::Subquery(query) => shown &= self.subquery(query, env),
                FunctionArguments::List(list) => {
                    shown &= self.args(&list.args, env);
                    for arg in &list.args {
                        if let FunctionArg::Unnamed(FunctionArgExpr::Expr(expr)) = arg {
                            shown &= !(json && self.masked_key(expr));
                        }
                    }
                    shown &= !list.clauses.iter().any(|clause| {
                        matches!(
                            clause,
                            FunctionArgumentClause::Having(_)
                                | FunctionArgumentClause::OnOverflow(_)
                        )
                    });
                }
            }
        }
        // `percentile_cont(0.5) WITHIN GROUP (ORDER BY salary)`
        shown &= self.exprs(function.within_group.iter().map(|order| &order.expr), env);
        count || shown
    }
}

/// The columns of a set operation: each is one from either side.
fn both(left: &[Col], right: &[Col]) -> Vec<Col> {
    if left.len() != right.len() {
        return unfollowed();
    }
    left.iter()
        .zip(right)
        .map(|pair| match pair {
            (Col::One(name, a), Col::One(_, b)) => Some(Col::One(name.clone(), *a && *b)),
            _ => None,
        })
        .collect::<Option<Vec<Col>>>()
        .unwrap_or_else(unfollowed)
}

fn worse(a: Found, b: Found) -> Found {
    match (a, b) {
        (Found::Hidden, _) | (_, Found::Hidden) => Found::Hidden,
        (Found::Shown, _) | (_, Found::Shown) => Found::Shown,
        _ => Found::Absent,
    }
}

/// The sources of `scope` that `qualifier` names.
fn named<'s>(scope: &'s [Source], qualifier: &'s [String]) -> impl Iterator<Item = &'s Source> {
    let like = |a: &str, b: &str| same(a, b) || may_be_same(a, b);
    let named = move |source: &&Source| {
        let own = source.name.as_deref().zip(qualifier.last());
        own.is_some_and(|(own, last)| like(own, last))
            && match &*source.rel {
                Rel::Table(full) if qualifier.len() > 1 => {
                    full.len() < qualifier.len()
                        || full
                            .iter()
                            .rev()
                            .zip(qualifier.iter().rev())
                            .all(|(a, b)| like(a, b))
                }
                _ => qualifier.len() == 1,
            }
    };
    scope.iter().filter(named)
}

/// The source of `scope` that `qualifier` names.
fn find_in(scope: &[Source], qualifier: &[String]) -> Option<Rc<Rel>> {
    let last = qualifier.last()?;
    let unclear = |own: &str| may_be_same(own, last);
    if named(scope, qualifier).any(|source| source.name.as_deref().is_some_and(unclear)) {
        return Some(Rc::new(Rel::Made(false)));
    }
    let mut found = named(scope, qualifier).map(|source| &source.rel);
    let first = found.next()?;
    // Two sources of one name: which of them is meant is not known.
    let one = found.all(|other| other == first);
    Some(if one {
        first.clone()
    } else {
        Rc::new(Rel::Made(false))
    })
}

/// Whether `engine` gives the value of a key column also under `name`. Oracle's
/// `ROWID` and PostgreSQL's `ctid` are places, not values. SQL Server's
/// `$IDENTITY` is never shown: a name with a `$` is not followed.
fn is_second_name_of_a_key(engine: Option<DatabaseType>, name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    let sqlite = matches!(name.as_str(), "rowid" | "_rowid_" | "oid");
    let mysql = name == "_rowid";
    let sql_server = matches!(name.as_str(), "identitycol" | "rowguidcol");
    match engine.map(DatabaseType::connection_kind) {
        None => sqlite || mysql || sql_server,
        Some(ConnectionKind::SqliteFile | ConnectionKind::HranaHttp) => sqlite,
        Some(ConnectionKind::MySqlWire) => mysql,
        Some(ConnectionKind::Tds) => sql_server,
        Some(_) => false,
    }
}

/// The source that `qualifier` names, innermost first.
fn find(env: &Env, qualifier: &[String]) -> Option<Rc<Rel>> {
    let mut scopes = env.scopes.iter().rev();
    scopes.find_map(|scope| find_in(scope, qualifier))
}

/// Whether `*` with these options still gives every column under its own name.
fn keeps_names(options: &WildcardAdditionalOptions) -> bool {
    options.opt_replace.is_none() && options.opt_rename.is_none() && options.opt_alias.is_none()
}

fn leaves_out(options: &WildcardAdditionalOptions) -> bool {
    options.opt_ilike.is_some() || options.opt_exclude.is_some() || options.opt_except.is_some()
}

/// Add what `*` gives of `rel`: its columns one by one where they are known.
fn star(rel: &Rc<Rel>, in_order: bool, out: &mut Vec<Col>) {
    match &**rel {
        Rel::Query(cols) if in_order && cols.iter().all(|col| matches!(col, Col::One(..))) => {
            out.extend(cols.iter().cloned());
        }
        _ => out.push(Col::Star(rel.clone())),
    }
}

/// Whether a join gives fewer columns than its sides have.
fn merges_columns(join: &JoinOperator) -> bool {
    use JoinOperator::{
        CrossApply, CrossJoin, FullOuter, Inner, Join, Left, LeftOuter, OuterApply, Right,
        RightOuter,
    };
    match join {
        CrossApply | OuterApply => false,
        Join(on) | Inner(on) | Left(on) | LeftOuter(on) | Right(on) | RightOuter(on)
        | FullOuter(on) | CrossJoin(on) => {
            !matches!(on, JoinConstraint::On(_) | JoinConstraint::None)
        }
        _ => true,
    }
}

/// What a column without an alias is called. Only a plain column has its own
/// name on every engine: `CAST(email AS CHAR)` is `email` to PostgreSQL and
/// `CAST(email AS CHAR)` to SQLite and MySQL.
fn implied_name(expr: &Expr, env: &Env) -> Name {
    match expr {
        Expr::Identifier(name) => Name::Sure(name.value.clone()),
        Expr::CompoundIdentifier(path) => {
            let names: Vec<String> = path.iter().map(|name| name.value.clone()).collect();
            match names.split_last() {
                Some((last, table)) if find(env, table).is_some() => Name::Sure(last.clone()),
                // A field of a column.
                Some((last, _)) => Name::Likely(last.clone()),
                None => Name::Unknown,
            }
        }
        Expr::Cast { expr, .. } | Expr::Nested(expr) => match implied_name(expr, env) {
            Name::Sure(name) | Name::Likely(name) => Name::Likely(name),
            Name::Unknown => Name::Unknown,
        },
        _ => Name::Unknown,
    }
}

fn table_name(alias: Option<&TableAlias>, name: &ObjectName) -> String {
    alias
        .map(|alias| alias.name.value.clone())
        .or_else(|| parts(name).and_then(|parts| parts.last().cloned()))
        .unwrap_or_default()
}

/// The lower-case name of a built-in function; another schema's are not.
fn function_name(name: &ObjectName) -> Option<String> {
    let mut parts = parts(name)?;
    let last = parts.pop()?.to_ascii_lowercase();
    let built_in = match parts.as_slice() {
        [] => true,
        [schema] => ["pg_catalog", "sys", "safe"]
            .iter()
            .any(|own| same(own, schema)),
        _ => false,
    };
    built_in.then_some(last)
}
