//! The shared filters of a board.
//!
//! A tile names a filter as `$region` (or `:region`, `@region`,
//! `{{param.region}}`). The query port has no slot for driver parameters, so
//! a value goes in as one typed literal of the engine, and [`bind`] then
//! proves it: the finished text is read again and must be the same tokens as
//! before, with nothing but that literal in each filter's place. A value that
//! could end its own quotes, start a comment or add a statement fails that
//! check and nothing is sent. The check is made with the editor's grammar and
//! with every way the server itself may read strings and comments, so a filter
//! that stands inside a string only the server sees is refused too.

use std::collections::BTreeMap;

use serde_json::Value;
use sqlly_core::DisplayMessage;
use sqlly_lang::seclex::{ConstructKind, LexEngine, Piece, text_readings};
use sqlly_lang::sqllex::{StrictLexer, TokenKind};
use sqlly_lang::sqlmodel::{ConnectionKind, DatabaseType, Dialect};

use crate::notebook::params::{
    BindError, Clock, ParamError, ParamType, ParamValue, ParameterDef, ResolvedParams,
    find_param_uses, parse_text, render_literal, resolve_all,
};

const FIELDS: [&str; 3] = ["start", "end", "end_exclusive"];

/// One place in a statement where a filter's value goes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Use {
    pub name: String,
    pub field: Option<String>,
    start: usize,
    end: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FilterError {
    Bind(BindError),
    /// The value would have changed the statement around it.
    Unsafe {
        name: String,
    },
    /// This engine's language has no literals the check above can read.
    Engine,
}

impl std::fmt::Display for FilterError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message().fallback())
    }
}

impl std::error::Error for FilterError {}

impl FilterError {
    #[must_use]
    pub fn message(&self) -> DisplayMessage {
        match self {
            Self::Bind(error) => error.message(),
            Self::Unsafe { name } => DisplayMessage::new(
                "workbench.boards.error_filter_unsafe",
                format!("The value of {name} cannot be used safely in this query"),
            )
            .with_arg("name", name),
            Self::Engine => DisplayMessage::new(
                "workbench.boards.error_filter_engine",
                "Filters do not work with this kind of database",
            ),
        }
    }
}

fn takes_filters(engine: DatabaseType) -> bool {
    engine.speaks_sql()
}

/// The grammar that reads this engine's strings as the engine does. Spark SQL
/// and GoogleSQL escape with a backslash, which their borrowed family does not.
fn grammar(engine: DatabaseType) -> Dialect {
    match engine {
        DatabaseType::Databricks | DatabaseType::Spanner => Dialect::MySql,
        other => other.family(),
    }
}

/// `sql` with everything that is not live code blanked, byte for byte.
fn live_code(engine: DatabaseType, sql: &str) -> Vec<u8> {
    let mut out = sql.as_bytes().to_vec();
    for token in StrictLexer::tokenize(sql, grammar(engine)) {
        if matches!(token.kind, TokenKind::Comment(_) | TokenKind::StringLit(_))
            || token.ident_quoted()
        {
            out[token.span.start..token.span.end].fill(b' ');
        }
    }
    out
}

/// Whether `sql` holds nothing but blanks, comments and semicolons.
pub(super) fn is_blank_code(engine: DatabaseType, sql: &str) -> bool {
    StrictLexer::tokenize(sql, grammar(engine)).iter().all(|t| {
        matches!(
            t.kind,
            TokenKind::Comment(_) | TokenKind::Whitespace | TokenKind::Semicolon
        )
    })
}

