//! Statement and clause segmentation: splitting the item stream into
//! [`Statement`]s, finding [`Clause`] boundaries inside a query block, and
//! the comma/CASE/alias scanning helpers the emitters share.

use std::ops::Range;

use super::casing::{fold_ascii_lower, word_in_sorted};
use super::tree::{Item, Node, is_word, word_text};
use crate::sqllex::{CommentShape, NumberShape, Token, TokenKind};
use crate::sqlmodel::{Dialect, Span};

pub(super) struct Statement<'a> {
    /// Contiguous slice range into the run's `items` buffer.
    pub(super) range: Range<usize>,
    pub(super) semicolon: Option<Item<'a>>,
    /// The T-SQL `GO` batch separator that ends this statement, if any.
    pub(super) separator: Option<BatchSeparator<'a>>,
    /// Source byte range covering the statement (incl. semicolon, excl. the
    /// batch separator), for verbatim passthrough of formatter-off regions.
    pub(super) src_start: usize,
    pub(super) src_end: usize,
    /// A client command line (MySQL `DELIMITER //`) that is passed through
    /// as written, on a line of its own.
    pub(super) verbatim: bool,
}

/// A T-SQL batch separator line: `GO`, an optional repeat count (`GO 5`), and
/// any comments that share its line.
pub(super) struct BatchSeparator<'a> {
    pub(super) go: Item<'a>,
    /// A MySQL custom delimiter (`//`, `$$`), which may span several
    /// tokens; it stays on the line of the statement it ends.
    pub(super) custom: Option<String>,
    pub(super) count: Option<Item<'a>>,
    /// Index range into the run's `items` buffer for comments trailing `GO`.
    pub(super) trailing_comments: Range<usize>,
}

