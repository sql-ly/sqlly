//! Lightweight SQL scanner — produces a token stream that skips string
//! literals, line/block comments, and tracks parenthesis depth so the
//! clause-context and table-ref extractors can filter to the cursor's
//! lexical scope (subquery nesting, CTE definitions).

use sqlly_lang::sqlmodel::DatabaseType;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanTokenKind {
    Word,
    LeftParen,
    RightParen,
    Comma,
    Dot,
    Semicolon,
    Other,
}

/// Token text borrows from the source SQL when the scanned span is contiguous
/// in the buffer. Stripped bracket/quoted identifiers own their text because
/// delimiters are removed.
#[derive(Debug, Clone)]
pub enum ScanText<'a> {
    Borrowed(&'a str),
    Owned(String),
}

impl<'a> ScanText<'a> {
    pub fn as_str(&self) -> &str {
        match self {
            ScanText::Borrowed(text) => text,
            ScanText::Owned(text) => text,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ScanToken<'a> {
    pub kind: ScanTokenKind,
    pub text: ScanText<'a>,
    pub byte_offset: usize,
    /// Byte offset one past the end of the token's source span. For
    /// bracketed/quoted identifiers this includes the delimiters, so
    /// `byte_offset..end_byte` always covers the raw source text even
    /// though `text` has delimiters stripped.
    pub end_byte: usize,
    pub paren_depth: usize,
}

/// Scans the full SQL string into a token vector. String literals
/// (`'…'` with `''` escaping), line comments (`-- …`) and block comments
/// (`/* … */`) are skipped entirely. Bracketed identifiers (`[…]`) and
/// double-quoted identifiers (`"…"`, T-SQL `QUOTED_IDENTIFIER`) are
/// emitted as `Word` tokens with delimiters stripped. Each token carries
/// the parenthesis depth at its position so callers can filter to a
/// specific nesting level.
pub fn scan_tokens(sql: &str) -> Vec<ScanToken<'_>> {
    scan_tokens_for(sql, DatabaseType::SqlServer)
}

/// Dialect/server-aware [`scan_tokens`]: enables `\'` backslash string escapes,
/// `#` line comments, `$$…$$`/`$tag$…$tag$` dollar-quoted strings, and `m['k']`
/// array/map bracket operators on ClickHouse, MySQL-family, Postgres-family,
/// and cloud warehouse servers, plus GoogleSQL's `#` comments, `\'`/`\"`
/// escapes, `"…"` string literals, `'''…'''`/`"""…"""` triple-quoted strings,
/// and `r'…'`/`rb'…'`/`br'…'` raw strings on BigQuery.
pub fn scan_tokens_for(sql: &str, db_type: DatabaseType) -> Vec<ScanToken<'_>> {
    let bytes = sql.as_bytes();
    let backslash_escape = matches!(
        db_type,
        DatabaseType::ClickHouse
            | DatabaseType::MySql
            | DatabaseType::MariaDb
            | DatabaseType::BigQuery
            | DatabaseType::Snowflake
            | DatabaseType::Databricks
            | DatabaseType::Redshift
    );
    let dollar_quote = matches!(
        db_type,
        DatabaseType::ClickHouse
            | DatabaseType::Postgres
            | DatabaseType::Snowflake
            | DatabaseType::Databricks
            | DatabaseType::Redshift
    ) || db_type.family() == sqlly_lang::sqlmodel::Dialect::Postgres;
    let hash_comment = matches!(
        db_type,
        DatabaseType::ClickHouse
            | DatabaseType::MySql
            | DatabaseType::MariaDb
            | DatabaseType::BigQuery
    );
    let bigquery_strings = db_type == DatabaseType::BigQuery;
    let bracket_ident = matches!(db_type, DatabaseType::SqlServer | DatabaseType::Sqlite);
    let mut tokens: Vec<ScanToken<'_>> = Vec::with_capacity(sql.len() / 4);
    let mut i = 0;
    let mut depth: usize = 0;

