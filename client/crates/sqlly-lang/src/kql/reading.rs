//! What the readers that guard something (read-only rules, table rules,
//! masks) need besides tokens: the names a text uses, however they are
//! written, and whether SQLLY and the service are sure to read it alike.

use super::lexer::{Token, TokenKind};

/// Words that make one literal of everything up to the next `)`, quotes and
/// comment marks included: `long(')`
/// (<https://github.com/microsoft/Kusto-Query-Language>, `TokenParser.ScanGoo`).
const LITERAL_WORDS: &[&str] = &[
    "bool", "boolean", "date", "datetime", "decimal", "double", "guid", "int", "int32", "int64",
    "long", "real", "time", "timespan", "uint", "uint64", "uniqueid", "uuid",
];

/// The first token of `src` after which the service may read other code than
/// SQLLY does. `None` for every text the service accepts, apart from odd ones
/// written to mislead: a check that cannot tell what runs must not pass it.
pub fn unsure<'t>(src: &str, tokens: &'t [Token]) -> Option<&'t Token> {
    tokens.iter().find(|token| {
        match token.kind {
            TokenKind::Unknown => true,
            // An escape the service does not know ends the string for it.
            TokenKind::String => string_value(token.text(src)).is_none(),
            // A client directive (`#connect …`) runs to the end of its line.
            TokenKind::Op => token.text(src) == "#",
            TokenKind::Ident if token.text(src).eq_ignore_ascii_case("typeof") => {
                // Raw text up to the first `)` as well, but with columns in it.
                src[token.end..].starts_with('(') && !ends_at_its_bracket(src, tokens, token.end)
            }
            TokenKind::Ident => {
                LITERAL_WORDS
                    .iter()
                    .any(|word| word.eq_ignore_ascii_case(token.text(src)))
                    && src[token.end..]
                        .strip_prefix('(')
                        .is_some_and(|own| !is_plain_literal(own))
            }
            _ => false,
        }
    })
}

/// Whether the first `)` behind `from` is a bracket to SQLLY too, and not a
/// part of a string or a comment.
fn ends_at_its_bracket(src: &str, tokens: &[Token], from: usize) -> bool {
    let Some(length) = src[from..].find(')') else {
        return false;
    };
    let close = from + length;
    let bracket = tokens.iter().find(|token| token.end > close);
    !src[from..close].contains("//")
        && bracket.is_some_and(|token| token.start == close && token.kind == TokenKind::RParen)
}

/// Whether what stands before the first `)` of `s` is one literal to SQLLY
/// too. At most, it is one string without anything special in it.
fn is_plain_literal(s: &str) -> bool {
    let Some((own, _)) = s.split_once(')') else {
        return false;
    };
    let own = own.trim();
    let bare = ['\'', '"']
        .into_iter()
        .find_map(|quote| own.strip_prefix(quote)?.strip_suffix(quote))
        .unwrap_or(own);
    !bare.contains(['\'', '"', '`', '~', '\\', '#', '(', '[', ']', '{', '}'])
        && !bare.contains("//")
}

/// The value of a KQL string literal in any of its forms (`'…'`, `"…"`,
/// `@'…'`, `h"…"`, ```` ```…``` ````), escapes decoded as the service does.
/// `None` when it has an escape the service does not know, or does not end.
pub fn string_value(literal: &str) -> Option<String> {
    let s = literal.strip_prefix(['h', 'H']).unwrap_or(literal);
    let (verbatim, s) = match s.strip_prefix('@') {
        Some(rest) => (true, rest),
        None => (false, s),
    };
    for fence in ["```", "~~~"] {
        if let Some(body) = s.strip_prefix(fence) {
            return body.strip_suffix(fence).map(str::to_string);
        }
    }
    let quote = s.chars().next().filter(|c| matches!(c, '"' | '\''))?;
    let body = s[1..].strip_suffix(quote)?;
    if verbatim {
        let doubled: String = [quote, quote].iter().collect();
        return Some(body.replace(&doubled, &quote.to_string()));
    }
    let mut out = String::with_capacity(body.len());
    let mut rest = body;
    while let Some(at) = rest.find('\\') {
        out.push_str(&rest[..at]);
        let (c, len) = escape(&rest[at + 1..])?;
        out.push(c);
        rest = &rest[at + 1 + len..];
    }
    out.push_str(rest);
    Some(out)
}

