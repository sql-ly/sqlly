//! Cypher highlighting inside AGE `cypher('g', $$ … $$)` bodies (feature 1).
//!
//! The SQL highlighter paints a dollar-quoted body as one string. This
//! module supplies what the editor needs to paint it as Cypher instead:
//!
//! - [`cypher_line_tokens`]: classify one line of Cypher (the editor shapes
//!   a line at a time). Keywords come from the shared graph keyword overlay
//!   (`sqlly_lang::graph::keywords`), so they match completion and the
//!   formatter.
//! - [`find_cypher_body_open`]: where on a SQL line a `cypher(…, $tag$`
//!   body opens, so the editor can switch into Cypher mode and carry the
//!   dollar tag across lines.
//!
//! Single pass, no allocation beyond the token vector; the editor calls it
//! per visible line.

use sqlly_lang::graph::GraphDialect;
use sqlly_lang::graph::keywords::is_graph_keyword;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CypherTokenKind {
    Keyword,
    Function,
    /// A label or relationship type after `:` (`(n:Person)`, `[:KNOWS]`).
    Label,
    /// `true`, `false`, `null`.
    Constant,
    String,
    Number,
    Comment,
    /// `$name` parameters.
    Parameter,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CypherToken {
    pub start: usize,
    pub end: usize,
    pub kind: CypherTokenKind,
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b >= 0x80
}

fn is_ident(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b >= 0x80
}

/// Classify one line of Cypher. Offsets are byte offsets into `line`, on
/// char boundaries. Unterminated strings and block comments run to the end
/// of the line.
pub fn cypher_line_tokens(line: &str) -> Vec<CypherToken> {
    let b = line.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    // The last significant byte, to tell `:Label` from `a ? b : c` and a
    // map key `{name: …}`.
    let mut prev: Option<u8> = None;
    let push = |start: usize, end: usize, kind: CypherTokenKind, out: &mut Vec<CypherToken>| {
        out.push(CypherToken { start, end, kind });
    };
    while i < b.len() {
        let c = b[i];
        match c {
            b' ' | b'\t' | b'\r' | b'\n' => {
                i += 1;
                continue;
            }
            b'/' if b.get(i + 1) == Some(&b'/') => {
                push(i, b.len(), CypherTokenKind::Comment, &mut out);
                break;
            }
            b'/' if b.get(i + 1) == Some(&b'*') => {
                let end = line[i + 2..].find("*/").map_or(b.len(), |p| i + 2 + p + 2);
                push(i, end, CypherTokenKind::Comment, &mut out);
                i = end;
                continue;
            }
            b'\'' | b'"' => {
                let mut j = i + 1;
                while j < b.len() && b[j] != c {
                    j += if b[j] == b'\\' { 2 } else { 1 };
                }
                let end = (j + 1).min(b.len());
                push(i, end, CypherTokenKind::String, &mut out);
                i = end;
            }
            b'`' => {
                // Escaped name: a label after `:`, otherwise a plain name.
                let mut j = i + 1;
                while j < b.len() && b[j] != b'`' {
                    j += 1;
                }
                let end = (j + 1).min(b.len());
                if matches!(prev, Some(b':') | Some(b'|')) {
                    push(i, end, CypherTokenKind::Label, &mut out);
                }
                i = end;
            }
            b'$' if b.get(i + 1).is_some_and(|n| is_ident(*n)) => {
                let mut j = i + 1;
                while j < b.len() && is_ident(b[j]) {
                    j += 1;
                }
                push(i, j, CypherTokenKind::Parameter, &mut out);
                i = j;
            }
            b'0'..=b'9' => {
                let mut j = i;
                while j < b.len() && (b[j].is_ascii_alphanumeric() || b[j] == b'_') {
                    j += 1;
                }
                // Decimal part, but not a `..` range (`*1..3`).
                if b.get(j) == Some(&b'.') && b.get(j + 1).is_some_and(u8::is_ascii_digit) {
                    j += 1;
                    while j < b.len() && (b[j].is_ascii_alphanumeric() || b[j] == b'_') {
                        j += 1;
                    }
                }
                if !(i > 0 && is_ident(b[i - 1])) {
                    push(i, j, CypherTokenKind::Number, &mut out);
                }
                i = j;
            }
            _ if is_ident_start(c) => {
                let mut j = i;
                while j < b.len() && is_ident(b[j]) {
                    j += 1;
                }
                // Keep offsets on char boundaries for multi-byte names.
                while j < b.len() && !line.is_char_boundary(j) {
                    j += 1;
                }
                let word = &line[i..j];
                let after_dot = prev == Some(b'.');
                let next = b[j..].iter().copied().find(|x| !x.is_ascii_whitespace());
                let kind = if matches!(prev, Some(b':') | Some(b'|')) && in_element(b, i) {
                    Some(CypherTokenKind::Label)
                } else if after_dot {
                    None // property access: `n.name`
                } else if ["true", "false", "null"]
                    .iter()
                    .any(|k| word.eq_ignore_ascii_case(k))
                {
                    Some(CypherTokenKind::Constant)
                } else if next == Some(b':') && !in_element(b, i) {
                    None // map key `{name: 'x'}`
                } else if is_graph_keyword(word, GraphDialect::PgAge) {
                    Some(CypherTokenKind::Keyword)
                } else if next == Some(b'(') {
                    Some(CypherTokenKind::Function)
                } else {
                    None
                };
                if let Some(kind) = kind {
                    push(i, j, kind, &mut out);
                }
                i = j;
            }
            _ => {
                i += 1;
            }
        }
        // The last significant byte before whatever comes next.
        prev = Some(b[i.min(b.len()) - 1]);
    }
    out
}

/// Whether offset `at` sits inside `( … )` or `[ … ]` of a pattern element
/// rather than a `{ … }` map, judged by the nearest unclosed bracket on the
/// line before it.
fn in_element(b: &[u8], at: usize) -> bool {
    let mut depth_round = 0i32;
    let mut depth_square = 0i32;
    let mut depth_curly = 0i32;
    for &c in b[..at].iter().rev() {
        match c {
            b')' => depth_round += 1,
            b']' => depth_square += 1,
            b'}' => depth_curly += 1,
            b'(' if depth_round == 0 => return true,
            b'[' if depth_square == 0 => return true,
            b'{' if depth_curly == 0 => return false,
            b'(' => depth_round -= 1,
            b'[' => depth_square -= 1,
            b'{' => depth_curly -= 1,
            _ => {}
        }
    }
    false
}

/// A `cypher(…, $tag$` body opening found on a SQL line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CypherBodyOpen {
    /// Offset of the opening dollar tag.
    pub tag_start: usize,
    /// The dollar tag itself (`$$`, `$q$`).
    pub tag: String,
}

