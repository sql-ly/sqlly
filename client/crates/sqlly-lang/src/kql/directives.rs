//! SQLLY's `-- sqlly …` directive lines and invisible characters, normalized
//! once for everything that reads or sends KQL. `--` is not a KQL comment, so
//! the safety classifier, the query/command routing, IntelliSense and the
//! request body must all see the same text: the one [`normalize`] returns.

use std::borrow::Cow;

use super::lexer::{is_line_break, line_len, string_literal_len};

/// Whether `line` is a SQLLY grid / pivot / format directive: `-- sqlly`
/// (ASCII case-insensitive) after optional indentation.
pub fn is_directive_line(line: &str) -> bool {
    line.trim_start()
        .get(..8)
        .is_some_and(|head| head.eq_ignore_ascii_case("-- sqlly"))
}

/// Characters that render as nothing and that `char::is_whitespace` does not
/// cover: the byte-order mark, zero-width space / non-joiner / joiner and the
/// word joiner. Left in place they hide a statement's real first token.
pub fn is_invisible(c: char) -> bool {
    matches!(c, '\u{FEFF}' | '\u{200B}'..='\u{200D}' | '\u{2060}')
}

/// `text` as KQL reads it, byte-length preserving so every offset still
/// holds: the leading `--` of each directive line becomes `//`, and invisible
/// characters outside string literals become ASCII spaces. Lines and
/// characters inside a string literal (including a multi-line one) are data
/// and stay as written. Borrowed when there is nothing to change.
pub fn normalize(text: &str) -> Cow<'_, str> {
    if !text.contains("--") && !text.contains(is_invisible) {
        return Cow::Borrowed(text);
    }
    let mut out: Option<String> = None;
    let mut line_starts = true;
    let mut i = 0;
    while i < text.len() {
        let rest = &text[i..];
        if line_starts {
            line_starts = false;
            let line = &rest[..line_len(rest)];
            if is_directive_line(line) {
                let at = i + (line.len() - line.trim_start().len());
                out.get_or_insert_with(|| text.to_string())
                    .replace_range(at..at + 2, "//");
                // The rest of the line is now a comment: nothing in it opens
                // a string.
                i += line.len();
                continue;
            }
        }
        if rest.starts_with("//") {
            i += line_len(rest);
            continue;
        }
        if let Some(len) = string_literal_len(rest) {
            let (Ok(n) | Err(n)) = len;
            i += n.max(1);
            continue;
        }
        let Some(c) = rest.chars().next() else {
            break;
        };
        let width = c.len_utf8();
        if is_line_break(c) {
            line_starts = true;
        } else if is_invisible(c) {
            out.get_or_insert_with(|| text.to_string())
                .replace_range(i..i + width, &" ".repeat(width));
        }
        i += width;
    }
    out.map_or(Cow::Borrowed(text), Cow::Owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directive_lines_become_comments_at_the_same_length() {
        let src = "-- sqlly grid: lock\n  -- SQLLY pivot: x\nT | take 1 -- sqlly not a line start";
        let out = normalize(src);
        assert_eq!(out.len(), src.len());
        assert_eq!(
            out,
            "// sqlly grid: lock\n  // SQLLY pivot: x\nT | take 1 -- sqlly not a line start"
        );
    }

    #[test]
    fn untouched_text_is_borrowed() {
        assert!(matches!(normalize("T | where a - b > 1"), Cow::Borrowed(_)));
        assert!(matches!(
            normalize("T | extend x = a -- b"),
            Cow::Borrowed(_)
        ));
    }

    #[test]
    fn directive_shaped_lines_inside_a_multi_line_string_are_data() {
        let src = "print s = ```a\n-- sqlly grid: lock\n```\n-- sqlly grid: lock\nT";
        let out = normalize(src);
        assert_eq!(
            out,
            "print s = ```a\n-- sqlly grid: lock\n```\n// sqlly grid: lock\nT"
        );
    }

    #[test]
    fn a_fence_inside_a_directive_does_not_open_a_string() {
        let src = "-- sqlly note: ```\n-- sqlly grid: lock\n.show tables";
        assert_eq!(
            normalize(src),
            "// sqlly note: ```\n// sqlly grid: lock\n.show tables"
        );
    }

    #[test]
    fn invisible_characters_become_spaces_outside_strings_only() {
        let src = "\u{FEFF}.drop table T; print '\u{200B}', \"\u{2060}\" \u{200D}| take 1";
        let out = normalize(src);
        assert_eq!(out.len(), src.len());
        assert_eq!(
            out,
            "   .drop table T; print '\u{200B}', \"\u{2060}\"    | take 1"
        );
    }

    #[test]
    fn comments_and_crlf_lines_are_handled() {
        let src = "// it's a note \u{200B}\r\n-- sqlly grid: lock\r\nT\r\n";
        let out = normalize(src);
        assert_eq!(out.len(), src.len());
        assert!(out.contains("\r\n// sqlly grid: lock\r\n"));
        // A quote in a comment opens no string.
        assert!(out.starts_with("// it's a note"));
    }

    #[test]
    fn a_directive_ends_and_starts_at_every_line_break() {
        for end in ["\r", "\u{2028}", "\u{2029}"] {
            let src = format!("-- sqlly a \u{200B}{end}T\u{200B}{end}-- sqlly b");
            let want = format!("// sqlly a \u{200B}{end}T   {end}// sqlly b");
            assert_eq!(normalize(&src), want);
        }
        // In a string, a line separator starts no line.
        let src = "print 'a\u{2028}-- sqlly b'";
        assert_eq!(normalize(src), src);
    }

    #[test]
    fn is_directive_line_matches_the_marker_only() {
        assert!(is_directive_line("-- sqlly grid: lock"));
        assert!(is_directive_line("\t-- Sqlly"));
        assert!(!is_directive_line("-- note"));
        assert!(!is_directive_line("--sqlly"));
        assert!(!is_directive_line("T -- sqlly"));
        assert!(!is_directive_line("-- é"));
    }
}
