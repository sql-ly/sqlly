//! A reader of KQL that gives up. The [lexer](super::lexer) makes tokens of
//! any text, which suits an editor. A check that protects data must know that
//! the service reads the text the same way, so here everything else is an
//! error or "not plain". Both functions expect the text as it is sent, after
//! [`normalize`](super::directives::normalize).

use super::lexer::{TokenKind, lex};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Word,
    Number,
    /// `simple`: without a prefix, a fence, a doubled quote or an escape that
    /// stands for another character than the one written.
    Text {
        simple: bool,
    },
    Mark(u8),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Part {
    kind: Kind,
    start: usize,
    end: usize,
}

/// Where the service may end a comment or a string elsewhere than SQLLY does,
/// so that one of them reads as code what the other skips. `None` when both
/// read the same.
pub fn unclear_at(text: &str) -> Option<usize> {
    parts(text).err()
}

/// Whether every word, string and bracket of `text` has one plain meaning: no
/// name in pieces or with escapes, no call by a quoted or computed name, only
/// documented operators after a `|`, and no command but `.show tables` and
/// `.show databases`. Which functions it calls is for the caller to check.
pub fn is_plain(text: &str) -> bool {
    const OPERATORS: &str = "\
        as consume count distinct extend facet filter fork getschema join limit lookup make mv \
        order parse partition project reduce render sample scan search serialize sort summarize \
        take top union where";
    let Ok(parts) = parts(text) else {
        return false;
    };
    let mark = |at: usize, own: u8| parts.get(at).is_some_and(|p| p.kind == Kind::Mark(own));
    let word = |at: usize| {
        let own = parts.get(at).filter(|p| p.kind == Kind::Word);
        own.map(|p| &text[p.start..p.end])
    };
    let is = |at: usize, own: &str| word(at).is_some_and(|w| w.eq_ignore_ascii_case(own));
    let is_text =
        |at: usize| matches!(parts.get(at), Some(p) if matches!(p.kind, Kind::Text { .. }));
    if mark(0, b'.') {
        let listed = is(1, "show") && (is(2, "tables") || is(2, "databases"));
        if !listed || !(mark(3, b'|') || parts.len() == 3) {
            return false;
        }
    }
    (0..parts.len()).all(|at| {
        let part = parts[at];
        let touches = |next: usize| parts.get(next).is_some_and(|p| p.start == part.end);
        let own = &text[part.start..part.end];
        match part.kind {
            // A stored name in another script could be one of a look-alike.
            Kind::Word => {
                own.is_ascii()
                    && !own.eq_ignore_ascii_case("select")
                    && !(is_text(at + 1) && touches(at + 1))
            }
            Kind::Number => is_number(own) || is_exponent(own) && touches(at + 1),
            Kind::Text { simple } => simple && !is_text(at + 1) && !mark(at + 1, b'('),
            Kind::Mark(b'|') => word(at + 1).is_some_and(|w| OPERATORS.split(' ').any(|o| o == w)),
            // A command that a blank line or a `;` parts from the query.
            Kind::Mark(b'.') => at == 0 || !is(at + 1, "show"),
            Kind::Mark(b']' | b'}') => !mark(at + 1, b'('),
            Kind::Mark(b'[') => {
                let after_a_value = at > 0
                    && (word(at - 1).is_some() || b")]}".iter().any(|own| mark(at - 1, *own)));
                let is_a_number = |at: usize| parts.get(at).is_some_and(|p| p.kind == Kind::Number);
                let constant = (is_text(at + 1) || is_a_number(at + 1)) && mark(at + 2, b']');
                // `[-1]` is the last one.
                let from_the_end = mark(at + 1, b'-') && is_a_number(at + 2) && mark(at + 3, b']');
                !after_a_value || constant || from_the_end
            }
            Kind::Mark(b'-') => !(mark(at + 1, b'-') && touches(at + 1)),
            Kind::Mark(b'/') => !(mark(at + 1, b'*') && touches(at + 1)),
            Kind::Mark(own) => b",;:(){=<>!+*%~?".contains(&own),
        }
    })
}

