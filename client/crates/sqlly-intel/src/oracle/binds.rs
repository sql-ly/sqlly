//! Finds the values an Oracle script asks the user for.

use crate::query::parameters::ParameterSourceSpan;
use sqlly_lang::sqllex::oracle_script::script_units;
use sqlly_lang::sqllex::{ParamStyle, TokenKind as Lex};

/// The placeholders an Oracle script asks the user to fill in: each `:name`
/// and `?`, as byte ranges in source order.
///
/// Left out:
/// - `CREATE TRIGGER / PROCEDURE / FUNCTION / PACKAGE / TYPE BODY`, whose
///   `:NEW` / `:OLD` (or the names a REFERENCING clause gives them) are the
///   server's own;
/// - a name the script writes to (`:n := 1`, `INTO :n`): no value typed
///   beforehand can stand in for it;
/// - SQL*Plus lines, strings (`q'[…]'` included), comments, and `'key':value`
///   in JSON constructors.
///
/// `&name` belongs to the SQL*Plus script runner, which reads `DEFINE`.
pub fn oracle_placeholder_spans(sql: &str) -> Vec<ParameterSourceSpan> {
    if !sql.contains([':', '?']) {
        return Vec::new();
    }
    let bytes = sql.as_bytes();
    let mut found = Vec::new();
    let mut written = std::collections::BTreeSet::new();
    for unit in script_units(sql) {
        let toks = &unit.tokens;
        if unit.plsql && toks[0].text.eq_ignore_ascii_case("create") {
            continue;
        }
        let mut in_into = false;
        for (i, t) in toks.iter().enumerate() {
            let (start, mut end) = (t.span.start, t.span.end);
            match t.kind {
                Lex::ParamMarker(ParamStyle::Question) => {
                    // `?2` names the second value.
                    end += bytes[end..]
                        .iter()
                        .take_while(|b| b.is_ascii_digit())
                        .count();
                    found.push(ParameterSourceSpan { start, end });
                }
                Lex::ParamMarker(ParamStyle::ColonName) => {
                    // Oracle names may hold `#`, which the lexer stops at.
                    end += bytes[end..]
                        .iter()
                        .take_while(|&&b| {
                            b.is_ascii_alphanumeric() || matches!(b, b'_' | b'$' | b'#')
                        })
                        .count();
                    let touches_left = start.checked_sub(1).is_some_and(|p| {
                        let b = bytes[p];
                        b.is_ascii_alphanumeric()
                            || b >= 0x80
                            || matches!(b, b'_' | b'$' | b'#' | b':' | b')' | b'"' | b'\'')
                    });
                    if touches_left {
                        continue;
                    }
                    if in_into || toks.get(i + 1).is_some_and(|n| n.text == ":=") {
                        written.insert(sql[start..end].to_ascii_lowercase());
                    }
                    found.push(ParameterSourceSpan { start, end });
                }
                Lex::Comma | Lex::Dot => {}
                Lex::Keyword | Lex::Ident(_) if t.text.eq_ignore_ascii_case("into") => {
                    in_into = true;
                }
                // `INTO a, :b` goes on; `INTO t (…) VALUES (:b)` does not.
                Lex::Ident(_) if in_into => {}
                _ => in_into = false,
            }
        }
    }
    if !written.is_empty() {
        found.retain(|span| !written.contains(&sql[span.start..span.end].to_ascii_lowercase()));
    }
    found
}
