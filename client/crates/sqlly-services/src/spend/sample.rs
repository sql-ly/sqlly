//! Rewrites a query to read a sample of its tables.
//!
//! Only a clause that makes the warehouse read less counts: BigQuery bills
//! the blocks `TABLESAMPLE SYSTEM` reads, while `LIMIT` still bills the whole
//! table. Anything that cannot be sampled for certain is refused.

use std::collections::HashSet;

use sqlly_lang::sqllex::{StrictLexer, Token, TokenKind};

use super::Warehouse;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NoSample {
    /// Databricks does not document that a sample reads less.
    Engine,
    /// More than one statement, or not a plain SELECT.
    NotOneSelect,
    /// The query samples already.
    AlreadySampled,
    /// BigQuery allows a sampled table once per query.
    TableTwice(String),
    /// A table inside an `IN (…)` subquery cannot be sampled.
    InSubquery,
    /// A source that takes no sample: a table function, a stage, a snapshot
    /// in time, a pivot.
    Source(String),
    /// No table is read.
    NoTable,
}

/// Words that end a table reference; anything else after one is its alias.
const AFTER_TABLE: &[&str] = &[
    "WHERE",
    "JOIN",
    "INNER",
    "LEFT",
    "RIGHT",
    "FULL",
    "CROSS",
    "NATURAL",
    "ON",
    "USING",
    "GROUP",
    "ORDER",
    "HAVING",
    "LIMIT",
    "QUALIFY",
    "WINDOW",
    "UNION",
    "INTERSECT",
    "EXCEPT",
    "MINUS",
    "OFFSET",
    "FETCH",
];
/// Words that change what a table reference reads.
const CHANGES_TABLE: &[&str] = &[
    "FOR",
    "AT",
    "BEFORE",
    "CHANGES",
    "PIVOT",
    "UNPIVOT",
    "MATCH_RECOGNIZE",
    "ASOF",
    "LATERAL",
    "START",
    "CONNECT",
    "WITH",
    "VERSION",
    "TIMESTAMP",
];

#[derive(Default)]
struct Scope {
    select: bool,
    /// Between FROM and the end of its list of sources.
    from: bool,
    after_in: bool,
    /// `FROM (a JOIN b)`: what it names is seen outside too.
    join: bool,
    /// `FROM (SELECT …)`: it does not see the sources beside it.
    derived: bool,
    /// Between WITH and its SELECT.
    with: bool,
    /// The query this parenthesis defines under WITH.
    defines: Option<String>,
    /// Names from WITH whose query has ended.
    ctes: HashSet<String>,
    /// What the FROM of the current SELECT has named so far.
    aliases: HashSet<String>,
}

fn is(token: &Token<'_>, word: &str) -> bool {
    token.is_word() && !token.ident_quoted() && token.text.eq_ignore_ascii_case(word)
}

fn any(token: &Token<'_>, words: &[&str]) -> bool {
    words.iter().any(|w| is(token, w))
}

