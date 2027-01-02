//! `sqlly-cli team viewer-run`: run one shared query for the team server's
//! viewer page.
//!
//! The team server starts this for each run, hands over the profile's
//! credential file by environment variable and one [`Job`] on stdin, and reads
//! one [`Reply`] from stdout. A run that is over leaves nothing behind.
//!
//! Values are bound by the driver and never become part of the statement:
//! `:name` (and `@name` on SQL Server) is replaced by the engine's own
//! placeholder, inside a cast to the type the link declares.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sqlly_core::credential_proxy::ProxyCatalog;
use sqlly_core::{
    CellValue, ConnectionProfile, MaskRule, MaterializedResultSet, RuleScope, SqlParam,
    StudioError, StudioResult,
};
use sqlly_engines::{clickhouse, duckdb, mysql, oracle, pg, sqlite, tds};
use sqlly_intel::query::safety::apply_connection_policy_for;
use sqlly_lang::sqllex::{ParamStyle, StrictLexer, TokenKind};
use sqlly_lang::sqlmodel::{ConnectionKind, DatabaseType};
use sqlly_services::DefaultQueryExecutor;
use sqlly_services::masking::{MASKED, MaskingRules, columns_for_ai_of, mask_error_values_on};
use sqlly_services::tool_read::{ReadError, read_table};
use tokio::io::AsyncReadExt as _;
use tokio_util::sync::CancellationToken;

/// A statement (512 KiB, doubled by escapes) and its values.
const MAX_JOB_BYTES: u64 = 2 * 1024 * 1024;
const MAX_REPLY_BYTES: usize = 8 * 1024 * 1024;
/// How long the server may take to stop a statement that ran out of time.
const CANCEL_GRACE: Duration = Duration::from_secs(5);
const MAX_CELL_CHARS: usize = 4000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Op {
    /// Name the statement's parameters, without connecting.
    Inspect,
    Run,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Text,
    Integer,
    Number,
    Date,
    Datetime,
    Boolean,
}

#[derive(Debug, Clone, Deserialize)]
struct Parameter {
    name: String,
    kind: Kind,
    /// Checked by the team server: `2026-01-31`, `2026-01-31 08:00:00`,
    /// `true`, a plain decimal. `None` is NULL.
    value: Option<String>,
}

#[derive(Debug, Deserialize)]
struct Job {
    op: Op,
    #[serde(default)]
    connection: Option<String>,
    #[serde(default)]
    database: Option<String>,
    sql: String,
    #[serde(default)]
    parameters: Vec<Parameter>,
    #[serde(default)]
    rows: usize,
    #[serde(default)]
    seconds: u64,
    /// More column names to hide, as masking patterns.
    #[serde(default)]
    hide: Vec<String>,
}

#[derive(Debug, PartialEq, Serialize)]
struct Column {
    name: String,
    hidden: bool,
    numeric: bool,
}

#[derive(Debug, PartialEq, Serialize)]
#[serde(untagged)]
enum Cell {
    Null,
    Text(String),
    Binary { bytes: usize },
}

#[derive(Debug, PartialEq, Serialize)]
#[serde(tag = "reply", rename_all = "snake_case")]
enum Reply {
    Parameters {
        names: Vec<String>,
    },
    Rows {
        columns: Vec<Column>,
        rows: Vec<Vec<Cell>>,
        /// More rows were there.
        truncated: bool,
        /// Long values were cut.
        shortened: bool,
    },
    /// The detail is for the server's audit log.
    Failed {
        code: &'static str,
        detail: String,
    },
}

#[derive(Debug, PartialEq)]
struct Failure {
    code: &'static str,
    detail: String,
}

fn failure(code: &'static str, detail: impl Into<String>) -> Failure {
    Failure {
        code,
        detail: detail.into(),
    }
}

