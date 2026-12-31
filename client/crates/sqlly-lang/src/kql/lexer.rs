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
    /// ```` ```…``` ```` (which takes the `h` and `@` prefixes too).
    String,
    /// Integer, real, hex or timespan literal (`7d`, `1.5h`, `10ms`).
    Number,
    /// `// …` to the next [line break](is_line_break).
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
    "macro-expand",
    "granny-asc",
    "granny-desc",
    "in~",
];

/// The service's own list, in its own spelling: with any other ending, digits
/// and letters are a name (`5D`, `7us`).
const TIMESPAN_SUFFIXES: &[&str] = &[
    "nanoseconds",
    "nanosecond",
    "nanosec",
    "nanos",
    "nano",
    "microseconds",
    "microsecond",
    "microsec",
    "micros",
    "micro",
    "milliseconds",
    "millisecond",
    "millisec",
    "millis",
    "milli",
    "seconds",
    "second",
    "sec",
    "minutes",
    "minute",
    "min",
    "hours",
    "hour",
    "hrs",
    "hr",
    "days",
    "day",
    "ticks",
    "tick",
    "ms",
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

#[inline]
fn is_ascii_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b == b'$'
}

#[inline]
fn is_ascii_ident_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn is_ident_start(c: char) -> bool {
    c.is_alphabetic() || c == '_' || c == '$'
}

fn is_ident_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// What the service ends a line at, and with it a `//` comment
/// (<https://github.com/microsoft/Kusto-Query-Language/blob/master/grammar/KqlTokens.g4>).
/// Every reader of KQL asks here: one that misses a line break takes the code
/// after it for a comment. A quoted string ends only at `\r` and `\n`.
pub fn is_line_break(c: char) -> bool {
    matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}')
}

/// Length of the line `s` starts with, its line break left out.
pub fn line_len(s: &str) -> usize {
    s.find(is_line_break).unwrap_or(s.len())
}

/// The lines of `text` as the service counts them, each with its line break.
pub fn lines_inclusive(text: &str) -> impl Iterator<Item = &str> {
    let mut rest = text;
    std::iter::from_fn(move || {
        if rest.is_empty() {
            return None;
        }
        let len = line_len(rest);
        let after = &rest[len..];
        let own = if after.starts_with("\r\n") {
            2
        } else {
            after.chars().next().map_or(0, char::len_utf8)
        };
        let (line, next) = rest.split_at(len + own);
        rest = next;
        Some(line)
    })
}

