//! Reading the text of a query: which dialect, where a token is, and without
//! its comments.

use sqlparser::dialect::{
    BigQueryDialect, ClickHouseDialect, DatabricksDialect, Dialect, DuckDbDialect, MsSqlDialect,
    MySqlDialect, OracleDialect, PostgreSqlDialect, RedshiftSqlDialect, SQLiteDialect,
    SnowflakeDialect,
};
use sqlparser::tokenizer::{Location, Token, Tokenizer, Whitespace};

use sqlly_lang::sqlmodel::DatabaseType;

/// The dialect a statement for this engine is read in. `None` for engines
/// whose queries cannot be followed.
pub(super) fn dialect_for(engine: DatabaseType) -> Option<(Box<dyn Dialect>, (char, char))> {
    use DatabaseType as D;
    const DOUBLE: (char, char) = ('"', '"');
    const TICK: (char, char) = ('`', '`');
    Some(match engine {
        D::SqlServer | D::AzureSqlDatabase => (Box::new(MsSqlDialect {}), ('[', ']')),
        D::Postgres
        | D::CockroachDb
        | D::YugabyteDb
        | D::AmazonAuroraPostgres
        | D::AmazonRdsPostgres
        | D::AzurePostgresFlexible
        | D::CloudSqlPostgres
        | D::Neon
        | D::Supabase
        | D::WarehousePg
        | D::Lance
        | D::LanceDb => (Box::new(PostgreSqlDialect {}), DOUBLE),
        D::MySql
        | D::MariaDb
        | D::AmazonAurora
        | D::AmazonRds
        | D::AzureMySqlFlexible
        | D::CloudSqlMySql
        | D::PlanetScale
        | D::TiDb => (Box::new(MySqlDialect {}), TICK),
        D::Sqlite | D::LibSql => (Box::new(SQLiteDialect {}), DOUBLE),
        D::DuckDb => (Box::new(DuckDbDialect), DOUBLE),
        D::Oracle => (Box::new(OracleDialect), DOUBLE),
        D::Snowflake => (Box::new(SnowflakeDialect), DOUBLE),
        D::Redshift => (Box::new(RedshiftSqlDialect {}), DOUBLE),
        D::BigQuery => (Box::new(BigQueryDialect), TICK),
        D::Databricks => (Box::new(DatabricksDialect), TICK),
        D::ClickHouse => (Box::new(ClickHouseDialect {}), TICK),
        _ => return None,
    })
}

pub(super) fn refuse<T>(why: impl std::fmt::Display) -> Result<T, String> {
    Err(format!("refused: {why}"))
}

/// Byte offset of a parser location, which counts characters from 1.
pub(super) fn offset(sql: &str, at: Location) -> Option<usize> {
    let line = usize::try_from(at.line).ok()?.checked_sub(1)?;
    let column = usize::try_from(at.column).ok()?.checked_sub(1)?;
    let start = if line == 0 {
        0
    } else {
        sql.match_indices('\n').nth(line - 1)?.0 + 1
    };
    let rest = &sql[start..];
    rest.char_indices()
        .map(|(i, _)| i)
        .chain(std::iter::once(rest.len()))
        .nth(column)
        .map(|i| start + i)
}

/// The text without comments. Servers disagree about where some comments end
/// and run the contents of others, so none is sent.
pub(super) fn without_comments(dialect: &dyn Dialect, sql: &str) -> Result<String, String> {
    let lower = sql.to_lowercase();
    if ["\\'", "\\\"", "\\`", "u&'", "u&\""]
        .iter()
        .any(|odd| lower.contains(odd))
    {
        return refuse("write the query without backslash or Unicode escapes next to quotes");
    }
    let tokens = Tokenizer::new(dialect, sql)
        .tokenize_with_location()
        .map_err(|error| format!("refused: the query could not be read: {error}"))?;
    let mut out = String::with_capacity(sql.len());
    let mut from = 0;
    for token in &tokens {
        match &token.token {
            Token::Whitespace(
                Whitespace::SingleLineComment { .. } | Whitespace::MultiLineComment(_),
            ) => {
                let (Some(start), Some(end)) =
                    (offset(sql, token.span.start), offset(sql, token.span.end))
                else {
                    return refuse("a comment could not be removed; send the query without it");
                };
                if start < from || end < start {
                    return refuse("a comment could not be removed; send the query without it");
                }
                out.push_str(&sql[from..start]);
                out.push('\n');
                from = end;
            }
            Token::QuoteDelimitedStringLiteral(_)
            | Token::NationalQuoteDelimitedStringLiteral(_)
            // Not a string on every server, so its text could be a query.
            | Token::DollarQuotedString(_) => {
                return refuse("write strings with single quotes");
            }
            Token::AtSign => return refuse("variables and stages are not available to this key"),
            _ => {}
        }
    }
    out.push_str(&sql[from..]);
    if out.contains("/*") || out.contains("*/") {
        return refuse("send the query without comments");
    }
    Ok(out)
}