/// The number in `digits` hexadecimal digits after the first letter of `s`.
fn hex_code(s: &str, digits: usize) -> Option<u32> {
    let own = s.get(1..=digits)?;
    let all = own.bytes().all(|b| b.is_ascii_hexdigit());
    all.then(|| u32::from_str_radix(own, 16).ok()).flatten()
}

/// The character an escape stands for and its length, without the backslash.
fn escape(s: &str) -> Option<(char, usize)> {
    let hex = |digits: usize| Some((char::from_u32(hex_code(s, digits)?)?, digits + 1));
    Some(match s.chars().next()? {
        c @ ('\'' | '"' | '\\') => (c, 1),
        'a' => ('\u{7}', 1),
        'b' => ('\u{8}', 1),
        'f' => ('\u{c}', 1),
        'n' => ('\n', 1),
        'r' => ('\r', 1),
        't' => ('\t', 1),
        'v' => ('\u{b}', 1),
        'x' => return hex(2),
        'u' => {
            let high = hex_code(s, 4)?;
            let low = || s[5..].strip_prefix('\\').and_then(|s| hex_code(s, 4));
            match char::from_u32(high) {
                Some(c) => (c, 5),
                // One character above U+FFFF, as its two UTF-16 halves.
                None => match low().filter(|low| s.as_bytes()[6] == b'u' && *low >= 0xDC00) {
                    Some(low) if high < 0xDC00 && low < 0xE000 => {
                        let code = 0x1_0000 + ((high - 0xD800) << 10) + (low - 0xDC00);
                        (char::from_u32(code)?, 11)
                    }
                    _ => (char::REPLACEMENT_CHARACTER, 5),
                },
            }
        }
        'U' => return hex(8),
        first @ '0'..='7' => {
            let most = if first <= '3' { 3 } else { 2 };
            let digits = s
                .bytes()
                .take(most)
                .take_while(|b| (b'0'..=b'7').contains(b))
                .count();
            // Another digit after a short one is read in two ways.
            if digits < 3 && s.as_bytes().get(digits).is_some_and(u8::is_ascii_digit) {
                return None;
            }
            let code = u32::from_str_radix(&s[..digits], 8).ok()?;
            (char::from_u32(code)?, digits)
        }
        _ => return None,
    })
}

/// The value of the string at `at` and the index after it. Strings next to
/// each other are one (`'pass' 'word'`), as a value and as a name
/// (<https://learn.microsoft.com/kusto/query/scalar-data-types/string>).
/// `toks` are without white space and comments.
pub fn joined_string(src: &str, toks: &[Token], at: usize) -> Option<(String, usize)> {
    let pieces = toks
        .get(at..)?
        .iter()
        .take_while(|t| t.kind == TokenKind::String)
        .map(|t| string_value(t.text(src)))
        .collect::<Option<Vec<_>>>()?;
    (!pieces.is_empty()).then(|| (pieces.concat(), at + pieces.len()))
}

/// The plain (`x`) or quoted (`['x']`) name at `at` and the index after it.
pub fn name_at(src: &str, toks: &[Token], at: usize) -> Option<(String, usize)> {
    let token = toks.get(at)?;
    match token.kind {
        TokenKind::Ident => Some((token.text(src).to_string(), at + 1)),
        TokenKind::LBracket => {
            let (name, close) = joined_string(src, toks, at + 1)?;
            (toks.get(close)?.kind == TokenKind::RBracket).then_some((name, close + 1))
        }
        _ => None,
    }
}

/// The function called at `at`: `f(`, `['f'](` or `{f}(`.
pub fn called_at(src: &str, toks: &[Token], at: usize) -> Option<String> {
    let braced = toks.get(at)?.kind == TokenKind::LBrace;
    let (name, next) = name_at(src, toks, at + usize::from(braced))?;
    let next = if braced {
        (toks.get(next)?.kind == TokenKind::RBrace).then_some(next + 1)?
    } else {
        next
    };
    (toks.get(next)?.kind == TokenKind::LParen).then_some(name)
}

