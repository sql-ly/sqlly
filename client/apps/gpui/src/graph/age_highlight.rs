//! Cypher highlighting inside Apache AGE `cypher('g', $$ … $$)` calls
//! (feature 1, AGE slice).
//!
//! The SQL classifier paints a dollar-quoted body as one string and, being
//! line-at-a-time, forgets it on the next line. Here a Postgres line that
//! opens (or starts inside) an AGE body is split into SQL segments, which go
//! through the ordinary classifier, and Cypher segments, which go through
//! `sqlly_intel::graph::engines::pg_age::highlight`. The open dollar tag
//! rides in [`CommentState::cypher_tag`] to the next line, so a multi-line
//! Cypher query stays Cypher until its closing tag and the SQL after it
//! (`) AS (n agtype)`) is SQL again.
//!
//! Lines with no AGE body return `None` and take the ordinary path
//! untouched; the only cost on them is a case-insensitive scan for
//! `cypher`.
//!
//! Known limit: the body must open on the same line as `cypher(` (the
//! common way it is written); a body whose `$$` sits on the next line is
//! painted as a plain dollar string, as before.

use sqlly_intel::graph::engines::pg_age::highlight::{
    CypherTokenKind, cypher_line_tokens, find_cypher_body_open,
};
use sqlly_lang::sqlmodel::Dialect;

use crate::sql_syntax::{CommentState, SyntaxToken, SyntaxTokenKind};

/// A PostgreSQL dollar-quote tag small enough to carry in the per-line
/// state (`$$`, `$q$`, up to 16 bytes). Longer tags are not tracked and
/// highlight as an ordinary dollar string.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct DollarTag {
    len: u8,
    bytes: [u8; 16],
}

impl DollarTag {
    pub fn new(tag: &str) -> Option<Self> {
        if tag.len() < 2 || tag.len() > 16 {
            return None;
        }
        let mut bytes = [0u8; 16];
        bytes[..tag.len()].copy_from_slice(tag.as_bytes());
        Some(Self {
            len: tag.len() as u8,
            bytes,
        })
    }

    pub fn as_str(&self) -> &str {
        std::str::from_utf8(&self.bytes[..self.len as usize]).unwrap_or("$$")
    }
}

fn syntax_kind(kind: CypherTokenKind) -> SyntaxTokenKind {
    match kind {
        CypherTokenKind::Keyword => SyntaxTokenKind::Keyword,
        CypherTokenKind::Function => SyntaxTokenKind::Function,
        CypherTokenKind::Label => SyntaxTokenKind::Type,
        CypherTokenKind::Constant => SyntaxTokenKind::Constant,
        CypherTokenKind::String => SyntaxTokenKind::String,
        CypherTokenKind::Number => SyntaxTokenKind::Number,
        CypherTokenKind::Comment => SyntaxTokenKind::Comment,
        CypherTokenKind::Parameter => SyntaxTokenKind::Variable,
    }
}

fn mentions_cypher(text: &str) -> bool {
    text.as_bytes()
        .windows(6)
        .any(|w| w.eq_ignore_ascii_case(b"cypher"))
}

