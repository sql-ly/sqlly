//! Tree building: collecting significant tokens into [`Item`]s and building
//! the paren tree ([`Node`]) that classifies each parenthesized group
//! ([`ParenKind`]) before layout.

use super::casing::{TYPE_WORDS, word_in};
use crate::sqllex::{CommentShape, IdentQuote, ParamStyle, StringShape, Token, TokenKind};
use crate::sqlmodel::{Dialect, Span, is_reserved_in_dialect};

/// A significant token plus how many newlines separated it from the previous
/// significant token in the source (0 = same line).
#[derive(Clone, Copy)]
pub(super) struct Item<'a> {
    pub(super) tok: Token<'a>,
    pub(super) newlines_before: u32,
    /// Set on words directly followed by a `(` that reads as a call — drives
    /// `function_case` and `space_before_function_parentheses`.
    pub(super) is_function_name: bool,
    /// Set on structural words the dialect keyword tables don't list but
    /// that read as keywords in context (`INCLUDE (…)` of an index).
    pub(super) is_context_keyword: bool,
    /// Set on a non-reserved keyword standing alone where a value goes
    /// (`SELECT type, key FROM`, `SET type = 1`): a user's column, so it
    /// keeps its own casing.
    pub(super) is_keyword_name: bool,
    /// Set on the target type of `CAST(x AS type)` (and `TRY_CAST`,
    /// `SAFE_CAST`), so data-type casing reaches it.
    pub(super) is_cast_type: bool,
    /// Print directly against the previous token, with no separator: the
    /// two were written touching, and a space would change how the server
    /// reads them (Snowflake `src:path`, MySQL `user@host`, Oracle
    /// `t@dblink`) or just read oddly (`arr[1]`, `int[]`).
    pub(super) attach: bool,
    /// Directly followed by `.`: the qualifier of a dotted name
    /// (`dbo.t`, `o.id`), so a name whatever it is spelled.
    pub(super) is_qualifier: bool,
    /// A `formatter:off` … `formatter:on` region folded into one item (see
    /// `collapse_control_regions`): printed byte for byte as written. Its
    /// token kind is a comment so every emitter places it like one.
    pub(super) verbatim: bool,
    /// The source line ends right after this token (or the input does).
    pub(super) ends_line: bool,
}

/// Collect the significant tokens of `src` (lexed as `dialect`) into items.
///
/// A few token runs become one item so layout can never pull them apart:
/// - operator characters written touching (`->` `>`, `<=` `>`, `*` `*`) are
///   one operator, so `j->>'$.a'` can never become `j -> > '$.a'`; a
///   trailing `-` / `+` stays separate so `x>=-1` still reads `x >= -1`;
/// - a `[ … ]` group (PostgreSQL arrays and subscripts, BigQuery arrays) is
///   one verbatim item;
/// - Oracle `name%TYPE` / `cursor%ROWCOUNT` attribute references are one
///   word.
pub(super) fn collect_items<'a>(
    src: &'a str,
    tokens: &[Token<'a>],
    dialect: Dialect,
) -> Vec<Item<'a>> {
    let mut items: Vec<Item<'a>> = Vec::with_capacity(tokens.len());
    let mut newlines = 0u32;
    let mut i = 0usize;
    while i < tokens.len() {
        let t = tokens[i];
        if t.kind == TokenKind::Whitespace {
            newlines += t.text.matches('\n').count() as u32;
            i += 1;
            continue;
        }
        let prev = items.last();
        let touches = prev.is_some_and(|p| {
            p.tok.span.end == t.span.start && !matches!(p.tok.kind, TokenKind::Comment(_))
        });
        let prev_is_operand = touches && prev.is_some_and(|p| is_operand(&p.tok));
        let prev_is_string =
            touches && prev.is_some_and(|p| matches!(p.tok.kind, TokenKind::StringLit(_)));
        let prev_is_bare_at = touches
            && prev.is_some_and(|p| {
                p.tok.text == "@" && matches!(p.tok.kind, TokenKind::ParamMarker(_))
            });

        // `[ … ]` as one verbatim item.
        if is_operator(&t, "[")
            && matches!(dialect, Dialect::Postgres | Dialect::MySql)
            && let Some(close) = matching_bracket(tokens, i)
        {
            let end = tokens[close].span.end;
            items.push(item(
                Token {
                    kind: TokenKind::StringLit(StringShape::Plain),
                    span: Span::new(t.span.start, end),
                    text: &src[t.span.start..end],
                },
                newlines,
                prev_is_operand,
            ));
            newlines = 0;
            i = close + 1;
            continue;
        }

        // Touching operator characters are one operator.
        if t.kind == TokenKind::Operator
            && touches
            && let Some(p) = items.last_mut()
            && p.tok.kind == TokenKind::Operator
            && !matches!(t.text, "[" | "]")
            && !matches!(p.tok.text, "[" | "]")
            && !(matches!(t.text, "-" | "+") && !operator_touches_next(tokens, i))
        {
            p.tok.span = Span::new(p.tok.span.start, t.span.end);
            p.tok.text = &src[p.tok.span.start..t.span.end];
            i += 1;
            continue;
        }

        // Oracle `emp.sal%TYPE`, `c1%NOTFOUND`, `SQL%ROWCOUNT`.
        if dialect == Dialect::Oracle
            && is_operator(&t, "%")
            && touches
            && let Some(p) = items.last_mut()
            && p.tok.is_word()
            && let Some(next) = tokens.get(i + 1)
            && next.is_word()
            && next.span.start == t.span.end
        {
            p.tok = Token {
                kind: TokenKind::Ident(IdentQuote::None),
                span: Span::new(p.tok.span.start, next.span.end),
                text: &src[p.tok.span.start..next.span.end],
            };
            i += 2;
            continue;
        }

        let attach = prev_is_operand
            && match t.kind {
                // Snowflake semi-structured paths (`src:customer.name`),
                // read with the PostgreSQL rules.
                TokenKind::ParamMarker(ParamStyle::ColonName) => dialect == Dialect::Postgres,
                // MySQL `'user'@host` / `user@host`, Oracle `t@dblink`.
                TokenKind::ParamMarker(ParamStyle::AtName) => {
                    matches!(dialect, Dialect::MySql | Dialect::Oracle)
                }
                _ => false,
            }
            // Two literals written touching (`'a''b'` is one string to the
            // server's lexer in some modes, a triple-quoted BigQuery string
            // lexes as three) stay touching.
            || (prev_is_string && matches!(t.kind, TokenKind::StringLit(_)))
            // The quoted half of a MySQL `@'host'` / `` @`var` ``.
            || prev_is_bare_at;
        items.push(item(t, newlines, attach));
        newlines = 0;
        i += 1;
    }
    mark_context_keywords(&mut items);
    mark_fetch_and_into_keywords(&mut items);
    mark_keyword_names(&mut items, dialect);
    mark_cast_types(&mut items);
    mark_qualifiers(&mut items);
    for k in 0..items.len() {
        items[k].ends_line = items.get(k + 1).is_none_or(|n| n.newlines_before > 0);
    }
    items
}