fn is_name_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Every `$name` in live code. `$1`, `$$`, `v$session` and SQL Server's own
/// `$action`, `$identity`, `$rowguid` and `$partition` are not filters.
fn dollar_names(engine: DatabaseType, sql: &str) -> Vec<Use> {
    let code = live_code(engine, sql);
    let mut found = Vec::new();
    let mut at = 0;
    while let Some(step) = code[at..].iter().position(|b| *b == b'$') {
        let start = at + step;
        at = start + 1;
        let glued = start
            .checked_sub(1)
            .map(|p| code[p])
            .is_some_and(|b| is_name_byte(b) || b == b'$' || b >= 0x80);
        let len = code[at..].iter().take_while(|b| is_name_byte(**b)).count();
        let mut end = at + len;
        let ends_oddly = code.get(end).is_some_and(|b| *b == b'$' || *b >= 0x80);
        if glued || len == 0 || code[at].is_ascii_digit() || ends_oddly {
            at = end.max(at);
            continue;
        }
        let name = String::from_utf8_lossy(&code[at..end]).into_owned();
        let server_own = grammar(engine) == Dialect::SqlServer
            && ["action", "identity", "rowguid", "partition"]
                .iter()
                .any(|own| own.eq_ignore_ascii_case(&name));
        if server_own {
            at = end;
            continue;
        }
        let mut field = None;
        if code.get(end) == Some(&b'.') {
            let len = code[end + 1..]
                .iter()
                .take_while(|b| is_name_byte(**b))
                .count();
            let word = String::from_utf8_lossy(&code[end + 1..end + 1 + len]).to_ascii_lowercase();
            if FIELDS.contains(&word.as_str()) {
                end += 1 + len;
                field = Some(word);
            }
        }
        at = end;
        found.push(Use {
            name,
            field,
            start,
            end,
        });
    }
    found
}

fn declared<'a>(defs: &'a [ParameterDef], name: &str) -> Option<&'a ParameterDef> {
    defs.iter().find(|d| d.name.eq_ignore_ascii_case(name))
}

/// Where `sql` uses the filters in `defs`, in order.
#[must_use]
pub fn uses(engine: DatabaseType, sql: &str, defs: &[ParameterDef]) -> Vec<Use> {
    if !takes_filters(engine) || defs.is_empty() {
        return Vec::new();
    }
    let mut found: Vec<Use> = dollar_names(engine, sql)
        .into_iter()
        .filter_map(|mut u| {
            u.name = declared(defs, &u.name)?.name.clone();
            Some(u)
        })
        .chain(find_param_uses(engine, sql, defs).into_iter().map(|u| Use {
            name: u.name,
            field: u.field,
            start: u.start,
            end: u.end,
        }))
        .collect();
    found.sort_by_key(|u| u.start);
    found
}

/// A definition for every `$name` in `sql` that `defs` does not have. Its
/// type is a guess from the name's use; the person can change it.
#[must_use]
pub fn undeclared(engine: DatabaseType, sql: &str, defs: &[ParameterDef]) -> Vec<ParameterDef> {
    if !takes_filters(engine) {
        return Vec::new();
    }
    let mut new: Vec<ParameterDef> = Vec::new();
    for u in dollar_names(engine, sql) {
        if declared(defs, &u.name).is_some() {
            continue;
        }
        let range = u.field.is_some();
        match new
            .iter_mut()
            .find(|d| d.name.eq_ignore_ascii_case(&u.name))
        {
            Some(def) if range => def.ty = ParamType::DateRange,
            Some(_) => {}
            None => new.push(ParameterDef::new(
                u.name,
                if range {
                    ParamType::DateRange
                } else {
                    ParamType::String
                },
            )),
        }
    }
    new
}

/// `sql` with a plain number for each `$name`, to judge the statement before
/// its filters have values.
pub(super) fn with_stand_ins(engine: DatabaseType, sql: &str) -> String {
    if !takes_filters(engine) {
        return sql.to_string();
    }
    let mut out = String::with_capacity(sql.len());
    let mut last = 0;
    for u in dollar_names(engine, sql) {
        out.push_str(&sql[last..u.start]);
        out.push('0');
        last = u.end;
    }
    out.push_str(&sql[last..]);
    out
}

/// The values of `defs`: what was typed, else each default. An empty field
/// means the default, except for text, where empty is a value of its own
/// once typed.
#[must_use]
pub fn resolve(
    defs: &[ParameterDef],
    typed: &BTreeMap<String, String>,
    clock: &dyn Clock,
) -> ResolvedParams {
    let mut values = BTreeMap::new();
    let mut errors = BTreeMap::new();
    for def in defs {
        let Some(text) = typed
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(&def.name))
            .map(|(_, text)| text)
        else {
            continue;
        };
        if text.trim().is_empty() && (def.ty != ParamType::String || def.default.is_some()) {
            continue;
        }
        match parse_text(def, text) {
            Ok(value) => {
                values.insert(def.name.clone(), value);
            }
            Err(error) => {
                errors.insert(def.name.clone(), error);
            }
        }
    }
    let mut resolved = resolve_all(defs, &values, clock);
    for (name, error) in errors {
        resolved.values.remove(&name);
        resolved.errors.insert(name, error);
    }
    resolved
}