/// Split the item stream into statements at `;` and at batch-separator
/// lines: T-SQL's `GO` under the SQL Server dialect, and the `/` that ends
/// a PL/SQL block in an Oracle (SQL*Plus / SQLcl) script.
pub(super) fn split_statements_items<'a>(
    items: &[Item<'a>],
    dialect: Dialect,
) -> Vec<Statement<'a>> {
    let batch_separators = matches!(dialect, Dialect::SqlServer | Dialect::Oracle);
    let mut out: Vec<Statement<'a>> = Vec::new();
    let mut cur_start = 0usize;
    let mut depth = 0usize;
    let mut i = 0usize;
    // The delimiter a MySQL `DELIMITER xx` line put in force.
    let mut custom: Option<String> = None;
    while i < items.len() {
        let item = &items[i];
        if dialect == Dialect::MySql {
            if cur_start == i
                && (i == 0 || item.newlines_before > 0)
                && is_word(&item.tok, "delimiter")
            {
                let end = (i + 1..items.len())
                    .find(|&k| items[k].newlines_before > 0)
                    .unwrap_or(items.len());
                let text: String = items[i + 1..end]
                    .iter()
                    .filter(|t| !matches!(t.tok.kind, TokenKind::Comment(_)))
                    .map(|t| t.tok.text)
                    .collect();
                custom = (!text.is_empty() && text != ";").then_some(text);
                out.push(Statement {
                    range: i..end,
                    semicolon: None,
                    separator: None,
                    src_start: item.tok.span.start,
                    src_end: items[end - 1].tok.span.end,
                    verbatim: true,
                });
                depth = 0;
                i = end;
                cur_start = end;
                continue;
            }
            if let Some(delimiter) = &custom
                && let Some(end) = custom_delimiter_end(items, i, delimiter)
            {
                let separator = BatchSeparator {
                    go: *item,
                    custom: Some(delimiter.clone()),
                    count: None,
                    trailing_comments: 0..0,
                };
                match out.last_mut() {
                    Some(prev) if cur_start == i && prev.separator.is_none() && !prev.verbatim => {
                        prev.separator = Some(separator);
                    }
                    _ => {
                        let cur = &items[cur_start..i];
                        let src_start = cur
                            .first()
                            .map(|it| it.tok.span.start)
                            .unwrap_or(item.tok.span.start);
                        let src_end = cur
                            .last()
                            .map(|it| it.tok.span.end)
                            .unwrap_or(item.tok.span.start);
                        out.push(Statement {
                            range: cur_start..i,
                            semicolon: None,
                            separator: Some(separator),
                            src_start,
                            src_end,
                            verbatim: false,
                        });
                    }
                }
                depth = 0;
                i = end;
                cur_start = end;
                continue;
            }
        }
        // A client-tool line (sqlcmd `:r`, psql `\d`, `COPY` data rows)
        // between statements stands alone, as written.
        if depth == 0 && item.tok.kind == TokenKind::Comment(CommentShape::ClientLine) {
            if cur_start < i {
                out.push(Statement {
                    src_start: items[cur_start].tok.span.start,
                    src_end: items[i - 1].tok.span.end,
                    range: cur_start..i,
                    semicolon: None,
                    separator: None,
                    verbatim: false,
                });
            }
            out.push(Statement {
                range: i..i + 1,
                semicolon: None,
                separator: None,
                src_start: item.tok.span.start,
                src_end: item.tok.span.end,
                verbatim: true,
            });
            i += 1;
            cur_start = i;
            continue;
        }
        if item.tok.kind == TokenKind::Semicolon {
            let src_start = if cur_start < i {
                items[cur_start].tok.span.start
            } else {
                item.tok.span.start
            };
            out.push(Statement {
                range: cur_start..i,
                semicolon: Some(*item),
                separator: None,
                src_start,
                src_end: item.tok.span.end,
                verbatim: false,
            });
            depth = 0;
            i += 1;
            cur_start = i;
            continue;
        }
        if batch_separators
            && depth == 0
            && let Some(end) = go_separator_end(items, i, &items[cur_start..i], dialect)
        {
            let mut comment_start = i + 1;
            let count = if comment_start < end
                && matches!(items[comment_start].tok.kind, TokenKind::Number(_))
            {
                let c = items[comment_start];
                comment_start += 1;
                Some(c)
            } else {
                None
            };
            let separator = BatchSeparator {
                go: *item,
                custom: None,
                count,
                trailing_comments: comment_start..end,
            };
            match out.last_mut() {
                // `SELECT 1;` then `GO`: the separator closes that statement.
                Some(prev) if cur_start == i && prev.separator.is_none() => {
                    prev.separator = Some(separator);
                }
                _ => {
                    let cur = &items[cur_start..i];
                    let src_start = cur
                        .first()
                        .map(|it| it.tok.span.start)
                        .unwrap_or(item.tok.span.start);
                    let src_end = cur
                        .last()
                        .map(|it| it.tok.span.end)
                        .unwrap_or(item.tok.span.start);
                    out.push(Statement {
                        range: cur_start..i,
                        semicolon: None,
                        separator: Some(separator),
                        src_start,
                        src_end,
                        verbatim: false,
                    });
                }
            }
            depth = 0;
            i = end;
            cur_start = end;
            continue;
        }
        match item.tok.kind {
            TokenKind::LParen => depth += 1,
            TokenKind::RParen => depth = depth.saturating_sub(1),
            _ => {}
        }
        i += 1;
    }
    if cur_start < items.len() {
        let src_start = items[cur_start].tok.span.start;
        let src_end = items[items.len() - 1].tok.span.end;
        out.push(Statement {
            range: cur_start..items.len(),
            semicolon: None,
            separator: None,
            src_start,
            src_end,
            verbatim: false,
        });
    }
    out
}