/// Mark words directly followed by a `.` (the qualifier of a dotted name).
fn mark_qualifiers(items: &mut [Item<'_>]) {
    let code: Vec<usize> = (0..items.len())
        .filter(|&k| !matches!(items[k].tok.kind, TokenKind::Comment(_)))
        .collect();
    for pair in code.windows(2) {
        if items[pair[1]].tok.kind == TokenKind::Dot && items[pair[0]].tok.is_word() {
            items[pair[0]].is_qualifier = true;
        }
    }
}

/// Mark the word after `AS` whose innermost open paren is a
/// `CAST` / `TRY_CAST` / `SAFE_CAST` call.
fn mark_cast_types(items: &mut [Item<'_>]) {
    let code: Vec<usize> = (0..items.len())
        .filter(|&k| !matches!(items[k].tok.kind, TokenKind::Comment(_)))
        .collect();
    // For each open paren: whether it opens a cast call.
    let mut parens: Vec<bool> = Vec::new();
    for p in 0..code.len() {
        let t = items[code[p]].tok;
        match t.kind {
            TokenKind::LParen => {
                let callee = p.checked_sub(1).map(|q| items[code[q]].tok);
                parens.push(callee.is_some_and(|c| {
                    ["cast", "try_cast", "safe_cast"]
                        .iter()
                        .any(|w| is_word(&c, w))
                }));
            }
            TokenKind::RParen => {
                parens.pop();
            }
            _ if parens.last() == Some(&true)
                && t.is_word()
                && p.checked_sub(1)
                    .is_some_and(|q| is_word(&items[code[q]].tok, "as")) =>
            {
                items[code[p]].is_cast_type = true;
            }
            _ => {}
        }
    }
}

/// Non-reserved keywords that start or steer a statement where a value
/// could also stand (`ELSE ROLLBACK;`, `THEN RETURN;`, `OVER (ROWS …`), so
/// a lone one there is never taken for a column.
const STATEMENT_KEYWORDS: &[&str] = &[
    "begin",
    "commit",
    "rollback",
    "return",
    "returns",
    "declare",
    "go",
    "revoke",
    "vacuum",
    "rows",
    "delimiter",
];

/// Mark keywords the dialect does not reserve that sit in an operand slot,
/// between a list/expression separator and the end of the operand
/// (`SELECT Type, Key FROM t`, `SET Type = 1`, `WHERE Status = 1`). Those
/// are user names that happen to be spelled like a keyword: re-casing them
/// would change the user's spelling, so the emitter treats them as names.
/// Built-in type words keep their data-type casing (`CONVERT(int, x)`).
fn mark_keyword_names(items: &mut [Item<'_>], dialect: Dialect) {
    let code: Vec<usize> = (0..items.len())
        .filter(|&k| !matches!(items[k].tok.kind, TokenKind::Comment(_)))
        .collect();
    for p in 0..code.len() {
        let t = items[code[p]].tok;
        if t.kind != TokenKind::Keyword
            || is_reserved_in_dialect(dialect, t.text)
            || word_in(TYPE_WORDS, t.text)
            || word_in(STATEMENT_KEYWORDS, t.text)
        {
            continue;
        }
        let prev = p.checked_sub(1).map(|q| items[code[q]].tok);
        let next = code.get(p + 1).map(|&k| items[k].tok);
        let opens_operand = prev.is_some_and(|t| {
            matches!(
                t.kind,
                TokenKind::Comma | TokenKind::LParen | TokenKind::Operator
            ) || [
                "select", "distinct", "where", "and", "or", "on", "by", "set", "having", "when",
                "then", "else",
            ]
            .iter()
            .any(|w| is_word(&t, w))
        });
        let closes_operand = next.is_none_or(|t| {
            matches!(
                t.kind,
                TokenKind::Comma | TokenKind::RParen | TokenKind::Semicolon | TokenKind::Operator
            ) || [
                "from", "as", "where", "and", "or", "asc", "desc", "is", "in", "like", "between",
                "not", "then", "else", "end", "when", "order", "group", "having", "union",
            ]
            .iter()
            .any(|w| is_word(&t, w))
        });
        if opens_operand && closes_operand {
            items[code[p]].is_keyword_name = true;
        }
    }
}

/// Words the dialect keyword tables leave as plain names (they are
/// deliberately the structural subset parsers dispatch on) but that read as
/// keywords where they stand, so keyword casing reaches them:
/// `OVER (`, `PARTITION BY`, `WITHIN GROUP`, `FILTER (WHERE`,
/// `WHEN [NOT] MATCHED`, `IF [NOT] EXISTS`, `CREATE OR REPLACE`,
/// `NULLS FIRST|LAST`, `INTERVAL '…'`, `ARRAY[…]`, and a `QUALIFY` clause.
/// A column that merely shares the name keeps its own casing.
fn mark_context_keywords<'a>(items: &mut [Item<'a>]) {
    let code: Vec<usize> = (0..items.len())
        .filter(|&k| !matches!(items[k].tok.kind, TokenKind::Comment(_)))
        .collect();
    let toks: Vec<Token<'a>> = code.iter().map(|&k| items[k].tok).collect();
    let at = |pos: Option<usize>| pos.and_then(|p| toks.get(p)).copied();
    let word = |t: Option<Token<'a>>, w: &str| t.is_some_and(|t| is_word(&t, w));
    let kind = |t: Option<Token<'a>>, k: TokenKind| t.is_some_and(|t| t.kind == k);
    // Where the statement holding `p` starts, for the DDL words below.
    let mut start = 0;
    for p in 0..code.len() {
        let k = code[p];
        if items[k].tok.kind == TokenKind::Semicolon {
            start = p + 1;
        }
        if items[k].tok.kind != TokenKind::Ident(IdentQuote::None) {
            continue;
        }
        let prev = at(p.checked_sub(1));
        let prev2 = at(p.checked_sub(2));
        let next = at(Some(p + 1));
        let next2 = at(Some(p + 2));
        let lower = items[k].tok.text.to_ascii_lowercase();
        let after_dot = kind(prev, TokenKind::Dot);
        let head = |w: &str| word(at(Some(start)), w) && p > start;
        // `CREATE [OR ALTER | OR REPLACE] [UNIQUE | CONSTRAINT] <kind>`.
        let creates = |what: &str| {
            (head("create") || head("alter"))
                && (start + 1..(start + 5).min(p)).any(|q| word(at(Some(q)), what))
        };
        if head("alter")
            && word_in(TYPE_WORDS, &lower)
            && !after_dot
            && (word(prev, "type") || ["add", "column", "modify"].iter().any(|w| word(prev2, w)))
        {
            // `ALTER TABLE t ALTER COLUMN c int`, `ADD c int`: the type slot.
            items[k].is_cast_type = true;
            continue;
        }
        if (head("create") || head("alter")) && !after_dot && is_with_option_word(&toks, p, &lower)
        {
            // `WITH (FILLFACTOR = 80, ONLINE = ON)` on an index or a
            // constraint: the option names and their fixed values.
            items[k].is_context_keyword = true;
            continue;
        }
        if !after_dot && word_in(TABLE_HINTS, &lower) && inside_with_list(&toks, p) {
            // `FROM t WITH (NOLOCK)`.
            items[k].is_context_keyword = true;
            continue;
        }
        let hit = match lower.as_str() {
            // DDL words the dialect tables leave out.
            "truncate" => p == start && word(next, "table"),
            // `ALTER INDEX ix ON t REBUILD WITH (…)`.
            "rebuild" | "reorganize" | "disable" => {
                head("alter") && creates("index") && prev.is_some_and(|t| t.is_word())
            }
            "add" => head("alter") && !after_dot && next.is_some_and(|t| t.is_word()),
            "cascade" | "restrict" => {
                (word(prev2, "on") && (word(prev, "delete") || word(prev, "update")))
                    || ((head("drop") || head("truncate"))
                        && next.is_none_or(|t| t.kind == TokenKind::Semicolon))
            }
            "no" => {
                word(next, "action")
                    || (creates("sequence")
                        && ["cycle", "minvalue", "maxvalue", "cache"]
                            .iter()
                            .any(|w| word(next, w)))
            }
            "action" => word(prev, "no"),
            "after" | "before" => {
                creates("trigger")
                    && ["insert", "update", "delete", "truncate"]
                        .iter()
                        .any(|w| word(next, w))
            }
            "instead" => creates("trigger") && word(next, "of"),
            "of" => creates("trigger") && word(prev, "instead"),
            "each" => {
                creates("trigger")
                    && word(prev, "for")
                    && (word(next, "row") || word(next, "statement"))
            }
            "row" | "statement" => creates("trigger") && word(prev, "each"),
            "execute" => creates("trigger") && (word(next, "function") || word(next, "procedure")),
            "start" => creates("sequence") && word(next, "with"),
            "increment" => creates("sequence") && word(next, "by"),
            "minvalue" | "maxvalue" | "cache" => {
                creates("sequence")
                    && (word(prev, "no")
                        || next.is_some_and(|t| matches!(t.kind, TokenKind::Number(_))))
            }
            "cycle" => creates("sequence") && !after_dot,
            "over" => kind(next, TokenKind::LParen) && kind(prev, TokenKind::RParen),
            "partition" => word(next, "by"),
            "within" => word(next, "group") && kind(prev, TokenKind::RParen),
            "filter" => {
                kind(next, TokenKind::LParen)
                    && kind(prev, TokenKind::RParen)
                    && word(next2, "where")
            }
            "matched" => word(prev, "when") || (word(prev, "not") && word(prev2, "when")),
            // `MERGE … USING source`, `JOIN … USING (col)` (T-SQL's keyword
            // table does not list it).
            "using" => {
                prev.is_some_and(|t| t.is_word() || t.kind == TokenKind::RParen)
                    && next.is_some_and(|t| t.is_word() || t.kind == TokenKind::LParen)
            }
            "if" => word(next, "exists") || (word(next, "not") && word(next2, "exists")),
            "replace" => word(prev, "or") && word(prev2, "create"),
            "nulls" => word(next, "first") || word(next, "last"),
            // Redshift table attributes after a CREATE TABLE body.
            "diststyle" => next.is_some_and(|t| t.is_word()) && kind(prev, TokenKind::RParen),
            "compound" | "interleaved" => word(next, "sortkey"),
            "distkey" => kind(next, TokenKind::LParen),
            // `ON CONFLICT (…) DO UPDATE | NOTHING` (SQLite; PostgreSQL lists DO).
            "do" => word(next, "update") || word(next, "nothing"),
            "last" => word(prev, "nulls"),
            // `INTERVAL '7 days'`, and MySQL / BigQuery `INTERVAL 7 DAY`.
            "interval" => next
                .is_some_and(|t| matches!(t.kind, TokenKind::StringLit(_) | TokenKind::Number(_))),
            "array" => {
                next.is_some_and(|t| {
                    matches!(t.kind, TokenKind::StringLit(_)) && t.text.starts_with('[')
                }) && items[code[p + 1]].attach
            }
            // A clause, not a column: something before it to qualify and a
            // condition after it.
            "qualify" => {
                prev.is_some_and(|t| {
                    !matches!(
                        t.kind,
                        TokenKind::Comma | TokenKind::Dot | TokenKind::LParen
                    ) && !is_word(&t, "select")
                        && !is_word(&t, "as")
                        && !is_word(&t, "distinct")
                }) && next.is_some_and(|t| {
                    !matches!(
                        t.kind,
                        TokenKind::Comma
                            | TokenKind::RParen
                            | TokenKind::Semicolon
                            | TokenKind::Dot
                    ) && !is_word(&t, "from")
                        && !is_word(&t, "as")
                })
            }
            _ => false,
        };
        if hit {
            items[k].is_context_keyword = true;
        }
    }
}

fn item(tok: Token<'_>, newlines_before: u32, attach: bool) -> Item<'_> {
    Item {
        tok,
        newlines_before,
        is_function_name: false,
        is_context_keyword: false,
        is_keyword_name: false,
        is_cast_type: false,
        attach,
        is_qualifier: false,
        verbatim: false,
        ends_line: false,
    }
}

fn is_operator(t: &Token<'_>, text: &str) -> bool {
    t.kind == TokenKind::Operator && t.text == text
}

/// The fixed values an index or constraint option takes, and the unit of
/// `MAX_DURATION = 60 MINUTES`.
const WITH_OPTION_VALUES: &[&str] = &[
    "on",
    "off",
    "page",
    "row",
    "none",
    "columnstore",
    "columnstore_archive",
    "self",
    "blockers",
    "minutes",
];

/// Whether the word at `p` is an option name (`FILLFACTOR = 80`) or a fixed
/// option value (`ONLINE = ON`) inside a `WITH ( … )` option list — an
/// index's, a constraint's, or a table's storage options.
fn is_with_option_word(toks: &[Token<'_>], p: usize, lower: &str) -> bool {
    let prev = p.checked_sub(1).and_then(|q| toks.get(q));
    let next = toks.get(p + 1);
    let is_name = next.is_some_and(|t| is_operator(t, "="))
        && prev.is_some_and(|t| matches!(t.kind, TokenKind::LParen | TokenKind::Comma));
    let is_value = prev.is_some_and(|t| is_operator(t, "=")) && word_in(WITH_OPTION_VALUES, lower);
    let is_unit = lower == "minutes"
        && prev.is_some_and(|t| matches!(t.kind, TokenKind::Number(_)))
        && p.checked_sub(2)
            .and_then(|q| toks.get(q))
            .is_some_and(|t| is_operator(t, "="));
    // `ONLINE = ON (WAIT_AT_LOW_PRIORITY ( … ))`: a group of options of its
    // own, named after a value.
    let is_group = next.is_some_and(|t| t.kind == TokenKind::LParen)
        && prev.is_some_and(|t| t.kind == TokenKind::LParen)
        && p.checked_sub(2).and_then(|q| toks.get(q)).is_some_and(|t| {
            t.is_word() && word_in(WITH_OPTION_VALUES, &t.text.to_ascii_lowercase())
        });
    (is_name || is_value || is_unit || is_group) && inside_with_list(toks, p)
}

/// T-SQL table hints, `FROM t WITH (NOLOCK, INDEX(ix))`.
const TABLE_HINTS: &[&str] = &[
    "nolock",
    "readuncommitted",
    "readcommitted",
    "readcommittedlock",
    "repeatableread",
    "serializable",
    "snapshot",
    "updlock",
    "xlock",
    "holdlock",
    "rowlock",
    "paglock",
    "tablock",
    "tablockx",
    "readpast",
    "nowait",
    "noexpand",
    "forceseek",
    "forcescan",
    "keepidentity",
    "keepdefaults",
    "ignore_constraints",
    "ignore_triggers",
];

/// Whether `p` sits inside a `WITH ( … )` list, at any nesting depth.
fn inside_with_list(toks: &[Token<'_>], p: usize) -> bool {
    // Walk out through the parentheses that enclose `p`; the list is an
    // option list when a `WITH` opens one of them (`ONLINE = ON
    // (WAIT_AT_LOW_PRIORITY (MAX_DURATION = 1 MINUTES))` nests twice).
    let mut depth = 0usize;
    let mut q = p;
    while q > 0 {
        q -= 1;
        match toks[q].kind {
            TokenKind::RParen => depth += 1,
            TokenKind::LParen if depth > 0 => depth -= 1,
            TokenKind::LParen
                if q.checked_sub(1)
                    .and_then(|r| toks.get(r))
                    .is_some_and(|t| is_word(t, "with")) =>
            {
                return true;
            }
            TokenKind::Semicolon => return false,
            _ => {}
        }
    }
    false
}

/// Something an attached suffix can hang off: a name, literal, parameter,
/// closing parenthesis or a `[ … ]` group.
fn is_operand(t: &Token<'_>) -> bool {
    matches!(
        t.kind,
        TokenKind::Ident(_)
            | TokenKind::Keyword
            | TokenKind::StringLit(_)
            | TokenKind::Number(_)
            | TokenKind::ParamMarker(_)
            | TokenKind::RParen
    )
}

/// Whether the token after `tokens[i]` is an operator written touching it.
fn operator_touches_next(tokens: &[Token<'_>], i: usize) -> bool {
    tokens
        .get(i + 1)
        .is_some_and(|n| n.kind == TokenKind::Operator && n.span.start == tokens[i].span.end)
}

/// Index of the `]` closing the `[` at `open`, if it closes before the
/// statement ends.
fn matching_bracket(tokens: &[Token<'_>], open: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (k, t) in tokens.iter().enumerate().skip(open) {
        match t.kind {
            TokenKind::Operator if t.text == "[" => depth += 1,
            TokenKind::Operator if t.text == "]" => {
                depth -= 1;
                if depth == 0 {
                    return Some(k);
                }
            }
            TokenKind::Semicolon => return None,
            _ => {}
        }
    }
    None
}

/// Cursor-orientation words of a statement-leading `FETCH`.
const FETCH_ORIENTATION: &[&str] = &[
    "fetch", "next", "prior", "first", "last", "absolute", "relative", "forward", "backward",
];

/// Mark the `FETCH [NEXT|PRIOR|…]` head of a FETCH statement and the
/// `BULK COLLECT` / `STRICT` words around `INTO` as keywords: not every
/// dialect's keyword table lists them, and they should case like `INTO`.
fn mark_fetch_and_into_keywords(items: &mut [Item<'_>]) {
    let is_code = |it: &Item<'_>| !matches!(it.tok.kind, TokenKind::Comment(_));
    let mut prev: Option<usize> = None;
    let mut fetch_head = false;
    for i in 0..items.len() {
        if !is_code(&items[i]) {
            continue;
        }
        let tok = items[i].tok;
        let next = items[i + 1..]
            .iter()
            .find(|it| is_code(it))
            .map(|it| it.tok);
        let prev_tok = prev.map(|p| items[p].tok);
        let statement_start = prev_tok.is_none_or(|p| p.kind == TokenKind::Semicolon);
        if is_word(&tok, "fetch") && statement_start {
            fetch_head = true;
        }
        if fetch_head {
            if word_text(&tok).is_some_and(|w| super::casing::word_in(FETCH_ORIENTATION, w)) {
                items[i].is_context_keyword = true;
            } else if !matches!(tok.kind, TokenKind::Number(_) | TokenKind::ParamMarker(_))
                && !(tok.kind == TokenKind::Operator && tok.text == "-")
            {
                fetch_head = false;
            }
        }
        let marks = (is_word(&tok, "bulk") && next.is_some_and(|n| is_word(&n, "collect")))
            || (is_word(&tok, "collect") && prev_tok.is_some_and(|p| is_word(&p, "bulk")))
            || (is_word(&tok, "strict")
                && prev_tok.is_some_and(|p| is_word(&p, "into"))
                && next.is_some_and(|n| {
                    matches!(
                        n.kind,
                        TokenKind::Keyword | TokenKind::Ident(_) | TokenKind::ParamMarker(_)
                    )
                }));
        if marks {
            items[i].is_context_keyword = true;
        }
        prev = Some(i);
    }
}

/// What a parenthesized group is, decided from surrounding tokens. Drives
/// which layout option applies inside.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(super) enum ParenKind {
    /// `(SELECT …)`, `(WITH …)` — subquery/derived table.
    Subquery,
    /// `fn(…)` — argument list of a function call.
    FunctionArgs,
    /// `IN (…)` over plain values (an `IN (SELECT …)` is `Subquery`).
    InList,
    /// The body of `CREATE TABLE t (…)`.
    DdlBody,
    /// A `VALUES (…)` tuple (also the follow-up tuples after commas).
    ValuesTuple,
    /// `INSERT INTO t (…)` column list.
    InsertColumns,
    /// An index key/INCLUDE column list: `CREATE INDEX ix ON t (…)`,
    /// `INCLUDE (…)`, and `PRIMARY KEY (…)` / `UNIQUE (…)` / `INDEX ix (…)`
    /// / `KEY ix (…)` inside a table definition.
    IndexColumns,
    /// Anything else: expression grouping, `OVER (…)`, …
    Plain,
}

pub(super) enum Node<'a> {
    Tok(Item<'a>),
    Paren {
        kind: ParenKind,
        children: Vec<Node<'a>>,
        /// False when the source is unbalanced; the emitter prints the `)`
        /// only when true so token counts stay equal.
        has_close: bool,
        /// Newlines before the `(` in the source.
        open_newlines: u32,
    },
}

impl<'a> Node<'a> {
    pub(super) fn newlines_before(&self) -> u32 {
        match self {
            Node::Tok(i) => i.newlines_before,
            Node::Paren { open_newlines, .. } => *open_newlines,
        }
    }

    pub(super) fn is_word(&self, w: &str) -> bool {
        matches!(self, Node::Tok(i) if is_word(&i.tok, w))
    }

    pub(super) fn is_kind(&self, k: TokenKind) -> bool {
        matches!(self, Node::Tok(i) if i.tok.kind == k)
    }

    pub(super) fn is_comment(&self) -> bool {
        matches!(self, Node::Tok(i) if matches!(i.tok.kind, TokenKind::Comment(_)))
    }

    pub(super) fn contains_line_comment(&self) -> bool {
        match self {
            Node::Tok(i) => matches!(
                i.tok.kind,
                TokenKind::Comment(CommentShape::Line | CommentShape::ClientLine)
            ),
            Node::Paren { children, .. } => children.iter().any(|c| c.contains_line_comment()),
        }
    }
}

/// Word match on keywords *and* unquoted identifiers — the dialect keyword
/// tables are deliberately narrow, so structural words (`PARTITION`, `OVER`,
/// `USING`, …) can lex as identifiers.
pub(super) fn is_word(t: &Token, w: &str) -> bool {
    matches!(
        t.kind,
        TokenKind::Keyword | TokenKind::Ident(IdentQuote::None)
    ) && t.text.eq_ignore_ascii_case(w)
}

pub(super) fn word_text<'a>(t: &Token<'a>) -> Option<&'a str> {
    match t.kind {
        TokenKind::Keyword | TokenKind::Ident(IdentQuote::None) => Some(t.text),
        _ => None,
    }
}

/// Build the paren tree for one statement's items.
///
/// A `)` with no `(` to close (unbalanced or half-typed input) becomes a
/// plain token where it stands, so no token is ever left out of the tree.
pub(super) fn build_tree<'a>(items: &[Item<'a>]) -> Vec<Node<'a>> {
    let mut history: Vec<Token<'a>> = Vec::new();
    let mut pos = 0usize;
    let mut out = build_tree_inner(items, &mut pos, &mut history);
    while pos < items.len() {
        // `build_tree_inner` only stops early at an unmatched `)`.
        history.push(items[pos].tok);
        out.push(Node::Tok(items[pos]));
        pos += 1;
        out.extend(build_tree_inner(items, &mut pos, &mut history));
    }
    out
}

