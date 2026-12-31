//! The rows an `.ingest inline` command carries. They are data, not KQL: a
//! `//` in them is no comment, white space counts, and a quote or a bracket
//! opens nothing
//! (<https://learn.microsoft.com/en-us/kusto/management/data-ingestion/ingest-inline>).

use super::directives::is_directive_line;
use super::lexer::{Token, TokenKind, lex};
use super::queries::{is_command, starts_query};
use super::tokens::bracket_delta;

/// First words of a query that take another word after them. Any other query
/// opens with a name on its own.
const QUERY_WORDS: &[&str] = &[
    "alias",
    "datatable",
    "declare",
    "evaluate",
    "externaldata",
    "find",
    "let",
    "macro-expand",
    "pattern",
    "print",
    "range",
    "restrict",
    "search",
    "set",
    "union",
];

/// The tokens of a script, with the rows of each `.ingest inline` as one
/// string token.
pub fn script_tokens(src: &str) -> Vec<Token> {
    let mut out = lex(src);
    let mentioned = src
        .as_bytes()
        .windows(".ingest".len())
        .any(|w| w.eq_ignore_ascii_case(b".ingest"));
    if !mentioned {
        return out;
    }
    let mut from = 0;
    while let Some(start) = (from..out.len()).find_map(|i| data_start(src, &out, i)) {
        let in_script = (0..out.len())
            .take_while(|&i| out[i].start < start)
            .any(|i| is_command(src, &out, i, "execute"));
        let end = data_end(src, start, in_script);
        out.truncate(out.partition_point(|t| t.end <= start));
        if end > start {
            let first = end - src[start..end].trim_start().len();
            if first > start {
                out.push(Token {
                    kind: TokenKind::Whitespace,
                    start,
                    end: first,
                });
            }
            out.push(Token {
                kind: TokenKind::String,
                start: first,
                end,
            });
        }
        from = out.len();
        // What the lexer made of the text after the rows may be wrong: a
        // quote in them opens nothing.
        out.extend(lex(&src[end..]).into_iter().map(|t| Token {
            kind: t.kind,
            start: t.start + end,
            end: t.end + end,
        }));
    }
    out
}

/// Where the rows begin when the token at `i` opens
/// `.ingest inline into table T [with (…)] <|` or the form with `[`.
fn data_start(src: &str, all: &[Token], i: usize) -> Option<usize> {
    let opens_line = |at: usize| {
        src[..at]
            .rsplit('\n')
            .next()
            .is_none_or(|line| line.trim().is_empty())
    };
    if !is_command(src, all, i, "ingest") || !opens_line(all[i].start) {
        return None;
    }
    let mut rest = all[i + 2..].iter().filter(|t| !t.kind.is_trivia());
    for word in ["inline", "into", "table"] {
        if !rest.next()?.text(src).eq_ignore_ascii_case(word) {
            return None;
        }
    }
    // `['my table']`
    if rest.next()?.kind == TokenKind::LBracket {
        rest.next()?;
        rest.next()?;
    }
    let mut next = rest.next()?;
    if next.text(src).eq_ignore_ascii_case("with") {
        let mut depth = 0;
        loop {
            depth += bracket_delta(rest.next()?.kind);
            if depth <= 0 {
                break;
            }
        }
        next = rest.next()?;
    }
    if next.kind == TokenKind::LBracket {
        return Some(next.start);
    }
    let pipe = rest.next()?;
    (next.text(src) == "<" && pipe.kind == TokenKind::Pipe && pipe.start == next.end)
        .then_some(pipe.end)
}

/// The end of the last row. As for a query, a blank line ends the rows when
/// what follows it reads as a query; when it reads as another row, the rows
/// go on. In an `.execute` script the next command ends them too.
fn data_end(src: &str, start: usize, in_script: bool) -> usize {
    let mut end = start;
    let mut blank = false;
    let mut at = start;
    while at < src.len() {
        let stop = row_end(src, at);
        let row = src[at..stop].trim_end_matches('\r');
        let text = row.trim();
        if text.is_empty() {
            blank = end > start;
        } else if blank && (text.starts_with("//") || is_directive_line(text)) {
            // A comment above the next query, unless another row follows it.
        } else if (blank && opens_query(row)) || (in_script && opens_command(row)) {
            break;
        } else {
            end = at + row.len();
            blank = false;
        }
        at = stop + 1;
    }
    end
}

/// The end of the line at `from`. A field in quotes may hold line breaks.
fn row_end(src: &str, from: usize) -> usize {
    let bytes = src.as_bytes();
    let mut field_starts = true;
    let mut i = from;
    while i < bytes.len() {
        match bytes[i] {
            b'\n' => return i,
            b'"' if field_starts => {
                i = quoted_end(bytes, i).unwrap_or(i);
                field_starts = false;
            }
            b',' | b'\t' | b'[' => field_starts = true,
            b' ' => {}
            _ => field_starts = false,
        }
        i += 1;
    }
    src.len()
}

