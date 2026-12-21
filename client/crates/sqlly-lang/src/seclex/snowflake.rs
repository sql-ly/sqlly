//! Snowflake lexical rules for the security lexer, and the statement splitter
//! that keeps Snowflake Scripting blocks whole.
//!
//! What sets it apart from every other modelled engine:
//! - `'…'` takes both `''` and backslash escapes, so `'it\'s'` is one string
//!   and `'C:\'` is not closed;
//! - `$$…$$` is a raw string with no tag: `$a$…$a$` quotes nothing;
//! - `//` is reported to start a line comment, which the reference does not
//!   say. Nor does it say whether block comments nest or whether a bare
//!   carriage return ends a line comment. A text that could tell the answers
//!   apart is judged under each of them;
//! - `BEGIN … END` and `DECLARE … BEGIN … END` hold semicolons that do not
//!   end the statement, while `BEGIN;` and `BEGIN TRANSACTION` open a
//!   transaction instead.

use super::LexEngine;
use super::rules::{Dollar, Rules, primary as engine_rules};
use super::scan::{Construct, ConstructKind, construct_at};
use super::units::{ExecUnit, strip_leading_trivia};

/// The default reading. `base` is the plain rule set of `rules::primary`.
pub(super) fn primary(base: Rules) -> Rules {
    Rules {
        single_backslash: true,
        slash_comment: true,
        dollar: Dollar::Untagged,
        ..base
    }
}

/// Every other reading of `sql` that can move a token boundary.
pub(super) fn alternates(sql: &str, base: Rules) -> Vec<(Rules, String)> {
    let bytes = sql.as_bytes();
    let has_slashes = bytes.windows(2).any(|w| w == b"//");
    let may_nest = bytes.windows(2).filter(|w| *w == b"/*").count() >= 2;
    let has_lone_cr = bytes
        .iter()
        .enumerate()
        .any(|(i, &b)| b == b'\r' && bytes.get(i + 1) != Some(&b'\n'));
    // `false` is the default rule, `true` the other one.
    let options = |matters: bool| {
        if matters {
            &[false, true][..]
        } else {
            &[false][..]
        }
    };

    let mut out = Vec::new();
    for &no_slash in options(has_slashes) {
        for &nested in options(may_nest) {
            for &ends_at_cr in options(has_lone_cr) {
                if !(no_slash || nested || ends_at_cr) {
                    continue;
                }
                let rules = Rules {
                    slash_comment: !no_slash,
                    nested_comments: nested,
                    line_ends_at_cr: ends_at_cr,
                    ..base
                };
                let mut notes = Vec::new();
                if no_slash {
                    notes.push("// is not a comment");
                }
                if nested {
                    notes.push("block comments nest");
                }
                if ends_at_cr {
                    notes.push("a bare carriage return ends a line comment");
                }
                out.push((rules, format!("Snowflake ({})", notes.join(", "))));
            }
        }
    }
    out
}

/// The `$$…$$` string that begins at `pos`, or `None` when the `$` belongs to
/// a variable (`$name`) or a column position (`$1`).
pub(super) fn dollar_quote(bytes: &[u8], pos: usize) -> Option<Construct> {
    if bytes.get(pos + 1) != Some(&b'$') {
        return None;
    }
    let body = pos + 2;
    let end = bytes[body..]
        .windows(2)
        .position(|w| w == b"$$")
        .map(|at| body + at + 2);
    Some(Construct {
        kind: ConstructKind::DollarQuoted,
        start: pos,
        end: end.unwrap_or(bytes.len()),
        terminated: end.is_some(),
        opener_len: 2,
    })
}

/// The statements of `sql`, in order, with scripting blocks and block-bodied
/// `CREATE` statements kept whole. Comment-only pieces are dropped.
pub(super) fn execution_units(sql: &str) -> Vec<ExecUnit> {
    statement_ranges(sql)
        .into_iter()
        .filter_map(|(start, end)| {
            let piece = &sql[start..end];
            let stripped = strip_leading_trivia(piece, LexEngine::Snowflake);
            let start = start + (piece.len() - stripped.len());
            let body = stripped.trim_end();
            (!body.is_empty()).then(|| ExecUnit {
                text: body.to_string(),
                start,
                end: start + body.len(),
                verbatim: true,
            })
        })
        .collect()
}

/// A word or single symbol of live code.
struct Piece {
    start: usize,
    /// Upper-cased word, or the symbol itself.
    text: String,
    /// A word that can be a keyword: not a variable, path step or member.
    word: bool,
}

