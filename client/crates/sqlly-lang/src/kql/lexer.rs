//! KQL lexer: where literals, comments, identifiers and punctuation begin and
//! end. Pipeline splitting, the debugger's prefix planner and the editor's
//! highlighter all read these boundaries, so a `|` inside a string, a comment
//! or a bracketed name never splits a stage.

/// One lexical token with its byte range in the source.
#[derive(Debug, Clone, PartialEq, Eq)]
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
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenKind {
    /// Identifier or keyword, including hyphenated operator names such as
    /// `project-away` and `mv-expand`, and `$left` / `$right`.
    Ident,
    /// `"…"`, `'…'`, verbatim `@"…"`, obfuscated `h"…"`, or multi-line
    /// ```` ```…``` ````.
    String,
    /// Integer, real, hex or timespan literal (`7d`, `1.5h`, `10ms`).
    Number,
    /// `// …` to end of line.
    Comment,
    Pipe,
    Semicolon,
    Comma,
    Dot,
    LParen,
    RParen,
    LBracket,
    RBracket,
    LBrace,
    RBrace,
    /// Any other operator or punctuation (`==`, `=~`, `!has`, `=`, `<`, …).
    Op,
    Whitespace,
    /// An unterminated string or a byte the lexer does not recognize. Kept so
    /// every byte of the input belongs to exactly one token.
    Unknown,
}

impl TokenKind {
    pub fn is_trivia(self) -> bool {
        matches!(self, TokenKind::Whitespace | TokenKind::Comment)
    }
}

/// Hyphenated (and `in~`) words KQL treats as one operator or keyword. Joined only when
/// written without spaces (`project-away`), so `x - away` stays arithmetic.
/// This list covers the words that can appear anywhere; right after a `|`
/// any `word-word` run is one operator name (see [`stage_operator_len`]), so
/// an operator missing here is still never split.
const COMPOUND_WORDS: &[&str] = &[
    "project-away",
    "project-keep",
    "project-rename",
    "project-reorder",
    "project-smart",
    "mv-expand",
    "mv-apply",
    "make-series",
    "make-graph",
    "graph-match",
    "graph-merge",
    "graph-to-table",
    "graph-shortest-paths",
    "parse-where",
    "parse-kv",
    "top-nested",
    "top-hitters",
    "sample-distinct",
    "find-in",
    "in~",
];

const TIMESPAN_SUFFIXES: &[&str] = &[
    "microseconds",
    "microsecond",
    "milliseconds",
    "millisecond",
    "seconds",
    "second",
    "minutes",
    "minute",
    "hours",
    "hour",
    "days",
    "day",
    "ticks",
    "tick",
    "micros",
    "milli",
    "ms",
    "us",
    "d",
    "h",
    "m",
    "s",
];

const MULTI_CHAR_OPS: &[&str] = &[
    "!contains_cs",
    "!startswith_cs",
    "!endswith_cs",
    "!has_cs",
    "!contains",
    "!startswith",
    "!endswith",
    "!between",
    "!has",
    "!in~",
    "!in",
    "!~",
    "!=",
    "==",
    "=~",
    "=>",
    "<=",
    ">=",
    "<>",
    "..",
];

fn is_ident_start(c: char) -> bool {
    c.is_alphabetic() || c == '_' || c == '$'
}

