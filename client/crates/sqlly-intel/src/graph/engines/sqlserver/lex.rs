//! A small T-SQL tokenizer for the graph analyses in this module: words
//! (including `$node_id`-style pseudo-columns, `@vars` and `#temp` names),
//! bracket/double-quoted identifiers, string literals, numbers and single
//! punctuation characters. Comments and whitespace are dropped. One pass,
//! no allocation per token beyond the output vector; never panics on
//! unterminated strings, comments or brackets (they run to the end).

use sqlly_lang::graph::pattern::Span;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokKind {
    /// Bare word: keyword or identifier (`select`, `p1`, `$node_id`).
    Word,
    /// `[name]` or `"name"`.
    Quoted,
    /// `'text'` or `N'text'`.
    Str,
    Number,
    Punct(u8),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tok {
    pub kind: TokKind,
    pub span: Span,
    /// Parenthesis depth before this token (a `(` has the outer depth).
    pub depth: u32,
}

impl Tok {
    pub fn text<'a>(&self, sql: &'a str) -> &'a str {
        sql.get(self.span.start..self.span.end).unwrap_or("")
    }

    /// True for a bare word equal to `w` (ASCII case-insensitive).
    pub fn is_word(&self, sql: &str, w: &str) -> bool {
        self.kind == TokKind::Word && self.text(sql).eq_ignore_ascii_case(w)
    }

    pub fn is_punct(&self, c: u8) -> bool {
        self.kind == TokKind::Punct(c)
    }

    /// True for any identifier-like token (bare word or quoted).
    pub fn is_ident(&self) -> bool {
        matches!(self.kind, TokKind::Word | TokKind::Quoted)
    }

    /// Identifier text with brackets/quotes removed (`]]` / `""` unescaped).
    pub fn ident(&self, sql: &str) -> String {
        unquote(self.text(sql))
    }
}

/// Strip `[..]` or `".."` from an identifier.
pub fn unquote(text: &str) -> String {
    let b = text.as_bytes();
    if b.len() >= 2 && b[0] == b'[' {
        let inner = &text[1..text.len() - usize::from(b[b.len() - 1] == b']')];
        return inner.replace("]]", "]");
    }
    if b.len() >= 2 && b[0] == b'"' {
        let inner = &text[1..text.len() - usize::from(b[b.len() - 1] == b'"')];
        return inner.replace("\"\"", "\"");
    }
    if b.len() == 1 && (b[0] == b'[' || b[0] == b'"') {
        return String::new();
    }
    text.to_string()
}

fn is_word_start(c: u8) -> bool {
    c.is_ascii_alphabetic() || c == b'_' || c == b'$' || c == b'@' || c == b'#' || c >= 0x80
}

fn is_word_byte(c: u8) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, b'_' | b'$' | b'@' | b'#') || c >= 0x80
}

/// Tokenize `sql`. Spans are byte offsets into `sql`.
pub fn lex(sql: &str) -> Vec<Tok> {
    let b = sql.as_bytes();
    let mut out = Vec::with_capacity(b.len() / 4);
    let mut i = 0;
    let mut depth: u32 = 0;
    while i < b.len() {
        let c = b[i];
        if c.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if c == b'-' && b.get(i + 1) == Some(&b'-') {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if c == b'/' && b.get(i + 1) == Some(&b'*') {
            // T-SQL block comments nest.
            let mut level = 0u32;
            while i < b.len() {
                if b[i] == b'/' && b.get(i + 1) == Some(&b'*') {
                    level += 1;
                    i += 2;
                } else if b[i] == b'*' && b.get(i + 1) == Some(&b'/') {
                    level -= 1;
                    i += 2;
                    if level == 0 {
                        break;
                    }
                } else {
                    i += 1;
                }
            }
            continue;
        }
        let start = i;
        let kind = if c == b'\'' || ((c == b'N' || c == b'n') && b.get(i + 1) == Some(&b'\'')) {
            i += if c == b'\'' { 1 } else { 2 };
            loop {
                match b.get(i) {
                    None => break,
                    Some(b'\'') if b.get(i + 1) == Some(&b'\'') => i += 2,
                    Some(b'\'') => {
                        i += 1;
                        break;
                    }
                    Some(_) => i += 1,
                }
            }
            TokKind::Str
        } else if c == b'[' {
            i += 1;
            loop {
                match b.get(i) {
                    None => break,
                    Some(b']') if b.get(i + 1) == Some(&b']') => i += 2,
                    Some(b']') => {
                        i += 1;
                        break;
                    }
                    Some(_) => i += 1,
                }
            }
            TokKind::Quoted
        } else if c == b'"' {
            i += 1;
            loop {
                match b.get(i) {
                    None => break,
                    Some(b'"') if b.get(i + 1) == Some(&b'"') => i += 2,
                    Some(b'"') => {
                        i += 1;
                        break;
                    }
                    Some(_) => i += 1,
                }
            }
            TokKind::Quoted
        } else if c.is_ascii_digit() {
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'.') {
                i += 1;
            }
            TokKind::Number
        } else if is_word_start(c) {
            while i < b.len() && is_word_byte(b[i]) {
                i += 1;
            }
            // Never split a UTF-8 sequence.
            while i < b.len() && !sql.is_char_boundary(i) {
                i += 1;
            }
            TokKind::Word
        } else {
            i += 1;
            while i < b.len() && !sql.is_char_boundary(i) {
                i += 1;
            }
            TokKind::Punct(c)
        };
        let tok_depth = depth;
        if c == b'(' && kind == TokKind::Punct(b'(') {
            depth += 1;
        } else if c == b')' && kind == TokKind::Punct(b')') {
            depth = depth.saturating_sub(1);
        }
        out.push(Tok {
            kind,
            span: Span::new(start, i),
            depth: if c == b')' && kind == TokKind::Punct(b')') {
                depth
            } else {
                tok_depth
            },
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_strings_comments_and_depth() {
        let sql = "SELECT p.$node_id, N'it''s' /* x /* y */ z */ FROM [my]]t] -- c\n WHERE MATCH(a-(b)->c)";
        let toks = lex(sql);
        let texts: Vec<&str> = toks.iter().map(|t| t.text(sql)).collect();
        assert_eq!(
            texts,
            vec![
                "SELECT", "p", ".", "$node_id", ",", "N'it''s'", "FROM", "[my]]t]", "WHERE",
                "MATCH", "(", "a", "-", "(", "b", ")", "-", ">", "c", ")"
            ]
        );
        assert_eq!(toks[7].ident(sql), "my]t");
        let open = &toks[10];
        let close = toks.last().unwrap();
        assert_eq!((open.depth, close.depth), (0, 0));
        assert_eq!(toks[14].depth, 2, "b sits inside two parens");
    }

    #[test]
    fn never_panics_on_garbage() {
        for s in [
            "'", "[", "\"", "/*", "N'", "é", "((((", "))))", "$", "-", "a.[b", "/* /* */",
        ] {
            let _ = lex(s);
        }
    }
}
