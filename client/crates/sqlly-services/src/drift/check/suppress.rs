//! `-- sqlly:allow rule-id: reason`: accept a finding where it stands. The
//! comment belongs to the statement it is in, the one that ends on its line,
//! or the next one.

use sqlly_lang::sqllex::{StrictLexer, TokenKind};
use sqlly_lang::sqlmodel::Dialect;

const MARK: &str = "sqlly:allow";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Allow {
    pub start: usize,
    pub end: usize,
    pub rules: Vec<String>,
    /// Empty when the comment gives none; it then silences nothing.
    pub reason: String,
}

/// The comments of `text` that silence rules. In Ruby a comment starts with
/// `#` and the SQL inside has its own.
pub fn read(dialect: Dialect, text: &str, ruby: bool) -> Vec<Allow> {
    if !text.contains(MARK) {
        return Vec::new();
    }
    if ruby {
        let mut at = 0;
        let mut out = Vec::new();
        for line in text.split_inclusive('\n') {
            let trimmed = line.trim();
            if let Some(body) = trimmed
                .strip_prefix("--")
                .or_else(|| trimmed.strip_prefix('#'))
            {
                out.extend(parse(body, at, at + line.trim_end().len()));
            }
            at += line.len();
        }
        return out;
    }
    StrictLexer::tokenize(text, dialect)
        .into_iter()
        .filter(|t| matches!(t.kind, TokenKind::Comment(_)))
        .filter_map(|t| {
            let body = t
                .text
                .trim_start_matches(['-', '/', '*', '#'])
                .trim_end_matches(['*', '/']);
            parse(body, t.span.start, t.span.end)
        })
        .collect()
}

fn parse(body: &str, start: usize, end: usize) -> Option<Allow> {
    let rest = body.trim().strip_prefix(MARK)?;
    let (rules, reason) = rest.split_once(':').unwrap_or((rest, ""));
    Some(Allow {
        start,
        end,
        rules: rules
            .split([',', ' '])
            .map(str::trim)
            .filter(|r| !r.is_empty())
            .map(str::to_ascii_lowercase)
            .collect(),
        reason: reason.trim().to_string(),
    })
}

/// The statement of `spans` (in order) that a comment belongs to.
pub fn statement_for(allow: &Allow, text: &str, spans: &[(usize, usize)]) -> Option<usize> {
    let inside = spans
        .iter()
        .position(|(start, end)| *start <= allow.start && allow.start < *end);
    if inside.is_some() {
        return inside;
    }
    let before = spans
        .iter()
        .rposition(|(_, end)| *end <= allow.start)
        .filter(|at| !text[spans[*at].1..allow.start].contains('\n'));
    before.or_else(|| spans.iter().position(|(start, _)| *start >= allow.end))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rules_and_reason_are_read() {
        let text = "-- sqlly:allow drop-table, drop-column: replaced in #12: done\r\nDROP TABLE a;\n/* sqlly:allow rename */";
        let found = read(Dialect::Postgres, text, false);
        assert_eq!(found[0].rules, ["drop-table", "drop-column"]);
        assert_eq!(found[0].reason, "replaced in #12: done");
        assert_eq!(found[1].reason, "");
    }

    #[test]
    fn a_string_silences_nothing() {
        let text = "SELECT '-- sqlly:allow drop-table: no';";
        assert!(read(Dialect::Postgres, text, false).is_empty());
    }

    #[test]
    fn a_comment_belongs_to_the_statement_beside_or_below_it() {
        let text = "A; -- sqlly:allow x: y\n-- sqlly:allow x: y\nB /* sqlly:allow x: y */ C;";
        let spans = [(0, 1), (text.find('B').unwrap(), text.rfind(';').unwrap())];
        let found = read(Dialect::Postgres, text, false);
        let of: Vec<_> = found
            .iter()
            .map(|a| statement_for(a, text, &spans))
            .collect();
        assert_eq!(of, [Some(0), Some(1), Some(1)]);
    }
}