pub(super) async fn run() -> std::io::Result<()> {
    // As the engine that serves browsers: a query may not reach this server's
    // files or network through DuckDB, and logins may be in a secret manager.
    duckdb::set_extension_downloads_allowed(false);
    duckdb::set_external_access_allowed(false);
    sqlly_services::vault::install();
    let mut text = String::new();
    tokio::io::stdin()
        .take(MAX_JOB_BYTES)
        .read_to_string(&mut text)
        .await?;
    let reply = answer(&text).await.unwrap_or_else(|f| Reply::Failed {
        code: f.code,
        detail: f.detail,
    });
    let bytes = serde_json::to_vec(&reply).map_err(std::io::Error::other)?;
    let mut out = std::io::stdout().lock();
    std::io::Write::write_all(&mut out, &bytes)?;
    std::io::Write::flush(&mut out)
}

async fn answer(text: &str) -> Result<Reply, Failure> {
    let job: Job = serde_json::from_str(text).map_err(|e| failure("failed", e.to_string()))?;
    let file = std::env::var_os("SQLLY_ENGINE_PROXY_CREDENTIALS")
        .ok_or_else(|| failure("failed", "no credential file was handed over"))?;
    let mut profile = profile(Path::new(&file), &job)?;
    // Whatever the document says: a link only ever reads.
    profile.block_all_but_select = true;
    profile.enforce_read_only = true;
    let kind = profile.database_type.connection_kind();
    let names = parameter_names(profile.database_type, &job.sql)?;
    if !names.is_empty() && !binds(kind) {
        return Err(failure(
            "unsupported",
            format!(
                "{} queries with parameters cannot be shared as a link",
                profile.database_type.display_name()
            ),
        ));
    }
    let bound = match job.op {
        // Judged with the placeholders already in the engine's own form.
        Op::Inspect => {
            let unset: Vec<Parameter> = names
                .iter()
                .map(|name| Parameter {
                    name: name.clone(),
                    kind: Kind::Text,
                    value: None,
                })
                .collect();
            bind(profile.database_type, &job.sql, &unset)?
        }
        Op::Run => bind(profile.database_type, &job.sql, &job.parameters)?,
    };
    let policied = apply_connection_policy_for(&profile, &bound.sql)
        .map_err(|e| failure("refused", e.to_string()))?;
    if job.op == Op::Inspect {
        return Ok(Reply::Parameters { names });
    }

    let limit = Duration::from_secs(job.seconds.max(1));
    let cancel = CancellationToken::new();
    let read = async {
        if names.is_empty() {
            read_table(
                Arc::new(DefaultQueryExecutor::new()),
                &profile,
                &job.sql,
                job.rows,
                &cancel,
            )
            .await
            .map(|t| (t.columns, t.rows, t.truncated))
            .map_err(|e| match e {
                ReadError::NotARead(why) => failure("refused", why),
                e => failure("failed", e.to_string()),
            })
        } else {
            let mut set = read_bound(&profile, &bound, &policied, job.rows, limit)
                .await
                .map_err(|e| failure(code_of(&e), e.to_string()))?;
            let truncated = set.rows.len() > job.rows;
            set.rows.truncate(job.rows);
            Ok((set.columns, set.rows, truncated))
        }
    };
    let mut overrides = profile.masking.clone();
    overrides
        .include
        .extend(job.hide.iter().map(|pattern| MaskRule {
            pattern: pattern.clone(),
            scope: RuleScope::ColumnName,
        }));
    let rules = MaskingRules::default();
    let engine = Some(profile.database_type);
    tokio::pin!(read);
    let (columns, rows, truncated) = match tokio::time::timeout(limit, &mut read).await {
        Ok(Ok(found)) => found,
        Ok(Err(mut failed)) => {
            failed.detail = mask_error_values_on(
                profile.database_type,
                &rules,
                &overrides,
                &job.sql,
                &failed.detail,
            );
            return Err(failed);
        }
        Err(_) => {
            // Leaving at once would let the statement run on at the server.
            cancel.cancel();
            let _ = tokio::time::timeout(CANCEL_GRACE, &mut read).await;
            return Err(failure("timeout", "the link's time limit passed"));
        }
    };
    let names: Vec<String> = columns.iter().map(|c| c.name.clone()).collect();
    // Whether a table read has a masked column is not looked up, so an
    // expression that cannot be followed is hidden.
    let hidden = columns_for_ai_of(engine, &rules, &overrides, &bound.traced, &names).hide(true);
    Ok(render(&names, &hidden, rows, truncated))
}