fn pieces(sql: &str) -> Vec<Piece> {
    let rules = engine_rules(LexEngine::Snowflake);
    let bytes = sql.as_bytes();
    let mut out: Vec<Piece> = Vec::new();
    let mut pos = 0;
    let mut glued_to: Option<u8> = None;
    while pos < bytes.len() {
        if let Some(found) = construct_at(bytes, pos, &rules) {
            let is_comment = matches!(
                found.kind,
                ConstructKind::LineComment | ConstructKind::BlockComment
            );
            if !is_comment {
                out.push(Piece {
                    start: pos,
                    text: "'".to_string(),
                    word: false,
                });
            }
            glued_to = None;
            pos = found.end.max(pos + 1);
            continue;
        }
        let b = bytes[pos];
        if rules.is_word_start(b) {
            let len = bytes[pos..]
                .iter()
                .take_while(|&&c| rules.is_word_continue(c))
                .count();
            out.push(Piece {
                start: pos,
                text: sql[pos..pos + len].to_ascii_uppercase(),
                word: !matches!(glued_to, Some(b'$' | b':' | b'.' | b'&' | b'@')),
            });
            glued_to = None;
            pos += len;
            continue;
        }
        if !b.is_ascii_whitespace() {
            out.push(Piece {
                start: pos,
                text: char::from(b).to_string(),
                word: false,
            });
        }
        glued_to = Some(b);
        pos += 1;
    }
    out
}