fn build_tree_inner<'a>(
    items: &[Item<'a>],
    pos: &mut usize,
    history: &mut Vec<Token<'a>>,
) -> Vec<Node<'a>> {
    let mut out: Vec<Node<'a>> = Vec::new();
    while *pos < items.len() {
        let item = items[*pos];
        match item.tok.kind {
            TokenKind::LParen => {
                let open_newlines = item.newlines_before;
                *pos += 1;
                let kind_hint = classify_paren_from_history(history);
                history.push(item.tok);
                let children = build_tree_inner(items, pos, history);
                let has_close = if *pos < items.len() && items[*pos].tok.kind == TokenKind::RParen {
                    history.push(items[*pos].tok);
                    *pos += 1;
                    true
                } else {
                    false
                };
                let kind = refine_paren_kind(kind_hint, &children);
                if kind == ParenKind::FunctionArgs {
                    mark_function_name(&mut out);
                }
                if kind == ParenKind::IndexColumns
                    && let Some(Node::Tok(item)) = out.last_mut()
                    && is_word(&item.tok, "include")
                {
                    item.is_context_keyword = true;
                }
                out.push(Node::Paren {
                    kind,
                    children,
                    has_close,
                    open_newlines,
                });
            }
            TokenKind::RParen => break,
            _ => {
                *pos += 1;
                if !matches!(item.tok.kind, TokenKind::Comment(_)) {
                    history.push(item.tok);
                }
                out.push(Node::Tok(item));
            }
        }
    }
    out
}