fn code_of(error: &StudioError) -> &'static str {
    match error {
        StudioError::PermissionDenied(_) => "refused",
        error => {
            let text = error.to_string().to_ascii_lowercase();
            // PostgreSQL, MySQL, MariaDB, ClickHouse.
            let slow = [
                "statement timeout",
                "execution time exceeded",
                "max_statement_time",
            ];
            if slow.iter().any(|own| text.contains(own)) {
                "timeout"
            } else {
                "failed"
            }
        }
    }
}

fn profile(file: &Path, job: &Job) -> Result<ConnectionProfile, Failure> {
    let text = std::fs::read_to_string(file).map_err(|e| failure("failed", e.to_string()))?;
    let catalog =
        ProxyCatalog::from_credential_text(&text).map_err(|e| failure("failed", e.to_string()))?;
    let found = match job.connection.as_deref().filter(|n| !n.trim().is_empty()) {
        Some(name) => catalog.profiles.iter().find(|p| p.name == name),
        None => match catalog.profiles.as_slice() {
            [only] => Some(only),
            _ => None,
        },
    };
    let mut profile = found
        .ok_or_else(|| {
            failure(
                "no_connection",
                "the profile has no connection of that name",
            )
        })?
        .clone();
    if profile.database_type.is_lance() {
        return Err(failure("failed", "local Lance datasets cannot be shared"));
    }
    // As in the engine that serves browsers, a connection that names its
    // database keeps to it. For a file engine it would be a path on this
    // server, and the query's author would choose which file is opened.
    let file = matches!(
        profile.database_type.connection_kind(),
        ConnectionKind::SqliteFile | ConnectionKind::DuckDbFile
    );
    if profile.database.is_none() && !file {
        profile.database = job.database.clone().filter(|d| !d.trim().is_empty());
    }
    Ok(profile)
}

/// Engines whose driver binds values here.
fn binds(kind: ConnectionKind) -> bool {
    matches!(
        kind,
        ConnectionKind::Tds
            | ConnectionKind::PostgresWire
            | ConnectionKind::MySqlWire
            | ConnectionKind::SqliteFile
            | ConnectionKind::DuckDbFile
            | ConnectionKind::OracleNet
            | ConnectionKind::ClickHouseHttp
    )
}

struct Marker<'a> {
    name: &'a str,
    start: usize,
    end: usize,
}

/// The named placeholders of a statement, in order. One that has no name is
/// refused: a form could not say what it asks for.
fn markers(db: DatabaseType, sql: &str) -> Result<Vec<Marker<'_>>, Failure> {
    // Redis commands, KQL and documents are full of `:` that means
    // something else.
    if !db.speaks_sql() {
        return Ok(Vec::new());
    }
    let tokens = StrictLexer::tokenize(sql, db.family());
    let tds = db.connection_kind() == ConnectionKind::Tds;
    let declares = tokens
        .iter()
        .any(|t| t.is_word() && t.text.eq_ignore_ascii_case("declare"));
    let mut found = Vec::new();
    let mut start = 0;
    for token in &tokens {
        // Tokens cover the text without gaps.
        let at = start;
        start += token.text.len();
        let TokenKind::ParamMarker(style) = token.kind else {
            continue;
        };
        let touches = at.checked_sub(1).is_some_and(|i| {
            let before = sql.as_bytes()[i];
            before.is_ascii_alphanumeric()
                || before >= 0x80
                || matches!(before, b'_' | b'$' | b':' | b']' | b')' | b'"' | b'`')
        });
        let name = match style {
            // `a[1:n]` and `src:path` are not placeholders.
            ParamStyle::ColonName if touches => continue,
            ParamStyle::ColonName => &token.text[1..],
            // A variable the script declares is its own.
            ParamStyle::AtName if !tds || declares || token.text.starts_with("@@") => continue,
            ParamStyle::AtName => &token.text[1..],
            ParamStyle::Question | ParamStyle::DollarNum => {
                return Err(failure(
                    "unnamed",
                    "the query has a placeholder without a name; write :name instead",
                ));
            }
        };
        found.push(Marker {
            name,
            start: at,
            end: at + token.text.len(),
        });
    }
    if start != sql.len() {
        return Err(failure("refused", "the query could not be read"));
    }
    Ok(found)
}