/// A value the way a person types it.
#[must_use]
pub fn shown(value: &ParamValue) -> String {
    match value {
        ParamValue::DateRange { start, end } => format!("{start}..{end}"),
        ParamValue::Null => "NULL".to_string(),
        ParamValue::List(items) => items.iter().map(shown).collect::<Vec<_>>().join(", "),
        other => match other.to_json() {
            Value::String(text) => text,
            json => json.to_string(),
        },
    }
}

/// `sql` with the value of every filter in place, checked as the module says.
pub fn bind(
    engine: DatabaseType,
    sql: &str,
    defs: &[ParameterDef],
    resolved: &ResolvedParams,
) -> Result<String, FilterError> {
    if !takes_filters(engine) {
        return if defs.is_empty() {
            Ok(sql.to_string())
        } else {
            Err(FilterError::Engine)
        };
    }
    let uses = uses(engine, sql, defs);
    let mut out = String::with_capacity(sql.len());
    let mut places = Vec::with_capacity(uses.len());
    let mut last = 0;
    for u in &uses {
        let missing = || {
            FilterError::Bind(BindError::Param {
                name: u.name.clone(),
                error: resolved
                    .error(&u.name)
                    .cloned()
                    .unwrap_or(ParamError::Missing),
            })
        };
        let def = declared(defs, &u.name).ok_or_else(missing)?;
        let value = resolved.get(&u.name).ok_or_else(missing)?;
        // The day after the last day there is has no literal.
        if let ParamValue::DateRange { end, .. } = value
            && end.succ_opt().is_none()
        {
            return Err(FilterError::Bind(BindError::Param {
                name: u.name.clone(),
                error: ParamError::OutOfRange,
            }));
        }
        let literal =
            render_literal(engine, def, value, u.field.as_deref()).map_err(FilterError::Bind)?;
        out.push_str(&sql[last..u.start]);
        let start = out.len();
        out.push_str(&literal);
        places.push(start..out.len());
        last = u.end;
    }
    out.push_str(&sql[last..]);

    let before: Vec<_> = uses.iter().map(|u| u.start..u.end).collect();
    let (Some(old), Some(new)) = (around(engine, sql, &before), around(engine, &out, &places))
    else {
        return Err(unsafe_value(&uses));
    };
    if old != new || !literals_only(engine, &out, &places) || !stands_alone(engine, &out, &places) {
        return Err(unsafe_value(&uses));
    }
    Ok(out)
}

fn unsafe_value(uses: &[Use]) -> FilterError {
    let mut names: Vec<&str> = uses.iter().map(|u| u.name.as_str()).collect();
    names.dedup();
    FilterError::Unsafe {
        name: names.join(", "),
    }
}

/// The tokens of `sql` outside `places`, grouped by the gap they stand in.
/// `None` when a token crosses the edge of a place.
fn around<'a>(
    engine: DatabaseType,
    sql: &'a str,
    places: &[std::ops::Range<usize>],
) -> Option<Vec<(usize, TokenKind, &'a str)>> {
    let mut out = Vec::new();
    for token in StrictLexer::tokenize(sql, grammar(engine)) {
        let (start, end) = (token.span.start, token.span.end);
        let gap = places.partition_point(|p| p.end <= start);
        match places.get(gap) {
            Some(place) if end > place.start => {
                if start < place.start || end > place.end {
                    return None;
                }
            }
            _ => out.push((gap, token.kind, token.text)),
        }
    }
    Some(out)
}

/// Whether each place holds values only: no comment, no statement end, and
/// nothing the lexer could not read.
fn literals_only(engine: DatabaseType, sql: &str, places: &[std::ops::Range<usize>]) -> bool {
    places.iter().all(|place| {
        StrictLexer::tokenize(&sql[place.clone()], grammar(engine))
            .iter()
            .all(|t| {
                !matches!(
                    t.kind,
                    TokenKind::Comment(_)
                        | TokenKind::Semicolon
                        | TokenKind::Error(_)
                        | TokenKind::ParamMarker(_)
                )
            })
    })
}

/// The grammars the server may read `sql` with. An engine without one of its
/// own is read with all of them, except Access, whose `#date#` they would take
/// for a comment.
fn server_grammars(engine: DatabaseType) -> Vec<LexEngine> {
    match LexEngine::for_database(engine) {
        Some(own) => vec![own],
        None if engine.connection_kind() == ConnectionKind::Odbc => {
            vec![LexEngine::for_dialect(grammar(engine))]
        }
        None => LexEngine::ALL.to_vec(),
    }
}

