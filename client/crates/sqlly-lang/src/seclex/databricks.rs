//! Databricks SQL (Spark SQL) lexical rules for the security lexer, and the
//! statement splitter built on them.
//!
//! What sets it apart from every other modelled engine:
//! - `"…"` is a string, never an identifier, and `\` escapes inside both
//!   quote forms;
//! - `r'…'` and `r"…"` are raw: the first matching quote closes them, even
//!   after a backslash;
//! - a `--` comment whose line ends in a backslash continues on the next
//!   line, so code that looks live there is not;
//! - block comments nest, but the body of a `/*+ … */` hint is tokenized: a
//!   `/*` inside a string in a hint opens nothing;
//! - `$$…$$` and `$tag$…$tag$` quote routine bodies.
//!
//! Source: the Spark SQL lexer grammar and the Databricks SQL language
//! reference. Whether every warehouse channel reads the comment continuation
//! and the dollar quotes is not documented, so [`alternatives`] asks for both
//! readings whenever the text could tell them apart.

use super::scan::{Construct, ConstructKind};

/// The parts of the grammar that may depend on the server's release.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct Reading {
    pub dollar_quotes: bool,
    /// `\` directly before a line feed keeps a `--` comment open.
    pub comment_continuation: bool,
}

impl Reading {
    pub(super) const PRIMARY: Reading = Reading {
        dollar_quotes: true,
        comment_continuation: true,
    };
}

/// The readings besides [`Reading::PRIMARY`] that could move a token boundary
/// in `sql`, each with the label a refusal message shows.
pub(super) fn alternatives(sql: &str) -> Vec<(Reading, &'static str)> {
    let dollars = sql.bytes().filter(|b| *b == b'$').count() >= 2;
    let continuation = sql.contains("\\\n");
    let mut out = Vec::new();
    if dollars {
        out.push((
            Reading {
                dollar_quotes: false,
                ..Reading::PRIMARY
            },
            "Databricks without dollar quotes",
        ));
    }
    if continuation {
        out.push((
            Reading {
                comment_continuation: false,
                ..Reading::PRIMARY
            },
            "Databricks with comments ending at every line break",
        ));
    }
    if dollars && continuation {
        out.push((
            Reading {
                dollar_quotes: false,
                comment_continuation: false,
            },
            "Databricks without dollar quotes or comment continuation",
        ));
    }
    out
}

/// The construct that begins at `pos`, a token start in code.
pub(super) fn construct_at(bytes: &[u8], pos: usize, reading: Reading) -> Option<Construct> {
    let b = *bytes.get(pos)?;
    let next = bytes.get(pos + 1).copied();
    let make = |kind, end: Option<usize>, opener_len| {
        Some(Construct {
            kind,
            start: pos,
            end: end.unwrap_or(bytes.len()),
            terminated: end.is_some(),
            opener_len,
        })
    };
    match b {
        b'-' if next == Some(b'-') => make(
            ConstructKind::LineComment,
            Some(line_comment_end(bytes, pos, reading.comment_continuation)),
            2,
        ),
        b'/' if next == Some(b'*') => {
            let end = if bytes.get(pos + 2) == Some(&b'+') {
                hint_end(bytes, pos + 3, reading)
            } else {
                block_comment_end(bytes, pos + 2)
            };
            make(ConstructKind::BlockComment, end, 2)
        }
        b'\'' | b'"' => make(
            ConstructKind::Str { prefix_len: 0 },
            escaped_string_end(bytes, pos + 1, b),
            1,
        ),
        b'r' | b'R' => {
            let quote = next.filter(|q| matches!(q, b'\'' | b'"'))?;
            make(
                ConstructKind::Str { prefix_len: 1 },
                find_byte(bytes, pos + 2, quote),
                2,
            )
        }
        b'`' => make(
            ConstructKind::QuotedIdent { open: b'`' },
            backtick_end(bytes, pos + 1),
            1,
        ),
        b'$' if reading.dollar_quotes => {
            let opener_len = dollar_tag_len(bytes, pos)?;
            let tag = &bytes[pos..pos + opener_len];
            let body = pos + opener_len;
            let end = bytes[body..]
                .windows(opener_len)
                .position(|w| w == tag)
                .map(|at| body + at + opener_len);
            make(ConstructKind::DollarQuoted, end, opener_len)
        }
        _ => None,
    }
}

/// Bytes that continue a bare word. `$` does not: `a$$` is a name followed by
/// the start of a dollar quote.
pub(super) fn is_word_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b >= 0x80
}

fn find_byte(bytes: &[u8], from: usize, wanted: u8) -> Option<usize> {
    bytes
        .get(from..)?
        .iter()
        .position(|&c| c == wanted)
        .map(|at| from + at + 1)
}