fn parameter_names(db: DatabaseType, sql: &str) -> Result<Vec<String>, Failure> {
    let mut names: Vec<String> = Vec::new();
    for marker in markers(db, sql)? {
        if !names.iter().any(|n| n.eq_ignore_ascii_case(marker.name)) {
            names.push(marker.name.to_string());
        }
    }
    Ok(names)
}

#[derive(Debug, PartialEq)]
struct Bound {
    sql: String,
    /// In placeholder order.
    values: Vec<SqlParam>,
    /// The statement with a constant for each value, for masking to follow.
    traced: String,
}

fn bind(db: DatabaseType, sql: &str, parameters: &[Parameter]) -> Result<Bound, Failure> {
    let kind = db.connection_kind();
    // These drivers take one value per placeholder, the others one per name.
    let each = matches!(kind, ConnectionKind::MySqlWire | ConnectionKind::OracleNet);
    let mut bound = Bound {
        sql: String::with_capacity(sql.len()),
        values: Vec::new(),
        traced: String::with_capacity(sql.len()),
    };
    let mut numbered: Vec<&str> = Vec::new();
    let mut copied = 0;
    for marker in markers(db, sql)? {
        let parameter = parameters
            .iter()
            .find(|p| p.name.eq_ignore_ascii_case(marker.name))
            .ok_or_else(|| failure("parameters", format!("no value for {}", marker.name)))?;
        let known = numbered
            .iter()
            .position(|n| n.eq_ignore_ascii_case(marker.name))
            .filter(|_| !each);
        let number = 1 + known.unwrap_or_else(|| {
            numbered.push(marker.name);
            bound.values.push(value(kind, parameter));
            numbered.len() - 1
        });
        let before = &sql[copied..marker.start];
        bound.sql.push_str(before);
        bound.sql.push_str(&placeholder(kind, parameter, number));
        bound.traced.push_str(before);
        bound.traced.push('1');
        copied = marker.end;
    }
    bound.sql.push_str(&sql[copied..]);
    bound.traced.push_str(&sql[copied..]);
    Ok(bound)
}

/// Whether the driver sends the value as a number or a truth value of its
/// own. Everything else goes as text and is cast by the server.
fn native(kind: ConnectionKind, parameter: Kind) -> bool {
    match kind {
        ConnectionKind::Tds
        | ConnectionKind::MySqlWire
        | ConnectionKind::SqliteFile
        | ConnectionKind::OracleNet => matches!(parameter, Kind::Integer | Kind::Boolean),
        _ => false,
    }
}

fn value(kind: ConnectionKind, parameter: &Parameter) -> SqlParam {
    let Some(text) = &parameter.value else {
        return SqlParam::Null;
    };
    if native(kind, parameter.kind) {
        match parameter.kind {
            Kind::Integer => {
                if let Ok(n) = text.parse() {
                    return SqlParam::I64(n);
                }
            }
            // Oracle before 23ai and SQLite have no truth values.
            Kind::Boolean if kind == ConnectionKind::Tds => return SqlParam::Bool(text == "true"),
            Kind::Boolean => return SqlParam::I64(i64::from(text == "true")),
            _ => {}
        }
    }
    SqlParam::String(text.clone())
}