/// Byte ranges between the semicolons that end a statement.
///
/// Every block construct closes with exactly one `END`, so a depth count is
/// enough. Counting a construct that is not one merges statements, which the
/// gates judge together and the server refuses on its statement count;
/// missing one cuts a block, which the server refuses the same way.
fn statement_ranges(sql: &str) -> Vec<(usize, usize)> {
    let pieces = pieces(sql);
    let mut out = Vec::new();
    let mut start = 0;
    let mut first_word: Option<&str> = None;
    let mut depth = 0usize;
    let mut declaring = false;
    // Whether a statement can begin here inside a block.
    let mut at_start = true;
    let mut i = 0;
    while i < pieces.len() {
        let piece = &pieces[i];
        let next = pieces.get(i + 1);
        let next_is = |text: &str| next.is_some_and(|n| n.text == text);
        if piece.text == ";" {
            if depth == 0 && !declaring {
                out.push((start, piece.start));
                start = piece.start + 1;
                first_word = None;
            }
            at_start = true;
            i += 1;
            continue;
        }
        if !piece.word {
            at_start = false;
            i += 1;
            continue;
        }
        let word = piece.text.as_str();
        let opens_statement = first_word.is_none();
        if opens_statement {
            first_word = Some(word);
        }
        let was_start = std::mem::replace(&mut at_start, false);
        match word {
            "DECLARE" if opens_statement => declaring = true,
            "BEGIN" => {
                let transaction = next.is_none()
                    || next_is(";")
                    || next.is_some_and(|n| {
                        n.word && matches!(n.text.as_str(), "TRANSACTION" | "WORK" | "NAME")
                    });
                let follows_as = i > 0 && pieces[i - 1].word && pieces[i - 1].text == "AS";
                let body_of_ddl =
                    follows_as && matches!(first_word, Some("CREATE" | "ALTER" | "WITH"));
                if !transaction
                    && (opens_statement || declaring || body_of_ddl || (depth > 0 && was_start))
                {
                    depth += 1;
                    declaring = false;
                    at_start = true;
                }
            }
            // `AS DECLARE … BEGIN … END` in a procedure body.
            "AS" if next_is("DECLARE") && first_word == Some("CREATE") => {
                declaring = true;
                i += 1;
            }
            "CASE" if depth > 0 => depth += 1,
            "IF" | "FOR" | "WHILE" if depth > 0 && was_start => depth += 1,
            // `REPEAT(` is the string function.
            "LOOP" | "REPEAT" if depth > 0 && was_start && !next_is("(") => {
                depth += 1;
                at_start = true;
            }
            "THEN" | "ELSE" | "DO" | "LOOP" if depth > 0 => at_start = true,
            "END" if depth > 0 => {
                depth -= 1;
                let names_construct = next.is_some_and(|n| {
                    n.word
                        && matches!(
                            n.text.as_str(),
                            "IF" | "FOR" | "WHILE" | "LOOP" | "REPEAT" | "CASE"
                        )
                });
                if names_construct {
                    i += 1;
                }
            }
            _ => {}
        }
        i += 1;
    }
    out.push((start, sql.len()));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::seclex::{LexTarget, views};

    fn units(sql: &str) -> Vec<String> {
        execution_units(sql).into_iter().map(|u| u.text).collect()
    }

    fn shadows(sql: &str) -> Vec<String> {
        views(sql, LexTarget::Engine(LexEngine::Snowflake))
            .views
            .into_iter()
            .map(|v| v.shadow)
            .collect()
    }

    #[test]
    fn strings_close_where_snowflake_closes_them() {
        for sql in [
            r"SELECT 'it\'s; DROP TABLE t'",
            "SELECT 'it''s; DROP TABLE t'",
            "SELECT $$it's; DROP TABLE t$$",
            "SELECT 1 -- ; DROP TABLE t",
            "SELECT 1 /* ; DROP TABLE t */",
        ] {
            assert!(shadows(sql).iter().all(|s| !s.contains("DROP")), "{sql}");
        }
        for sql in [
            r"SELECT 'a\\'; DROP TABLE t; --'",
            "SELECT $a$; DROP TABLE t; SELECT $a$",
            "SELECT \"a\"\"\"; DROP TABLE t; --\"",
            "SELECT `'`; DROP TABLE t; --`",
        ] {
            assert!(shadows(sql).iter().all(|s| s.contains("DROP")), "{sql}");
        }
    }

    #[test]
    fn undocumented_comment_rules_are_judged_both_ways() {
        for sql in [
            "SELECT 1 // x ; DROP TABLE t",
            "SELECT 1 -- x\r; DROP TABLE t",
            "SELECT 1 /* /* */ ; DROP TABLE t /* */ */",
        ] {
            let shadows = shadows(sql);
            assert!(shadows.iter().any(|s| s.contains("DROP")), "{sql}");
            assert!(shadows.iter().any(|s| !s.contains("DROP")), "{sql}");
        }
    }

    #[test]
    fn plain_text_has_one_reading() {
        assert_eq!(
            shadows("SELECT a:b.c, $1 FROM @stage/x; USE ROLE r").len(),
            1
        );
    }

    #[test]
    fn statements_split_at_top_level_semicolons() {
        assert_eq!(
            units("-- lead\nSELECT ';'; ;\n SELECT $$a;b$$ ;\nSELECT 3 // x;y\n"),
            ["SELECT ';'", "SELECT $$a;b$$", "SELECT 3 // x;y"]
        );
        assert!(units(" -- nothing\n").is_empty());
        assert_eq!(units("SHOW TABLES ->> SELECT * FROM $1; SELECT 2").len(), 2);
    }

    #[test]
    fn units_are_verbatim_slices() {
        let sql = "  SELECT 1 ;\n/* x */ SELECT 2  ;";
        for unit in execution_units(sql) {
            assert!(unit.verbatim);
            assert_eq!(&sql[unit.start..unit.end], unit.text);
        }
    }

    #[test]
    fn scripting_blocks_stay_whole() {
        for block in [
            "BEGIN\n SELECT 1;\n SELECT 2;\nEND",
            "DECLARE x INT; y INT DEFAULT 1; BEGIN x := 1; RETURN x; END",
            "BEGIN IF (1 = 1) THEN SELECT 1; ELSE SELECT 2; END IF; RETURN 1; END",
            "BEGIN WHILE (i < 3) DO IF (i = 1) THEN i := 2; END IF; END WHILE; SELECT 1; END",
            "BEGIN FOR r IN c DO LET x := CASE WHEN 1 = 1 THEN 1 ELSE 2 END; END FOR; END",
            "BEGIN LOOP BREAK; END LOOP; REPEAT i := 1; UNTIL (i > 0) END REPEAT; END",
            "BEGIN CASE (x) WHEN 1 THEN SELECT 1; ELSE SELECT repeat('a', 2); END CASE; END",
            "BEGIN BEGIN TRANSACTION; INSERT INTO t VALUES (1); COMMIT; END",
            "BEGIN BEGIN SELECT 1; END; EXCEPTION WHEN OTHER THEN RETURN 1; END",
            "CREATE PROCEDURE p() RETURNS INT LANGUAGE SQL AS BEGIN SELECT 1; RETURN 1; END",
            "CREATE PROCEDURE p() RETURNS INT AS DECLARE x INT; BEGIN RETURN x; END",
            "CREATE TASK k SCHEDULE = '1 minute' AS BEGIN SELECT 1; SELECT 2; END",
        ] {
            let sql = format!("SELECT 0; {block}; SELECT 9");
            assert_eq!(units(&sql), ["SELECT 0", block, "SELECT 9"], "{block}");
        }
    }

    #[test]
    fn transactions_are_not_blocks() {
        for begin in ["BEGIN", "BEGIN TRANSACTION", "BEGIN WORK", "BEGIN NAME t1"] {
            let sql = format!("{begin}; DELETE FROM t; COMMIT");
            assert_eq!(units(&sql).len(), 3, "{sql}");
        }
    }

    #[test]
    fn names_that_look_like_keywords_do_not_open_blocks() {
        assert_eq!(
            units("SELECT $begin, a:begin, t.begin FROM t; SELECT 2").len(),
            2
        );
        assert_eq!(units("DROP TABLE IF EXISTS t; SELECT 2").len(), 2);
        assert_eq!(
            units("SELECT CASE WHEN a THEN 1 END FROM t; SELECT 2").len(),
            2
        );
    }
}