fn is_ident_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Lex the whole input. Never fails: malformed input yields `Unknown` tokens
/// and every byte is covered by exactly one token.
pub fn lex(src: &str) -> Vec<Token> {
    let bytes = src.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    // Whether the last significant token was a `|`: the next word names a
    // stage operator.
    let mut after_pipe = false;
    while i < src.len() {
        let start = i;
        let c = src[i..].chars().next().unwrap_or('\0');
        let kind = if is_space(c) {
            while let Some(ch) = src[i..].chars().next() {
                if !is_space(ch) {
                    break;
                }
                i += ch.len_utf8();
            }
            TokenKind::Whitespace
        } else if src[i..].starts_with("//") {
            while i < src.len() && bytes[i] != b'\n' {
                i += src[i..].chars().next().map_or(1, char::len_utf8);
            }
            TokenKind::Comment
        } else if src[i..].starts_with("```") || src[i..].starts_with("~~~") {
            let fence = &src[i..i + 3];
            match src[i + 3..].find(fence) {
                Some(rel) => {
                    i += 3 + rel + 3;
                    TokenKind::String
                }
                None => {
                    i = src.len();
                    TokenKind::Unknown
                }
            }
        } else if let Some(len) = string_literal_len(&src[i..]) {
            match len {
                Ok(n) => {
                    i += n;
                    TokenKind::String
                }
                Err(n) => {
                    i += n;
                    TokenKind::Unknown
                }
            }
        } else if c.is_ascii_digit() || (c == '.' && next_is_digit(src, i + 1)) {
            i += number_len(&src[i..]);
            TokenKind::Number
        } else if is_ident_start(c) {
            let len = ident_len(&src[i..]);
            i += if after_pipe {
                len.max(stage_operator_len(&src[i..]))
            } else {
                len
            };
            TokenKind::Ident
        } else {
            match c {
                '|' => {
                    i += 1;
                    TokenKind::Pipe
                }
                ';' => {
                    i += 1;
                    TokenKind::Semicolon
                }
                ',' => {
                    i += 1;
                    TokenKind::Comma
                }
                '(' => {
                    i += 1;
                    TokenKind::LParen
                }
                ')' => {
                    i += 1;
                    TokenKind::RParen
                }
                '[' => {
                    i += 1;
                    TokenKind::LBracket
                }
                ']' => {
                    i += 1;
                    TokenKind::RBracket
                }
                '{' => {
                    i += 1;
                    TokenKind::LBrace
                }
                '}' => {
                    i += 1;
                    TokenKind::RBrace
                }
                _ => {
                    if let Some(op) = MULTI_CHAR_OPS.iter().find(|op| src[i..].starts_with(**op)) {
                        // `!has` must not swallow the start of `!hasprefix`.
                        let after = i + op.len();
                        let word_op = op.chars().last().is_some_and(char::is_alphabetic);
                        if word_op && src[after..].chars().next().is_some_and(is_ident_char) {
                            i += 1;
                        } else {
                            i = after;
                        }
                        TokenKind::Op
                    } else if c == '.' {
                        i += 1;
                        TokenKind::Dot
                    } else if c.is_ascii_punctuation() {
                        i += 1;
                        TokenKind::Op
                    } else {
                        i += c.len_utf8();
                        TokenKind::Unknown
                    }
                }
            }
        };
        if !kind.is_trivia() {
            after_pipe = kind == TokenKind::Pipe;
        }
        out.push(Token {
            kind,
            start,
            end: i,
        });
    }
    out
}

/// Whitespace as the lexer sees it: Unicode whitespace plus the invisible
/// characters (byte-order mark, zero-width space and joiners) that would
/// otherwise hide a statement's first token behind an `Unknown` one.
fn is_space(c: char) -> bool {
    c.is_whitespace() || super::directives::is_invisible(c)
}

/// Length of a `word(-word)+` run written without spaces at the start of
/// `s`, or 0 when there is no hyphen to join. Only used right after a `|`,
/// where the word is a stage operator name and never arithmetic.
fn stage_operator_len(s: &str) -> usize {
    let word = |s: &str| -> usize {
        let mut len = 0;
        for (idx, ch) in s.char_indices() {
            let ok = if idx == 0 {
                ch.is_alphabetic() || ch == '_'
            } else {
                is_ident_char(ch)
            };
            if !ok {
                break;
            }
            len = idx + ch.len_utf8();
        }
        len
    };
    let mut len = word(s);
    if len == 0 {
        return 0;
    }
    let mut joined = false;
    while s[len..].starts_with('-') {
        let next = word(&s[len + 1..]);
        if next == 0 {
            break;
        }
        len += 1 + next;
        joined = true;
    }
    if joined { len } else { 0 }
}

fn next_is_digit(src: &str, i: usize) -> bool {
    src.as_bytes().get(i).is_some_and(u8::is_ascii_digit)
}