fn placeholder(kind: ConnectionKind, parameter: &Parameter, n: usize) -> String {
    let cast = |own: String, to: Option<&str>| match to {
        Some(to) => format!("CAST({own} AS {to})"),
        None => own,
    };
    match kind {
        ConnectionKind::Tds => cast(
            format!("@P{n}"),
            match parameter.kind {
                Kind::Number => Some("DECIMAL(38, 10)"),
                Kind::Date => Some("DATE"),
                Kind::Datetime => Some("DATETIME2"),
                Kind::Text | Kind::Integer | Kind::Boolean => None,
            },
        ),
        // The first cast tells the server the value arrives as text.
        ConnectionKind::PostgresWire => match parameter.kind {
            Kind::Text => format!("${n}::text"),
            Kind::Integer => format!("(${n}::text)::bigint"),
            Kind::Number => format!("(${n}::text)::numeric"),
            Kind::Date => format!("(${n}::text)::date"),
            Kind::Datetime => format!("(${n}::text)::timestamp"),
            Kind::Boolean => format!("(${n}::text)::boolean"),
        },
        ConnectionKind::MySqlWire => cast(
            "?".into(),
            match parameter.kind {
                Kind::Number => Some("DECIMAL(38, 10)"),
                Kind::Date => Some("DATE"),
                Kind::Datetime => Some("DATETIME"),
                Kind::Text | Kind::Integer | Kind::Boolean => None,
            },
        ),
        ConnectionKind::SqliteFile => cast(
            format!("?{n}"),
            (parameter.kind == Kind::Number).then_some("NUMERIC"),
        ),
        ConnectionKind::DuckDbFile => cast(
            format!("${n}"),
            Some(match parameter.kind {
                Kind::Text => "VARCHAR",
                Kind::Integer => "BIGINT",
                Kind::Number => "DECIMAL(38, 10)",
                Kind::Date => "DATE",
                Kind::Datetime => "TIMESTAMP",
                Kind::Boolean => "BOOLEAN",
            }),
        ),
        // Formats spelled out: the session's own could read 1.5 as 15.
        ConnectionKind::OracleNet => match parameter.kind {
            Kind::Number => format!(
                "TO_NUMBER(:{n}, '{}D{}', 'NLS_NUMERIC_CHARACTERS=''.,''')",
                "9".repeat(28),
                "9".repeat(10)
            ),
            Kind::Date => format!("TO_DATE(:{n}, 'YYYY-MM-DD')"),
            Kind::Datetime => format!("TO_DATE(:{n}, 'YYYY-MM-DD HH24:MI:SS')"),
            Kind::Text | Kind::Integer | Kind::Boolean => format!(":{n}"),
        },
        ConnectionKind::ClickHouseHttp => {
            let own = match parameter.kind {
                Kind::Text => "String",
                Kind::Integer => "Int64",
                Kind::Number => "Decimal(38, 10)",
                Kind::Date => "Date",
                Kind::Datetime => "DateTime",
                Kind::Boolean => "Bool",
            };
            // LIMIT takes no Nullable, so only a missing value is one.
            match parameter.value {
                Some(_) => format!("{{p{n}:{own}}}"),
                None => format!("{{p{n}:Nullable({own})}}"),
            }
        }
        // Refused before this by `binds`.
        _ => format!(":{n}"),
    }
}

/// Without the semicolon that ends it, so it can stand in parentheses.
fn unterminated(sql: &str) -> &str {
    sql.trim_end_matches(|c: char| c.is_whitespace() || c == ';')
}