/// `sql` with every table it reads sampled at `percent`.
pub fn rewrite(warehouse: Warehouse, sql: &str, percent: u32) -> Result<String, NoSample> {
    let clause = match warehouse {
        Warehouse::BigQuery => format!(" TABLESAMPLE SYSTEM ({} PERCENT)", percent.clamp(1, 100)),
        Warehouse::Snowflake => format!(" SAMPLE SYSTEM ({})", percent.clamp(1, 100)),
        Warehouse::Databricks => return Err(NoSample::Engine),
    };
    let all = StrictLexer::tokenize(sql, warehouse.engine().family());
    let mut tokens: Vec<Token<'_>> = all.into_iter().filter(|t| !t.is_trivia()).collect();
    while tokens
        .last()
        .is_some_and(|t| t.kind == TokenKind::Semicolon)
    {
        tokens.pop();
    }
    if tokens
        .iter()
        .any(|t| matches!(t.kind, TokenKind::Semicolon | TokenKind::Error(_)))
        || !tokens.first().is_some_and(|t| any(t, &["SELECT", "WITH"]))
        || tokens.iter().any(|t| t.text.starts_with("|>"))
        || tokens
            .iter()
            .any(|t| any(t, &["INSERT", "MERGE", "UPDATE", "DELETE", "INTO"]))
    {
        return Err(NoSample::NotOneSelect);
    }
    if tokens.iter().any(|t| any(t, &["TABLESAMPLE", "SAMPLE"])) {
        return Err(NoSample::AlreadySampled);
    }
    let any_cte = cte_names(&tokens, warehouse);
    let mut names: HashSet<String> = HashSet::new();
    let mut inserts: Vec<usize> = Vec::new();
    let mut scopes = vec![Scope::default()];
    let mut i = 0;
    // The next token starts a table reference.
    let mut source = false;
    while i < tokens.len() {
        let token = tokens[i];
        let expected = std::mem::take(&mut source);
        if expected && token.kind != TokenKind::LParen {
            if !token.ident_quoted() && any(&token, CHANGES_TABLE) {
                return Err(NoSample::Source(token.text.to_string()));
            }
            let end = path_end(&tokens, i, warehouse);
            let name = path_name(&tokens[i..end]);
            let first = key(&tokens[i], warehouse);
            if end == i {
                return Err(NoSample::Source(token.text.to_string()));
            }
            if tokens.get(end).is_some_and(|t| t.kind == TokenKind::LParen) {
                // An array costs nothing extra; any other function may.
                if !is(&token, "UNNEST") {
                    return Err(NoSample::Source(name));
                }
                i = end;
                continue;
            }
            // Text glued to the name was not understood as part of it.
            if tokens.get(end).is_some_and(|t| {
                t.span.start == tokens[end - 1].span.end
                    && !matches!(t.kind, TokenKind::RParen | TokenKind::Comma)
            }) {
                return Err(NoSample::Source(name));
            }
            let mut last = end;
            if tokens.get(last).is_some_and(|t| is(t, "AS")) {
                last += 1;
            }
            let mut alias = None;
            if let Some(t) = tokens.get(last)
                && t.is_word()
                && (t.ident_quoted() || !(any(t, AFTER_TABLE) || any(t, CHANGES_TABLE)))
            {
                alias = Some(key(t, warehouse));
                last += 1;
            }
            if let Some(t) = tokens.get(last)
                && !t.ident_quoted()
                && any(t, CHANGES_TABLE)
            {
                return Err(NoSample::Source(name));
            }
            let single = end == i + 1;
            let own = single && scopes.iter().any(|s| s.ctes.contains(&first));
            // A name from WITH used where it may still mean a table.
            if single && !own && any_cte.contains(&first) {
                return Err(NoSample::Source(name));
            }
            // `FROM t, t.items` reads an array of t, in BigQuery only.
            let correlated = !single && warehouse == Warehouse::BigQuery && {
                let seen = scopes.iter().rposition(|s| s.aliases.contains(&first));
                if seen.is_some_and(|at| scopes[at + 1..].iter().any(|s| s.derived)) {
                    return Err(NoSample::Source(name));
                }
                seen.is_some()
            };
            if !(correlated || own) {
                if scopes.iter().any(|s| s.after_in) {
                    return Err(NoSample::InSubquery);
                }
                if name.to_uppercase().contains("INFORMATION_SCHEMA") {
                    return Err(NoSample::Source(name));
                }
                if !names.insert(name.to_lowercase()) && warehouse == Warehouse::BigQuery {
                    return Err(NoSample::TableTwice(name));
                }
                inserts.push(tokens[last - 1].span.end);
            }
            let alias = alias.unwrap_or_else(|| {
                let name = key(&tokens[end - 1], warehouse);
                // `p.d.t` in one pair of backticks is still named t.
                match name.rsplit_once('.') {
                    Some((_, table)) if warehouse == Warehouse::BigQuery => table.to_string(),
                    _ => name,
                }
            });
            if let Some(scope) = scopes.last_mut() {
                scope.aliases.insert(alias);
            }
            i = last;
            continue;
        }
        match token.kind {
            TokenKind::LParen => {
                // `FROM (a JOIN b)` keeps reading sources inside.
                let subquery = tokens
                    .get(i + 1)
                    .is_some_and(|t| any(t, &["SELECT", "WITH"]));
                let defines = scopes
                    .last()
                    .filter(|s| s.with && i > 0 && is(&tokens[i - 1], "AS"))
                    .and_then(|_| cte_name(&tokens, i - 1, warehouse));
                scopes.push(Scope {
                    from: expected && !subquery,
                    after_in: i > 0 && is(&tokens[i - 1], "IN"),
                    join: expected && !subquery,
                    derived: expected && subquery,
                    defines,
                    ..Scope::default()
                });
                source = expected && !subquery;
            }
            TokenKind::RParen if scopes.len() > 1 => {
                if let Some(ended) = scopes.pop()
                    && let Some(outer) = scopes.last_mut()
                {
                    outer.ctes.extend(ended.defines);
                    if ended.join {
                        outer.aliases.extend(ended.aliases);
                    }
                }
            }
            TokenKind::Comma => {
                source = scopes.last().is_some_and(|s| s.from);
            }
            _ => {
                let scope = scopes.last_mut().expect("the outer scope is never popped");
                if is(&token, "SELECT") {
                    scope.select = true;
                    scope.from = false;
                    scope.with = false;
                    scope.aliases.clear();
                } else if is(&token, "WITH") && !scope.select {
                    scope.with = true;
                } else if is(&token, "FROM") {
                    // Not `EXTRACT(x FROM y)` or `IS DISTINCT FROM`.
                    if scope.select && !is(&tokens[i - 1], "DISTINCT") {
                        scope.from = true;
                        source = true;
                    }
                } else if is(&token, "JOIN") {
                    scope.from = true;
                    source = true;
                } else if any(
                    &token,
                    &[
                        "WHERE",
                        "GROUP",
                        "ORDER",
                        "HAVING",
                        "LIMIT",
                        "QUALIFY",
                        "WINDOW",
                        "UNION",
                        "INTERSECT",
                        "EXCEPT",
                        "MINUS",
                    ],
                ) {
                    scope.from = false;
                }
            }
        }
        i += 1;
    }
    if inserts.is_empty() {
        return Err(NoSample::NoTable);
    }
    let end = tokens.last().map_or(sql.len(), |t| t.span.end);
    let mut out = String::with_capacity(end + inserts.len() * clause.len());
    let mut from = 0;
    inserts.sort_unstable();
    for at in inserts {
        out.push_str(&sql[from..at]);
        out.push_str(&clause);
        from = at;
    }
    out.push_str(&sql[from..end]);
    Ok(out)
}