/// `Some(Ok(len))` for a terminated string literal at the start of `s`,
/// `Some(Err(len))` for an unterminated one (runs to end of line), `None` when
/// `s` does not start a string.
pub(crate) fn string_literal_len(s: &str) -> Option<Result<usize, usize>> {
    let b = s.as_bytes();
    let mut prefix = 0;
    let mut verbatim = false;
    // Obfuscated `h"…"` / `H'…'`, verbatim `@"…"`, and the combination `h@"…"`.
    if matches!(b.first(), Some(b'h' | b'H')) && matches!(b.get(1), Some(b'"' | b'\'' | b'@')) {
        prefix = 1;
    }
    if b.get(prefix) == Some(&b'@') && matches!(b.get(prefix + 1), Some(b'"' | b'\'')) {
        verbatim = true;
        prefix += 1;
    }
    let quote = *b.get(prefix)?;
    if quote != b'"' && quote != b'\'' {
        return None;
    }
    let mut i = prefix + 1;
    while i < b.len() {
        let ch = b[i];
        if ch == b'\n' {
            return Some(Err(i));
        }
        if verbatim {
            if ch == quote {
                if b.get(i + 1) == Some(&quote) {
                    i += 2;
                    continue;
                }
                return Some(Ok(i + 1));
            }
        } else if ch == b'\\' {
            // A backslash never carries a string onto the next line.
            if matches!(b.get(i + 1), Some(b'\n' | b'\r')) {
                return Some(Err(i + 1));
            }
            i += 2;
            continue;
        } else if ch == quote {
            return Some(Ok(i + 1));
        }
        i += 1;
    }
    Some(Err(b.len()))
}

fn number_len(s: &str) -> usize {
    let b = s.as_bytes();
    if s.starts_with("0x") || s.starts_with("0X") {
        let mut i = 2;
        while i < b.len() && b[i].is_ascii_hexdigit() {
            i += 1;
        }
        return i;
    }
    let mut i = 0;
    while i < b.len() && b[i].is_ascii_digit() {
        i += 1;
    }
    if i < b.len() && b[i] == b'.' && next_is_digit(s, i + 1) {
        i += 1;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
    }
    if i < b.len() && (b[i] == b'e' || b[i] == b'E') {
        let mut j = i + 1;
        if j < b.len() && (b[j] == b'+' || b[j] == b'-') {
            j += 1;
        }
        if next_is_digit(s, j) {
            i = j;
            while i < b.len() && b[i].is_ascii_digit() {
                i += 1;
            }
        }
    }
    // Timespan suffix: longest match that is not followed by an identifier char.
    let rest = &s[i..];
    for suffix in TIMESPAN_SUFFIXES {
        if rest
            .get(..suffix.len())
            .is_some_and(|p| p.eq_ignore_ascii_case(suffix))
        {
            let after = &rest[suffix.len()..];
            if !after.chars().next().is_some_and(is_ident_char) {
                return i + suffix.len();
            }
        }
    }
    i
}