/// `12`, `0x1F`, `7d`, `10ms` or `1e5`.
fn is_number(text: &str) -> bool {
    const UNITS: &str = "\
        d day days h hour hours m minute minutes s second seconds ms milli millis millisecond \
        milliseconds micro micros microsecond microseconds tick ticks";
    let rest = text.trim_start_matches(|c: char| c.is_ascii_digit());
    let hex = |rest: &str| {
        let digits = rest.strip_prefix(['x', 'X']);
        digits.is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_hexdigit()))
    };
    let power = |rest: &str| {
        let digits = rest.strip_prefix(['e', 'E']);
        digits.is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()))
    };
    rest.is_empty()
        || UNITS.split(' ').any(|unit| unit == rest)
        || text.starts_with('0') && text.len() - rest.len() == 1 && hex(rest)
        || power(rest)
}

/// The first half of `1e-5`.
fn is_exponent(text: &str) -> bool {
    text.strip_suffix(['e', 'E'])
        .is_some_and(|digits| digits.bytes().all(|b| b.is_ascii_digit()))
}

/// Whether a bracket after this word holds raw text up to the next `)`, not
/// code: `datetime(2026-01-01)`, `long(')`.
fn starts_raw_text(word: &str) -> bool {
    const TYPES: &str = "\
        bool boolean byte date datetime decimal double float guid int int16 int32 int64 int8 long \
        real time timespan typeof uint16 uint32 uint64 uint8 uniqueid uuid";
    TYPES.split(' ').any(|own| own.eq_ignore_ascii_case(word))
}

/// Whether raw text read as code has its strings and comments end in it.
fn raw_text_is_clear(raw: &str) -> bool {
    let raw = raw.trim();
    let opens = |text: &str| {
        text.contains(['\'', '"', '`', '\\', '@']) || text.contains("//") || text.contains("~~~")
    };
    let inner = ['\'', '"'].iter().find_map(|own| {
        let rest = raw.strip_prefix(*own)?;
        rest.strip_suffix(*own)
    });
    !opens(inner.unwrap_or(raw))
}