/// When the touching tokens starting at `items[i]` spell `delimiter`, the
/// index just past them.
fn custom_delimiter_end(items: &[Item<'_>], i: usize, delimiter: &str) -> Option<usize> {
    let mut rest = delimiter;
    let mut k = i;
    while !rest.is_empty() {
        let item = items.get(k)?;
        if k > i && item.tok.span.start != items[k - 1].tok.span.end {
            return None;
        }
        rest = rest.strip_prefix(item.tok.text)?;
        k += 1;
    }
    Some(k)
}

/// Words after which the statement still needs an operand, so a `GO` line
/// following them is a column/alias named `go`, not a batch separator.
/// Sorted lowercase.
pub(super) const OPERAND_EXPECTED_AFTER: &[&str] = &[
    "and", "as", "between", "by", "case", "distinct", "else", "exec", "execute", "from", "having",
    "in", "into", "is", "join", "like", "not", "or", "select", "set", "then", "top", "update",
    "values", "when", "where",
];

/// Words that can only continue a statement, never begin one — a `GO` line
/// right before them is part of the statement. Sorted lowercase.
pub(super) const CONTINUATION_WORDS: &[&str] = &[
    "and",
    "as",
    "between",
    "cross",
    "else",
    "except",
    "from",
    "full",
    "group",
    "having",
    "in",
    "inner",
    "intersect",
    "into",
    "is",
    "join",
    "left",
    "like",
    "on",
    "or",
    "order",
    "outer",
    "right",
    "then",
    "union",
    "when",
    "where",
];

/// When `items[i]` starts a T-SQL `GO` batch-separator line, the index just
/// past that line (the word `GO`, an optional integer repeat count, and any
/// same-line comments). `cur` holds the statement collected so far.
///
/// The line must hold nothing else, and the surrounding code must read as a
/// statement boundary: a `go` column on its own line inside a select list
/// (`a,\ngo\n, b` or `select\ngo\nfrom t`) is left alone. Quoted, string,
/// and comment `go`s never reach here — they are not words.
fn go_separator_end(
    items: &[Item<'_>],
    i: usize,
    cur: &[Item<'_>],
    dialect: Dialect,
) -> Option<usize> {
    let item = &items[i];
    let oracle = dialect == Dialect::Oracle;
    let is_separator = if oracle {
        item.tok.kind == TokenKind::Operator && item.tok.text == "/"
    } else {
        is_word(&item.tok, "go")
    };
    if !is_separator || (i > 0 && item.newlines_before == 0) {
        return None;
    }
    let mut end = i + 1;
    // `GO 5` repeats the batch; Oracle's `/` takes no count.
    if !oracle
        && let Some(n) = items.get(end)
        && n.newlines_before == 0
        && matches!(n.tok.kind, TokenKind::Number(NumberShape::Integer))
    {
        end += 1;
    }
    while let Some(c) = items.get(end)
        && c.newlines_before == 0
        && matches!(c.tok.kind, TokenKind::Comment(_))
    {
        end += 1;
    }
    if items.get(end).is_some_and(|n| n.newlines_before == 0) {
        return None;
    }

    let prev = cur
        .iter()
        .rev()
        .find(|t| !matches!(t.tok.kind, TokenKind::Comment(_)));
    if let Some(prev) = prev
        && (matches!(
            prev.tok.kind,
            TokenKind::Comma | TokenKind::Operator | TokenKind::Dot | TokenKind::LParen
        ) || word_text(&prev.tok).is_some_and(|w| word_in_sorted(OPERAND_EXPECTED_AFTER, w)))
    {
        return None;
    }
    let next = items[end..]
        .iter()
        .find(|t| !matches!(t.tok.kind, TokenKind::Comment(_)));
    if let Some(next) = next {
        let continues = match next.tok.kind {
            TokenKind::Comma | TokenKind::Dot | TokenKind::RParen => true,
            // `:setvar`/`:r` sqlcmd commands may follow a GO line.
            TokenKind::Operator => !next.tok.text.starts_with(':'),
            _ => word_text(&next.tok).is_some_and(|w| word_in_sorted(CONTINUATION_WORDS, w)),
        };
        if continues {
            return None;
        }
    }
    Some(end)
}

/// `-- formatter:off` / `/* formatter: on */` (prefix configurable). Returns
/// `Some(false)` for off, `Some(true)` for on. Zero heap allocations.
pub(super) fn control_comment_state(text: &str, prefix: &str) -> Option<bool> {
    let inner = if let Some(rest) = text.strip_prefix("--") {
        rest
    } else if let Some(rest) = text.strip_prefix('#') {
        rest
    } else if text.starts_with("/*") {
        text.trim_start_matches("/*").trim_end_matches("*/")
    } else {
        return None;
    };
    let inner = inner.trim();
    let prefix = prefix.trim();
    if prefix.is_empty() || inner.len() < prefix.len() || !inner.is_char_boundary(prefix.len()) {
        return None;
    }
    if !inner[..prefix.len()].eq_ignore_ascii_case(prefix) {
        return None;
    }
    let rest = inner[prefix.len()..].trim_start_matches([':', ' ']).trim();
    if rest.eq_ignore_ascii_case("off") || rest.eq_ignore_ascii_case("disable") {
        Some(false)
    } else if rest.eq_ignore_ascii_case("on") || rest.eq_ignore_ascii_case("enable") {
        Some(true)
    } else {
        None
    }
}

/// Fold every `formatter:off` … `formatter:on` run of `items` into one
/// verbatim item spanning the source from the start of the off comment to
/// the end of the on comment (or to the last token when no on comment
/// follows). Done before statements are split, so a protected region may sit
/// anywhere — mid-list, inside parentheses, across `;` and `GO` — and its
/// tokens (an unbalanced `(`, a `;`) never steer the layout around it.
///
/// The folded item is a comment to the emitters: a line comment (it must end
/// its line) when the region spans lines or ends in a line comment, a block
/// comment when it is a single-line run closed by a block comment.
pub(super) fn collapse_control_regions<'a>(
    src: &'a str,
    items: Vec<Item<'a>>,
    prefix: &str,
) -> Vec<Item<'a>> {
    let is_toggle = |it: &Item<'_>, on: bool| {
        matches!(it.tok.kind, TokenKind::Comment(_))
            && control_comment_state(it.tok.text, prefix) == Some(on)
    };
    if !items.iter().any(|it| is_toggle(it, false)) {
        return items;
    }
    let mut out = Vec::with_capacity(items.len());
    let mut i = 0usize;
    while i < items.len() {
        if !is_toggle(&items[i], false) {
            out.push(items[i]);
            i += 1;
            continue;
        }
        let end = (i + 1..items.len())
            .find(|&k| is_toggle(&items[k], true))
            .unwrap_or(items.len() - 1);
        let start = items[i].tok.span.start;
        // A lexer that ends a line comment at `\n` leaves the `\r` of a
        // `\r\n` in it; that byte is the line break, which the writer adds.
        let stop = start
            + src[start..items[end].tok.span.end]
                .trim_end_matches('\r')
                .len();
        let text = &src[start..stop];
        let ends_in_line_comment =
            matches!(items[end].tok.kind, TokenKind::Comment(CommentShape::Line));
        let shape = if ends_in_line_comment || text.contains('\n') {
            CommentShape::Line
        } else {
            CommentShape::Block
        };
        let mut region = items[i];
        region.tok = Token {
            kind: TokenKind::Comment(shape),
            span: Span::new(start, stop),
            text,
        };
        region.verbatim = true;
        region.ends_line = items[end].ends_line;
        region.attach = false;
        out.push(region);
        i = end + 1;
    }
    out
}

