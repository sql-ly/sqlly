//! Parse checks for FalkorDB command lines (feature 1: parse errors), cheap
//! enough to run on every edit: the command's shape (graph key and query
//! present, the query's quote closed), the Cypher's brackets and string
//! literals, and the first `MATCH` pattern through the shared pattern
//! parser.

use sqlly_lang::graph::locate::{parse_falkor_command, parse_first_cypher_match};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FalkorDiagnostic {
    /// Byte range in the line.
    pub start: usize,
    pub end: usize,
    /// Stable key: `missing_graph`, `missing_query`, `unterminated_query`,
    /// `unbalanced_bracket`, `unclosed_bracket`, `unterminated_string`, or
    /// `pattern.<PatternErrorKind::key()>`.
    pub key: String,
    /// The bracket or token involved, when there is one.
    pub detail: Option<String>,
}

/// Commands whose second argument is a Cypher query.
fn takes_query(command: &str) -> bool {
    matches!(
        command,
        "GRAPH.QUERY" | "GRAPH.RO_QUERY" | "GRAPH.EXPLAIN" | "GRAPH.PROFILE"
    )
}

fn takes_graph(command: &str) -> bool {
    takes_query(command)
        || matches!(
            command,
            "GRAPH.DELETE" | "GRAPH.SLOWLOG" | "GRAPH.COPY" | "GRAPH.MEMORY" | "GRAPH.CONSTRAINT"
        )
}

/// Check one line; empty for lines that are not `GRAPH.*` commands.
pub fn check_line(line: &str) -> Vec<FalkorDiagnostic> {
    let Some(cmd) = parse_falkor_command(line) else {
        return Vec::new();
    };
    let lead = line.len() - line.trim_start().len();
    let cmd_span = (lead, lead + cmd.command.len());
    let mut out = Vec::new();
    let diag = |start: usize, end: usize, key: &str, detail: Option<String>| FalkorDiagnostic {
        start,
        end: end.max(start + 1).min(line.len().max(start + 1)),
        key: key.to_string(),
        detail,
    };
    if takes_graph(&cmd.command) && cmd.graph_name.as_ref().is_none_or(|(n, _)| n.is_empty()) {
        out.push(diag(cmd_span.0, cmd_span.1, "missing_graph", None));
        return out;
    }
    if !takes_query(&cmd.command) {
        return out;
    }
    let Some(q) = cmd.query_span else {
        out.push(diag(cmd_span.0, cmd_span.1, "missing_query", None));
        return out;
    };
    let quote = line.as_bytes()[q.start - 1];
    if q.end >= line.len() || line.as_bytes()[q.end] != quote {
        out.push(diag(q.start - 1, q.start, "unterminated_query", None));
    }
    let body = &line[q.start..q.end.min(line.len())];
    out.extend(check_cypher(body).into_iter().map(|mut d| {
        d.start += q.start;
        d.end += q.start;
        d
    }));
    out
}