fn parts(text: &str) -> Result<Vec<Part>, usize> {
    let bytes = text.as_bytes();
    let at = |i: usize| bytes.get(i).copied();
    let is_word = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b >= 0x80;
    let mut out = Vec::new();
    // Strings and comments, to compare with those of the lexer.
    let mut skipped: Vec<(usize, usize)> = Vec::new();
    // The end of the last line with a `#` that was looked at.
    let mut checked = 0;
    let mut i = 0;
    while let Some(b) = at(i) {
        let start = i;
        let rest = &text[i..];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if rest.starts_with("//") {
            let line = rest.split('\n').next().unwrap_or_default();
            // Kusto ends a comment at these as well.
            let own = line.strip_suffix('\r').unwrap_or(line);
            if let Some(end) = own.find(['\r', '\u{2028}', '\u{2029}']) {
                return Err(start + end);
            }
            // As in the lexer, the `\r` of a `\r\n` is not part of the comment.
            i += own.len();
            skipped.push((start, i));
            continue;
        }
        if let Some(fence) = ["```", "~~~"].into_iter().find(|own| rest.starts_with(own)) {
            // `=~~~~` and `h```` have two readings.
            let before = start.checked_sub(1).and_then(at);
            let length = rest[3..].find(fence).ok_or(start)? + 6;
            i += length;
            let unclear: &[u8] = if fence == "```" { b"~`hH@" } else { b"=!~`hH@" };
            if before.is_some_and(|b| unclear.contains(&b)) || at(i) == Some(fence.as_bytes()[0]) {
                return Err(start);
            }
            skipped.push((start, i));
            out.push(Part {
                kind: Kind::Text { simple: false },
                start,
                end: i,
            });
            continue;
        }
        let prefix = ["", "@", "h", "H", "h@", "H@"].into_iter().find(|own| {
            rest.starts_with(own) && matches!(at(start + own.len()), Some(b'\'' | b'"'))
        });
        if let Some(prefix) = prefix {
            let verbatim = prefix.contains('@');
            i += prefix.len();
            let quote = bytes[i];
            let mut simple = prefix.is_empty() || prefix == "@";
            i += 1;
            loop {
                match at(i) {
                    None | Some(b'\n' | b'\r') => return Err(start),
                    Some(b) if b == quote && verbatim && at(i + 1) == Some(quote) => {
                        simple = false;
                        i += 2;
                    }
                    Some(b) if b == quote => break,
                    Some(b'\\') if !verbatim => {
                        let own = at(i + 1).ok_or(start)?;
                        if matches!(own, b'\n' | b'\r') || own >= 0x80 {
                            return Err(start);
                        }
                        simple &= b"\\'\"nrt".contains(&own);
                        i += 2;
                    }
                    Some(_) => i += 1,
                }
            }
            i += 1;
            skipped.push((start, i));
            out.push(Part {
                kind: Kind::Text { simple },
                start,
                end: i,
            });
            continue;
        }
        let kind = if is_word(b) || b == b'$' {
            i += 1;
            while at(i).is_some_and(is_word) {
                i += 1;
            }
            let next = i + bytes[i..]
                .iter()
                .take_while(|b| b.is_ascii_whitespace())
                .count();
            if at(next) == Some(b'(') && starts_raw_text(&text[start..i]) {
                // No value is longer, and nested brackets would be read again
                // and again.
                let mut most = bytes[next + 1..].iter().take(10_000);
                let length = most.position(|b| *b == b')').ok_or(start)?;
                let raw = &text[next + 1..next + 1 + length];
                if !raw_text_is_clear(raw) {
                    return Err(start);
                }
                // `2026-01-01T00:00:00Z` and the digits of a GUID are no
                // numbers and names of their own.
                let is_value = |b: u8| b.is_ascii_alphanumeric() || b" .:+-".contains(&b);
                if raw.starts_with(|c: char| c.is_ascii_hexdigit() || " -+".contains(c))
                    && raw.contains(|c: char| c.is_ascii_digit())
                    && raw.bytes().all(is_value)
                {
                    let close = next + 1 + raw.len();
                    let kinds = [(Kind::Word, start, i), (Kind::Mark(b'('), next, next + 1)];
                    out.extend(kinds.map(|(kind, start, end)| Part { kind, start, end }));
                    out.push(Part {
                        kind: Kind::Mark(b')'),
                        start: close,
                        end: close + 1,
                    });
                    i = close + 1;
                    continue;
                }
            }
            if b.is_ascii_digit() {
                Kind::Number
            } else {
                Kind::Word
            }
        } else {
            i += 1;
            // The service may skip the rest of the line.
            if b == b'#' && start >= checked {
                let line = rest.split('\n').next().unwrap_or_default();
                if !raw_text_is_clear(line) {
                    return Err(start);
                }
                checked = start + line.len();
            }
            Kind::Mark(b)
        };
        out.push(Part {
            kind,
            start,
            end: i,
        });
    }
    // The editor, the splitter and the other checks go by the lexer.
    let tokens = lex(text);
    let lexed = tokens
        .iter()
        .filter(|t| matches!(t.kind, TokenKind::String | TokenKind::Comment));
    let mut lexed = lexed.map(|t| (t.start, t.end));
    for own in skipped {
        if lexed.next() != Some(own) {
            return Err(own.0);
        }
    }
    match lexed.next() {
        Some((start, _)) => Err(start),
        None => Ok(out),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordinary_queries_are_plain() {
        for text in [
            "users",
            "users | where id > 1 // it's\r\n| project id, name = tolower(city)",
            "['my table'] | where ['a b'] == \"x\" and c =~ 'y' | take 10",
            "T | where t > ago(1.5h) and t < datetime(2026-01-01 10:00) and n == long(5)",
            "T | where t > datetime(\"2026-01-01\") | extend x = 1e5 + 1e-5 + 0x1F",
            "T | where s matches regex @'\\d+' | extend y = d.items[0]['a']",
            "T | join kind=inner (U | project a, b) on $left.a == $right.b | sort by b desc",
            "let k = 5;\nT | summarize count() by bin(t, 10ms) | order by count_",
            "cluster('c').database('d').T | mv-expand d | project-away x",
            "T | extend d = dynamic({'a': [1, 2]}) | partition by id (top 1 by n)",
            "T | where t > datetime(2026-01-01T00:00:00Z) and t < datetime(2026-01-02T01:02:03.4567Z)",
            "T | where t between (datetime(2026-01-01) .. datetime( 2026-12-31 23:59 ))",
            "T | where g == guid(74be27de-1e4e-49d9-b579-fe0b331d3642)",
            "T | where g in (guid(0e5f2a7c-01T0-4e10-9d00-7f8a9b0c1d2e), guid(123e4567-e89b-12d3-a456-426614174000))",
            "T | extend a = split(b, '/')[-1], c = split(b, '/')[0]",
            "T | extend a = time(1.02:03:04), b = timespan(7d), c = int64(5)",
            ".show tables",
            ".show databases | project DatabaseName",
        ] {
            assert_eq!(unclear_at(text), None, "{text}");
            assert!(is_plain(text), "{text}");
        }
    }

    #[test]
    fn text_with_two_readings_is_unclear() {
        for text in [
            "T //\r| take 1",
            "T // a\u{2028}| take 1",
            "T // a\u{2029}| take 1\n| take 2",
            "T | extend a = long(') | take 1 //')",
            "T | extend a = guid(//) | take 1",
            "T | extend a = datetime (\") | take 1 //\")",
            "T | extend a = int64(') | take 1 //')",
            "T | extend a = int32(//) | take 1",
            "T | extend a = typeof(') | take 1 //')",
            "#x ```\n| take 1",
            "#connect it's\nT",
            "T | where a =~~~~x~~~",
            "T | where a == 'x\n| take 1",
            "T | where a == 'x",
            "T | where a == ```x",
            "T | where a == 'x\\\ny'",
        ] {
            assert!(unclear_at(text).is_some(), "{text:?}");
            assert!(!is_plain(text), "{text:?}");
        }
    }

    #[test]
    fn unusual_text_is_not_plain() {
        for text in [
            "T | project c = ['em' 'ail']",
            "T | project c = ['em' // a\n 'ail']",
            "T | project c = ['em\\u0061il']",
            "T | project c = ['em\\141il']",
            "T | project c = d[h'x']",
            "T | project c = d[```x```]",
            "T | project c = d[k]",
            "T | project c = d[strcat('em', 'ail')]",
            "T | extend a = @'x''y'",
            "T | extend a = ['pack_all']()",
            "T | extend a = {pack_all}()",
            "T | project c = 2email",
            "T | unknown x",
            "T | project c = \u{435}mail",
            ".show queries | project c = Text",
            ".show tables details",
            ".drop table T",
            "T\n\n.show queries",
            "T; .show queries",
            "SELECT a FROM T",
            "--\nT",
            "T /* a */",
        ] {
            assert!(!is_plain(text), "{text}");
        }
    }

    #[test]
    fn a_wide_schema_is_clear() {
        let columns: Vec<String> = (0..150)
            .map(|n| format!("a_rather_long_column_name_{n}: datetime"))
            .collect();
        let text = format!(
            "T | evaluate python(typeof(*, {}), 'x')",
            columns.join(", ")
        );
        assert!(text.len() > 5_000);
        assert_eq!(unclear_at(&text), None);
    }

    #[test]
    fn any_text_can_be_asked_about() {
        for text in [
            "",
            "é🎉 ü\r\n\t--/*[\"'`|;(){}",
            "h",
            "@",
            "'\\",
            "long(",
            "```",
            "#",
            "'é\\é'",
        ] {
            let _ = (unclear_at(text), is_plain(text));
        }
    }
}