/// The first `cypher( 'graph' , $tag$` on `line` whose opening tag starts
/// at or after `from`. Matching is textual; callers confirm the tag is code
/// (not inside a comment or string) with their own SQL scan.
pub fn find_cypher_body_open(line: &str, from: usize) -> Option<CypherBodyOpen> {
    let b = line.as_bytes();
    let mut search = 0;
    while let Some(pos) = find_ci(&b[search..], b"cypher") {
        let start = search + pos;
        search = start + 6;
        if start > 0
            && (is_ident(b[start - 1]) || b[start - 1] == b'.')
            && !preceded_by_schema(b, start)
        {
            continue;
        }
        let mut i = skip_ws(b, start + 6);
        if b.get(i) != Some(&b'(') {
            continue;
        }
        i = skip_ws(b, i + 1);
        // Graph name: a string literal (or, in prepared statements, `$1`).
        match b.get(i) {
            Some(b'\'') => {
                i += 1;
                while i < b.len() && b[i] != b'\'' {
                    i += 1;
                }
                i += 1;
            }
            _ => continue,
        }
        i = skip_ws(b, i.min(b.len()));
        if b.get(i) != Some(&b',') {
            continue;
        }
        i = skip_ws(b, i + 1);
        let Some(len) = dollar_tag_len(b, i) else {
            continue;
        };
        if i < from {
            continue;
        }
        return Some(CypherBodyOpen {
            tag_start: i,
            tag: line[i..i + len].to_string(),
        });
    }
    None
}

/// `ag_catalog.cypher` — a schema-qualified call is still the call.
fn preceded_by_schema(b: &[u8], start: usize) -> bool {
    start > 0 && b[start - 1] == b'.'
}