// ---------------------------------------------------------------------------
// Clause segmentation
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Debug)]
pub(super) enum ClauseKind {
    Select,
    From,
    Where,
    GroupBy,
    Having,
    OrderBy,
    LimitOffset,
    With,
    SetOp,
    UpdateSet,
    Values,
    MergeWhen,
    Using,
    On,
    Returning,
    /// `INTO` / `BULK COLLECT INTO` naming the variables (or the one new
    /// table) a SELECT or FETCH writes into.
    Into,
    Other,
}

pub(super) struct Clause<'a, 'n> {
    pub(super) kind: ClauseKind,
    pub(super) nodes: &'n [Node<'a>],
}

/// What the query block's first word says about which words start clauses.
#[derive(Clone, Copy)]
struct BlockShape {
    in_update: bool,
    in_merge: bool,
    /// `FETCH … FROM cursor`: the FROM belongs to the FETCH phrase.
    in_fetch: bool,
    /// SELECT / WITH / FETCH: an `INTO` here names variables or a new table.
    into_targets: bool,
}

/// Words that put the following `INTO` in an INSERT/MERGE-style target
/// phrase (or PostgreSQL's `SELECT INTO target …` prefix form). Sorted lowercase.
const NOT_AN_INTO_CLAUSE_AFTER: &[&str] = &[
    "all", "distinct", "ignore", "insert", "merge", "replace", "select", "upsert",
];

