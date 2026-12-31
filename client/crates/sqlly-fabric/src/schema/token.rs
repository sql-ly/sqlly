//! A small T-SQL scanner: words, quoted names, strings, numbers and signs,
//! with comments skipped. Enough to find names and table definitions without
//! being fooled by text inside strings or comments.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Word,
    /// `[name]` or `"name"`; the text is without the quotes.
    Quoted,
    Str,
    Number,
    Sign,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Token {
    pub kind: Kind,
    pub text: String,
    /// Byte range in the source.
    pub start: usize,
    pub end: usize,
}

impl Token {
    /// An unquoted keyword, ignoring case.
    pub fn is(&self, word: &str) -> bool {
        self.kind == Kind::Word && self.text.eq_ignore_ascii_case(word)
    }

    pub fn is_any(&self, words: &[&str]) -> bool {
        words.iter().any(|w| self.is(w))
    }

    pub fn is_sign(&self, sign: char) -> bool {
        self.kind == Kind::Sign && self.text.starts_with(sign)
    }

    pub fn is_name(&self) -> bool {
        matches!(self.kind, Kind::Word | Kind::Quoted)
    }
}

/// Reads up to `close`, where a doubled `close` stands for itself. Returns
/// the text and the index after the closing quote (or the end of the text).
fn quoted(chars: &[(usize, char)], mut i: usize, close: char) -> (String, usize) {
    let mut out = String::new();
    while i < chars.len() {
        if chars[i].1 == close {
            if chars.get(i + 1).is_some_and(|c| c.1 == close) {
                out.push(close);
                i += 2;
                continue;
            }
            return (out, i + 1);
        }
        out.push(chars[i].1);
        i += 1;
    }
    (out, i)
}

pub fn tokens(sql: &str) -> Vec<Token> {
    let chars: Vec<(usize, char)> = sql.char_indices().collect();
    let at = |i: usize| chars.get(i).map(|c| c.1);
    let offset = |i: usize| chars.get(i).map_or(sql.len(), |c| c.0);
    let is_word = |c: char| c.is_alphanumeric() || matches!(c, '_' | '@' | '#' | '$');
    let mut out = Vec::new();
    let mut i = 0;
    while let Some(c) = at(i) {
        let from = i;
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        if c == '-' && at(i + 1) == Some('-') {
            while at(i).is_some_and(|c| c != '\n') {
                i += 1;
            }
            continue;
        }
        if c == '/' && at(i + 1) == Some('*') {
            // Block comments nest in T-SQL.
            let mut depth = 1;
            i += 2;
            while depth > 0 && at(i).is_some() {
                match (at(i), at(i + 1)) {
                    (Some('*'), Some('/')) => {
                        depth -= 1;
                        i += 2;
                    }
                    (Some('/'), Some('*')) => {
                        depth += 1;
                        i += 2;
                    }
                    _ => i += 1,
                }
            }
            continue;
        }
        let (kind, text) = if c == '\'' || (matches!(c, 'N' | 'n') && at(i + 1) == Some('\'')) {
            let (text, next) = quoted(&chars, if c == '\'' { i + 1 } else { i + 2 }, '\'');
            i = next;
            (Kind::Str, text)
        } else if c == '[' || c == '"' {
            let (text, next) = quoted(&chars, i + 1, if c == '[' { ']' } else { '"' });
            i = next;
            (Kind::Quoted, text)
        } else if c.is_ascii_digit() {
            while at(i).is_some_and(|c| is_word(c) || c == '.') {
                i += 1;
            }
            (Kind::Number, sql[offset(from)..offset(i)].to_string())
        } else if is_word(c) {
            while at(i).is_some_and(is_word) {
                i += 1;
            }
            (Kind::Word, sql[offset(from)..offset(i)].to_string())
        } else {
            i += 1;
            (Kind::Sign, c.to_string())
        };
        out.push(Token {
            kind,
            text,
            start: offset(from),
            end: offset(i),
        });
    }
    out
}