/// Whether the server, however it is set up, reads each place as whole values
/// in live code: no string or comment reaches into it or out of it.
fn stands_alone(engine: DatabaseType, sql: &str, places: &[std::ops::Range<usize>]) -> bool {
    if places.is_empty() {
        return true;
    }
    if sql.contains('\0') {
        return false;
    }
    server_grammars(engine).into_iter().all(|grammar| {
        let (readings, too_many) = text_readings(sql, grammar);
        !too_many
            && readings.iter().all(|reading| {
                let mut good = true;
                reading.walk(sql, |start, end, piece| {
                    let next = places.partition_point(|p| p.end <= start);
                    let Some(place) = places.get(next).filter(|p| end > p.start) else {
                        return;
                    };
                    let value = match piece {
                        Piece::Space | Piece::Word | Piece::Number => true,
                        Piece::Symbol => sql.as_bytes()[start] != b';',
                        Piece::Construct(found) => matches!(
                            found.kind,
                            ConstructKind::Str { .. }
                                | ConstructKind::DollarQuoted
                                | ConstructKind::QuotedIdent { .. }
                        ),
                        Piece::Unclosed(_) | Piece::ExecOpen | Piece::ExecClose => false,
                    };
                    good &= value && place.start <= start && end <= place.end;
                });
                good
            })
    })
}

#[cfg(test)]
mod tests {
    use chrono::NaiveDate;

    use super::*;
    use crate::notebook::params::FixedClock;

    fn clock() -> FixedClock {
        FixedClock(
            NaiveDate::from_ymd_opt(2026, 3, 15)
                .unwrap()
                .and_hms_opt(9, 0, 0)
                .unwrap(),
        )
    }