/// The closing quote of the field opened at `open`; `None` when the quote is
/// only a character of the text (`"5 inch`).
fn quoted_end(bytes: &[u8], open: usize) -> Option<usize> {
    let mut i = open + 1;
    while i < bytes.len() {
        if bytes[i] == b'"' {
            match bytes.get(i + 1) {
                Some(b'"') => i += 1,
                None | Some(b',' | b'\t' | b'\r' | b'\n' | b' ' | b']') => return Some(i),
                Some(_) => return None,
            }
        }
        i += 1;
    }
    None
}

fn opens_command(row: &str) -> bool {
    let tokens = lex(row);
    tokens
        .iter()
        .position(|t| !t.kind.is_trivia())
        .is_some_and(|i| {
            tokens[i].kind == TokenKind::Dot
                && tokens
                    .get(i + 1)
                    .is_some_and(|n| n.kind == TokenKind::Ident)
        })
}

/// Whether a line reads as the start of a query or command rather than as a
/// row (`Shoes,1000`, `Wide Shoes,50`, `["a",1]`).
fn opens_query(row: &str) -> bool {
    if row.trim() == "--" || opens_command(row) {
        return true;
    }
    let tokens = lex(row);
    let Some(i) = tokens.iter().position(|t| !t.kind.is_trivia()) else {
        return false;
    };
    let mut rest = tokens[i + 1..]
        .iter()
        .filter(|t| !t.kind.is_trivia())
        .map(|t| t.kind);
    if !starts_query(row, &tokens, i, false) {
        return false;
    }
    if tokens[i].kind == TokenKind::LBracket {
        return rest.nth(1) == Some(TokenKind::RBracket);
    }
    let next = rest.next();
    if QUERY_WORDS.contains(&tokens[i].text(row)) {
        return next != Some(TokenKind::Comma);
    }
    matches!(
        next,
        None | Some(TokenKind::Pipe | TokenKind::Semicolon | TokenKind::Dot | TokenKind::LParen)
    )
}

#[cfg(test)]
mod tests {
    use super::super::queries::{queries, requests};
    use super::*;

    fn split(src: &str) -> Vec<&str> {
        queries(src).into_iter().map(|(s, e)| &src[s..e]).collect()
    }

    #[test]
    fn the_rows_of_an_ingest_command_are_never_cut() {
        for one in [
            ".ingest inline into table T <|\n1,http://example.com",
            ".ingest inline into table T <|\n1,foo,",
            ".ingest inline into table T <| 1,a // b",
            ".ingest inline into table ['my table'] with (format = 'csv') <|\na,it's\nb,```\nc,(\n",
            // Another row after a blank line, by what it looks like.
            ".ingest inline into table T <|\n1,a\n\n2,b//c",
            ".ingest inline into table T <|\nShoes,1\n\nWide Shoes,2\n\n\"Coats\",3",
            // A quoted field may hold a blank line.
            ".ingest inline into table T <|\n1,\"a\n\nT | count\",2",
            ".ingest inline into table T\n[1,http://a]\n[2,http://b]",
        ] {
            assert_eq!(split(one), [one.trim_end()], "{one:?}");
            assert_eq!(requests(one), [one], "{one:?}");
        }
    }

    #[test]
    fn the_query_after_the_rows_is_its_own() {
        for rows in [
            ".ingest inline into table T <|\n1,foo,",
            ".ingest inline into table T <|\r\n1,http://example.com",
            ".ingest inline into table T <|\n1,\"5 inch",
            ".ingest inline into table T\n[1,http://a]",
        ] {
            for next in [
                "T | count",
                "union A, B",
                "['my table'] | take 1",
                ".show tables",
                "print x = \"a\"",
                "--\nselect 1",
            ] {
                let src = format!("A | take 1\n\n{rows}\n\n// next\n{next}");
                assert_eq!(split(&src), ["A | take 1", rows, next], "{src:?}");
            }
        }
    }

    #[test]
    fn rows_inside_an_execute_script_end_at_the_next_command() {
        let script = ".execute database script <|\n.ingest inline into table T <|\n\
                      1,it's\n.create table U (a: long)\n\n.ingest inline into table U <|\n\
                      http://example.com";
        assert_eq!(split(script), [script]);
        assert_eq!(
            split(&format!("{script}\n\nT | count")),
            [script, "T | count"]
        );
    }

    #[test]
    fn tokens_cover_every_byte() {
        for src in [
            "T | take 1",
            ".ingest inline into table T <|",
            ".ingest inline into table T <|\n\n",
            ".ingest inline into table T <|\n  é,'\r\n\r\nT // c",
            ".ingest inline into table T [",
            ".ingest inline into",
        ] {
            let mut at = 0;
            for t in script_tokens(src) {
                assert_eq!(t.start, at, "{src:?}");
                at = t.end;
            }
            assert_eq!(at, src.len(), "{src:?}");
        }
    }
}