/// Lex the whole input. Never fails: malformed input yields `Unknown` tokens
/// and every byte is covered by exactly one token.
pub fn lex(src: &str) -> Vec<Token> {
    let bytes = src.as_bytes();
    let mut out = Vec::with_capacity(src.len() / 4);
    let mut i = 0;
    // Whether the last significant token was a `|`: the next word names a
    // stage operator.
    let mut after_pipe = false;
    while i < bytes.len() {
        let start = i;
        let b = bytes[i];
        let kind = if b.is_ascii_whitespace() {
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            while i < bytes.len() && bytes[i] >= 0x80 {
                let Some(ch) = src[i..].chars().next() else {
                    break;
                };
                if !is_space(ch) {
                    break;
                }
                i += ch.len_utf8();
                while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
            }
            TokenKind::Whitespace
        } else if b >= 0x80 && src[i..].chars().next().is_some_and(is_space) {
            while i < bytes.len() {
                if bytes[i].is_ascii_whitespace() {
                    i += 1;
                } else if bytes[i] >= 0x80 {
                    let Some(ch) = src[i..].chars().next() else {
                        break;
                    };
                    if !is_space(ch) {
                        break;
                    }
                    i += ch.len_utf8();
                } else {
                    break;
                }
            }
            TokenKind::Whitespace
        } else if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
            i += line_len(&src[i..]);
            TokenKind::Comment
        } else if matches!(b, b'"' | b'\'' | b'@' | b'h' | b'H' | b'`' | b'~')
            && let Some(len) = string_literal_len(&src[i..])
        {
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
        } else if let Some(len) = digit_name_len(&src[i..]) {
            i += len;
            TokenKind::Ident
        } else if b == b'.' && digit_name_len(&src[i + 1..]).is_some() {
            // `database('d').2024Sales`
            i += 1;
            TokenKind::Dot
        } else if b.is_ascii_digit() || (b == b'.' && next_is_digit(src, i + 1)) {
            i += number_len(&src[i..]);
            TokenKind::Number
        } else if is_ascii_ident_start(b)
            || (b >= 0x80 && src[i..].chars().next().is_some_and(is_ident_start))
        {
            let len = ident_len(&src[i..]);
            i += if after_pipe {
                len.max(stage_operator_len(&src[i..]))
            } else {
                len
            };
            TokenKind::Ident
        } else {
            match b {
                b'|' => {
                    i += 1;
                    TokenKind::Pipe
                }
                b';' => {
                    i += 1;
                    TokenKind::Semicolon
                }
                b',' => {
                    i += 1;
                    TokenKind::Comma
                }
                b'(' => {
                    i += 1;
                    TokenKind::LParen
                }
                b')' => {
                    i += 1;
                    TokenKind::RParen
                }
                b'[' => {
                    i += 1;
                    TokenKind::LBracket
                }
                b']' => {
                    i += 1;
                    TokenKind::RBracket
                }
                b'{' => {
                    i += 1;
                    TokenKind::LBrace
                }
                b'}' => {
                    i += 1;
                    TokenKind::RBrace
                }
                _ => {
                    if matches!(b, b'!' | b'=' | b'<' | b'>' | b'.')
                        && let Some(op) =
                            MULTI_CHAR_OPS.iter().find(|op| src[i..].starts_with(**op))
                    {
                        // `!has` must not swallow the start of `!hasprefix`.
                        let after = i + op.len();
                        let word_op = op.as_bytes().last().is_some_and(u8::is_ascii_alphabetic);
                        if word_op && next_is_ident_char(src, after) {
                            i += 1;
                        } else {
                            i = after;
                        }
                        TokenKind::Op
                    } else if b == b'.' {
                        i += 1;
                        TokenKind::Dot
                    } else if b.is_ascii_punctuation() {
                        i += 1;
                        TokenKind::Op
                    } else if b < 0x80 {
                        i += 1;
                        TokenKind::Unknown
                    } else {
                        i += src[i..].chars().next().map_or(1, char::len_utf8);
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

#[inline]
fn next_is_ident_char(src: &str, idx: usize) -> bool {
    let bytes = src.as_bytes();
    match bytes.get(idx).copied() {
        None => false,
        Some(b) if b < 0x80 => is_ascii_ident_char(b),
        Some(_) => src[idx..].chars().next().is_some_and(is_ident_char),
    }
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
        let bytes = s.as_bytes();
        let Some(&first) = bytes.first() else {
            return 0;
        };
        let mut len = if first < 0x80 {
            if first.is_ascii_alphabetic() || first == b'_' {
                1
            } else {
                return 0;
            }
        } else {
            let Some(ch) = s.chars().next() else {
                return 0;
            };
            if ch.is_alphabetic() || ch == '_' {
                ch.len_utf8()
            } else {
                return 0;
            }
        };
        while len < bytes.len() {
            let b = bytes[len];
            if b < 0x80 {
                if is_ascii_ident_char(b) {
                    len += 1;
                } else {
                    break;
                }
            } else {
                let Some(ch) = s[len..].chars().next() else {
                    break;
                };
                if is_ident_char(ch) {
                    len += ch.len_utf8();
                } else {
                    break;
                }
            }
        }
        len
    };
    let mut len = word(s);
    if len == 0 {
        return 0;
    }
    let mut joined = false;
    while s.as_bytes().get(len) == Some(&b'-') {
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

/// Length of a name that starts with digits (`2024Sales`) at the start of
/// `s`. The service reads one where digits run into letters without being a
/// number or a timespan.
fn digit_name_len(s: &str) -> Option<usize> {
    let digits = s.bytes().take_while(u8::is_ascii_digit).count();
    let next = *s.as_bytes().get(digits)?;
    if digits == 0 || !(next.is_ascii_alphabetic() || next == b'_') {
        return None;
    }
    let number = number_len(s);
    let bare_hex = number == 2 && matches!(next, b'x' | b'X') && s.starts_with('0');
    (bare_hex || next_is_ident_char(s, number))
        .then(|| s.find(|c: char| !is_ident_char(c)).unwrap_or(s.len()))
}

/// `Some(Ok(len))` for a terminated string literal at the start of `s`,
/// `Some(Err(len))` for an unterminated one (a quoted one runs to the end of
/// its line, a multi-line one to the end of `s`), `None` when `s` does not
/// start a string.
pub(crate) fn string_literal_len(s: &str) -> Option<Result<usize, usize>> {
    let b = s.as_bytes();
    let mut prefix = 0;
    let mut verbatim = false;
    // Obfuscated `h"…"` / `H'…'`, verbatim `@"…"`, and the combination `h@"…"`.
    if matches!(b.first(), Some(b'h' | b'H'))
        && matches!(b.get(1), Some(b'"' | b'\'' | b'@' | b'`' | b'~'))
    {
        prefix = 1;
    }
    if b.get(prefix) == Some(&b'@') && matches!(b.get(prefix + 1), Some(b'"' | b'\'' | b'`' | b'~'))
    {
        verbatim = true;
        prefix += 1;
    }
    for fence in ["```", "~~~"] {
        if s[prefix..].starts_with(fence) {
            let body = prefix + fence.len();
            return Some(match s[body..].find(fence) {
                Some(at) => Ok(body + at + fence.len()),
                None => Err(s.len()),
            });
        }
    }
    let quote = *b.get(prefix)?;
    if quote != b'"' && quote != b'\'' {
        return None;
    }
    let mut i = prefix + 1;
    while i < b.len() {
        let ch = b[i];
        if matches!(ch, b'\n' | b'\r') {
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
    if rest.as_bytes().first().is_some_and(u8::is_ascii_alphabetic) {
        for suffix in TIMESPAN_SUFFIXES {
            if rest.get(..suffix.len()).is_some_and(|p| p == *suffix)
                && !next_is_ident_char(rest, suffix.len())
            {
                return i + suffix.len();
            }
        }
    }
    i
}

fn ident_len(s: &str) -> usize {
    let bytes = s.as_bytes();
    let Some(&first) = bytes.first() else {
        return 0;
    };
    let mut len = if first < 0x80 {
        1
    } else {
        s.chars().next().map_or(0, char::len_utf8)
    };
    while len < bytes.len() {
        let b = bytes[len];
        if b < 0x80 {
            if is_ascii_ident_char(b) {
                len += 1;
            } else {
                break;
            }
        } else {
            let Some(ch) = s[len..].chars().next() else {
                break;
            };
            if is_ident_char(ch) {
                len += ch.len_utf8();
            } else {
                break;
            }
        }
    }
    // Join a hyphenated keyword written without spaces.
    if matches!(bytes.get(len), Some(b'-' | b'~')) {
        for word in COMPOUND_WORDS {
            if s.get(..word.len())
                .is_some_and(|p| p.eq_ignore_ascii_case(word))
            {
                let complete = !next_is_ident_char(s, word.len());
                if complete && word.len() > len {
                    return word.len();
                }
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
    fn hyphenated_words_that_need_no_pipe_are_one_token() {
        let k = kinds("macro-expand G as X (X.T | sort by a granny-asc, b granny-desc)");
        for word in ["macro-expand", "granny-asc", "granny-desc"] {
            assert!(k.contains(&(TokenKind::Ident, word)), "{word}");
        }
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
        assert_eq!(kinds("5min")[0], (TokenKind::Number, "5min"));
    }

    #[test]
    fn digits_that_run_into_letters_are_a_name() {
        for name in ["2024Sales", "5days_ago", "5D", "1e5x", "0x", "7_"] {
            assert_eq!(kinds(name), [(TokenKind::Ident, name)]);
        }
        let k = kinds("database('d').2024Sales | take 1");
        assert_eq!(k[4], (TokenKind::Dot, "."));
        assert_eq!(k[5], (TokenKind::Ident, "2024Sales"));
        assert_eq!(kinds(".5")[0], (TokenKind::Number, ".5"));
        assert_eq!(kinds(".5h")[0], (TokenKind::Number, ".5h"));
    }

    #[test]
    fn a_comment_ends_at_every_line_break_of_the_service() {
        for end in ["\n", "\r", "\r\n", "\u{2028}", "\u{2029}"] {
            let src = format!("T // a{end}| take 1");
            let k = kinds(&src);
            assert_eq!(k[1], (TokenKind::Comment, "// a"), "{end:?}");
            assert_eq!(k[2], (TokenKind::Pipe, "|"), "{end:?}");
            let text = format!("a{end}{end}b{end}");
            let lines: Vec<_> = lines_inclusive(&text).collect();
            assert_eq!(lines, [format!("a{end}"), end.into(), format!("b{end}")]);
        }
    }

    #[test]
    fn a_quoted_string_ends_with_its_line_but_not_at_a_line_separator() {
        assert_eq!(kinds("'a\u{2028}| b'")[0].0, TokenKind::String);
        assert_eq!(kinds("'a\r| b'")[0], (TokenKind::Unknown, "'a"));
        assert_eq!(kinds("@'a\r| b'")[0], (TokenKind::Unknown, "@'a"));
    }

    #[test]
    fn string_forms() {
        assert_eq!(kinds(r#"h"secret""#)[0].0, TokenKind::String);
        assert_eq!(kinds(r#"@'C:\path'"#)[0].0, TokenKind::String);
        assert_eq!(kinds(r#""esc\"aped""#)[0].0, TokenKind::String);
        assert_eq!(kinds("```multi\n|line```")[0].0, TokenKind::String);
        for one in ["h```a\nb```", "@~~~a'b~~~", "H@```a```"] {
            assert_eq!(kinds(one), [(TokenKind::String, one)]);
        }
        assert_eq!(kinds("h```open\nT").len(), 1);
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
