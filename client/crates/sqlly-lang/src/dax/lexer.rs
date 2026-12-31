//! DAX lexer: where strings, quoted tables, bracketed columns, comments and
//! words begin and end. The query splitter, the read-only gate, the formatter
//! and the editor's highlighter all read these boundaries, so an `EVALUATE`
//! or a `;` inside a string, a comment or a name is never mistaken for
//! syntax. MDX and `$SYSTEM` metadata queries share the same literals.

/// One lexical token with its byte range in the source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Token {
    pub kind: TokenKind,
    pub start: usize,
    pub end: usize,
}

impl Token {
    /// The token's source text.
    pub fn text<'a>(&self, src: &'a str) -> &'a str {
        &src[self.start..self.end]
    }

    /// Whether this is the word `word`, ignoring case.
    pub fn is_word(&self, src: &str, word: &str) -> bool {
        self.kind == TokenKind::Ident && self.text(src).eq_ignore_ascii_case(word)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TokenKind {
    /// Word: keyword, function (`RANK.EQ`, `INFO.VIEW.TABLES`), unquoted
    /// table, variable, `$SYSTEM`.
    Ident,
    /// `'Sales Orders'`, with `''` for a quote. A string in MDX.
    QuotedName,
    /// `[Amount]`, with `]]` for a bracket.
    Bracketed,
    /// `"text"`, with `""` for a quote.
    String,
    Number,
    /// `@parameter`.
    Parameter,
    /// `// …` or `-- …` to the end of the line.
    LineComment,
    /// `/* … */`.
    BlockComment,
    LParen,
    RParen,
    LBrace,
    RBrace,
    Comma,
    Semicolon,
    /// `+ - * / ^ & && || = == <> < > <= >= => :=` and other punctuation.
    Op,
    Whitespace,
    /// A string, name or comment with no end, running to the end of the text
    /// (a `"` string also ends at a line break, so one typo does not swallow
    /// the rest of the script while it is being typed).
    Unterminated,
}

impl TokenKind {
    pub fn is_trivia(self) -> bool {
        self == TokenKind::Whitespace || self.is_comment()
    }

    pub fn is_comment(self) -> bool {
        matches!(self, TokenKind::LineComment | TokenKind::BlockComment)
    }
}

const TWO_CHAR_OPS: &[&str] = &["&&", "||", "==", "<>", "<=", ">=", "=>", ":="];

fn is_word_start(c: char) -> bool {
    c.is_alphabetic() || c == '_' || c == '$'
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Whitespace, plus the invisible characters pasted text brings along.
fn is_space(c: char) -> bool {
    c.is_whitespace() || matches!(c, '\u{feff}' | '\u{200b}' | '\u{200c}' | '\u{200d}')
}

/// Split `src` into tokens that cover every byte, in order.
pub fn lex(src: &str) -> Vec<Token> {
    let mut out = Vec::new();
    let mut at = 0;
    while let Some(c) = src[at..].chars().next() {
        let rest = &src[at..];
        let (kind, len) = match c {
            c if is_space(c) => (TokenKind::Whitespace, run(rest, is_space)),
            '/' if rest.starts_with("//") => (TokenKind::LineComment, line_len(rest)),
            '-' if rest.starts_with("--") => (TokenKind::LineComment, line_len(rest)),
            '/' if rest.starts_with("/*") => match rest[2..].find("*/") {
                Some(end) => (TokenKind::BlockComment, end + 4),
                None => (TokenKind::Unterminated, rest.len()),
            },
            '"' => delimited(rest, '"', TokenKind::String, true),
            '\'' => delimited(rest, '\'', TokenKind::QuotedName, true),
            '[' => delimited(rest, ']', TokenKind::Bracketed, true),
            '(' => (TokenKind::LParen, 1),
            ')' => (TokenKind::RParen, 1),
            '{' => (TokenKind::LBrace, 1),
            '}' => (TokenKind::RBrace, 1),
            ',' => (TokenKind::Comma, 1),
            ';' => (TokenKind::Semicolon, 1),
            '@' => (TokenKind::Parameter, 1 + run(&rest[1..], is_word_char)),
            c if c.is_ascii_digit() => (TokenKind::Number, number_len(rest)),
            '.' if rest[1..].starts_with(|c: char| c.is_ascii_digit()) => {
                (TokenKind::Number, number_len(rest))
            }
            c if is_word_start(c) => (TokenKind::Ident, word_len(rest)),
            c => {
                let two = TWO_CHAR_OPS.iter().any(|op| rest.starts_with(op));
                (TokenKind::Op, if two { 2 } else { c.len_utf8() })
            }
        };
        out.push(Token {
            kind,
            start: at,
            end: at + len,
        });
        at += len;
    }
    out
}

fn run(text: &str, keep: fn(char) -> bool) -> usize {
    text.find(|c| !keep(c)).unwrap_or(text.len())
}

fn line_len(text: &str) -> usize {
    text.find(['\n', '\r']).unwrap_or(text.len())
}

/// A literal opened by the first character of `text` and closed by `close`,
/// which is doubled to appear inside.
fn delimited(text: &str, close: char, kind: TokenKind, stop_at_line: bool) -> (TokenKind, usize) {
    let mut chars = text.char_indices().skip(1).peekable();
    while let Some((i, c)) = chars.next() {
        if c == close {
            if chars.peek().is_some_and(|&(_, next)| next == close) {
                chars.next();
                continue;
            }
            return (kind, i + close.len_utf8());
        }
        if stop_at_line && (c == '\n' || c == '\r') && !closes_later(&text[i..], close) {
            return (TokenKind::Unterminated, i);
        }
    }
    (TokenKind::Unterminated, text.len())
}

/// Whether `close` still appears in `text`: DAX strings may span lines, so a
/// line break only ends a literal that is never closed.
fn closes_later(text: &str, close: char) -> bool {
    text.contains(close)
}

fn number_len(text: &str) -> usize {
    let bytes = text.as_bytes();
    let digits = |mut i: usize| {
        while bytes.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
        i
    };
    let mut i = digits(0);
    if bytes.get(i) == Some(&b'.') {
        i = digits(i + 1);
    }
    if matches!(bytes.get(i), Some(b'e' | b'E')) {
        let sign = usize::from(matches!(bytes.get(i + 1), Some(b'+' | b'-')));
        let end = digits(i + 1 + sign);
        if end > i + 1 + sign {
            i = end;
        }
    }
    i
}

/// A word, taking in dotted function names (`BETA.DIST`).
fn word_len(text: &str) -> usize {
    let first = text.chars().next().map_or(0, char::len_utf8);
    let mut end = first + run(&text[first..], is_word_char);
    while let Some(after) = text[end..].strip_prefix('.') {
        if !after.starts_with(is_word_start) {
            break;
        }
        end += 1 + run(after, |c| is_word_char(c) || c == '$');
    }
    end
}

#[cfg(test)]
mod tests {
    use super::*;
    use TokenKind::*;

    fn kinds(src: &str) -> Vec<(TokenKind, &str)> {
        lex(src)
            .into_iter()
            .filter(|t| t.kind != Whitespace)
            .map(|t| (t.kind, &src[t.start..t.end]))
            .collect()
    }

    #[test]
    fn names_strings_and_comments() {
        assert_eq!(
            kinds("'It''s'[A]]b] & \"q\"\"q\" // c\n-- d\n/* e\n*/ RANK.EQ(1.5e-3, @p)"),
            vec![
                (QuotedName, "'It''s'"),
                (Bracketed, "[A]]b]"),
                (Op, "&"),
                (String, "\"q\"\"q\""),
                (LineComment, "// c"),
                (LineComment, "-- d"),
                (BlockComment, "/* e\n*/"),
                (Ident, "RANK.EQ"),
                (LParen, "("),
                (Number, "1.5e-3"),
                (Comma, ","),
                (Parameter, "@p"),
                (RParen, ")"),
            ]
        );
    }

    #[test]
    fn metadata_query_words() {
        assert_eq!(
            kinds("SELECT * FROM $SYSTEM.TMSCHEMA_TABLES"),
            vec![
                (Ident, "SELECT"),
                (Op, "*"),
                (Ident, "FROM"),
                (Ident, "$SYSTEM.TMSCHEMA_TABLES"),
            ]
        );
    }

    #[test]
    fn an_open_quote_stops_at_its_line_unless_it_closes_later() {
        assert_eq!(
            kinds("\"abc\nEVALUATE T"),
            vec![(Unterminated, "\"abc"), (Ident, "EVALUATE"), (Ident, "T")]
        );
        assert_eq!(kinds("\"a\nb\""), vec![(String, "\"a\nb\"")]);
        assert_eq!(kinds("/* a"), vec![(Unterminated, "/* a")]);
    }

    #[test]
    fn every_byte_belongs_to_one_token() {
        for src in [
            "é🎉 ü\r\n[\"'`|;(){}",
            "a..b.1.",
            "1e+ @ $ .5",
            "\u{feff}EVALUATE T",
        ] {
            let tokens = lex(src);
            let mut at = 0;
            for t in &tokens {
                assert_eq!(t.start, at);
                assert!(t.end > t.start);
                at = t.end;
            }
            assert_eq!(at, src.len());
        }
    }
}
