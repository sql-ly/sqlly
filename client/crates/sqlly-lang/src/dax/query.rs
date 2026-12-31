//! Splitting a script into the queries that are sent one request at a time,
//! and quoting names.

use super::lexer::{Token, TokenKind, lex};

/// The language a query is written in, judged by its first word.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum QueryLanguage {
    /// `EVALUATE` / `DEFINE`.
    Dax,
    /// `SELECT … FROM [cube]`, `WITH …`, `DRILLTHROUGH …`.
    Mdx,
    /// `SELECT … FROM $SYSTEM.<rowset>`: a metadata query (DMV).
    Dmv,
    /// Starts with none of those words.
    Unknown,
}

/// One query of a script, with its byte range (first to last real token).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Query {
    pub start: usize,
    pub end: usize,
    pub language: QueryLanguage,
    /// How many result tables it asks for (`EVALUATE` count; 1 otherwise).
    pub results: usize,
}

/// The queries of `src` in order. One query is a `DEFINE` with every
/// `EVALUATE` that follows it, because the definitions are shared by them;
/// a `;` outside brackets, a new `DEFINE`, or a new MDX statement starts the
/// next one.
pub fn queries(src: &str) -> Vec<Query> {
    let tokens: Vec<Token> = lex(src)
        .into_iter()
        .filter(|t| !t.kind.is_trivia())
        .collect();
    let mut out: Vec<Query> = Vec::new();
    let mut current: Vec<Token> = Vec::new();
    let mut depth = 0usize;
    // Whether the current query already holds its `SELECT` or `EVALUATE`.
    let mut has_body = false;
    for token in tokens {
        match token.kind {
            TokenKind::LParen | TokenKind::LBrace => depth += 1,
            TokenKind::RParen | TokenKind::RBrace => depth = depth.saturating_sub(1),
            TokenKind::Semicolon if depth == 0 => {
                flush(src, &mut current, &mut out);
                has_body = false;
                continue;
            }
            _ => {}
        }
        if depth == 0 && token.kind == TokenKind::Ident {
            let word = |w| token.is_word(src, w);
            let starts_next = (word("DEFINE") && !current.is_empty())
                || (has_body && (word("SELECT") || word("DRILLTHROUGH")))
                || (word("EVALUATE") && current.first().is_some_and(|t| is_mdx_start(t, src)));
            if starts_next {
                flush(src, &mut current, &mut out);
                has_body = false;
            }
            has_body |= word("SELECT") || word("EVALUATE");
        }
        current.push(token);
    }
    flush(src, &mut current, &mut out);
    out
}

fn is_mdx_start(token: &Token, src: &str) -> bool {
    ["SELECT", "WITH", "DRILLTHROUGH"]
        .iter()
        .any(|w| token.is_word(src, w))
}

fn flush(src: &str, tokens: &mut Vec<Token>, out: &mut Vec<Query>) {
    let (Some(first), Some(last)) = (tokens.first(), tokens.last()) else {
        return;
    };
    let language = if first.is_word(src, "EVALUATE") || first.is_word(src, "DEFINE") {
        QueryLanguage::Dax
    } else if is_mdx_start(first, src) {
        let is_dmv = tokens.windows(2).any(|pair| {
            pair[0].is_word(src, "FROM")
                && pair[1]
                    .text(src)
                    .to_ascii_uppercase()
                    .starts_with("$SYSTEM")
        });
        if is_dmv {
            QueryLanguage::Dmv
        } else {
            QueryLanguage::Mdx
        }
    } else {
        QueryLanguage::Unknown
    };
    let mut depth = 0usize;
    let evaluates = tokens
        .iter()
        .filter(|t| {
            match t.kind {
                TokenKind::LParen | TokenKind::LBrace => depth += 1,
                TokenKind::RParen | TokenKind::RBrace => depth = depth.saturating_sub(1),
                _ => {}
            }
            depth == 0 && t.is_word(src, "EVALUATE")
        })
        .count();
    out.push(Query {
        start: first.start,
        end: last.end,
        language,
        results: evaluates.max(1),
    });
    tokens.clear();
}