/// The batches of a script: the text between lines that say only `GO`.
pub fn batches(sql: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut from = 0;
    for token in tokens(sql) {
        if !token.is("go") {
            continue;
        }
        let line_start = sql[..token.start].rfind('\n').map_or(0, |n| n + 1);
        let line_end = sql[token.end..]
            .find('\n')
            .map_or(sql.len(), |n| token.end + n);
        let after = sql[token.end..line_end].trim().trim_end_matches(';');
        let alone = sql[line_start..token.start].trim().is_empty()
            && (after.is_empty()
                || after.chars().all(|c| c.is_ascii_digit())
                || after.starts_with("--"));
        if alone {
            out.push(&sql[from..line_start]);
            from = line_end;
        }
    }
    out.push(&sql[from..]);
    out.into_iter().filter(|b| !b.trim().is_empty()).collect()
}

/// A one- to four-part name at `i`: its parts and the index after it.
/// `a..b` reads as `a`, ``, `b`.
pub fn name_at(tokens: &[Token], mut i: usize) -> Option<(Vec<String>, usize)> {
    let mut parts = vec![tokens.get(i).filter(|t| t.is_name())?.text.clone()];
    i += 1;
    while tokens.get(i).is_some_and(|t| t.is_sign('.')) {
        match tokens.get(i + 1) {
            Some(t) if t.is_name() => {
                parts.push(t.text.clone());
                i += 2;
            }
            Some(t) if t.is_sign('.') => {
                parts.push(String::new());
                i += 1;
            }
            _ => break,
        }
    }
    Some((parts, i))
}

/// The index after the group that opens at `i` (which must be `(`).
pub fn skip_group(tokens: &[Token], i: usize) -> usize {
    let mut depth = 0usize;
    for (ix, t) in tokens.iter().enumerate().skip(i) {
        if t.is_sign('(') {
            depth += 1;
        } else if t.is_sign(')') {
            depth = depth.saturating_sub(1);
            if depth == 0 {
                return ix + 1;
            }
        }
    }
    tokens.len()
}

/// `[name]`, with `]` doubled.
pub fn quote(name: &str) -> String {
    format!("[{}]", name.replace(']', "]]"))
}

/// `[schema].[name]`.
pub fn quote_pair(schema: &str, name: &str) -> String {
    format!("{}.{}", quote(schema), quote(name))
}

/// A string literal. Text outside ASCII gets the `N` prefix, so it cannot be
/// lost to a code page on the way in.
pub fn literal(text: &str) -> String {
    let prefix = if text.is_ascii() { "" } else { "N" };
    format!("{prefix}'{}'", text.replace('\'', "''"))
}

/// Text that is safe after `--`: one line only.
pub fn comment(text: &str) -> String {
    text.split(['\r', '\n'])
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strings_comments_and_brackets_hide_keywords() {
        let t = tokens("SELECT 'FROM x' /* FROM /* y */ z */ [from]]w] -- FROM q\n, \"a\"\"b\"");
        let words: Vec<(Kind, &str)> = t.iter().map(|t| (t.kind, t.text.as_str())).collect();
        assert_eq!(
            words,
            [
                (Kind::Word, "SELECT"),
                (Kind::Str, "FROM x"),
                (Kind::Quoted, "from]w"),
                (Kind::Sign, ","),
                (Kind::Quoted, "a\"b"),
            ]
        );
    }

    #[test]
    fn go_splits_only_on_its_own_line() {
        let sql = "SELECT 1\r\nGO\r\nSELECT 'x\nGO\ny' AS go\nGO 5\nSELECT 2";
        let b = batches(sql);
        assert_eq!(b.len(), 3, "{b:?}");
        assert!(b[1].contains("GO\ny"), "GO inside a string stays");
    }

    #[test]
    fn names_have_up_to_four_parts() {
        let t = tokens("db..[my table] x");
        let (parts, next) = name_at(&t, 0).unwrap();
        assert_eq!(parts, ["db", "", "my table"]);
        assert!(t[next].is("x"));
    }

    #[test]
    fn quoting_cannot_be_escaped() {
        assert_eq!(quote("a]b"), "[a]]b]");
        assert_eq!(literal("it's"), "'it''s'");
        assert_eq!(literal("é"), "N'é'");
        assert_eq!(comment("a\r\nDROP TABLE x"), "a DROP TABLE x");
    }
}
