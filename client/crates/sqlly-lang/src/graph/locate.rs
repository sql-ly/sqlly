//! Find graph contexts inside ordinary statement text: SQL/PGQ
//! `GRAPH_TABLE(g MATCH … COLUMNS (…))`, Apache AGE
//! `cypher('g', $$ … $$)`, SQL Server `MATCH(…)` in a WHERE clause, and
//! FalkorDB `GRAPH.QUERY g "…"` command lines.
//!
//! Every locator skips string literals, quoted identifiers, comments and
//! PostgreSQL dollar quotes (except where the dollar-quoted body *is* the
//! graph text), returns absolute byte spans, and never panics on
//! unbalanced input (an unclosed call runs to the end of the text).
//!
//! Pattern spans inside the returned [`PatternParse`] are relative to
//! `pattern_span.start`; add it to map back to the statement.

use super::pattern::{
    PatternParse, Span, parse_cypher_pattern, parse_pgq_pattern, parse_sqlserver_match,
};

/// One `GRAPH_TABLE ( … )` call.
#[derive(Debug, Clone)]
pub struct GraphTableCall {
    /// From `GRAPH_TABLE` to the closing paren (inclusive).
    pub span: Span,
    /// Between the parens.
    pub body_span: Span,
    /// The graph name as written (possibly `schema.graph`, quotes kept).
    pub graph_name: Option<(String, Span)>,
    /// The `MATCH` keyword.
    pub match_span: Option<Span>,
    /// The pattern text after `MATCH` up to `COLUMNS`/the closing paren.
    pub pattern_span: Span,
    pub pattern: PatternParse,
    /// Inside `COLUMNS ( … )`.
    pub columns_span: Option<Span>,
    pub closed: bool,
}

/// One AGE `cypher('graph', $tag$ … $tag$ [, params])` call.
#[derive(Debug, Clone)]
pub struct AgeCypherCall {
    pub span: Span,
    pub graph_name: Option<(String, Span)>,
    /// The Cypher query inside the dollar quotes.
    pub query_span: Span,
}

/// One SQL Server `MATCH ( … )` predicate.
#[derive(Debug, Clone)]
pub struct SqlServerMatchCall {
    pub span: Span,
    pub body_span: Span,
    pub closed: bool,
}