fn ident_len(s: &str) -> usize {
    let mut len = 0;
    for (idx, ch) in s.char_indices() {
        if idx == 0 || is_ident_char(ch) {
            len = idx + ch.len_utf8();
        } else {
            break;
        }
    }
    // Join a hyphenated keyword written without spaces.
    for word in COMPOUND_WORDS {
        if s.get(..word.len())
            .is_some_and(|p| p.eq_ignore_ascii_case(word))
        {
            let after = &s[word.len()..];
            let complete = !after.chars().next().is_some_and(is_ident_char);
            if complete && word.len() > len {
                return word.len();
            }
        }
    }
    len
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(src: &str) -> Vec<(TokenKind, &str)> {
        lex(src)
            .into_iter()
            .filter(|t| t.kind != TokenKind::Whitespace)
            .map(|t| (t.kind, &src[t.start..t.end]))
            .collect()
    }

    #[test]
    fn covers_every_byte() {
        let src = "T | where x == \"a|b\" // c|d\n| project-away ['col|x'] ; é 🙂 \"open";
        let toks = lex(src);
        let mut at = 0;
        for t in &toks {
            assert_eq!(t.start, at);
            at = t.end;
        }
        assert_eq!(at, src.len());
    }

    #[test]
    fn pipes_inside_literals_are_not_pipes() {
        let src = "T | where s == 'a|b' and t == @\"c\"\"|d\" // e|f";
        let pipes = lex(src)
            .iter()
            .filter(|t| t.kind == TokenKind::Pipe)
            .count();
        assert_eq!(pipes, 1);
    }

    #[test]
    fn hyphen_words_and_arithmetic() {
        assert_eq!(kinds("project-away")[0], (TokenKind::Ident, "project-away"));
        assert_eq!(kinds("mv-expand")[0], (TokenKind::Ident, "mv-expand"));
        let k = kinds("x - away");
        assert_eq!(k.len(), 3);
        let k = kinds("project-awayish");
        assert_eq!(k[0], (TokenKind::Ident, "project"));
    }

    #[test]
    fn any_hyphenated_word_after_a_pipe_is_one_operator() {
        let k = kinds("T | project-by-names \"a*\" | graph-mark-components | where a-b > 1");
        assert!(k.contains(&(TokenKind::Ident, "project-by-names")));
        assert!(k.contains(&(TokenKind::Ident, "graph-mark-components")));
        // Past the operator word a hyphen is arithmetic again.
        assert!(k.contains(&(TokenKind::Ident, "a")));
        assert!(k.contains(&(TokenKind::Op, "-")));
        // A trailing hyphen or a number is not joined.
        assert_eq!(kinds("T | take-1")[2], (TokenKind::Ident, "take"));
        assert_eq!(kinds("T | x- y")[2], (TokenKind::Ident, "x"));
    }

    #[test]
    fn invisible_characters_are_whitespace() {
        let k = kinds("\u{FEFF}\u{200B}.drop table T");
        assert_eq!(k[0], (TokenKind::Dot, "."));
    }

    #[test]
    fn a_backslash_does_not_carry_a_string_across_a_line() {
        let k = kinds("T | where s == \"abc\\\n| take 5");
        assert!(k.contains(&(TokenKind::Pipe, "|")));
        assert_eq!(k.iter().filter(|t| t.0 == TokenKind::Pipe).count(), 2);
        assert!(k.contains(&(TokenKind::Ident, "take")));
        let k = kinds("print \"a\\\r\nT");
        assert_eq!(k.last().unwrap(), &(TokenKind::Ident, "T"));
    }

    #[test]
    fn timespans_and_numbers() {
        assert_eq!(kinds("ago(7d)")[2], (TokenKind::Number, "7d"));
        assert_eq!(kinds("1.5h")[0], (TokenKind::Number, "1.5h"));
        assert_eq!(kinds("10ms")[0], (TokenKind::Number, "10ms"));
        assert_eq!(kinds("0x1F")[0], (TokenKind::Number, "0x1F"));
        assert_eq!(kinds("1e5")[0], (TokenKind::Number, "1e5"));
        // A trailing identifier is not a timespan suffix.
        assert_eq!(kinds("5days_ago").len(), 2);
    }

    #[test]
    fn string_forms() {
        assert_eq!(kinds(r#"h"secret""#)[0].0, TokenKind::String);
        assert_eq!(kinds(r#"@'C:\path'"#)[0].0, TokenKind::String);
        assert_eq!(kinds(r#""esc\"aped""#)[0].0, TokenKind::String);
        assert_eq!(kinds("```multi\n|line```")[0].0, TokenKind::String);
        assert_eq!(kinds("\"open\nT")[0].0, TokenKind::Unknown);
    }

    #[test]
    fn negated_word_operators() {
        let k = kinds("a !has 'x' and b !hasprefix 'y' and c !~ 'z'");
        assert!(k.contains(&(TokenKind::Op, "!has")));
        assert!(k.contains(&(TokenKind::Op, "!~")));
        assert!(k.contains(&(TokenKind::Ident, "hasprefix")));
    }
}