/// Set `is_function_name` on the trailing word node (the call target). A
/// word already read as a keyword of its context (`WAIT_AT_LOW_PRIORITY (`
/// in an index's options) is not a call.
fn mark_function_name(out: &mut [Node]) {
    if let Some(Node::Tok(item)) = out.last_mut()
        && matches!(item.tok.kind, TokenKind::Keyword | TokenKind::Ident(_))
        && !item.is_context_keyword
    {
        item.is_function_name = true;
    }
}

/// Classify an `(` from the significant-token history preceding it.
fn classify_paren_from_history(history: &[Token]) -> ParenKind {
    let Some((&prev, _)) = history.split_last() else {
        return ParenKind::Plain;
    };
    let i = history.len() - 1;
    if is_word(&prev, "in") {
        return ParenKind::InList;
    }
    if is_word(&prev, "values") {
        return ParenKind::ValuesTuple;
    }
    // Walk back over a dotted name chain to find the word before it. This
    // runs before the index-list check so a table named `key` or `index`
    // (`INSERT INTO key (…)`, `CREATE TABLE index (…)`) keeps its column
    // list / DDL body.
    let is_name = matches!(prev.kind, TokenKind::Keyword | TokenKind::Ident(_));
    if is_name {
        let mut j = i;
        loop {
            if j == 0 {
                break;
            }
            let before = history[j - 1];
            if before.kind == TokenKind::Dot && j >= 2 {
                j -= 2;
                continue;
            }
            // `CREATE TABLE IF NOT EXISTS name (` is still a DDL body.
            if is_word(&before, "exists") {
                let mut m = j - 1;
                if m >= 1 && is_word(&history[m - 1], "not") {
                    m -= 1;
                }
                if m >= 2 && is_word(&history[m - 1], "if") && is_word(&history[m - 2], "table") {
                    return ParenKind::DdlBody;
                }
            }
            if is_word(&before, "into") {
                return ParenKind::InsertColumns;
            }
            // `REFERENCES dbo.Customers (CustomerId)`, `CREATE VIEW v (a, b)`:
            // a column list after a name, not a call.
            if is_word(&before, "references") || is_word(&before, "view") {
                return ParenKind::Plain;
            }
            // `PARTITION BY RANGE (created_at)` in DDL names a strategy.
            if j == i
                && is_word(&before, "by")
                && j >= 2
                && is_word(&history[j - 2], "partition")
                && ["range", "list", "hash", "key"]
                    .iter()
                    .any(|w| is_word(&prev, w))
                && history
                    .first()
                    .is_some_and(|t| is_word(t, "create") || is_word(t, "alter"))
            {
                return ParenKind::Plain;
            }
            if is_word(&before, "table") {
                return ParenKind::DdlBody;
            }
            break;
        }
    }
    if let Some(kind) = classify_index_paren(history) {
        return kind;
    }
    if is_name {
        if is_function_word(&prev) {
            return ParenKind::FunctionArgs;
        }
        return ParenKind::Plain;
    }
    // `, (` right after a VALUES tuple keeps tuple flavor; the VALUES clause
    // emitter treats Plain parens as tuples anyway.
    ParenKind::Plain
}