/// One FalkorDB `GRAPH.<CMD> key "query"` command.
#[derive(Debug, Clone)]
pub struct FalkorCommand {
    pub command: String,
    pub graph_name: Option<(String, Span)>,
    /// Inside the quotes of the query argument.
    pub query_span: Option<Span>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scan {
    Code,
    Skip,
}

/// Mark every byte as code or skipped (literal/comment). Dollar-quoted
/// bodies are skipped too; callers that want them look for them directly.
fn classify(text: &str) -> Vec<Scan> {
    let b = text.as_bytes();
    let n = b.len();
    let mut out = vec![Scan::Code; n];
    let mut i = 0;
    while i < n {
        let start = i;
        let end = match b[i] {
            b'\'' | b'"' => {
                let q = b[i];
                let mut j = i + 1;
                loop {
                    if j >= n {
                        break n;
                    }
                    if b[j] == q {
                        if b.get(j + 1) == Some(&q) {
                            j += 2;
                            continue;
                        }
                        break j + 1;
                    }
                    j += 1;
                }
            }
            b'-' if b.get(i + 1) == Some(&b'-') => {
                let mut j = i;
                while j < n && b[j] != b'\n' {
                    j += 1;
                }
                j
            }
            b'/' if b.get(i + 1) == Some(&b'*') => match text[i + 2..].find("*/") {
                Some(k) => i + 2 + k + 2,
                None => n,
            },
            b'$' => match dollar_tag(b, i) {
                Some(tag_len) => {
                    let tag = &text[i..i + tag_len];
                    match text[i + tag_len..].find(tag) {
                        Some(k) => i + tag_len + k + tag_len,
                        None => n,
                    }
                }
                None => i + 1,
            },
            _ => i + 1,
        };
        if end > start + 1 || matches!(b[start], b'\'' | b'"') {
            for s in out.iter_mut().take(end.min(n)).skip(start) {
                *s = Scan::Skip;
            }
        }
        i = end.max(start + 1);
    }
    out
}

/// Length of a `$tag$` opener at `i`, if any.
fn dollar_tag(b: &[u8], i: usize) -> Option<usize> {
    let mut j = i + 1;
    while j < b.len() && (b[j].is_ascii_alphanumeric() || b[j] == b'_') {
        if j == i + 1 && b[j].is_ascii_digit() {
            return None; // `$1` parameter
        }
        j += 1;
    }
    (b.get(j) == Some(&b'$')).then_some(j + 1 - i)
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$' || b == b'#' || b >= 0x80
}

/// Offsets of `word` (case-insensitive, whole word, in code) followed by
/// optional whitespace and `(`. Returns (word start, paren offset).
fn find_calls(text: &str, scan: &[Scan], word: &str) -> Vec<(usize, usize)> {
    let b = text.as_bytes();
    let w = word.len();
    let mut out = Vec::new();
    let mut i = 0;
    while i + w <= b.len() {
        let hit = scan[i] == Scan::Code
            && b[i..i + w].eq_ignore_ascii_case(word.as_bytes())
            && (i == 0 || !is_word_byte(b[i - 1]))
            && b.get(i + w).is_none_or(|c| !is_word_byte(*c));
        if hit {
            let mut j = i + w;
            while j < b.len() && b[j].is_ascii_whitespace() {
                j += 1;
            }
            if b.get(j) == Some(&b'(') && scan[j] == Scan::Code {
                out.push((i, j));
                i = j + 1;
                continue;
            }
        }
        i += 1;
    }
    out
}

/// Offset of the paren matching the `(` at `open`, or `None` if unclosed.
fn matching_paren(text: &str, scan: &[Scan], open: usize) -> Option<usize> {
    let b = text.as_bytes();
    let mut depth = 0i64;
    for i in open..b.len() {
        if scan[i] != Scan::Code {
            continue;
        }
        match b[i] {
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}

fn skip_ws(b: &[u8], mut i: usize, end: usize) -> usize {
    while i < end && b[i].is_ascii_whitespace() {
        i += 1;
    }
    i
}

/// A (possibly dotted, possibly quoted) name starting at `i`.
fn read_name(text: &str, i: usize, end: usize) -> Option<(String, Span)> {
    let b = text.as_bytes();
    let mut j = i;
    loop {
        if j >= end {
            break;
        }
        if b[j] == b'"' || b[j] == b'`' || b[j] == b'[' {
            let close = if b[j] == b'[' { b']' } else { b[j] };
            j += 1;
            while j < end && b[j] != close {
                j += 1;
            }
            j = (j + 1).min(end);
        } else if is_word_byte(b[j]) {
            while j < end && is_word_byte(b[j]) {
                j += 1;
            }
        } else {
            break;
        }
        if j < end && b[j] == b'.' {
            j += 1;
            continue;
        }
        break;
    }
    (j > i).then(|| (text[i..j].to_string(), Span::new(i, j)))
}

/// Every `GRAPH_TABLE(…)` call in `sql`.
pub fn find_graph_table_calls(sql: &str) -> Vec<GraphTableCall> {
    let scan = classify(sql);
    let b = sql.as_bytes();
    find_calls(sql, &scan, "graph_table")
        .into_iter()
        .map(|(start, open)| {
            let close = matching_paren(sql, &scan, open);
            let body_end = close.unwrap_or(sql.len());
            let body_span = Span::new(open + 1, body_end);
            let i = skip_ws(b, open + 1, body_end);
            let graph_name = read_name(sql, i, body_end);
            let mut k = skip_ws(b, graph_name.as_ref().map_or(i, |g| g.1.end), body_end);
            let match_span = if body_end >= k + 5
                && sql
                    .get(k..k + 5)
                    .is_some_and(|w| w.eq_ignore_ascii_case("match"))
                && b.get(k + 5).is_none_or(|c| !is_word_byte(*c))
            {
                let s = Span::new(k, k + 5);
                k += 5;
                Some(s)
            } else {
                None
            };
            let pattern_text = &sql[k..body_end];
            let pattern = parse_pgq_pattern(pattern_text);
            let pattern_end = k + pattern.end;
            let pattern_span = Span::new(k, pattern_end);
            let columns_span = find_calls(&sql[..body_end], &scan[..body_end], "columns")
                .into_iter()
                .find(|(s, _)| *s >= pattern_end)
                .map(|(_, p)| {
                    let c =
                        matching_paren(&sql[..body_end], &scan[..body_end], p).unwrap_or(body_end);
                    Span::new(p + 1, c)
                });
            GraphTableCall {
                span: Span::new(start, close.map_or(sql.len(), |c| c + 1)),
                body_span,
                graph_name,
                match_span,
                pattern_span,
                pattern,
                columns_span,
                closed: close.is_some(),
            }
        })
        .collect()
}

/// Every AGE `cypher('graph', $$ … $$)` call in `sql`.
pub fn find_age_cypher_calls(sql: &str) -> Vec<AgeCypherCall> {
    let scan = classify(sql);
    let b = sql.as_bytes();
    find_calls(sql, &scan, "cypher")
        .into_iter()
        .map(|(start, open)| {
            let close = matching_paren(sql, &scan, open);
            let end = close.unwrap_or(sql.len());
            let mut i = skip_ws(b, open + 1, end);
            let mut graph_name = None;
            if b.get(i) == Some(&b'\'') {
                let name_start = i + 1;
                let mut j = name_start;
                while j < end && b[j] != b'\'' {
                    j += 1;
                }
                graph_name = Some((
                    sql[name_start..j.min(end)].to_string(),
                    Span::new(name_start, j.min(end)),
                ));
                i = skip_ws(b, (j + 1).min(end), end);
                if b.get(i) == Some(&b',') {
                    i = skip_ws(b, i + 1, end);
                }
            }
            let query_span = match dollar_tag(b, i) {
                Some(tag_len) => {
                    let tag = &sql[i..i + tag_len];
                    let body = i + tag_len;
                    let body_end = sql[body..end.max(body)].find(tag).map_or(end, |k| body + k);
                    Span::new(body, body_end)
                }
                None => Span::new(i, i),
            };
            AgeCypherCall {
                span: Span::new(start, close.map_or(sql.len(), |c| c + 1)),
                graph_name,
                query_span,
            }
        })
        .collect()
}

/// Every SQL Server `MATCH(…)` predicate in `sql`.
pub fn find_sqlserver_match_calls(sql: &str) -> Vec<SqlServerMatchCall> {
    let scan = classify(sql);
    find_calls(sql, &scan, "match")
        .into_iter()
        .map(|(start, open)| {
            let close = matching_paren(sql, &scan, open);
            SqlServerMatchCall {
                span: Span::new(start, close.map_or(sql.len(), |c| c + 1)),
                body_span: Span::new(open + 1, close.unwrap_or(sql.len())),
                closed: close.is_some(),
            }
        })
        .collect()
}

/// Parse one FalkorDB command line (`GRAPH.QUERY social "MATCH …"`).
/// Returns `None` when the line is not a `GRAPH.*` command.
pub fn parse_falkor_command(line: &str) -> Option<FalkorCommand> {
    let b = line.as_bytes();
    let start = skip_ws(b, 0, b.len());
    let cmd_end = (start..b.len())
        .find(|&i| b[i].is_ascii_whitespace())
        .unwrap_or(b.len());
    let command = &line[start..cmd_end];
    if !super::keywords::is_falkordb_command(command) {
        return None;
    }
    let i = skip_ws(b, cmd_end, b.len());
    let graph_name = if i < b.len() {
        let (s, e) = if b[i] == b'"' || b[i] == b'\'' {
            let q = b[i];
            let e = (i + 1..b.len()).find(|&j| b[j] == q).unwrap_or(b.len());
            (i + 1, e)
        } else {
            let e = (i..b.len())
                .find(|&j| b[j].is_ascii_whitespace())
                .unwrap_or(b.len());
            (i, e)
        };
        Some((line[s..e].to_string(), Span::new(s, e)))
    } else {
        None
    };
    let after = graph_name
        .as_ref()
        .map(|(_, s)| {
            if s.end < b.len() && (b[s.end] == b'"' || b[s.end] == b'\'') {
                s.end + 1
            } else {
                s.end
            }
        })
        .unwrap_or(i);
    let q = skip_ws(b, after, b.len());
    let query_span = (q < b.len() && (b[q] == b'"' || b[q] == b'\'')).then(|| {
        let quote = b[q];
        let mut j = q + 1;
        while j < b.len() {
            if b[j] == b'\\' {
                j += 2;
                continue;
            }
            if b[j] == quote {
                break;
            }
            j += 1;
        }
        Span::new(q + 1, j.min(b.len()))
    });
    Some(FalkorCommand {
        command: command.to_ascii_uppercase(),
        graph_name,
        query_span,
    })
}

/// Parse the pattern of a Cypher query body (text after the first `MATCH`),
/// returning the parse and the absolute offset its spans are relative to.
pub fn parse_first_cypher_match(query: &str) -> Option<(usize, PatternParse)> {
    let scan = classify(query);
    let b = query.as_bytes();
    let mut i = 0;
    while i + 5 <= b.len() {
        if scan[i] == Scan::Code
            && b[i..i + 5].eq_ignore_ascii_case(b"match")
            && (i == 0 || !is_word_byte(b[i - 1]))
            && b.get(i + 5).is_none_or(|c| !is_word_byte(*c))
        {
            let base = i + 5;
            return Some((base, parse_cypher_pattern(&query[base..])));
        }
        i += 1;
    }
    None
}

/// Parse a SQL Server `MATCH(…)` call found by
/// [`find_sqlserver_match_calls`] with the statement's alias map.
pub fn parse_sqlserver_call(
    sql: &str,
    call: &SqlServerMatchCall,
    aliases: &[(&str, &str)],
) -> PatternParse {
    parse_sqlserver_match(call.body_span.slice(sql), aliases)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn graph_table_call_parts() {
        let sql = "SELECT * FROM GRAPH_TABLE ( social\n  MATCH (a IS Person)-[e IS Knows]->(b)\n  WHERE a.id < b.id\n  COLUMNS (a.name AS a_name, b.name AS b_name)\n) AS g WHERE x = 'GRAPH_TABLE(no)'";
        let calls = find_graph_table_calls(sql);
        assert_eq!(calls.len(), 1, "string literal must not match");
        let c = &calls[0];
        assert!(c.closed);
        assert_eq!(c.graph_name.as_ref().unwrap().0, "social");
        assert_eq!(c.match_span.unwrap().slice(sql), "MATCH");
        assert!(c.pattern.is_ok(), "{:?}", c.pattern.errors);
        assert_eq!(c.pattern.pattern.vertices().len(), 2);
        assert_eq!(
            c.columns_span.unwrap().slice(sql),
            "a.name AS a_name, b.name AS b_name"
        );
        assert!(
            c.pattern_span
                .slice(sql)
                .trim_end()
                .ends_with("a.id < b.id")
        );
        // Relative spans map back by adding pattern_span.start.
        let v = c.pattern.pattern.vertices()[0];
        assert_eq!(
            v.span.shifted(c.pattern_span.start).slice(sql),
            "(a IS Person)"
        );
    }

    #[test]
    fn unclosed_graph_table_runs_to_end() {
        let sql = "select * from graph_table(g match (a is ";
        let calls = find_graph_table_calls(sql);
        assert_eq!(calls.len(), 1);
        assert!(!calls[0].closed);
        assert_eq!(calls[0].span.end, sql.len());
    }

    #[test]
    fn age_cypher_call() {
        let sql = "SELECT * FROM cypher('social', $$ MATCH (a:Person)-[:KNOWS]->(b) RETURN b $$) AS (b agtype);";
        let calls = find_age_cypher_calls(sql);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].graph_name.as_ref().unwrap().0, "social");
        let q = calls[0].query_span.slice(sql);
        assert_eq!(q.trim(), "MATCH (a:Person)-[:KNOWS]->(b) RETURN b");
        let (base, parse) = parse_first_cypher_match(q).unwrap();
        assert!(parse.is_ok());
        assert_eq!(&q[base + parse.end..], "RETURN b ");
        let tagged = "select * from cypher('g', $q$ MATCH (n) RETURN n $q$) as (n agtype)";
        let c = &find_age_cypher_calls(tagged)[0];
        assert_eq!(c.query_span.slice(tagged).trim(), "MATCH (n) RETURN n");
    }

    #[test]
    fn sqlserver_match_call() {
        let sql = "SELECT p2.name FROM Person p1, friendOf f, Person p2 WHERE MATCH(p1-(f)->p2) AND p1.name = 'match(x)'";
        let calls = find_sqlserver_match_calls(sql);
        assert_eq!(calls.len(), 1);
        let parse = parse_sqlserver_call(
            sql,
            &calls[0],
            &[("p1", "Person"), ("f", "friendOf"), ("p2", "Person")],
        );
        assert!(parse.is_ok(), "{:?}", parse.errors);
    }

    #[test]
    fn falkor_command_line() {
        let c =
            parse_falkor_command(r#"GRAPH.QUERY social "MATCH (a:Person) RETURN a.name""#).unwrap();
        assert_eq!(c.command, "GRAPH.QUERY");
        assert_eq!(c.graph_name.unwrap().0, "social");
        let line = r#"GRAPH.QUERY social "MATCH (a:Person) RETURN a.name""#;
        assert_eq!(
            c.query_span.unwrap().slice(line),
            "MATCH (a:Person) RETURN a.name"
        );
        assert!(parse_falkor_command("GET key").is_none());
        assert!(parse_falkor_command("graph.list").is_some());
        assert!(parse_falkor_command("").is_none());
    }

    #[test]
    fn locators_survive_garbage() {
        for s in [
            "graph_table(",
            "GRAPH_TABLE((((",
            "cypher('",
            "cypher('g', $$",
            "match(",
            "'unterminated graph_table(",
            "/* graph_table( ",
            "$$ graph_table( $$ graph_table(g match (a))",
            "é graph_table(é match (é))",
        ] {
            let _ = find_graph_table_calls(s);
            let _ = find_age_cypher_calls(s);
            let _ = find_sqlserver_match_calls(s);
            let _ = parse_falkor_command(s);
        }
        assert_eq!(
            find_graph_table_calls("$$ graph_table( $$ graph_table(g match (a))").len(),
            1
        );
    }
}