/// Bracket, string and pattern checks over a Cypher query.
pub fn check_cypher(body: &str) -> Vec<FalkorDiagnostic> {
    let b = body.as_bytes();
    let mut out = Vec::new();
    let mut stack: Vec<(u8, usize)> = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if c == b'/' && b.get(i + 1) == Some(&b'/') {
            i = body[i..].find('\n').map(|p| i + p + 1).unwrap_or(b.len());
            continue;
        }
        if c == b'/' && b.get(i + 1) == Some(&b'*') {
            i = body[i + 2..]
                .find("*/")
                .map(|p| i + p + 4)
                .unwrap_or(b.len());
            continue;
        }
        let escaped_double = c == b'\\' && b.get(i + 1) == Some(&b'"');
        if c == b'\'' || escaped_double {
            let start = i;
            i += if escaped_double { 2 } else { 1 };
            let mut closed = false;
            while i < b.len() {
                if escaped_double && b[i] == b'\\' && b.get(i + 1) == Some(&b'"') {
                    i += 2;
                    closed = true;
                    break;
                }
                if !escaped_double && b[i] == b'\'' {
                    i += 1;
                    closed = true;
                    break;
                }
                i += if b[i] == b'\\' { 2 } else { 1 };
            }
            if !closed {
                out.push(FalkorDiagnostic {
                    start,
                    end: b.len().max(start + 1),
                    key: "unterminated_string".into(),
                    detail: None,
                });
                return out;
            }
            continue;
        }
        if c == b'`' {
            i = body[i + 1..]
                .find('`')
                .map(|p| i + p + 2)
                .unwrap_or(b.len());
            continue;
        }
        match c {
            b'(' | b'[' | b'{' => stack.push((c, i)),
            b')' | b']' | b'}' => {
                let want = match c {
                    b')' => b'(',
                    b']' => b'[',
                    _ => b'{',
                };
                match stack.pop() {
                    Some((open, _)) if open == want => {}
                    _ => {
                        out.push(FalkorDiagnostic {
                            start: i,
                            end: i + 1,
                            key: "unbalanced_bracket".into(),
                            detail: Some(char::from(c).to_string()),
                        });
                        return out;
                    }
                }
            }
            b'\\' => i += 1,
            _ => {}
        }
        i += 1;
    }
    if let Some((open, at)) = stack.last() {
        out.push(FalkorDiagnostic {
            start: *at,
            end: at + 1,
            key: "unclosed_bracket".into(),
            detail: Some(char::from(*open).to_string()),
        });
        return out;
    }
    if let Some((base, parse)) = parse_first_cypher_match(body) {
        for e in parse.errors.iter().take(1) {
            out.push(FalkorDiagnostic {
                start: base + e.span.start,
                end: (base + e.span.end)
                    .max(base + e.span.start + 1)
                    .min(b.len().max(1)),
                key: format!("pattern.{}", e.kind.key()),
                detail: None,
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(line: &str) -> Vec<String> {
        check_line(line).into_iter().map(|d| d.key).collect()
    }

    #[test]
    fn clean_lines_have_no_diagnostics() {
        for line in [
            r#"GRAPH.QUERY social "MATCH (a:Person)-[:KNOWS]->(b) RETURN a, b""#,
            r#"GRAPH.RO_QUERY social "MATCH (n {name: 'Al)ice'}) RETURN n" --compact"#,
            r#"GRAPH.QUERY social "CREATE (:P {s: \"x(\"})""#,
            "GRAPH.LIST",
            "GRAPH.DELETE social",
            "GET key",
            "",
        ] {
            assert!(keys(line).is_empty(), "{line}: {:?}", check_line(line));
        }
    }

    #[test]
    fn shape_errors() {
        assert_eq!(keys("GRAPH.QUERY"), ["missing_graph"]);
        assert_eq!(keys("GRAPH.DELETE"), ["missing_graph"]);
        assert_eq!(keys("GRAPH.QUERY social"), ["missing_query"]);
        assert_eq!(
            keys(r#"GRAPH.QUERY social "MATCH (n) RETURN n"#),
            ["unterminated_query"]
        );
    }

    #[test]
    fn cypher_errors_point_at_the_problem() {
        let line = r#"GRAPH.QUERY social "MATCH (a:Person RETURN a""#;
        let d = check_line(line);
        assert_eq!(d[0].key, "unclosed_bracket");
        assert_eq!(&line[d[0].start..d[0].end], "(");
        let line = r#"GRAPH.QUERY social "MATCH (a)) RETURN a""#;
        let d = check_line(line);
        assert_eq!(d[0].key, "unbalanced_bracket");
        assert_eq!(&line[d[0].start..d[0].end], ")");
        assert_eq!(
            keys(r#"GRAPH.QUERY social "MATCH (a {n: 'x}) RETURN a""#),
            ["unterminated_string"]
        );
        let d = check_line(r#"GRAPH.QUERY social "MATCH (a)-[:R]-<(b) RETURN a""#);
        assert!(d.iter().all(|d| d.key.starts_with("pattern.")), "{d:?}");
    }

    #[test]
    fn never_panics() {
        let line = r#"GRAPH.QUERY "g" "MATCH (a:P {n: 'x\"'})-[:R*1..3]->(b) /* c"#;
        for i in 0..=line.len() {
            if line.is_char_boundary(i) {
                for d in check_line(&line[..i]) {
                    assert!(d.start <= d.end);
                }
            }
        }
    }
}