/// Index key / INCLUDE column lists, decided from the tokens before `(`.
fn classify_index_paren(history: &[Token]) -> Option<ParenKind> {
    let (&prev, rest) = history.split_last()?;
    let create_index = is_create_index(history);
    // `PRIMARY KEY (`, `UNIQUE (`, `UNIQUE KEY (`, optionally followed by
    // `CLUSTERED` / `NONCLUSTERED`.
    let mut k = rest.len();
    let mut last = prev;
    if is_word(&last, "clustered") || is_word(&last, "nonclustered") {
        // `INDEX ix NONCLUSTERED (…)`, `PRIMARY KEY CLUSTERED (…)`: the
        // word only ever sits in front of a key column list.
        let Some(before) = k.checked_sub(1).and_then(|j| rest.get(j)) else {
            return Some(ParenKind::IndexColumns);
        };
        if before.kind != TokenKind::Dot {
            if !(is_word(before, "unique") || is_word(before, "key") || is_word(before, "index")) {
                return Some(ParenKind::IndexColumns);
            }
            last = *before;
            k -= 1;
        }
    }
    if is_word(&last, "unique") {
        return Some(ParenKind::IndexColumns);
    }
    if is_word(&last, "key") || is_word(&last, "index") {
        // Not `FOREIGN KEY (…)` (referencing columns), MySQL index hints
        // (`USE INDEX (…)`, `FORCE KEY (…)`, …) and T-SQL ones (`WITH
        // (INDEX (…))`), which list index names, nor a table that happens
        // to be named `key` / `index` (`FROM key (NOLOCK)`, `UPDATE index (…)`).
        let before = k.checked_sub(1).and_then(|j| rest.get(j));
        let excluded = before.is_some_and(|b| {
            matches!(
                b.kind,
                TokenKind::LParen | TokenKind::Comma | TokenKind::Dot
            ) || [
                "foreign", "use", "force", "ignore", "for", "into", "table", "from", "join",
                "update",
            ]
            .iter()
            .any(|w| is_word(b, w))
        });
        return (!excluded).then_some(ParenKind::IndexColumns);
    }
    // `INCLUDE (…)` also follows an inline index in a table body.
    let after_list = rest.last().is_some_and(|t| t.kind == TokenKind::RParen);
    if (create_index || after_list) && is_word(&prev, "include") {
        return Some(ParenKind::IndexColumns);
    }
    if !matches!(prev.kind, TokenKind::Keyword | TokenKind::Ident(_)) {
        return None;
    }
    // A (dotted) name: the word before it decides.
    let mut j = history.len() - 1;
    while j >= 2 && history[j - 1].kind == TokenKind::Dot {
        j -= 2;
    }
    let before = j.checked_sub(1).map(|b| history[b])?;
    let is_index_name = (is_word(&before, "index") || is_word(&before, "key"))
        && !(is_word(&before, "key") && j >= 2 && is_word(&history[j - 2], "foreign"));
    if is_index_name || (create_index && (is_word(&before, "on") || is_word(&before, "using"))) {
        return Some(ParenKind::IndexColumns);
    }
    None
}