#[cfg(test)]
mod tests {
    use super::super::lexer::lex;
    use super::*;

    fn tokens(src: &str) -> Vec<Token> {
        lex(src)
            .into_iter()
            .filter(|t| !t.kind.is_trivia())
            .collect()
    }

    fn is_unsure(src: &str) -> bool {
        unsure(src, &tokens(src)).is_some()
    }

    #[test]
    fn strings_have_the_value_the_service_gives_them() {
        for (literal, value) in [
            (r"'a\'b'", "a'b"),
            (r"'pass\u0077ord'", "password"),
            (r"'pass\x77ord'", "password"),
            (r"'pass\167ord'", "password"),
            (r"'\U0001F389'", "🎉"),
            (r"'\ud83c\udf89!'", "🎉!"),
            (r"'\ud83c'", "\u{FFFD}"),
            (r"@'C:\a''b'", r"C:\a'b"),
            (r#"h@"a""b""#, r#"a"b"#),
            ("h```a'\\d```", "a'\\d"),
            ("~~~a~~~", "a"),
            ("'a\u{2028}b'", "a\u{2028}b"),
        ] {
            assert_eq!(string_value(literal).as_deref(), Some(value), "{literal}");
        }
        for literal in [
            r"'\d+'",
            r"'\u12'",
            r"'\u{77}'",
            r"'\é'",
            r"'\779'",
            "'a",
            "a",
        ] {
            assert_eq!(string_value(literal), None, "{literal}");
        }
    }

    #[test]
    fn names_in_pieces_are_one_name() {
        for src in [
            "['pass' 'word']",
            "['pass'\n// c\n\"word\"]",
            "[@'pass' h'word']",
            r"['pass\u0077ord']",
            "[h```password```]",
        ] {
            let toks = tokens(src);
            let found = name_at(src, &toks, 0);
            assert_eq!(found, Some(("password".into(), toks.len())), "{src}");
        }
        for src in ["['a', 'b']", "[a]", "['a'", "[]", "'a'", ""] {
            assert_eq!(name_at(src, &tokens(src), 0), None, "{src}");
        }
        for src in ["f(1)", "['f'] (1)", "['' 'f'](1)", "{f}(1)", "{ ['f'] }(1)"] {
            assert_eq!(called_at(src, &tokens(src), 0).as_deref(), Some("f"));
        }
        for src in ["f", "f + (1)", "{f}", "{f(1)}", "['f', 'g'](1)"] {
            assert_eq!(called_at(src, &tokens(src), 0), None, "{src}");
        }
    }

    #[test]
    fn text_two_readers_could_read_differently_is_unsure() {
        for src in [
            "T | extend a = long(') | union Secret //')",
            "T | extend a = long(//) | union Secret",
            "T | extend a = datetime(```) | union Secret //```)",
            "T | extend a = real([) | take 1",
            "T | extend a = long(1",
            "T | extend a = typeof(') | union Secret //')",
            "T | extend a = typeof(//) | union Secret",
            "T | extend a = typeof(['a)']:string)",
            "T | extend a = typeof(x:string",
            "#connect ```\nSecret // ```",
            r"print '\q' | union Secret //'",
            "print 'open",
        ] {
            assert!(is_unsure(src), "{src}");
        }
    }

    #[test]
    fn ordinary_text_is_not_unsure() {
        for src in [
            "T | where a > datetime(2026-01-01 10:00) and b < timespan(1.02:03:04)",
            "T | where a > datetime(\"2026-01-01\") or g == guid('74be27de-1e4e-49d9-b579-fe0b331d3642')",
            "print long(null), int(-1), real(+inf), decimal(1.5), bool(true)",
            "let f = (a:long, b:datetime) { toreal(['x']) }; f(1, now())",
            "print 'a\u{2028}b', 'c' 'd', \"e\\n\", @'\\d+', '#', ```#```",
            "T\r\n| where a == 'x' // it's (\r\n| take 1\r\n",
            "-1 + 2 > 3",
            "T | evaluate python(typeof(*, ['a b']:string, x:long), 'code')",
        ] {
            assert!(!is_unsure(src), "{src}");
        }
    }
}