fn line_comment_end(bytes: &[u8], pos: usize, continuation: bool) -> usize {
    let mut i = pos + 2;
    while let Some(&c) = bytes.get(i) {
        match c {
            b'\r' => return i,
            b'\n' if !(continuation && bytes[i - 1] == b'\\') => return i,
            _ => i += 1,
        }
    }
    bytes.len()
}

fn block_comment_end(bytes: &[u8], body: usize) -> Option<usize> {
    let mut depth = 1u32;
    let mut i = body;
    while i + 1 < bytes.len() {
        match (bytes[i], bytes[i + 1]) {
            (b'*', b'/') => {
                depth -= 1;
                i += 2;
                if depth == 0 {
                    return Some(i);
                }
            }
            (b'/', b'*') => {
                depth += 1;
                i += 2;
            }
            _ => i += 1,
        }
    }
    None
}

/// End of a hint whose text starts at `body`. Its strings and comments are
/// skipped as tokens, so neither can fake or hide the closing `*/`.
fn hint_end(bytes: &[u8], body: usize, reading: Reading) -> Option<usize> {
    let mut i = body;
    while let Some(&c) = bytes.get(i) {
        let next = bytes.get(i + 1).copied();
        if c == b'*' && next == Some(b'/') {
            return Some(i + 2);
        }
        if c == b'/' && next == Some(b'*') {
            // A hint inside a hint is not valid Spark SQL; calling the outer
            // one unterminated makes every gate refuse the text.
            if bytes.get(i + 2) == Some(&b'+') {
                return None;
            }
            i = block_comment_end(bytes, i + 2)?;
            continue;
        }
        if is_word_continue(c) && !matches!(c, b'r' | b'R') {
            while bytes.get(i).is_some_and(|&c| is_word_continue(c)) {
                i += 1;
            }
            continue;
        }
        match construct_at(bytes, i, reading) {
            Some(found) if found.terminated => i = found.end,
            Some(_) => return None,
            None if is_word_continue(c) => {
                while bytes.get(i).is_some_and(|&c| is_word_continue(c)) {
                    i += 1;
                }
            }
            None => i += 1,
        }
    }
    None
}

/// A doubled quote needs no case of its own: read as an escape or as two
/// adjacent literals, the bytes outside the quotes are the same.
fn escaped_string_end(bytes: &[u8], body: usize, quote: u8) -> Option<usize> {
    let mut i = body;
    while let Some(&c) = bytes.get(i) {
        if c == b'\\' {
            i += 2;
        } else if c == quote {
            if bytes.get(i + 1) == Some(&quote) {
                i += 2;
            } else {
                return Some(i + 1);
            }
        } else {
            i += 1;
        }
    }
    None
}

fn backtick_end(bytes: &[u8], body: usize) -> Option<usize> {
    let mut i = body;
    while let Some(&c) = bytes.get(i) {
        if c == b'`' {
            if bytes.get(i + 1) == Some(&b'`') {
                i += 2;
                continue;
            }
            return Some(i + 1);
        }
        i += 1;
    }
    None
}