/// True when `nodes[i]` starts a new major clause at the top level of a
/// query block.
fn clause_start(
    nodes: &[Node<'_>],
    i: usize,
    shape: BlockShape,
    only_comments_before: bool,
) -> Option<ClauseKind> {
    let Node::Tok(item) = &nodes[i] else {
        return None;
    };
    let w = word_text(&item.tok)?;
    let mut buf = [0u8; 16];
    let lower = fold_ascii_lower(w, &mut buf)?;
    let next_word = |k: usize| -> Option<&str> {
        nodes[i + 1..]
            .iter()
            .filter(|n| !n.is_comment())
            .nth(k)
            .and_then(|n| match n {
                Node::Tok(it) => word_text(&it.tok),
                _ => None,
            })
    };
    let prev_word = || -> Option<&str> {
        match nodes[..i].iter().rev().find(|n| !n.is_comment())? {
            Node::Tok(it) => word_text(&it.tok),
            _ => None,
        }
    };
    let kind = match lower {
        "select" => ClauseKind::Select,
        "from" if shape.in_fetch => return None,
        "from" => ClauseKind::From,
        "into"
            if shape.into_targets
                && !prev_word().is_some_and(|p| {
                    word_in_sorted(NOT_AN_INTO_CLAUSE_AFTER, p) || p.eq_ignore_ascii_case("collect")
                })
                && !next_word(0).is_some_and(|n| {
                    n.eq_ignore_ascii_case("outfile") || n.eq_ignore_ascii_case("dumpfile")
                }) =>
        {
            ClauseKind::Into
        }
        "bulk"
            if shape.into_targets
                && next_word(0).is_some_and(|n| n.eq_ignore_ascii_case("collect"))
                && next_word(1).is_some_and(|n| n.eq_ignore_ascii_case("into")) =>
        {
            ClauseKind::Into
        }
        "where" => ClauseKind::Where,
        "prewhere" if item.is_context_keyword => ClauseKind::Where,
        "group" if next_word(0).is_some_and(|n| n.eq_ignore_ascii_case("by")) => {
            ClauseKind::GroupBy
        }
        "having" => ClauseKind::Having,
        // Snowflake / BigQuery / Databricks `QUALIFY`: a condition on window
        // results, laid out like HAVING. Only when it reads as a clause
        // (see `mark_context_keywords`), never for a column named qualify.
        "qualify" if item.is_context_keyword => ClauseKind::Having,
        "order" if next_word(0).is_some_and(|n| n.eq_ignore_ascii_case("by")) => {
            ClauseKind::OrderBy
        }
        "limit" | "fetch" => ClauseKind::LimitOffset,
        "offset" => {
            if offset_belongs_to_sample_or_limit_by(nodes, i) {
                return None;
            }
            ClauseKind::LimitOffset
        }
        "settings" | "format" if item.is_context_keyword => ClauseKind::Other,
        "with" if only_comments_before => ClauseKind::With,
        "union" | "intersect" | "except" | "minus" => ClauseKind::SetOp,
        "set" if shape.in_update => ClauseKind::UpdateSet,
        // `DEFAULT VALUES` and MySQL's `VALUES(col)` function are not a
        // row list.
        "values"
            if !nodes[..i]
                .iter()
                .rev()
                .find(|n| !n.is_comment())
                .is_some_and(|n| match n {
                    Node::Tok(it) => {
                        it.tok.text == "=" || it.tok.text.eq_ignore_ascii_case("default")
                    }
                    _ => false,
                }) =>
        {
            ClauseKind::Values
        }
        "when" if shape.in_merge => ClauseKind::MergeWhen,
        "using" if shape.in_merge => ClauseKind::Using,
        "on" if shape.in_merge => ClauseKind::On,
        "returning" | "output" => ClauseKind::Returning,
        _ => return None,
    };
    Some(kind)
}

/// True when `nodes[i]` (`OFFSET`) belongs to ClickHouse `SAMPLE k OFFSET m`
/// or `LIMIT n OFFSET m BY ...` rather than starting a top-level `OFFSET`
/// clause.
fn offset_belongs_to_sample_or_limit_by(nodes: &[Node<'_>], i: usize) -> bool {
    let mut back = nodes[..i].iter().rev().filter(|n| !n.is_comment());
    let mut saw_sample_num = false;
    let mut after_sample_or_limit: Option<&str> = None;
    for node in &mut back {
        match node {
            Node::Tok(it)
                if matches!(
                    it.tok.kind,
                    TokenKind::Number(_) | TokenKind::ParamMarker(_)
                ) || (it.tok.kind == TokenKind::Operator && it.tok.text == "/") =>
            {
                saw_sample_num = true;
            }
            Node::Paren { .. } => {
                saw_sample_num = true;
            }
            Node::Tok(it) => {
                after_sample_or_limit = word_text(&it.tok);
                break;
            }
        }
    }
    if saw_sample_num && after_sample_or_limit.is_some_and(|w| w.eq_ignore_ascii_case("sample")) {
        return true;
    }
    if saw_sample_num && after_sample_or_limit.is_some_and(|w| w.eq_ignore_ascii_case("limit")) {
        let mut fwd = nodes[i + 1..].iter().filter(|n| !n.is_comment());
        let mut saw_offset_val = false;
        for node in &mut fwd {
            match node {
                Node::Tok(it)
                    if matches!(
                        it.tok.kind,
                        TokenKind::Number(_) | TokenKind::ParamMarker(_)
                    ) =>
                {
                    saw_offset_val = true;
                }
                Node::Paren { .. } => {
                    saw_offset_val = true;
                }
                Node::Tok(it) => {
                    return saw_offset_val
                        && word_text(&it.tok).is_some_and(|w| w.eq_ignore_ascii_case("by"));
                }
            }
        }
    }
    false
}

pub(super) fn segment_clauses<'a, 'n>(nodes: &'n [Node<'a>]) -> Vec<Clause<'a, 'n>> {
    let first_word = nodes.iter().find_map(|n| match n {
        Node::Tok(i) if !matches!(i.tok.kind, TokenKind::Comment(_)) => word_text(&i.tok),
        _ => None,
    });
    let is_first = |w: &str| first_word.is_some_and(|f| f.eq_ignore_ascii_case(w));
    let shape = BlockShape {
        in_update: is_first("update"),
        in_merge: is_first("merge"),
        in_fetch: is_first("fetch"),
        into_targets: is_first("select") || is_first("with") || is_first("fetch"),
    };

    // CASE…END spans may contain WHEN/ELSE words that must not be treated as
    // clause starts (MERGE) — track case depth.
    let mut case_depth = 0usize;
    let mut seen_non_comment = false;
    let mut boundaries: Vec<(usize, ClauseKind)> = Vec::new();
    for i in 0..nodes.len() {
        let only_comments_before = !seen_non_comment;
        if !nodes[i].is_comment() {
            seen_non_comment = true;
        }
        if nodes[i].is_word("case") {
            case_depth += 1;
            continue;
        }
        if nodes[i].is_word("end") && case_depth > 0 {
            case_depth -= 1;
            continue;
        }
        if case_depth > 0 {
            continue;
        }
        if let Some(kind) = clause_start(nodes, i, shape, only_comments_before) {
            // A directly-preceding comment run belongs to this clause.
            let mut start = i;
            let floor = boundaries.last().map(|&(b, _)| b + 1).unwrap_or(0);
            while start > floor && nodes[start - 1].is_comment() {
                start -= 1;
            }
            if boundaries.last().map(|&(b, _)| b) == Some(start) {
                if let Some(last) = boundaries.last_mut() {
                    last.1 = kind;
                }
            } else {
                boundaries.push((start, kind));
            }
        }
    }
    if boundaries.is_empty() {
        boundaries.push((0, ClauseKind::Other));
    } else if boundaries[0].0 != 0 {
        boundaries.insert(0, (0, ClauseKind::Other));
    }

    let mut clauses = Vec::with_capacity(boundaries.len());
    for (bi, &(start, kind)) in boundaries.iter().enumerate() {
        let end = boundaries
            .get(bi + 1)
            .map(|&(s, _)| s)
            .unwrap_or(nodes.len());
        if start < end {
            clauses.push(Clause {
                kind,
                nodes: &nodes[start..end],
            });
        }
    }
    clauses
}

/// Split top-level comma-separated elements. Returns (element, comma node).
/// A list that ends on a comma (`a int,` while the next column is still
/// being typed) yields a final empty element, so every emitter prints that
/// comma instead of dropping it.
pub(super) fn split_commas<'a, 'n>(
    nodes: &'n [Node<'a>],
) -> Vec<(&'n [Node<'a>], Option<&'n Node<'a>>)> {
    let mut out = Vec::new();
    let mut start = 0usize;
    for (i, n) in nodes.iter().enumerate() {
        if n.is_kind(TokenKind::Comma) {
            out.push((&nodes[start..i], Some(n)));
            start = i + 1;
        }
    }
    out.push((&nodes[start..], None));
    out
}