/// The query around `cursor`, or the one just before it.
pub fn query_at(src: &str, cursor: usize) -> Option<Query> {
    let all = queries(src);
    all.iter()
        .find(|q| q.start <= cursor && cursor <= q.end)
        .or_else(|| all.iter().rev().find(|q| q.end <= cursor))
        .or(all.first())
        .copied()
}

/// `'Name'`, with quotes doubled.
pub fn quote_table(name: &str) -> String {
    format!("'{}'", name.replace('\'', "''"))
}

/// `[Name]`, with closing brackets doubled.
pub fn quote_column(name: &str) -> String {
    format!("[{}]", name.replace(']', "]]"))
}

/// `"text"`, with quotes doubled.
pub fn string_literal(text: &str) -> String {
    format!("\"{}\"", text.replace('"', "\"\""))
}

/// The name inside `'…'` or `[…]`; other text is returned as it is.
pub fn unquote(text: &str) -> String {
    let inner = |open: char, close: char| {
        text.strip_prefix(open)
            .map(|t| t.strip_suffix(close).unwrap_or(t))
    };
    if let Some(name) = inner('\'', '\'') {
        name.replace("''", "'")
    } else if let Some(name) = inner('[', ']') {
        name.replace("]]", "]")
    } else {
        text.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn split(src: &str) -> Vec<(&str, QueryLanguage, usize)> {
        queries(src)
            .iter()
            .map(|q| (&src[q.start..q.end], q.language, q.results))
            .collect()
    }

    #[test]
    fn definitions_stay_with_their_evaluates() {
        assert_eq!(
            split(
                "DEFINE MEASURE T[a] = 1\nEVALUATE T\nEVALUATE ROW(\"x\", [a]) // done\n\nDEFINE VAR b = 2 EVALUATE {b}"
            ),
            vec![
                (
                    "DEFINE MEASURE T[a] = 1\nEVALUATE T\nEVALUATE ROW(\"x\", [a])",
                    QueryLanguage::Dax,
                    2
                ),
                ("DEFINE VAR b = 2 EVALUATE {b}", QueryLanguage::Dax, 1),
            ]
        );
    }

    #[test]
    fn metadata_and_mdx_queries_are_told_apart() {
        assert_eq!(
            split(
                "SELECT * FROM $SYSTEM.DBSCHEMA_CATALOGS; WITH MEMBER x AS 1 SELECT x ON 0 FROM [Model] DRILLTHROUGH SELECT y FROM [Model]\nEVALUATE T"
            ),
            vec![
                (
                    "SELECT * FROM $SYSTEM.DBSCHEMA_CATALOGS",
                    QueryLanguage::Dmv,
                    1
                ),
                (
                    "WITH MEMBER x AS 1 SELECT x ON 0 FROM [Model]",
                    QueryLanguage::Mdx,
                    1
                ),
                ("DRILLTHROUGH SELECT y FROM [Model]", QueryLanguage::Mdx, 1),
                ("EVALUATE T", QueryLanguage::Dax, 1),
            ]
        );
    }

    #[test]
    fn words_in_names_and_strings_never_split() {
        let src = "EVALUATE FILTER('DEFINE; EVALUATE', [EVALUATE] = \"; DEFINE\") -- ; EVALUATE";
        assert_eq!(split(src).len(), 1);
        assert_eq!(split(src)[0].2, 1);
        assert_eq!(split(" -- nothing\n;;"), vec![]);
        assert_eq!(split("{\"refresh\": {}}")[0].1, QueryLanguage::Unknown);
    }

    #[test]
    fn the_query_at_the_caret() {
        let src = "EVALUATE A;\n\nEVALUATE B";
        assert_eq!(query_at(src, 3).unwrap().start, 0);
        assert_eq!(query_at(src, 12).unwrap().start, 0);
        assert_eq!(query_at(src, src.len()).unwrap().start, 13);
        assert!(query_at("", 0).is_none());
    }

    #[test]
    fn names_round_trip() {
        for name in ["Sales", "It's [x]", "a]]b''c"] {
            assert_eq!(unquote(&quote_table(name)), name);
            assert_eq!(unquote(&quote_column(name)), name);
        }
        assert_eq!(string_literal("a\"b"), "\"a\"\"b\"");
        assert_eq!(unquote("Sales"), "Sales");
    }
}