/// Length of `$$` or `$tag$` at `pos`; `None` for a lone `$`.
fn dollar_tag_len(bytes: &[u8], pos: usize) -> Option<usize> {
    let mut i = pos + 1;
    if bytes.get(i).is_some_and(u8::is_ascii_digit) {
        return None;
    }
    while bytes.get(i).is_some_and(|&c| is_word_continue(c)) {
        i += 1;
    }
    (bytes.get(i) == Some(&b'$')).then_some(i + 1 - pos)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Block {
    Begin,
    Case,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Piece {
    Word(String),
    Symbol(u8),
    /// A literal or quoted identifier.
    Quoted,
}

/// Byte ranges of the statements in `sql`, terminators excluded, untrimmed,
/// empty pieces kept. A `BEGIN … END` script and a procedure body stay whole,
/// because the API takes each as one statement.
pub(super) fn unit_spans(sql: &str) -> Vec<(usize, usize)> {
    let pieces = pieces(sql);
    let word = |at: usize| match pieces.get(at) {
        Some((_, Piece::Word(w))) => Some(w.as_str()),
        _ => None,
    };
    let symbol = |at: usize| match pieces.get(at) {
        Some((_, Piece::Symbol(s))) => Some(*s),
        _ => None,
    };

    let mut out = Vec::new();
    let mut unit_start = 0usize;
    let mut blocks: Vec<Block> = Vec::new();
    let mut parens = 0usize;
    let mut statement_start = true;
    let mut first_word: Option<&str> = None;
    let mut is_procedure = false;
    let mut is_handler = false;
    let mut at = 0usize;
    while at < pieces.len() {
        let (offset, piece) = &pieces[at];
        match piece {
            Piece::Quoted => statement_start = false,
            Piece::Symbol(b';') => {
                if blocks.is_empty() {
                    out.push((unit_start, *offset));
                    unit_start = offset + 1;
                }
                parens = 0;
                statement_start = true;
                first_word = None;
                is_procedure = false;
                is_handler = false;
            }
            Piece::Symbol(s) => {
                match s {
                    b'(' => parens += 1,
                    b')' => parens = parens.saturating_sub(1),
                    _ => {}
                }
                // `name:` labels the statement that follows it.
                let is_label = *s == b':'
                    && !blocks.is_empty()
                    && first_word.is_some()
                    && at >= 1
                    && word(at - 1) == first_word
                    && symbol(at + 1) != Some(b':');
                statement_start = is_label;
                if is_label {
                    first_word = None;
                }
            }
            Piece::Word(_) if at > 0 && symbol(at - 1) == Some(b'.') => statement_start = false,
            Piece::Word(text) => {
                let text = text.as_str();
                let opens_statement = statement_start;
                statement_start = false;
                if opens_statement && first_word.is_none() {
                    first_word = Some(text);
                }
                match text {
                    "PROCEDURE" if first_word == Some("CREATE") => is_procedure = true,
                    "HANDLER" if first_word == Some("DECLARE") => is_handler = true,
                    "BEGIN" => {
                        let body =
                            (is_procedure && parens == 0 && at > 0 && word(at - 1) == Some("AS"))
                                || is_handler;
                        let transaction = matches!(word(at + 1), Some("TRANSACTION" | "WORK"))
                            || matches!(symbol(at + 1), Some(b';'))
                            || at + 1 == pieces.len();
                        if (opens_statement || body) && !transaction {
                            blocks.push(Block::Begin);
                            statement_start = true;
                            first_word = None;
                            is_procedure = false;
                            is_handler = false;
                        }
                    }
                    // `BEGIN ATOMIC` and `BEGIN NOT ATOMIC`.
                    "ATOMIC" | "NOT"
                        if opens_statement
                            && at > 0
                            && matches!(word(at - 1), Some("BEGIN" | "NOT")) =>
                    {
                        statement_start = true;
                        first_word = None;
                    }
                    // Outside a script CASE is only an expression, which
                    // cannot hold a `;`, so it never has to be tracked there.
                    "CASE" if !blocks.is_empty() => blocks.push(Block::Case),
                    "END" => match blocks.last() {
                        Some(Block::Case) => {
                            blocks.pop();
                            if word(at + 1) == Some("CASE") {
                                at += 1;
                            }
                        }
                        Some(Block::Begin) if opens_statement => {
                            if matches!(
                                word(at + 1),
                                Some("IF" | "WHILE" | "FOR" | "LOOP" | "REPEAT")
                            ) {
                                at += 1;
                            } else {
                                blocks.pop();
                            }
                        }
                        _ => {}
                    },
                    "THEN" | "ELSE" | "DO" | "LOOP" | "REPEAT" if !blocks.is_empty() => {
                        statement_start = true;
                        first_word = None;
                    }
                    _ => {}
                }
            }
        }
        at += 1;
    }
    out.push((unit_start, sql.len()));
    out
}

fn pieces(sql: &str) -> Vec<(usize, Piece)> {
    let bytes = sql.as_bytes();
    let mut out = Vec::new();
    let mut pos = 0;
    while pos < bytes.len() {
        if bytes[pos].is_ascii_whitespace() {
            pos += 1;
            continue;
        }
        if let Some(found) = construct_at(bytes, pos, Reading::PRIMARY) {
            if !matches!(
                found.kind,
                ConstructKind::LineComment | ConstructKind::BlockComment
            ) {
                out.push((pos, Piece::Quoted));
            }
            pos = found.end.max(pos + 1);
            continue;
        }
        let start = pos;
        while bytes.get(pos).is_some_and(|&c| is_word_continue(c)) {
            pos += 1;
        }
        if pos > start {
            out.push((start, Piece::Word(sql[start..pos].to_ascii_uppercase())));
        } else {
            out.push((start, Piece::Symbol(bytes[pos])));
            pos += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at_start(text: &str) -> Construct {
        construct_at(text.as_bytes(), 0, Reading::PRIMARY).expect(text)
    }

    fn units(sql: &str) -> Vec<&str> {
        unit_spans(sql)
            .into_iter()
            .map(|(s, e)| sql[s..e].trim())
            .filter(|s| !s.is_empty())
            .collect()
    }

    #[test]
    fn whole_constructs_end_where_spark_ends_them() {
        for text in [
            "''",
            "'it\\'s'",
            "'it''s'",
            "\"a ' b\"",
            "'two\nlines'",
            "r'\\'",
            "R\"c:\\\"",
            "`a``b`",
            "/* a /* b */ c */",
            "/*+ BROADCAST(t) */",
            "/*+ COALESCE(' /* ') */",
            "/*+ COALESCE(r'\\') */",
            "$$ it's; $$",
            "$py$ a $$ b $py$",
        ] {
            let found = at_start(text);
            assert!(found.terminated, "{text}");
            assert_eq!(found.end, text.len(), "{text}");
        }
    }

    #[test]
    fn unterminated_constructs_are_reported() {
        for text in [
            "'a",
            "'a\\'",
            "r'a",
            "`a",
            "/* a /* b */",
            "$$ a",
            "/*+ 'x */",
            "/*+ /*+ */ */",
        ] {
            assert!(!at_start(text).terminated, "{text}");
        }
    }

    // A raw string read with escapes would swallow its closing quote and hide
    // what follows it.
    #[test]
    fn a_backslash_does_not_keep_a_raw_string_open() {
        let sql = "r'\\' ; DROP TABLE t -- '";
        assert_eq!(at_start(sql).end, 4);
    }

    // Reading the hint as an ordinary nested comment would hide the call.
    #[test]
    fn a_comment_opener_in_a_hint_string_hides_nothing() {
        let hint = "/*+ COALESCE(' /* ') */";
        let sql = format!("{hint} ai_query('m', 'p') -- */");
        assert_eq!(at_start(&sql).end, hint.len());
    }

    #[test]
    fn a_backslash_before_the_line_break_continues_a_comment() {
        let sql = "-- a \\\nstill comment\nSELECT 1";
        assert_eq!(&sql[at_start(sql).end..], "\nSELECT 1");
        let other = construct_at(
            sql.as_bytes(),
            0,
            Reading {
                comment_continuation: false,
                ..Reading::PRIMARY
            },
        )
        .unwrap();
        assert_eq!(&sql[other.end..], "\nstill comment\nSELECT 1");
        // A carriage return ends the comment whatever comes before it.
        assert_eq!(at_start("-- a \\\r\nSELECT 1").end, 6);
    }

    #[test]
    fn both_readings_are_asked_for_only_when_they_can_differ() {
        assert!(alternatives("SELECT '$', 1 -- x").is_empty());
        assert_eq!(alternatives("SELECT $$x$$").len(), 1);
        assert_eq!(alternatives("-- x\\\nSELECT 1").len(), 1);
        assert_eq!(alternatives("-- x\\\nSELECT $$x$$").len(), 3);
    }

    #[test]
    fn words_and_parameters_are_code() {
        for text in ["rank", "r.x", "$1", "$", "r", "-1", "/2"] {
            assert!(
                construct_at(text.as_bytes(), 0, Reading::PRIMARY).is_none(),
                "{text}"
            );
        }
    }

    #[test]
    fn plain_scripts_split_at_semicolons() {
        assert_eq!(
            units("SELECT ';'; SELECT r'\\'; -- ;\nSELECT `a;b`;;"),
            ["SELECT ';'", "SELECT r'\\'", "-- ;\nSELECT `a;b`"]
        );
        assert_eq!(
            units("SELECT CASE WHEN a THEN 1 END; SELECT begin, end FROM t; SELECT 2").len(),
            3
        );
        assert_eq!(units("SELECT CASE WHEN a THEN 1; SELECT 2").len(), 2);
    }

    #[test]
    fn scripts_stay_whole() {
        for script in [
            "BEGIN SELECT 1; SELECT 2; END",
            "BEGIN ATOMIC INSERT INTO t VALUES (1); END",
            "BEGIN NOT ATOMIC SELECT 1; END",
            "BEGIN DECLARE x INT; IF x > 1 THEN SELECT 1; ELSE BEGIN SELECT 2; END; END IF; END",
            "BEGIN WHILE a DO SELECT 1; END WHILE; l: LOOP LEAVE l; END LOOP l; END",
            "BEGIN l: BEGIN SELECT 1; END l; SELECT 2; END",
            "BEGIN CASE x WHEN 1 THEN SELECT 1; ELSE SELECT 2; END CASE; END",
            "BEGIN SELECT CASE WHEN a THEN 1 ELSE 2 END; SELECT 3; END",
            "BEGIN DECLARE EXIT HANDLER FOR SQLEXCEPTION BEGIN SELECT 1; END; SELECT 2; END",
            "CREATE OR REPLACE PROCEDURE p(x INT) LANGUAGE SQL AS BEGIN SELECT 1; SELECT 2; END",
        ] {
            let sql = format!("{script}; SELECT 9");
            assert_eq!(units(&sql), [script, "SELECT 9"], "{script}");
        }
    }

    #[test]
    fn a_transaction_begin_opens_no_block() {
        assert_eq!(
            units("BEGIN TRANSACTION; SELECT 1; COMMIT"),
            ["BEGIN TRANSACTION", "SELECT 1", "COMMIT"]
        );
        assert_eq!(units("BEGIN; SELECT 1").len(), 2);
    }
}