/// A name as the warehouse compares it.
fn key(token: &Token<'_>, warehouse: Warehouse) -> String {
    let text = token.ident_text();
    match warehouse {
        Warehouse::Snowflake if token.ident_quoted() => text.to_string(),
        Warehouse::Snowflake => text.to_uppercase(),
        _ => text.to_lowercase(),
    }
}

/// Every name that WITH may define anywhere in the text.
fn cte_names(tokens: &[Token<'_>], warehouse: Warehouse) -> HashSet<String> {
    if !tokens.iter().any(|t| is(t, "WITH")) {
        return HashSet::new();
    }
    (1..tokens.len().saturating_sub(1))
        .filter(|&at| is(&tokens[at], "AS") && tokens[at + 1].kind == TokenKind::LParen)
        .filter_map(|at| cte_name(tokens, at, warehouse))
        .collect()
}

/// The name before the AS at `at`: `name AS (` or `name (a, b) AS (`.
fn cte_name(tokens: &[Token<'_>], at: usize, warehouse: Warehouse) -> Option<String> {
    let mut name = at.checked_sub(1)?;
    if tokens[name].kind == TokenKind::RParen {
        while name > 0 && tokens[name].kind != TokenKind::LParen {
            name -= 1;
        }
        name = name.checked_sub(1)?;
    }
    tokens[name]
        .is_word()
        .then(|| key(&tokens[name], warehouse))
}

/// One past the last token of the dotted name at `start`; `start` when there
/// is no name there. BigQuery project names may hold bare dashes.
fn path_end(tokens: &[Token<'_>], start: usize, warehouse: Warehouse) -> usize {
    if !tokens[start].is_word() {
        return start;
    }
    let mut end = start + 1;
    while end + 1 < tokens.len() {
        let touching = tokens[end - 1].span.end == tokens[end].span.start
            && tokens[end].span.end == tokens[end + 1].span.start;
        let dash = warehouse == Warehouse::BigQuery && tokens[end].text == "-" && touching;
        let joins = tokens[end].kind == TokenKind::Dot || dash;
        let part = tokens[end + 1].is_word()
            || dash && matches!(tokens[end + 1].kind, TokenKind::Number(_));
        if !(joins && part) {
            break;
        }
        end += 2;
    }
    end
}

fn path_name(tokens: &[Token<'_>]) -> String {
    tokens.iter().map(|t| t.ident_text()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bq(sql: &str) -> Result<String, NoSample> {
        rewrite(Warehouse::BigQuery, sql, 1)
    }

    #[test]
    fn the_sample_goes_after_the_alias_and_never_becomes_a_limit() {
        assert_eq!(
            bq("SELECT * FROM `p-1.d.t` AS x WHERE x.a = 1;").unwrap(),
            "SELECT * FROM `p-1.d.t` AS x TABLESAMPLE SYSTEM (1 PERCENT) WHERE x.a = 1"
        );
        assert_eq!(
            bq("select a from my-proj.d.t limit 5").unwrap(),
            "select a from my-proj.d.t TABLESAMPLE SYSTEM (1 PERCENT) limit 5"
        );
        assert_eq!(
            rewrite(Warehouse::Snowflake, "SELECT 1 FROM db.s.t t1", 5).unwrap(),
            "SELECT 1 FROM db.s.t t1 SAMPLE SYSTEM (5)"
        );
    }

    #[test]
    fn every_table_is_sampled_and_nothing_else() {
        let out = bq("WITH c AS (SELECT * FROM d.a) \
             SELECT EXTRACT(YEAR FROM z.day), 'FROM d.no' FROM c JOIN d.b AS z ON c.i = z.i, \
             UNNEST(z.tags) AS tag WHERE c.x IS DISTINCT FROM z.x")
        .unwrap();
        assert_eq!(out.matches("TABLESAMPLE").count(), 2);
        assert!(out.contains("FROM d.a TABLESAMPLE"));
        assert!(out.contains("JOIN d.b AS z TABLESAMPLE"));
        assert!(out.contains("EXTRACT(YEAR FROM z.day), 'FROM d.no' FROM c JOIN"));
    }

    #[test]
    fn a_table_after_a_join_condition_is_not_missed() {
        let out = bq("SELECT 1 FROM d.a JOIN d.b ON a.i = b.i, d.c, (d.e JOIN d.f ON true)");
        assert_eq!(out.unwrap().matches("TABLESAMPLE").count(), 5);
    }

    #[test]
    fn a_name_from_with_hides_a_table_only_where_it_is_known() {
        let source = |name: &str| Err(NoSample::Source(name.into()));
        assert_eq!(
            bq("WITH t AS (SELECT * FROM t) SELECT 1 FROM t JOIN d.big ON true"),
            source("t")
        );
        assert_eq!(
            bq("SELECT 1 FROM (WITH t AS (SELECT * FROM d.a) SELECT * FROM t), t"),
            source("t")
        );
        let nested = bq("WITH a AS (SELECT * FROM d.a), b(x) AS (SELECT x FROM a) \
             SELECT 1 FROM b JOIN (SELECT * FROM a) ON true");
        assert_eq!(nested.unwrap().matches("TABLESAMPLE").count(), 1);
        let quoted = rewrite(
            Warehouse::Snowflake,
            "WITH \"t\" AS (SELECT * FROM a) SELECT 1 FROM T JOIN \"t\" ON true",
            1,
        );
        assert_eq!(quoted.unwrap().matches("SAMPLE").count(), 2);
    }

    #[test]
    fn a_schema_named_like_an_alias_is_not_an_array() {
        let count = |sql: &str| {
            let out = rewrite(Warehouse::Snowflake, sql, 1).unwrap();
            out.matches("SAMPLE").count()
        };
        assert_eq!(
            count("SELECT 1 FROM sales.orders sales JOIN sales.items i ON true"),
            2
        );
        let arrays = bq("SELECT 1 FROM `p.d.orders`, orders.items \
             WHERE EXISTS (SELECT 1 FROM orders.tags)");
        assert_eq!(arrays.unwrap().matches("TABLESAMPLE").count(), 1);
        let union = bq("SELECT 1 FROM d.a AS s UNION ALL SELECT 1 FROM s.b");
        assert_eq!(union.unwrap().matches("TABLESAMPLE").count(), 2);
        assert_eq!(
            bq("SELECT 1 FROM d.a AS s, (SELECT * FROM s.b)"),
            Err(NoSample::Source("s.b".into()))
        );
    }

    #[test]
    fn what_cannot_be_sampled_is_refused() {
        assert_eq!(
            bq("SELECT 1 FROM d.t a JOIN d.t b ON a.i = b.i"),
            Err(NoSample::TableTwice("d.t".into()))
        );
        assert_eq!(
            bq("SELECT 1 FROM d.t WHERE i IN (SELECT i FROM d.u)"),
            Err(NoSample::InSubquery)
        );
        assert_eq!(bq("DELETE FROM d.t"), Err(NoSample::NotOneSelect));
        assert_eq!(
            bq("SELECT 1 FROM d.t; SELECT 2"),
            Err(NoSample::NotOneSelect)
        );
        assert_eq!(bq("SELECT 1"), Err(NoSample::NoTable));
        assert!(matches!(
            bq("SELECT 1 FROM my-proj-12.d.t"),
            Err(NoSample::Source(_))
        ));
        assert!(matches!(
            bq("SELECT 1 FROM d.f(3)"),
            Err(NoSample::Source(_))
        ));
        assert!(matches!(
            bq("SELECT 1 FROM d.t FOR SYSTEM_TIME AS OF x"),
            Err(NoSample::Source(_))
        ));
        assert_eq!(
            rewrite(Warehouse::Databricks, "SELECT 1 FROM t", 1),
            Err(NoSample::Engine)
        );
    }
}
