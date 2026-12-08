//! A small, allocation-light Cypher lexer for FalkorDB command lines
//! (feature 1: highlighting inside `GRAPH.QUERY g "…"`).
//!
//! It classifies words the way a reader sees them — keywords, functions and
//! procedures, node labels, relationship types, variables, properties,
//! parameters, literals, comments — tracking just enough bracket state to
//! tell a label (`(a:Person)`) from a relationship type (`[:KNOWS]`) from a
//! map key (`{name: 'x'}`). It never fails: unterminated strings and
//! comments run to the end of the text.
//!
//! The query argument sits inside a Redis double-quoted string, so `\"` and
//! `\\` escapes are skipped as one unit wherever they appear.

use sqlly_lang::graph::GraphDialect;
use sqlly_lang::graph::keywords::is_graph_keyword;
use sqlly_lang::graph::locate::parse_falkor_command;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CypherTokenKind {
    /// The `GRAPH.*` command name.
    Command,
    /// The graph key argument.
    GraphName,
    Keyword,
    /// Function calls and procedures (`count(`, `db.labels`).
    Function,
    /// A node label after `:` inside `( … )`.
    Label,
    /// A relationship type after `:` (or `|`) inside `[ … ]`.
    RelType,
    Variable,
    /// A property after `.`, or a key in a `{ … }` map.
    Property,
    /// `$name`.
    Parameter,
    String,
    Number,
    /// `true`, `false`, `null`.
    Constant,
    Comment,
    /// Trailing command options (`--compact`, `TIMEOUT`).
    Option,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CypherToken {
    pub start: usize,
    pub end: usize,
    pub kind: CypherTokenKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Bracket {
    Paren,
    Square,
    Brace,
}

fn is_word_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b >= 0x80
}

fn is_word(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b >= 0x80
}

/// Next index after a backslash escape at `i` (or `i + 1`). Always a char
/// boundary: an escaped multi-byte character (`\é`) is skipped whole, so
/// later slicing never lands inside it.
fn skip_escape(b: &[u8], i: usize) -> usize {
    let mut j = if b[i] == b'\\' && i + 1 < b.len() {
        i + 2
    } else {
        i + 1
    };
    while j < b.len() && (b[j] & 0xC0) == 0x80 {
        j += 1;
    }
    j
}

/// Lex Cypher text; token offsets are relative to `text`.
pub fn cypher_tokens(text: &str) -> Vec<CypherToken> {
    let b = text.as_bytes();
    let mut out: Vec<CypherToken> = Vec::new();
    let mut stack: Vec<Bracket> = Vec::new();
    // After `:` or `|` in a pattern: the next word names a label/type.
    let mut expect_label = false;
    // After `.`: the next word is a property (or a procedure segment).
    let mut after_dot = false;
    let mut i = 0;
    let push = |out: &mut Vec<CypherToken>, start: usize, end: usize, kind: CypherTokenKind| {
        if end > start {
            out.push(CypherToken { start, end, kind });
        }
    };
    while i < b.len() {
        let c = b[i];
        // Comments.
        if c == b'/' && b.get(i + 1) == Some(&b'/') {
            let end = (i..b.len()).find(|&j| b[j] == b'\n').unwrap_or(b.len());
            push(&mut out, i, end, CypherTokenKind::Comment);
            i = end;
            continue;
        }
        if c == b'/' && b.get(i + 1) == Some(&b'*') {
            let end = text[i + 2..]
                .find("*/")
                .map(|p| i + 2 + p + 2)
                .unwrap_or(b.len());
            push(&mut out, i, end, CypherTokenKind::Comment);
            i = end;
            continue;
        }
        // Strings: '…', and "…" written as \"…\" inside the Redis argument.
        if c == b'\'' || (c == b'\\' && b.get(i + 1) == Some(&b'"')) || c == b'"' {
            let escaped_double = c == b'\\';
            let start = i;
            i += if escaped_double { 2 } else { 1 };
            while i < b.len() {
                if escaped_double && b[i] == b'\\' && b.get(i + 1) == Some(&b'"') {
                    i += 2;
                    break;
                }
                if !escaped_double && b[i] == c {
                    i += 1;
                    break;
                }
                i = skip_escape(b, i);
            }
            push(&mut out, start, i.min(b.len()), CypherTokenKind::String);
            i = i.min(b.len());
            expect_label = false;
            after_dot = false;
            continue;
        }
        if c == b'\\' {
            i = skip_escape(b, i);
            continue;
        }
        // Backticked names.
        if c == b'`' {
            let start = i;
            i += 1;
            while i < b.len() && b[i] != b'`' {
                i += 1;
            }
            i = (i + 1).min(b.len());
            let kind = word_kind(text, b, start, i, &stack, expect_label, after_dot);
            push(&mut out, start, i, kind);
            expect_label = false;
            after_dot = false;
            continue;
        }
        if c == b'$' {
            let start = i;
            i += 1;
            while i < b.len() && is_word(b[i]) {
                i += 1;
            }
            push(&mut out, start, i, CypherTokenKind::Parameter);
            continue;
        }
        if c.is_ascii_digit() {
            let start = i;
            while i < b.len()
                && (b[i].is_ascii_alphanumeric()
                    || (b[i] == b'.' && b.get(i + 1).is_some_and(u8::is_ascii_digit)))
            {
                i += 1;
            }
            push(&mut out, start, i, CypherTokenKind::Number);
            continue;
        }
        if is_word_start(c) {
            let start = i;
            while i < b.len() && is_word(b[i]) {
                i += 1;
            }
            let kind = word_kind(text, b, start, i, &stack, expect_label, after_dot);
            push(&mut out, start, i, kind);
            expect_label = false;
            after_dot = false;
            continue;
        }
        match c {
            b'(' => stack.push(Bracket::Paren),
            b'[' => stack.push(Bracket::Square),
            b'{' => stack.push(Bracket::Brace),
            b')' | b']' | b'}' => {
                stack.pop();
            }
            _ => {}
        }
        if !c.is_ascii_whitespace() {
            // Whitespace keeps a pending `:` (`(a: Person)`).
            let in_pattern = matches!(stack.last(), Some(Bracket::Paren | Bracket::Square));
            expect_label = in_pattern && (c == b':' || (c == b'|' && expect_label_context(&out)));
            after_dot = c == b'.' && b.get(i + 1) != Some(&b'.');
        }
        i += 1;
    }
    out
}

/// `|` continues a label/type list when the previous token was one.
fn expect_label_context(out: &[CypherToken]) -> bool {
    out.last()
        .is_some_and(|t| matches!(t.kind, CypherTokenKind::Label | CypherTokenKind::RelType))
}

fn word_kind(
    text: &str,
    b: &[u8],
    start: usize,
    end: usize,
    stack: &[Bracket],
    expect_label: bool,
    after_dot: bool,
) -> CypherTokenKind {
    let word = &text[start..end];
    let next = b[end..].iter().copied().find(|c| !c.is_ascii_whitespace());
    if expect_label {
        // `:` in a map is a key separator, handled below; in a pattern the
        // bracket says which kind of name it is.
        match stack.last() {
            Some(Bracket::Square) => return CypherTokenKind::RelType,
            Some(Bracket::Paren) => return CypherTokenKind::Label,
            _ => {}
        }
    }
    if after_dot {
        // `db.labels(` / `db.idx.fulltext.queryNodes(` are procedures.
        return if b.get(end) == Some(&b'(') || procedure_prefix(text, start) {
            CypherTokenKind::Function
        } else {
            CypherTokenKind::Property
        };
    }
    if b.get(end) == Some(&b'(') {
        return CypherTokenKind::Function;
    }
    if next == Some(b'.') && word.eq_ignore_ascii_case("db") {
        return CypherTokenKind::Function;
    }
    if matches!(stack.last(), Some(Bracket::Brace)) && next == Some(b':') {
        return CypherTokenKind::Property;
    }
    if word.eq_ignore_ascii_case("true")
        || word.eq_ignore_ascii_case("false")
        || word.eq_ignore_ascii_case("null")
    {
        return CypherTokenKind::Constant;
    }
    if !word.starts_with('`') && is_graph_keyword(word, GraphDialect::FalkorDb) {
        return CypherTokenKind::Keyword;
    }
    CypherTokenKind::Variable
}

/// True when the dotted chain this word ends starts with `db.`.
fn procedure_prefix(text: &str, start: usize) -> bool {
    let b = text.as_bytes();
    let mut j = start;
    while j > 0 && (is_word(b[j - 1]) || b[j - 1] == b'.') {
        j -= 1;
    }
    text[j..start].to_ascii_lowercase().starts_with("db.")
}

/// Tokens for one editor line holding a `GRAPH.*` command; `None` when the
/// line is not one (so the caller keeps its normal highlighting). Offsets
/// are relative to `line`.
pub fn falkor_line_tokens(line: &str) -> Option<Vec<CypherToken>> {
    let cmd = parse_falkor_command(line)?;
    let lead = line.len() - line.trim_start().len();
    let mut out = vec![CypherToken {
        start: lead,
        end: lead + cmd.command.len(),
        kind: CypherTokenKind::Command,
    }];
    let mut tail_from = lead + cmd.command.len();
    if let Some((_, span)) = &cmd.graph_name {
        out.push(CypherToken {
            start: span.start,
            end: span.end,
            kind: CypherTokenKind::GraphName,
        });
        tail_from = span.end;
    }
    if let Some(q) = cmd.query_span {
        let body = &line[q.start..q.end];
        // The quotes themselves read as the string they delimit.
        out.push(CypherToken {
            start: q.start - 1,
            end: q.start,
            kind: CypherTokenKind::String,
        });
        out.extend(cypher_tokens(body).into_iter().map(|t| CypherToken {
            start: t.start + q.start,
            end: t.end + q.start,
            kind: t.kind,
        }));
        if q.end < line.len() {
            out.push(CypherToken {
                start: q.end,
                end: q.end + 1,
                kind: CypherTokenKind::String,
            });
            tail_from = q.end + 1;
        } else {
            tail_from = line.len();
        }
    }
    // Trailing options: `--compact`, `TIMEOUT 500`, `--version 3`.
    let b = line.as_bytes();
    let mut i = tail_from.min(b.len());
    while i < b.len() {
        if b[i].is_ascii_whitespace() {
            i += 1;
            continue;
        }
        let start = i;
        while i < b.len() && !b[i].is_ascii_whitespace() {
            i += 1;
        }
        let word = &line[start..i];
        let kind = if word.bytes().all(|c| c.is_ascii_digit()) {
            CypherTokenKind::Number
        } else {
            CypherTokenKind::Option
        };
        out.push(CypherToken {
            start,
            end: i,
            kind,
        });
    }
    out.sort_by_key(|t| (t.start, t.end));
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use CypherTokenKind as K;

    fn kinds(text: &str) -> Vec<(&str, K)> {
        cypher_tokens(text)
            .into_iter()
            .map(|t| (&text[t.start..t.end], t.kind))
            .collect()
    }

    #[test]
    fn labels_types_properties_and_keywords() {
        let k = kinds("MATCH (a:Person)-[e:KNOWS|WORKS_AT]->(b) WHERE a.age > 30 RETURN b.name");
        assert!(k.contains(&("MATCH", K::Keyword)));
        assert!(k.contains(&("Person", K::Label)));
        assert!(k.contains(&("KNOWS", K::RelType)));
        assert!(k.contains(&("WORKS_AT", K::RelType)));
        assert!(k.contains(&("age", K::Property)));
        assert!(k.contains(&("name", K::Property)));
        assert!(k.contains(&("30", K::Number)));
        assert!(k.contains(&("a", K::Variable)));
        assert!(k.contains(&("RETURN", K::Keyword)));
    }

    #[test]
    fn maps_strings_params_and_procedures() {
        let k = kinds(
            "CREATE (:Person:Admin {name: 'Al\\'ice', since: $year}) // note\nCALL db.labels() RETURN count(*), null",
        );
        assert!(k.contains(&("Person", K::Label)));
        assert!(k.contains(&("Admin", K::Label)));
        assert!(k.contains(&("name", K::Property)));
        assert!(k.contains(&("since", K::Property)));
        assert!(k.contains(&("'Al\\'ice'", K::String)));
        assert!(k.contains(&("$year", K::Parameter)));
        assert!(k.contains(&("// note", K::Comment)));
        assert!(k.contains(&("db", K::Function)));
        assert!(k.contains(&("labels", K::Function)));
        assert!(k.contains(&("count", K::Function)));
        assert!(k.contains(&("null", K::Constant)));
    }

    #[test]
    fn escaped_double_quotes_and_backticks() {
        let k = kinds(r#"MATCH (n:`My Label` {name: \"Bob\"}) RETURN n"#);
        assert!(k.contains(&("`My Label`", K::Label)));
        assert!(k.contains(&(r#"\"Bob\""#, K::String)));
    }

    #[test]
    fn command_line_tokens() {
        let line = r#"  GRAPH.RO_QUERY social "MATCH (a:Person) RETURN a" --compact TIMEOUT 500"#;
        let toks = falkor_line_tokens(line).unwrap();
        let get = |k: K| {
            toks.iter()
                .filter(|t| t.kind == k)
                .map(|t| &line[t.start..t.end])
                .collect::<Vec<_>>()
        };
        assert_eq!(get(K::Command), vec!["GRAPH.RO_QUERY"]);
        assert_eq!(get(K::GraphName), vec!["social"]);
        assert_eq!(get(K::Label), vec!["Person"]);
        assert_eq!(get(K::Option), vec!["--compact", "TIMEOUT"]);
        assert_eq!(get(K::Number), vec!["500"]);
        assert_eq!(get(K::String), vec!["\"", "\""]);
        assert!(falkor_line_tokens("GET key").is_none());
        // Tokens are ordered and never overlap.
        for w in toks.windows(2) {
            assert!(w[0].end <= w[1].start);
        }
    }

    #[test]
    fn never_panics_on_prefixes() {
        let line = r#"GRAPH.QUERY "g x" "MATCH (a:P {n: 'x\"'})-[:R*1..3]->(b) /* c"#;
        for i in 0..=line.len() {
            if line.is_char_boundary(i) {
                let _ = falkor_line_tokens(&line[..i]);
                let toks = cypher_tokens(&line[..i]);
                for t in toks {
                    assert!(t.start < t.end && t.end <= i);
                }
            }
        }
        let _ = cypher_tokens("ü(:é)-[:ß]");
    }

    #[test]
    fn escaped_multibyte_char_is_skipped_whole() {
        // `\é` once left the lexer inside `é`, and the next word sliced
        // the line mid-character (a panic on the render path).
        for text in ["RETURN \\é", "MATCH (a:P\\日本n) RETURN a", "x \\😀y"] {
            for t in cypher_tokens(text) {
                assert!(text.is_char_boundary(t.start) && text.is_char_boundary(t.end));
            }
        }
        let line = r#"GRAPH.QUERY g "MATCH (a:Person\日本n) RETURN a""#;
        assert!(falkor_line_tokens(line).is_some());
    }
}