/// Run a statement with values, reading one row more than `rows`. Drivers
/// collect a bound result whole, so the server is told to stop there.
async fn read_bound(
    profile: &ConnectionProfile,
    bound: &Bound,
    policied: &str,
    rows: usize,
    limit: Duration,
) -> StudioResult<MaterializedResultSet> {
    let most = rows.saturating_add(1);
    let millis = limit.as_millis();
    let inner = unterminated(&bound.sql);
    // The line break ends a comment on the last line.
    let limited = format!("SELECT * FROM (\n{inner}\n) AS sqlly_rows LIMIT {most}");
    let values = bound.values.as_slice();
    let sets = match profile.database_type.connection_kind() {
        ConnectionKind::Tds => {
            let mut client = tds::open_client(profile).await?;
            let stop = format!("SET ROWCOUNT {most}");
            tds::execute_batch_on_client(&mut client, &stop).await?;
            // With the rollback that stands in for a read-only transaction.
            tds::query_rows_on_client(&mut client, policied, values).await?
        }
        ConnectionKind::PostgresWire => {
            let client = pg::open_client(profile).await?;
            let begin = format!("BEGIN READ ONLY; SET LOCAL statement_timeout = {millis}");
            pg::execute_batch_on_client(&client, &begin).await?;
            pg::query_rows_on_client(&client, &limited, values).await?
        }
        ConnectionKind::MySqlWire => {
            let client = mysql::open_client(profile).await?;
            // Not a subquery: MySQL refuses one with two columns of a name.
            let stop = format!("SET SESSION sql_select_limit = {most}");
            mysql::execute_batch_on_client(&client, &stop).await?;
            // MySQL counts milliseconds, MariaDB seconds, and neither knows
            // the other's name.
            let own = format!("SET SESSION max_execution_time = {millis}");
            if mysql::execute_batch_on_client(&client, &own).await.is_err() {
                let own = format!("SET SESSION max_statement_time = {}", millis / 1000);
                mysql::execute_batch_on_client(&client, &own).await?;
            }
            mysql::execute_batch_on_client(&client, "START TRANSACTION READ ONLY").await?;
            mysql::query_rows_on_client(&client, inner, values).await?
        }
        ConnectionKind::SqliteFile => {
            let client = sqlite::open_client(profile).await?;
            sqlite::execute_batch_on_client(&client, "PRAGMA query_only = ON").await?;
            sqlite::query_rows_on_client(&client, &limited, values).await?
        }
        ConnectionKind::DuckDbFile => {
            let client = duckdb::open_client(profile).await?;
            duckdb::query_rows_on_client(&client, &limited, values).await?
        }
        ConnectionKind::OracleNet => {
            // A read-only transaction ends with the first automatic commit.
            let client = oracle::open_client_manual_commit(profile).await?;
            oracle::execute_batch_on_client(&client, "SET TRANSACTION READ ONLY").await?;
            let limited = format!("SELECT * FROM (\n{inner}\n) WHERE ROWNUM <= {most}");
            oracle::query_rows_on_client(&client, &limited, values).await?
        }
        ConnectionKind::ClickHouseHttp => {
            let client = clickhouse::open_client(profile).await?;
            let named: Vec<clickhouse::NamedParamValue> = values
                .iter()
                .enumerate()
                .map(|(i, value)| (format!("p{}", i + 1), value.clone()))
                .collect();
            let timed = format!("{limited} SETTINGS max_execution_time = {}", millis / 1000);
            let first = clickhouse::query_rows_named_on_client(&client, &timed, &named).await;
            vec![match first {
                // A login that may only read may not change settings either.
                Err(e) if e.to_string().to_ascii_lowercase().contains("readonly") => {
                    clickhouse::query_rows_named_on_client(&client, &limited, &named).await?
                }
                first => first?,
            }]
        }
        _ => {
            return Err(StudioError::InvalidInput(
                "this engine takes no parameters here".into(),
            ));
        }
    };
    Ok(sets
        .into_iter()
        .find(|set| !set.columns.is_empty())
        .unwrap_or_else(|| MaterializedResultSet {
            columns: Vec::new(),
            rows: Vec::new(),
        }))
}