/// Classify a line that opens or continues an AGE Cypher body; `None` when
/// the line has nothing to do with one (the caller then classifies it as
/// plain SQL). `sql` is the ordinary single-line SQL classifier.
pub fn classify_line(
    dialect: Dialect,
    text: &str,
    entry: CommentState,
    sql: impl Fn(Dialect, &str, CommentState) -> (Vec<SyntaxToken>, CommentState),
) -> Option<(Vec<SyntaxToken>, CommentState)> {
    if dialect != Dialect::Postgres || (entry.cypher_tag.is_none() && !mentions_cypher(text)) {
        return None;
    }
    let mut tokens: Vec<SyntaxToken> = Vec::new();
    let mut pos = 0;
    let mut state = entry;
    let mut touched = false;
    loop {
        if let Some(tag) = state.cypher_tag {
            touched = true;
            let tag_str = tag.as_str();
            let close = text[pos..].find(tag_str).map(|o| pos + o);
            let end = close.unwrap_or(text.len());
            tokens.extend(
                cypher_line_tokens(&text[pos..end])
                    .into_iter()
                    .map(|t| SyntaxToken {
                        start: pos + t.start,
                        end: pos + t.end,
                        kind: syntax_kind(t.kind),
                    }),
            );
            let Some(close) = close else {
                return Some((tokens, state));
            };
            let after = close + tag_str.len();
            tokens.push(SyntaxToken {
                start: close,
                end: after,
                kind: SyntaxTokenKind::String,
            });
            pos = after;
            state.cypher_tag = None;
            continue;
        }
        let rest = &text[pos..];
        let (sql_tokens, exit) = sql(dialect, rest, state);
        // The opening tag must be where the SQL classifier itself starts a
        // dollar string, which rules out `cypher(` in comments and strings.
        let mut from = 0;
        let open = loop {
            match find_cypher_body_open(rest, from) {
                Some(open)
                    if sql_tokens.iter().any(|t| {
                        t.start == open.tag_start && t.kind == SyntaxTokenKind::String
                    }) =>
                {
                    break Some(open);
                }
                Some(open) => from = open.tag_start + 1,
                None => break None,
            }
        };
        let tag = open
            .as_ref()
            .and_then(|o| DollarTag::new(&o.tag).map(|t| (o.tag_start, t)));
        let Some((tag_start, tag)) = tag else {
            if !touched {
                return None;
            }
            tokens.extend(sql_tokens.into_iter().map(|t| SyntaxToken {
                start: pos + t.start,
                end: pos + t.end,
                kind: t.kind,
            }));
            return Some((tokens, exit));
        };
        touched = true;
        tokens.extend(
            sql_tokens
                .into_iter()
                .filter(|t| t.end <= tag_start)
                .map(|t| SyntaxToken {
                    start: pos + t.start,
                    end: pos + t.end,
                    kind: t.kind,
                }),
        );
        let tag_end = pos + tag_start + tag.as_str().len();
        tokens.push(SyntaxToken {
            start: pos + tag_start,
            end: tag_end,
            kind: SyntaxTokenKind::String,
        });
        pos = tag_end;
        state = CommentState {
            depth: 0,
            cypher_tag: Some(tag),
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sql_syntax::{classify_for, classify_line as classify, comment_states};

    fn spans(text: &str, tokens: &[SyntaxToken]) -> Vec<(String, SyntaxTokenKind)> {
        tokens
            .iter()
            .map(|t| (text[t.start..t.end].to_string(), t.kind))
            .collect()
    }

    #[test]
    fn single_line_call_paints_cypher_then_sql() {
        let sql = "SELECT * FROM cypher('social', $$ MATCH (a:Person) RETURN a $$) AS (a agtype);";
        let got = spans(sql, &classify_for(Dialect::Postgres, sql));
        assert!(
            got.contains(&("SELECT".into(), SyntaxTokenKind::Keyword)),
            "{got:?}"
        );
        assert!(got.contains(&("'social'".into(), SyntaxTokenKind::String)));
        assert!(
            got.contains(&("MATCH".into(), SyntaxTokenKind::Keyword)),
            "{got:?}"
        );
        assert!(got.contains(&("Person".into(), SyntaxTokenKind::Type)));
        assert!(got.contains(&("RETURN".into(), SyntaxTokenKind::Keyword)));
        assert!(
            got.contains(&("AS".into(), SyntaxTokenKind::Keyword)),
            "{got:?}"
        );
        assert_eq!(
            got.iter().filter(|(t, _)| t == "$$").count(),
            2,
            "both tags are strings: {got:?}"
        );
        // Nothing paints the body as one string any more.
        assert!(!got.iter().any(|(t, _)| t.starts_with("$$ MATCH")));
    }

    #[test]
    fn multi_line_body_carries_the_tag() {
        let doc = "SELECT *\nFROM cypher('social', $q$\n  MATCH (a)-[:KNOWS]->(b) // friends\n  RETURN b.name\n$q$) AS (name agtype);\nSELECT 1;";
        let states = comment_states(Dialect::Postgres, doc);
        let lines: Vec<&str> = doc.split('\n').collect();
        assert_eq!(states[0].cypher_tag, None);
        assert_eq!(
            states[2].cypher_tag.map(|t| t.as_str().to_string()),
            Some("$q$".into())
        );
        assert!(states[3].cypher_tag.is_some());
        assert!(states[4].cypher_tag.is_some());
        assert_eq!(states[5].cypher_tag, None);

        let (t2, _) = classify(Dialect::Postgres, lines[2], states[2]);
        let got = spans(lines[2], &t2);
        assert_eq!(
            got,
            vec![
                ("MATCH".into(), SyntaxTokenKind::Keyword),
                ("KNOWS".into(), SyntaxTokenKind::Type),
                ("// friends".into(), SyntaxTokenKind::Comment),
            ]
        );
        let (t4, exit) = classify(Dialect::Postgres, lines[4], states[4]);
        let got = spans(lines[4], &t4);
        assert_eq!(got[0], ("$q$".into(), SyntaxTokenKind::String));
        assert!(
            got.contains(&("AS".into(), SyntaxTokenKind::Keyword)),
            "{got:?}"
        );
        assert_eq!(exit.cypher_tag, None);
    }

    #[test]
    fn other_lines_and_dialects_are_untouched() {
        let plain = "SELECT $$ MATCH (n) $$, 'cypher(' FROM t -- cypher('g', $$";
        assert!(
            classify_line(
                Dialect::Postgres,
                plain,
                CommentState::default(),
                |d, t, e| { crate::sql_syntax::classify_line_sql(d, t, e) }
            )
            .is_none()
        );
        let call = "SELECT * FROM cypher('g', $$ MATCH (n) RETURN n $$) AS (n agtype)";
        assert!(
            classify_line(
                Dialect::SqlServer,
                call,
                CommentState::default(),
                |d, t, e| { crate::sql_syntax::classify_line_sql(d, t, e) }
            )
            .is_none()
        );
        // An unterminated body leaves the state open at the end of the doc.
        let states = comment_states(Dialect::Postgres, "SELECT * FROM cypher('g', $$\nMATCH (n)");
        assert!(states[1].cypher_tag.is_some());
        // A body inside a block comment does not open Cypher mode.
        let states = comment_states(Dialect::Postgres, "/* cypher('g', $$ */\nSELECT 1");
        assert_eq!(states[1].cypher_tag, None);
    }

    #[test]
    fn tags_are_bounded() {
        assert!(DollarTag::new("$$").is_some());
        assert!(DollarTag::new("$a_long_tag_17_$").is_some());
        assert!(DollarTag::new("$a_very_long_tag_over_16$").is_none());
        assert_eq!(DollarTag::new("$q$").unwrap().as_str(), "$q$");
    }
}