/// The statement is `CREATE [UNIQUE] [CLUSTERED|…] INDEX …`: `INDEX` appears
/// among the words before the first `ON`.
fn is_create_index(history: &[Token]) -> bool {
    let Some(first) = history.first() else {
        return false;
    };
    if !is_word(first, "create") {
        return false;
    }
    for t in &history[1..] {
        if is_word(t, "index") {
            return true;
        }
        if is_word(t, "on") || t.kind == TokenKind::LParen || is_word(t, "table") {
            return false;
        }
    }
    false
}

fn refine_paren_kind(hint: ParenKind, children: &[Node]) -> ParenKind {
    let first_word = children.iter().find_map(|n| match n {
        Node::Tok(i) if !matches!(i.tok.kind, TokenKind::Comment(_)) => word_text(&i.tok),
        _ => None,
    });
    if matches!(first_word, Some(w) if w.eq_ignore_ascii_case("select") || w.eq_ignore_ascii_case("with"))
    {
        return ParenKind::Subquery;
    }
    hint
}

/// Words that read as a call target when directly followed by `(`.
fn is_function_word(t: &Token) -> bool {
    const NOT_FUNCTIONS: &[&str] = &[
        "and",
        "or",
        "not",
        "in",
        "exists",
        "between",
        "like",
        "ilike",
        "on",
        "values",
        "from",
        "where",
        "select",
        "with",
        "as",
        "union",
        "intersect",
        "except",
        "minus",
        "all",
        "distinct",
        "set",
        "when",
        "then",
        "else",
        "case",
        "end",
        "join",
        "using",
        "is",
        "any",
        "some",
        "having",
        "group",
        "order",
        "by",
        "limit",
        "offset",
        "top",
        "into",
        "references",
        "check",
        "default",
        "returning",
        "output",
        "over",
        "partition",
        "primary",
        "foreign",
        "key",
        "unique",
        "index",
        "table",
        "add",
        "constraint",
        "asc",
        "desc",
        "recursive",
        "merge",
        "matched",
        "insert",
        "update",
        "delete",
        "return",
        "while",
        "'",
    ];
    match word_text(t) {
        Some(w) => !NOT_FUNCTIONS.iter().any(|n| w.eq_ignore_ascii_case(n)),
        None => matches!(t.kind, TokenKind::Ident(_)),
    }
}