    fn typed(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    const HOSTILE: [&str; 9] = [
        "x' OR 1=1 --",
        r"x\' OR 1=1 --",
        r"\",
        "'; DROP TABLE orders; --",
        "/* ",
        "$$",
        "$other",
        "\u{2019} OR 1=1",
        "a\0b",
    ];

    #[test]
    fn a_hostile_value_stays_one_literal_on_every_engine() {
        let sql = "SELECT * FROM t WHERE a = $v AND b = 'it''s $v' -- $v";
        let defs = [ParameterDef::new("v", ParamType::String)];
        for engine in [
            DatabaseType::Postgres,
            DatabaseType::Redshift,
            DatabaseType::SqlServer,
            DatabaseType::MySql,
            DatabaseType::BigQuery,
            DatabaseType::Databricks,
            DatabaseType::Snowflake,
            DatabaseType::ClickHouse,
            DatabaseType::Oracle,
            DatabaseType::Sqlite,
            DatabaseType::DuckDb,
        ] {
            for value in HOSTILE {
                let resolved = resolve(&defs, &typed(&[("v", value)]), &clock());
                // Refusing is fine. Sending a changed statement is not.
                let Ok(bound) = bind(engine, sql, &defs, &resolved) else {
                    continue;
                };
                let expected = format!(
                    "SELECT * FROM t WHERE a = {} AND b = 'it''s $v' -- $v",
                    engine.string_literal(value)
                );
                assert_eq!(bound, expected, "{engine:?}");
            }
            let plain = resolve(&defs, &typed(&[("v", "O'Brien")]), &clock());
            assert!(bind(engine, sql, &defs, &plain).is_ok(), "{engine:?}");
        }
    }

    #[test]
    fn a_literal_that_joins_its_neighbour_is_refused() {
        // 'a' directly before the filter would read as one longer string.
        let sql = "SELECT 'a'$v";
        let defs = [ParameterDef::new("v", ParamType::String)];
        let resolved = resolve(&defs, &typed(&[("v", "b")]), &clock());
        assert!(matches!(
            bind(DatabaseType::Sqlite, sql, &defs, &resolved),
            Err(FilterError::Unsafe { .. })
        ));
    }

    #[test]
    fn a_statement_whose_strings_are_in_doubt_is_refused() {
        let defs = [ParameterDef::new("v", ParamType::String)];
        let resolved = resolve(&defs, &typed(&[("v", " OR 1=1 --")]), &clock());
        for (engine, sql) in [
            (DatabaseType::Snowflake, r"SELECT 'it\'s $v'"),
            (DatabaseType::Redshift, r"SELECT 'it\'s $v'"),
            (DatabaseType::ClickHouse, "SELECT $tag$ $v $tag$"),
            // Strings and comments only the server sees.
            (
                DatabaseType::Snowflake,
                "SELECT 1 // it's\nFROM t WHERE a = 'x $v y'",
            ),
            (DatabaseType::BigQuery, "SELECT '''it's $v'''"),
            (DatabaseType::MySql, r"SELECT 'a\'', $v, 'b'"),
            (DatabaseType::Postgres, r"SELECT 'a\', $v, 'b'"),
        ] {
            assert!(bind(engine, sql, &defs, &resolved).is_err(), "{engine:?}");
        }
        // Here the backslash is read as the server reads it.
        let sql = r"SELECT 'it\'s $v', $v";
        let bound = bind(DatabaseType::Databricks, sql, &defs, &resolved).unwrap();
        assert_eq!(bound, r"SELECT 'it\'s $v', ' OR 1=1 --'");
    }

    #[test]
    fn a_backslash_elsewhere_does_not_stop_a_filter() {
        let defs = [ParameterDef::new("v", ParamType::String)];
        let resolved = resolve(&defs, &typed(&[("v", "EU")]), &clock());
        for engine in [DatabaseType::Snowflake, DatabaseType::Redshift] {
            let bound = bind(engine, r"SELECT 'a\\b', $v", &defs, &resolved).unwrap();
            assert_eq!(bound, r"SELECT 'a\\b', 'EU'", "{engine:?}");
        }
    }

    #[test]
    fn the_last_day_there_is_gives_an_error_and_no_panic() {
        let defs = [ParameterDef::new("p", ParamType::DateRange)];
        let end = NaiveDate::MAX.format("%Y-%m-%d");
        let resolved = resolve(
            &defs,
            &typed(&[("p", &format!("2026-01-01..{end}"))]),
            &clock(),
        );
        let sql = "select * from o where d < $p.end_exclusive";
        assert!(bind(DatabaseType::Postgres, sql, &defs, &resolved).is_err());
    }

    #[test]
    fn names_that_are_not_filters_are_left_alone() {
        let names = |engine, sql: &str| -> Vec<String> {
            undeclared(engine, sql, &[])
                .into_iter()
                .map(|d| d.name)
                .collect()
        };
        assert!(names(DatabaseType::Postgres, "select $1, $$ $x $$, '$y', a$b").is_empty());
        assert!(names(DatabaseType::Oracle, "select * from v$session").is_empty());
        assert!(names(DatabaseType::SqlServer, "select $IDENTITY from t").is_empty());
        assert!(names(DatabaseType::Kusto, "T | where a == $x").is_empty());
        assert_eq!(
            names(DatabaseType::Postgres, "select $region, $since, $REGION"),
            ["region", "since"]
        );
    }

    #[test]
    fn a_range_is_seen_from_its_ends_and_bound_as_dates() {
        let sql = "select * from o where d >= $p.start and d < $p.end_exclusive";
        let mut defs = undeclared(DatabaseType::Postgres, sql, &[]);
        assert_eq!(defs[0].ty, ParamType::DateRange);
        let bound = |defs: &[ParameterDef], text| {
            let resolved = resolve(defs, &typed(&[("p", text)]), &clock());
            bind(DatabaseType::Postgres, sql, defs, &resolved)
        };
        let sql = bound(&defs, "2026-01-01..2026-01-31").unwrap();
        assert!(
            sql.contains("2026-01-01") && sql.contains("2026-02-01"),
            "{sql}"
        );
        assert!(bound(&defs, "2026-01-31..2026-01-01").is_err());
        assert!(bound(&defs, "").is_err(), "no value and no default");
        defs[0].default = Some(serde_json::json!({"preset": "previous_month"}));
        assert!(bound(&defs, "").unwrap().contains("2026-02-01"));
    }

    #[test]
    fn a_wrong_value_never_falls_back_to_the_default() {
        let mut def = ParameterDef::new("n", ParamType::Integer);
        def.default = Some(serde_json::json!(5));
        let defs = [def];
        let resolved = resolve(&defs, &typed(&[("n", "1 or 1=1")]), &clock());
        assert!(bind(DatabaseType::Postgres, "select $n", &defs, &resolved).is_err());
        let resolved = resolve(&defs, &typed(&[]), &clock());
        assert_eq!(
            bind(DatabaseType::Postgres, "select $n", &defs, &resolved).unwrap(),
            "select 5"
        );
    }
}