fn render(
    names: &[String],
    hidden: &[bool],
    rows: Vec<Vec<CellValue>>,
    mut truncated: bool,
) -> Reply {
    let mut shortened = false;
    let mut size = 0;
    let mut numeric = vec![true; names.len()];
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let cells: Vec<Cell> = row
            .into_iter()
            .enumerate()
            .map(|(i, cell)| {
                let number = matches!(
                    cell,
                    CellValue::I64(_) | CellValue::F64(_) | CellValue::Null
                );
                if let Some(numeric) = numeric.get_mut(i) {
                    *numeric &= number;
                }
                let text = match cell {
                    // A column masking did not judge is hidden, and so is
                    // which of its values are missing.
                    _ if hidden.get(i).copied().unwrap_or(true) => {
                        return Cell::Text(MASKED.into());
                    }
                    CellValue::Null => return Cell::Null,
                    CellValue::Bytes(bytes) => return Cell::Binary { bytes: bytes.len() },
                    CellValue::Bool(b) => b.to_string(),
                    CellValue::I64(n) => n.to_string(),
                    CellValue::F64(n) => n.to_string(),
                    CellValue::String(text) => text,
                };
                Cell::Text(match text.char_indices().nth(MAX_CELL_CHARS) {
                    Some((end, _)) => {
                        shortened = true;
                        format!("{}…", &text[..end])
                    }
                    None => text,
                })
            })
            .collect();
        size += cells
            .iter()
            .map(|cell| match cell {
                Cell::Text(text) => text.len() + 4,
                Cell::Null | Cell::Binary { .. } => 16,
            })
            .sum::<usize>();
        if size > MAX_REPLY_BYTES {
            truncated = true;
            break;
        }
        out.push(cells);
    }
    Reply::Rows {
        columns: names
            .iter()
            .enumerate()
            .map(|(i, name)| {
                let hidden = hidden.get(i).copied().unwrap_or(true);
                Column {
                    name: name.clone(),
                    hidden,
                    numeric: numeric[i] && !hidden && !out.is_empty(),
                }
            })
            .collect(),
        rows: out,
        truncated,
        shortened,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ENGINES: [DatabaseType; 7] = [
        DatabaseType::SqlServer,
        DatabaseType::Postgres,
        DatabaseType::MySql,
        DatabaseType::Sqlite,
        DatabaseType::DuckDb,
        DatabaseType::Oracle,
        DatabaseType::ClickHouse,
    ];

    fn set(name: &str, kind: Kind, value: &str) -> Parameter {
        Parameter {
            name: name.into(),
            kind,
            value: Some(value.into()),
        }
    }

    #[test]
    fn a_value_never_becomes_part_of_the_statement() {
        let hostile = "x'; DROP TABLE orders; --";
        for db in ENGINES {
            assert!(binds(db.connection_kind()), "{db:?}");
            for kind in [Kind::Text, Kind::Number, Kind::Date, Kind::Datetime] {
                let sql = "select * from orders where a = :who or b = :who";
                let bound = bind(db, sql, &[set("who", kind, hostile)]).unwrap();
                assert!(!bound.sql.contains("DROP"), "{db:?}: {}", bound.sql);
                assert!(!bound.traced.contains("DROP"));
                assert!(!bound.sql.contains(":who"), "{db:?}: {}", bound.sql);
                assert!(bound.values.contains(&SqlParam::String(hostile.into())));
            }
        }
    }

    #[test]
    fn placeholders_take_the_form_each_driver_binds() {
        let sql = "select :a, :b, :A";
        let values = [
            set("a", Kind::Integer, "7"),
            set("b", Kind::Date, "2026-01-31"),
        ];
        let of = |db| bind(db, sql, &values).unwrap();
        assert_eq!(
            of(DatabaseType::SqlServer).sql,
            "select @P1, CAST(@P2 AS DATE), @P1"
        );
        assert_eq!(
            of(DatabaseType::Postgres).sql,
            "select ($1::text)::bigint, ($2::text)::date, ($1::text)::bigint"
        );
        let mysql = of(DatabaseType::MySql);
        assert_eq!(mysql.sql, "select ?, CAST(? AS DATE), ?");
        assert_eq!(mysql.values.len(), 3, "one value for each question mark");
        let oracle = of(DatabaseType::Oracle);
        assert_eq!(oracle.sql, "select :1, TO_DATE(:2, 'YYYY-MM-DD'), :3");
        assert_eq!(oracle.values.len(), 3);
        assert_eq!(
            of(DatabaseType::ClickHouse).sql,
            "select {p1:Int64}, {p2:Date}, {p1:Int64}"
        );
        assert_eq!(of(DatabaseType::SqlServer).values.len(), 2);
    }

    #[test]
    fn only_real_placeholders_count() {
        let names = |db, sql: &str| parameter_names(db, sql).unwrap();
        let pg = DatabaseType::Postgres;
        assert_eq!(
            names(
                pg,
                "select ':no', x::date, a[1:n] -- :no\n from t where d > :since /* :no */"
            ),
            ["since"]
        );
        let tds = DatabaseType::SqlServer;
        assert_eq!(names(tds, "select @@version, @id, @ID"), ["id"]);
        assert!(names(tds, "declare @id int = 1; select @id").is_empty());
        for (db, sql) in [(DatabaseType::MySql, "select ?"), (pg, "select $1")] {
            assert_eq!(parameter_names(db, sql).unwrap_err().code, "unnamed");
        }
    }

    #[test]
    fn a_missing_value_is_an_error_and_not_a_guess() {
        let failed = bind(DatabaseType::MySql, "select :a", &[]).unwrap_err();
        assert_eq!(failed.code, "parameters");
    }

    #[test]
    fn hidden_and_unjudged_columns_show_no_value() {
        let row = vec![
            CellValue::String("open".into()),
            CellValue::String("hunter2".into()),
            CellValue::String("extra".into()),
        ];
        let names = ["a".to_string(), "b".into(), "c".into()];
        let reply = render(&names, &[false, true], vec![row], false);
        let text = serde_json::to_string(&reply).unwrap();
        assert!(text.contains("open"), "{text}");
        assert!(
            !text.contains("hunter2") && !text.contains("extra"),
            "{text}"
        );
        let rows = vec![vec![CellValue::Null, CellValue::Null]];
        let Reply::Rows { rows, .. } = render(&names[..2], &[false, true], rows, false) else {
            panic!("rows");
        };
        assert_eq!(rows, [[Cell::Null, Cell::Text(MASKED.into())]]);
    }

    #[test]
    fn a_query_chooses_its_database_only_where_the_connection_has_none() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("credentials.json");
        let login = serde_json::json!({ "type": "sql-login", "username": "a", "password": "b" });
        let document = serde_json::json!({
            "format": "sqlly-credentials", "version": 1, "connections": [
                { "name": "server", "engine": "postgres", "server": "pg1", "authentication": login },
                { "name": "pinned", "engine": "postgres", "server": "pg1", "database": "sales",
                  "authentication": login },
                { "name": "file", "engine": "sqlite", "server": "/data/shop.db" },
            ],
        });
        std::fs::write(&file, document.to_string()).unwrap();
        let of = |connection: &str| {
            let job = serde_json::json!({
                "op": "run", "sql": "select 1", "connection": connection, "database": "/etc/other.db",
            });
            profile(&file, &serde_json::from_value(job).unwrap()).unwrap()
        };
        assert_eq!(of("server").database.as_deref(), Some("/etc/other.db"));
        assert_eq!(of("pinned").database.as_deref(), Some("sales"));
        assert_eq!(sqlite::database_path(&of("file")).unwrap(), "/data/shop.db");
    }

    #[test]
    fn long_values_are_cut_and_said_to_be() {
        let long = "é".repeat(MAX_CELL_CHARS + 1);
        let rows = vec![vec![CellValue::String(long)]];
        let Reply::Rows {
            rows, shortened, ..
        } = render(&["a".into()], &[false], rows, false)
        else {
            panic!("rows");
        };
        assert!(shortened);
        assert!(matches!(&rows[0][0], Cell::Text(t) if t.chars().count() == MAX_CELL_CHARS + 1));
    }

    #[test]
    fn masking_follows_a_statement_with_values() {
        let sql = "select id, password as p from users where id = :id";
        let bound = bind(
            DatabaseType::Postgres,
            sql,
            &[set("id", Kind::Integer, "1")],
        )
        .unwrap();
        let columns = ["id".to_string(), "p".into()];
        let hidden = columns_for_ai_of(
            Some(DatabaseType::Postgres),
            &MaskingRules::default(),
            &Default::default(),
            &bound.traced,
            &columns,
        )
        .hide(true);
        assert_eq!(hidden, [false, true]);
    }

    #[test]
    fn a_comment_or_semicolon_at_the_end_does_not_escape_the_row_limit() {
        assert_eq!(unterminated("select 1 ;\n; "), "select 1");
    }
}