/// Index just past the END matching the CASE at `start`.
pub(super) fn find_case_end(nodes: &[Node], start: usize) -> usize {
    let mut depth = 0usize;
    for (i, n) in nodes.iter().enumerate().skip(start) {
        if n.is_word("case") {
            depth += 1;
        } else if n.is_word("end") {
            depth = depth.saturating_sub(1);
            if depth == 0 {
                return i + 1;
            }
        }
    }
    nodes.len()
}

const NOT_BARE_ALIAS: &[&str] = &["asc", "desc", "false", "not", "null", "true"];

/// Index of the token starting the alias tail of a select-list element:
/// the `AS`, or a bare trailing identifier directly after an expression.
pub(super) fn find_alias_pos(elem: &[Node]) -> Option<usize> {
    let mut end = elem.len();
    while end > 0 && elem[end - 1].is_comment() {
        end -= 1;
    }
    if end == 0 {
        return None;
    }
    let mut case_depth = 0usize;
    for (i, n) in elem[..end].iter().enumerate() {
        if n.is_word("case") {
            case_depth += 1;
        } else if n.is_word("end") && case_depth > 0 {
            case_depth -= 1;
        } else if case_depth == 0 && n.is_word("as") {
            return Some(i);
        }
    }
    if end >= 2
        && let Node::Tok(last) = &elem[end - 1]
        && matches!(last.tok.kind, TokenKind::Ident(_))
        && !word_in_sorted(NOT_BARE_ALIAS, last.tok.text)
    {
        if let Node::Tok(prev) = &elem[end - 2] {
            if !matches!(
                prev.tok.kind,
                TokenKind::Operator | TokenKind::Dot | TokenKind::Comma
            ) && !is_word(&prev.tok, "as")
            {
                return Some(end - 1);
            }
        } else {
            return Some(end - 1);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn segment_sorted_tables_are_strictly_sorted_and_lowercase() {
        for table in [
            OPERAND_EXPECTED_AFTER,
            CONTINUATION_WORDS,
            NOT_AN_INTO_CLAUSE_AFTER,
            NOT_BARE_ALIAS,
        ] {
            assert!(
                table.windows(2).all(|w| w[0] < w[1]),
                "table not strictly sorted: {:?}",
                table.windows(2).find(|w| w[0] >= w[1])
            );
            assert!(
                table.iter().all(|w| *w == w.to_ascii_lowercase()),
                "table contains non-lowercase entry"
            );
        }
    }
}