    while i < bytes.len() {
        let ch = bytes[i];

        if ch.is_ascii_whitespace() {
            i += 1;
            continue;
        }

        // Line comment: -- … \n
        if ch == b'-' && i + 1 < bytes.len() && bytes[i + 1] == b'-' {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }

        // ClickHouse / MySQL line comment: # … \n
        if hash_comment && ch == b'#' {
            i += 1;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }

        // Block comment: /* … */
        if ch == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            i += 2;
            let mut closed = false;
            while i + 1 < bytes.len() {
                if bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    i += 2;
                    closed = true;
                    break;
                }
                i += 1;
            }
            if !closed {
                i = bytes.len();
            }
            continue;
        }

        // Dollar-quoted string literal: $$…$$ or $tag$…$tag$
        if dollar_quote
            && ch == b'$'
            && (i == 0
                || !(bytes[i - 1].is_ascii_alphanumeric()
                    || matches!(bytes[i - 1], b'_' | b'@' | b'#' | b'$')))
            && let Some(delim_end) = dollar_quote_end(bytes, i)
        {
            let delim = &bytes[i..delim_end];
            i = delim_end;
            let mut closed = false;
            while i + delim.len() <= bytes.len() {
                if &bytes[i..i + delim.len()] == delim {
                    i += delim.len();
                    closed = true;
                    break;
                }
                i += 1;
            }
            if !closed {
                i = bytes.len();
            }
            continue;
        }

        // BigQuery raw string literals: r'…', R'…', r"…", rb'…', br'…', and
        // triple-quoted raw strings r'''…''' / r"""…""" where `\` does NOT
        // escape the closing quote.
        if bigquery_strings
            && (i == 0
                || !(bytes[i - 1].is_ascii_alphanumeric()
                    || matches!(bytes[i - 1], b'_' | b'@' | b'#' | b'$')))
            && let Some((quote_start, quote)) = bigquery_raw_string_prefix(bytes, i)
        {
            let triple = (quote == b'\'' && bytes[quote_start..].starts_with(b"'''"))
                || (quote == b'"' && bytes[quote_start..].starts_with(b"\"\"\""));
            if triple {
                let delim = if quote == b'\'' {
                    b"'''".as_slice()
                } else {
                    b"\"\"\"".as_slice()
                };
                i = quote_start + 3;
                while i < bytes.len() {
                    if bytes[i..].starts_with(delim) {
                        i += 3;
                        break;
                    }
                    i += 1;
                }
            } else {
                i = quote_start + 1;
                while i < bytes.len() {
                    if bytes[i] == quote {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
            }
            continue;
        }

        // BigQuery triple-quoted string literals: '''…''' and """…"""
        if bigquery_strings
            && ((ch == b'\'' && bytes[i..].starts_with(b"'''"))
                || (ch == b'"' && bytes[i..].starts_with(b"\"\"\"")))
        {
            let delim = if ch == b'\'' {
                b"'''".as_slice()
            } else {
                b"\"\"\"".as_slice()
            };
            i += 3;
            while i < bytes.len() {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(bytes.len());
                    continue;
                }
                if bytes[i..].starts_with(delim) {
                    i += 3;
                    break;
                }
                i += 1;
            }
            continue;
        }

        // String literal: '…' with '' (and optional \') escaping, plus BigQuery
        // double-quoted string literals ("…" with \" escaping).
        if ch == b'\'' || (bigquery_strings && ch == b'"') {
            let quote = ch;
            i += 1;
            while i < bytes.len() {
                if backslash_escape && bytes[i] == b'\\' {
                    i = (i + 2).min(bytes.len());
                    continue;
                }
                if bytes[i] == quote {
                    if !bigquery_strings && i + 1 < bytes.len() && bytes[i + 1] == quote {
                        i += 2;
                    } else {
                        i += 1;
                        break;
                    }
                } else {
                    i += 1;
                }
            }
            continue;
        }

        // Bracketed identifier `[…]` on T-SQL / SQLite, unless written as a
        // subscript (`m['k']`, `arr[1]`) directly against an operand.
        let touches_operand = tokens.last().is_some_and(|prev| {
            prev.end_byte == i
                && (matches!(prev.kind, ScanTokenKind::Word | ScanTokenKind::RightParen)
                    || prev.text.as_str() == "]")
        });
        let looks_like_subscript = touches_operand
            && bytes
                .get(i + 1)
                .is_some_and(|&next| next == b'\'' || next.is_ascii_digit() || next == b']');
        if bracket_ident && ch == b'[' && !looks_like_subscript {
            let start = i;
            i += 1;
            let mut has_escape = false;
            // `]]` inside brackets is an escaped `]`.
            while i < bytes.len() && (bytes[i] != b']' || bytes.get(i + 1) == Some(&b']')) {
                if bytes[i] == b']' {
                    has_escape = true;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            let text = if i < bytes.len() {
                let inner = &sql[start + 1..i];
                i += 1;
                if has_escape {
                    ScanText::Owned(inner.replace("]]", "]"))
                } else {
                    ScanText::Borrowed(inner)
                }
            } else {
                let inner = &sql[start + 1..];
                i = bytes.len();
                if has_escape {
                    ScanText::Owned(inner.replace("]]", "]"))
                } else {
                    ScanText::Borrowed(inner)
                }
            };
            tokens.push(ScanToken {
                kind: ScanTokenKind::Word,
                text,
                byte_offset: start,
                end_byte: i,
                paren_depth: depth,
            });
            continue;
        }

        // Double-quoted identifier: "…" with "" escaping (T-SQL
        // QUOTED_IDENTIFIER ON), or a MySQL-family backticked one. Emitted
        // as a Word with quotes stripped, mirroring the bracketed-identifier
        // handling above.
        if ch == b'"' || ch == b'`' {
            let quote = ch;
            let start = i;
            i += 1;
            let inner_start = i;
            let mut has_escape = false;
            let mut has_backslash = false;
            while i < bytes.len() {
                if backslash_escape && bytes[i] == b'\\' && i + 1 < bytes.len() {
                    has_backslash = true;
                    i += 2;
                    continue;
                }
                if bytes[i] == quote {
                    if i + 1 < bytes.len() && bytes[i + 1] == quote {
                        has_escape = true;
                        i += 2;
                    } else {
                        break;
                    }
                } else {
                    i += 1;
                }
            }
            let inner_end = i.min(bytes.len());
            if i < bytes.len() {
                i += 1; // consume closing quote
            }
            let inner = &sql[inner_start..inner_end];
            let text = if has_backslash {
                let mut unescaped = String::with_capacity(inner.len());
                let mut chars = inner.chars();
                while let Some(c) = chars.next() {
                    if c == '\\' {
                        if let Some(next_c) = chars.next() {
                            unescaped.push(next_c);
                        }
                    } else if c == (quote as char) {
                        unescaped.push(c);
                        let _ = chars.next();
                    } else {
                        unescaped.push(c);
                    }
                }
                ScanText::Owned(unescaped)
            } else if has_escape {
                let doubled = if quote == b'"' { "\"\"" } else { "``" };
                let single = if quote == b'"' { "\"" } else { "`" };
                ScanText::Owned(inner.replace(doubled, single))
            } else {
                ScanText::Borrowed(inner)
            };
            tokens.push(ScanToken {
                kind: ScanTokenKind::Word,
                text,
                byte_offset: start,
                end_byte: i,
                paren_depth: depth,
            });
            continue;
        }

        match ch {
            b'(' => {
                tokens.push(ScanToken {
                    kind: ScanTokenKind::LeftParen,
                    text: ScanText::Borrowed("("),
                    byte_offset: i,
                    end_byte: i + 1,
                    paren_depth: depth,
                });
                depth += 1;
                i += 1;
                continue;
            }
            b')' => {
                depth = depth.saturating_sub(1);
                tokens.push(ScanToken {
                    kind: ScanTokenKind::RightParen,
                    text: ScanText::Borrowed(")"),
                    byte_offset: i,
                    end_byte: i + 1,
                    paren_depth: depth,
                });
                i += 1;
                continue;
            }
            b',' => {
                tokens.push(ScanToken {
                    kind: ScanTokenKind::Comma,
                    text: ScanText::Borrowed(","),
                    byte_offset: i,
                    end_byte: i + 1,
                    paren_depth: depth,
                });
                i += 1;
                continue;
            }
            b'.' => {
                tokens.push(ScanToken {
                    kind: ScanTokenKind::Dot,
                    text: ScanText::Borrowed("."),
                    byte_offset: i,
                    end_byte: i + 1,
                    paren_depth: depth,
                });
                i += 1;
                continue;
            }
            b';' => {
                tokens.push(ScanToken {
                    kind: ScanTokenKind::Semicolon,
                    text: ScanText::Borrowed(";"),
                    byte_offset: i,
                    end_byte: i + 1,
                    paren_depth: depth,
                });
                i += 1;
                continue;
            }
            _ => {}
        }

        // Word: alphanumeric, underscore, @, and a leading `#` — a SQL
        // Server temp-table name (`#temp`, `##shared`) is one identifier.
        if ch.is_ascii_alphanumeric() || ch == b'_' || ch == b'@' || ch == b'#' {
            let start = i;
            while i < bytes.len() && bytes[i] == b'#' {
                i += 1;
            }
            while i < bytes.len() {
                let c = bytes[i];
                if c.is_ascii_alphanumeric() || c == b'_' || c == b'@' {
                    i += 1;
                } else {
                    break;
                }
            }
            tokens.push(ScanToken {
                kind: ScanTokenKind::Word,
                text: ScanText::Borrowed(&sql[start..i]),
                byte_offset: start,
                end_byte: i,
                paren_depth: depth,
            });
            continue;
        }

        // Any other character — including a multi-byte UTF-8 scalar sitting
        // in code position (e.g. an accented identifier). Advance by the
        // char's full width and record boundary-accurate offsets so a
        // downstream `sql[byte_offset..end_byte]` never slices mid-char.
        let width = if ch < 0x80 {
            1
        } else {
            sql[i..].chars().next().map_or(1, char::len_utf8)
        };
        tokens.push(ScanToken {
            kind: ScanTokenKind::Other,
            text: ScanText::Borrowed(&sql[i..i + width]),
            byte_offset: i,
            end_byte: i + width,
            paren_depth: depth,
        });
        i += width;
    }

    tokens
}

/// Returns the parenthesis depth at `cursor` by counting unmatched
/// left parens in the scanned tokens before the cursor. String-literal
/// and comment parens are already skipped by the scanner, so the count
/// reflects only structural SQL parentheses.
pub fn cursor_depth(tokens: &[ScanToken<'_>], cursor: usize) -> usize {
    let mut depth = 0usize;
    for tok in tokens {
        if tok.byte_offset >= cursor {
            break;
        }
        match tok.kind {
            ScanTokenKind::LeftParen => depth += 1,
            ScanTokenKind::RightParen if depth > 0 => {
                depth = depth.saturating_sub(1);
            }
            _ => {}
        }
    }
    depth
}

/// If `bytes[start..]` begins a BigQuery raw string prefix (`r`, `R`, `rb`,
/// `br`, etc.) immediately followed by `'` or `"`, returns `(quote_pos, quote)`.
fn bigquery_raw_string_prefix(bytes: &[u8], start: usize) -> Option<(usize, u8)> {
    let b0 = *bytes.get(start)?;
    let b1 = *bytes.get(start + 1)?;
    if matches!(b0, b'r' | b'R') && matches!(b1, b'\'' | b'"') {
        return Some((start + 1, b1));
    }
    let b2 = *bytes.get(start + 2)?;
    let is_rb = (matches!(b0, b'r' | b'R') && matches!(b1, b'b' | b'B'))
        || (matches!(b0, b'b' | b'B') && matches!(b1, b'r' | b'R'));
    if is_rb && matches!(b2, b'\'' | b'"') {
        return Some((start + 2, b2));
    }
    None
}

/// If `bytes[start..]` begins a dollar-quoted delimiter (`$$` or `$tag$`),
/// returns the byte index just past the opening delimiter.
fn dollar_quote_end(bytes: &[u8], start: usize) -> Option<usize> {
    if bytes.get(start) != Some(&b'$') {
        return None;
    }
    let mut j = start + 1;
    if bytes.get(j) == Some(&b'$') {
        return Some(j + 1);
    }
    if !bytes
        .get(j)
        .is_some_and(|b| b.is_ascii_alphabetic() || *b == b'_')
    {
        return None;
    }
    j += 1;
    while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
        j += 1;
    }
    (bytes.get(j) == Some(&b'$')).then_some(j + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clickhouse_scanner_handles_backslash_escapes_heredocs_hash_comments_and_subscripts() {
        let sql = "SELECT 'it\\'s FROM fake', $tag$SELECT FROM fake$tag$, m['a]b'] # FROM fake\nFROM real_events PREWHERE id = 1";
        let toks = scan_tokens_for(sql, DatabaseType::ClickHouse);
        let words: Vec<&str> = toks
            .iter()
            .filter(|t| t.kind == ScanTokenKind::Word)
            .map(|t| t.text.as_str())
            .collect();
        assert_eq!(
            words,
            vec!["SELECT", "m", "FROM", "real_events", "PREWHERE", "id", "1"]
        );
    }

    #[test]
    fn bigquery_scanner_handles_hash_comments_escapes_double_quoted_and_triple_quoted_strings() {
        let sql = "SELECT 'it\\'s FROM fake', \"also \\\"FROM fake\\\"\", '''multi\n'FROM fake'\n\\'''still''' , \"\"\"multi \"FROM fake\" \"\"\" # FROM fake\nFROM `my_proj.my_ds.real_events` WHERE id = 1";
        let toks = scan_tokens_for(sql, DatabaseType::BigQuery);
        let words: Vec<&str> = toks
            .iter()
            .filter(|t| t.kind == ScanTokenKind::Word)
            .map(|t| t.text.as_str())
            .collect();
        assert_eq!(
            words,
            vec![
                "SELECT",
                "FROM",
                "my_proj.my_ds.real_events",
                "WHERE",
                "id",
                "1"
            ]
        );
    }

    #[test]
    fn bigquery_scanner_handles_empty_single_and_double_quoted_strings() {
        let sql = "SELECT '', \"\", x FROM d.t";
        let toks = scan_tokens_for(sql, DatabaseType::BigQuery);
        let words: Vec<&str> = toks
            .iter()
            .filter(|t| t.kind == ScanTokenKind::Word)
            .map(|t| t.text.as_str())
            .collect();
        assert_eq!(words, vec!["SELECT", "x", "FROM", "d", "t"]);
    }

    #[test]
    fn bigquery_scanner_handles_raw_strings_without_backslash_escaping() {
        let sql = r#"SELECT r'C:\path\FROM fake\', R'a\', r"b\", rb'c\', br"d\", r'''multi\''' FROM real_t WHERE x = r"#;
        let toks = scan_tokens_for(sql, DatabaseType::BigQuery);
        let words: Vec<&str> = toks
            .iter()
            .filter(|t| t.kind == ScanTokenKind::Word)
            .map(|t| t.text.as_str())
            .collect();
        assert_eq!(words, vec!["SELECT", "FROM", "real_t", "WHERE", "x", "r"]);
    }

    #[test]
    fn warehouse_and_postgres_scanners_handle_backslash_escapes_and_dollar_quotes() {
        for db in [
            DatabaseType::Snowflake,
            DatabaseType::Databricks,
            DatabaseType::Redshift,
        ] {
            let sql =
                "SELECT 'it\\'s FROM fake', $$SELECT FROM fake$$ FROM real_table WHERE id = 1";
            let toks = scan_tokens_for(sql, db);
            let words: Vec<&str> = toks
                .iter()
                .filter(|t| t.kind == ScanTokenKind::Word)
                .map(|t| t.text.as_str())
                .collect();
            assert_eq!(
                words,
                vec!["SELECT", "FROM", "real_table", "WHERE", "id", "1"],
                "{db:?}"
            );
        }

        let pg_sql = "SELECT $$FROM fake$$, $body$SELECT FROM fake$body$ FROM real_pg";
        let pg_toks = scan_tokens_for(pg_sql, DatabaseType::Postgres);
        let pg_words: Vec<&str> = pg_toks
            .iter()
            .filter(|t| t.kind == ScanTokenKind::Word)
            .map(|t| t.text.as_str())
            .collect();
        assert_eq!(pg_words, vec!["SELECT", "FROM", "real_pg"]);
    }
}