fn skip_ws(b: &[u8], mut i: usize) -> usize {
    while i < b.len() && b[i].is_ascii_whitespace() {
        i += 1;
    }
    i
}

fn find_ci(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len())
        .position(|w| w.eq_ignore_ascii_case(needle))
}

/// Byte length of a PostgreSQL dollar-quote tag (`$$`, `$tag$`) at `i`.
pub fn dollar_tag_len(b: &[u8], i: usize) -> Option<usize> {
    if b.get(i) != Some(&b'$') {
        return None;
    }
    let mut j = i + 1;
    if b.get(j).is_some_and(u8::is_ascii_digit) {
        return None;
    }
    while j < b.len() && (b[j].is_ascii_alphanumeric() || b[j] == b'_') {
        j += 1;
    }
    (b.get(j) == Some(&b'$')).then_some(j + 1 - i)
}

#[cfg(test)]
mod tests {
    use super::*;
    use CypherTokenKind::*;

    fn kinds(line: &str) -> Vec<(&str, CypherTokenKind)> {
        cypher_line_tokens(line)
            .into_iter()
            .map(|t| (&line[t.start..t.end], t.kind))
            .collect()
    }

    #[test]
    fn classifies_a_match_query() {
        assert_eq!(
            kinds(
                "MATCH (a:Person {name: 'Ann'})-[k:KNOWS*1..3]->(b) WHERE b.age > 30 RETURN b.name, count(*) // hi"
            ),
            vec![
                ("MATCH", Keyword),
                ("Person", Label),
                ("'Ann'", String),
                ("KNOWS", Label),
                ("1", Number),
                ("3", Number),
                ("WHERE", Keyword),
                ("30", Number),
                ("RETURN", Keyword),
                ("count", Function),
                ("// hi", Comment),
            ]
        );
    }

    #[test]
    fn labels_params_constants_and_maps() {
        assert_eq!(
            kinds("MERGE (n:`My Label`|Other {ok: true, v: $p, w: 1.5})"),
            vec![
                ("MERGE", Keyword),
                ("`My Label`", Label),
                ("Other", Label),
                ("true", Constant),
                ("$p", Parameter),
                ("1.5", Number),
            ]
        );
        // A map key that is also a keyword is not a keyword.
        assert_eq!(kinds("{match: 1}"), vec![("1", Number)]);
        // Property access after a dot is plain.
        assert_eq!(kinds("n.match"), vec![]);
        // Unterminated string / block comment run to the end of the line.
        assert_eq!(
            kinds("RETURN 'abc"),
            vec![("RETURN", Keyword), ("'abc", String)]
        );
        assert_eq!(kinds("/* a"), vec![("/* a", Comment)]);
    }

    #[test]
    fn never_panics_on_any_prefix_or_unicode() {
        let line = "MATCH (é:Pérson {nom: 'Zoë'})-[:KNÖWS]->(x) RETURN `x`, $é /* ü */ 'a\\";
        for i in 0..=line.len() {
            if line.is_char_boundary(i) {
                for t in cypher_line_tokens(&line[..i]) {
                    assert!(line.is_char_boundary(t.start) && t.end <= i);
                }
            }
        }
        assert!(kinds(line).contains(&("Pérson", Label)));
    }

    #[test]
    fn finds_body_openings() {
        let line =
            "SELECT * FROM ag_catalog.cypher('social', $q$ MATCH (n) RETURN n $q$) AS (n agtype);";
        let open = find_cypher_body_open(line, 0).unwrap();
        assert_eq!(open.tag, "$q$");
        assert_eq!(&line[open.tag_start..open.tag_start + 3], "$q$");
        assert_eq!(find_cypher_body_open(line, open.tag_start + 1), None);
        assert!(find_cypher_body_open("select * from cypher ( 'g' ,$$", 0).is_some());
        assert!(find_cypher_body_open("SELECT mycypher('g', $$", 0).is_none());
        assert!(find_cypher_body_open("SELECT cypher('g', 'MATCH')", 0).is_none());
        assert!(find_cypher_body_open("SELECT cypher($1, $$", 0).is_none());
    }
}
