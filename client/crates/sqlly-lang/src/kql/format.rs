//! KQL formatter and the time-range chip's filter writer.
//!
//! [`format_kql`] lays a script out one stage per line with a leading `| `,
//! normalizes spacing around operators and commas, indents pipelines nested
//! in parentheses or braces, puts every statement on its own line and keeps
//! comments, literals and blank lines exactly. It works on the lexer's
//! tokens only and checks its own output re-lexes to the same tokens, so it
//! can move whitespace but never change what the query means; input it
//! cannot lex cleanly is refused rather than guessed at. Formatting is
//! idempotent. A T-SQL query and a management command that share the text
//! with KQL queries are kept byte for byte.
//!
//! [`apply_time_range`] / [`detect_time_range`] insert, replace and read the
//! `where <col> > ago(<span>)` (or `between`) filter right after a
//! statement's source.

use super::directives;
use super::json_path::{Literal, quote_identifier};
use super::lexer::{Token, TokenKind, lex};
use super::pipeline::{Statement, StatementKind, is_management_command, script_at};
use super::queries::query_ranges;
use super::request::is_tsql;
use super::tokens::{Depth, name_at, significant_in};

const INDENT: &str = "    ";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FormatError {
    /// An unterminated string or a character the lexer does not recognize.
    UnrecognizedToken { offset: usize },
    /// Management commands have their own grammar; they are left alone.
    ManagementCommand { offset: usize },
    /// The layout could change what the text does: it would not re-lex to
    /// the same tokens, or the text has a `--`, which starts a comment in
    /// T-SQL. The input is left untouched by refusing.
    WouldChangeMeaning,
}

/// Calls whose parenthesized argument is literal text (`datetime(2024-01-01
/// 10:00)`, `dynamic({...})`): copied byte for byte.
const LITERAL_CALLS: &[&str] = &[
    "datetime", "date", "timespan", "time", "guid", "uuid", "uniqueid", "dynamic", "decimal",
    "real", "double", "long", "int", "bool", "boolean",
];

/// Words that take `name=value` options written without spaces.
const OPTION_WORDS: &[&str] = &[
    "kind",
    "withsource",
    "isfuzzy",
    "bagexpansion",
    "with_itemindex",
    "flags",
    "decodeblocks",
    "bin_legacy",
];

/// Words after which `-` / `+` is a sign, not a binary operator.
const PREFIX_WORDS: &[&str] = &[
    "and",
    "or",
    "not",
    "by",
    "on",
    "in",
    "from",
    "to",
    "step",
    "with",
    "where",
    "filter",
    "print",
    "extend",
    "project",
    "take",
    "limit",
    "top",
    "summarize",
    "between",
    "asc",
    "desc",
    "return",
    "sort",
    "order",
    "range",
    "has",
    "contains",
    "startswith",
    "endswith",
    "has_cs",
    "contains_cs",
    "hasprefix",
    "hassuffix",
    "let",
    "set",
];

const TYPE_NAMES: &[&str] = &[
    "int", "long", "string", "real", "double", "bool", "boolean", "datetime", "date", "timespan",
    "time", "dynamic", "guid", "decimal",
];

const BINARY_OPS: &[&str] = &[
    "==", "!=", "=~", "!~", "<", ">", "<=", ">=", "<>", "/", "%", "..", "=>",
];

/// Operators whose arguments are a graph pattern: `(a)-[e*1..3]->(b)`,
/// `Source --> Target`.
const GRAPH_OPERATORS: &[&str] = &["make-graph", "graph-match", "graph-shortest-paths"];

/// The words that end the pattern.
const AFTER_PATTERN: &[&str] = &["where", "project", "with"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OpStyle {
    Spaced,
    Tight,
    Preserve,
    /// A sign: spaced before as usual, nothing after.
    Prefix,
}

struct Item {
    tok: Token,
    space_before: bool,
    newlines_before: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Sep {
    None,
    Space,
    Newline { count: usize, level: usize },
}

#[inline]
fn word_in_ci(list: &[&str], w: &str) -> bool {
    list.iter().any(|x| w.eq_ignore_ascii_case(x))
}

struct Layout<'a> {
    src: &'a str,
    items: Vec<Item>,
    close_of: Vec<Option<usize>>,
    open_of: Vec<Option<usize>>,
    multiline: Vec<bool>,
    op_style: Vec<Option<OpStyle>>,
    /// Index of the last non-comment item before `k` (precomputed in O(N)).
    prev_sig: Vec<Option<usize>>,
    /// True when any item in `(prev_sig[k] + 1)..=k` had `newlines_before >= 2`.
    blank_since_prev_sig: Vec<bool>,
    /// Index of the first non-comment item at or after `k` (precomputed in O(N)).
    next_sig: Vec<Option<usize>>,
}

impl<'a> Layout<'a> {
    fn kind(&self, k: usize) -> TokenKind {
        self.items[k].tok.kind
    }

    fn text(&self, k: usize) -> &'a str {
        self.items[k].tok.text(self.src)
    }

    fn is_multiline_open(&self, k: usize) -> bool {
        self.multiline[k]
    }

    fn is_multiline_close(&self, k: usize) -> bool {
        self.open_of[k].is_some_and(|o| self.multiline[o])
    }

    fn is_operand(&self, k: usize) -> bool {
        match self.kind(k) {
            TokenKind::Number
            | TokenKind::String
            | TokenKind::RParen
            | TokenKind::RBracket
            | TokenKind::RBrace => true,
            TokenKind::Ident => !word_in_ci(PREFIX_WORDS, self.text(k)),
            _ => false,
        }
    }

    fn compute_op_style(&self, k: usize) -> OpStyle {
        let text = self.text(k);
        let prev = k.checked_sub(1);
        match text {
            // `name:type` is tight; other colons (`step s: cond`) keep their spacing.
            ":" => {
                let typed = self.items.get(k + 1).is_some_and(|n| {
                    n.tok.kind == TokenKind::Ident && word_in_ci(TYPE_NAMES, n.tok.text(self.src))
                });
                if typed {
                    OpStyle::Tight
                } else {
                    OpStyle::Preserve
                }
            }
            "*" => OpStyle::Preserve,
            "-" | "+" => {
                // `word-word` written with no space on either side is left
                // as written: it may be a hyphenated name the lexer does not
                // know, and spacing it would change what it means.
                let glued = text == "-"
                    && !self.items[k].space_before
                    && self.items[k].newlines_before == 0
                    && prev.is_some_and(|p| self.kind(p) == TokenKind::Ident)
                    && self.items.get(k + 1).is_some_and(|n| {
                        n.tok.kind == TokenKind::Ident && !n.space_before && n.newlines_before == 0
                    });
                if prev.is_some_and(|p| self.is_operand(p)) {
                    OpStyle::Spaced
                } else if glued {
                    OpStyle::Tight
                } else {
                    OpStyle::Prefix
                }
            }
            "=" => {
                let option = prev.is_some_and(|p| {
                    self.kind(p) == TokenKind::Ident
                        && (word_in_ci(OPTION_WORDS, self.text(p))
                            || (p >= 2
                                && self.kind(p - 1) == TokenKind::Dot
                                && self.text(p - 2).eq_ignore_ascii_case("hint")))
                });
                if option {
                    OpStyle::Tight
                } else {
                    OpStyle::Spaced
                }
            }
            _ if BINARY_OPS.contains(&text) => OpStyle::Spaced,
            // Negated word operators (`!has`, `!in~`, …).
            _ if text.len() > 2 && text.starts_with('!') => OpStyle::Spaced,
            _ => OpStyle::Preserve,
        }
    }

    /// Keeps the arrows of the graph pattern behind the operator at `k` as
    /// written: to the lexer `-->` is three tokens, to the service it is one.
    fn keep_arrows(&mut self, k: usize) {
        let mut depth = 0i32;
        for i in k + 1..self.items.len() {
            match self.kind(i) {
                TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => depth += 1,
                TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => {
                    depth -= 1;
                    if depth < 0 {
                        return;
                    }
                }
                TokenKind::Pipe | TokenKind::Semicolon if depth == 0 => return,
                TokenKind::Ident if depth == 0 && word_in_ci(AFTER_PATTERN, self.text(i)) => {
                    return;
                }
                TokenKind::Op => self.op_style[i] = Some(OpStyle::Preserve),
                _ => {}
            }
        }
    }

    /// Whether a `--` stands outside a graph pattern. Spaces between the two
    /// would turn what T-SQL reads as a comment into code.
    fn has_double_minus(&self) -> bool {
        (1..self.items.len()).any(|k| {
            let minus = |i: usize| {
                self.kind(i) == TokenKind::Op
                    && self.text(i) == "-"
                    && self.op_style[i] != Some(OpStyle::Preserve)
            };
            minus(k - 1) && minus(k) && self.items[k - 1].tok.end == self.items[k].tok.start
        })
    }

    /// Mid-stage line (after a comment): indent one more level. O(1).
    fn continuation(&self, k: usize) -> bool {
        let Some(p) = self.prev_sig[k] else {
            return false;
        };
        if self.blank_since_prev_sig[k] {
            return false;
        }
        if self.kind(p) == TokenKind::Semicolon || self.is_multiline_open(p) {
            return false;
        }
        match self.next_sig[k] {
            None => false,
            Some(n) => self.kind(n) != TokenKind::Pipe && !self.is_multiline_close(n),
        }
    }

    fn line_level(&self, k: usize, level: usize) -> usize {
        if self.is_multiline_close(k) {
            level.saturating_sub(1)
        } else if self.kind(k) == TokenKind::Pipe {
            level
        } else if self.continuation(k) {
            level + 1
        } else {
            level
        }
    }

    fn inline(&self, p: usize, k: usize) -> Sep {
        use TokenKind as K;
        let (pk, nk) = (self.kind(p), self.kind(k));
        let orig = if self.items[k].space_before {
            Sep::Space
        } else {
            Sep::None
        };
        match (pk, nk) {
            (K::LParen | K::LBracket, _) => return Sep::None,
            (K::LBrace, K::RBrace) => return Sep::None,
            (K::LBrace, _) => return Sep::Space,
            (_, K::RParen | K::RBracket) => return Sep::None,
            (_, K::RBrace) => return Sep::Space,
            (_, K::Comma | K::Semicolon) => return Sep::None,
            (K::Comma | K::Pipe, _) => return Sep::Space,
            (K::Dot, _) | (_, K::Dot) => return Sep::None,
            _ => {}
        }
        if pk == K::Op {
            match self.op_style[p] {
                Some(OpStyle::Spaced) => return Sep::Space,
                Some(OpStyle::Tight | OpStyle::Prefix) => return Sep::None,
                _ => {}
            }
        }
        if nk == K::Op {
            match self.op_style[k] {
                Some(OpStyle::Spaced | OpStyle::Prefix) => return Sep::Space,
                Some(OpStyle::Tight) => return Sep::None,
                _ => {}
            }
        }
        orig
    }

    fn sep(&self, k: usize, level: usize) -> Sep {
        let item = &self.items[k];
        let nl = item.newlines_before;
        let p = k - 1;
        let lines = |min_one: bool| if nl >= 2 { nl } else { usize::from(min_one) };
        let nk = self.kind(k);
        if self.kind(p) == TokenKind::Comment {
            return Sep::Newline {
                count: nl.max(1),
                level: self.line_level(k, level),
            };
        }
        if nk == TokenKind::Comment {
            return if nl == 0 {
                Sep::Space
            } else {
                Sep::Newline {
                    count: nl,
                    level: self.line_level(k, level),
                }
            };
        }
        if nk == TokenKind::Pipe
            || self.kind(p) == TokenKind::Semicolon
            || self.is_multiline_open(p)
            || self.is_multiline_close(k)
        {
            return Sep::Newline {
                count: lines(true),
                level: self.line_level(k, level),
            };
        }
        if nl >= 2 {
            return Sep::Newline { count: nl, level };
        }
        self.inline(p, k)
    }
}

/// Byte offset of the first `;`-separated statement whose head is a
/// management command (`.show`, `.create`, …), without allocating a parsed
/// [`super::pipeline::Script`]. Matches `pipeline::head_is_command` exactly.
fn first_management_command_offset(tokens: &[Token]) -> Option<usize> {
    let mut depth = Depth::default();
    let mut stmt_begin = 0usize;
    let check_stmt = |slice: &[Token]| -> Option<usize> {
        let mut sig = slice.iter().filter(|t| !t.kind.is_trivia());
        let first = sig.next()?;
        let mut stray = false;
        let mut cur = Some(first);
        while let Some(tok) = cur {
            match tok.kind {
                TokenKind::Dot => {
                    if !stray || sig.next().is_some_and(|t| t.kind == TokenKind::Ident) {
                        return Some(first.start);
                    }
                    return None;
                }
                TokenKind::Op | TokenKind::Unknown => stray = true,
                _ => return None,
            }
            cur = sig.next();
        }
        None
    };
    for (i, tok) in tokens.iter().enumerate() {
        if depth.step(tok.kind) {
            continue;
        }
        if tok.kind == TokenKind::Semicolon && depth.is_top() {
            if let Some(offset) = check_stmt(&tokens[stmt_begin..i]) {
                return Some(offset);
            }
            stmt_begin = i + 1;
        }
    }
    check_stmt(&tokens[stmt_begin..])
}

/// Formats a KQL script. See the module docs for the layout.
pub fn format_kql(src: &str) -> Result<String, FormatError> {
    let eol = if src.contains("\r\n") { "\r\n" } else { "\n" };
    let ranges = query_ranges(src);
    let kept: Vec<(usize, usize)> = ranges
        .iter()
        .copied()
        .filter(|&(start, end)| {
            let query = &src[start..end];
            is_tsql(query) || is_management_command(query)
        })
        .collect();
    let only_commands = kept.len() == ranges.len()
        && kept
            .iter()
            .all(|&(start, end)| is_management_command(&src[start..end]));
    if kept.is_empty() || only_commands {
        return format_text(src, eol);
    }
    // Only the text between those queries is laid out; the white space next
    // to them stays, so they end where they ended before.
    let mut out = String::with_capacity(src.len() + src.len() / 4);
    let mut at = 0;
    for &(start, end) in &kept {
        format_between(src, at, start, eol, &mut out)?;
        out.push_str(&src[start..end]);
        at = end;
    }
    format_between(src, at, src.len(), eol, &mut out)?;
    Ok(out)
}

/// Appends `src[start..end]` to `out`, formatted but for the white space
/// around it.
fn format_between(
    src: &str,
    start: usize,
    end: usize,
    eol: &str,
    out: &mut String,
) -> Result<(), FormatError> {
    let text = &src[start..end];
    let body = text.trim();
    if body.is_empty() {
        out.push_str(text);
        return Ok(());
    }
    let lead = text.len() - text.trim_start().len();
    let base = start + lead;
    let formatted = format_text(body, eol).map_err(|error| match error {
        FormatError::UnrecognizedToken { offset } => FormatError::UnrecognizedToken {
            offset: base + offset,
        },
        FormatError::ManagementCommand { offset } => FormatError::ManagementCommand {
            offset: base + offset,
        },
        FormatError::WouldChangeMeaning => FormatError::WouldChangeMeaning,
    })?;
    out.push_str(&text[..lead]);
    out.push_str(&formatted);
    out.push_str(&text[lead + body.len()..]);
    Ok(())
}

/// [`format_kql`] of `text[range]`, a selection. The rest of the text says
/// what the selection is: a piece of a T-SQL query or of the rows of an
/// ingest command cannot be told from KQL on its own, so it is refused.
pub fn format_kql_part(text: &str, range: std::ops::Range<usize>) -> Result<String, FormatError> {
    for (start, end) in query_ranges(text) {
        let query = &text[start..end];
        let touches = range.start < end && start < range.end;
        let whole = text[start..range.start.clamp(start, end)].trim().is_empty()
            && text[range.end.clamp(start, end)..end].trim().is_empty();
        if !touches || whole {
            continue;
        }
        if is_tsql(query) {
            return Err(FormatError::WouldChangeMeaning);
        }
        if is_management_command(query) && query.to_ascii_lowercase().contains(".ingest") {
            return Err(FormatError::ManagementCommand { offset: 0 });
        }
    }
    format_kql(&text[range])
}

fn format_text(src: &str, eol: &str) -> Result<String, FormatError> {
    // One lex, of the text as KQL reads it: a `-- sqlly` directive line is a
    // comment token (its own text is still emitted as written).
    let normalized = directives::normalize(src);
    let tokens = lex(&normalized);
    if let Some(t) = tokens.iter().find(|t| t.kind == TokenKind::Unknown) {
        return Err(FormatError::UnrecognizedToken { offset: t.start });
    }
    if let Some(offset) = first_management_command_offset(&tokens) {
        return Err(FormatError::ManagementCommand { offset });
    }
    let mut items = Vec::with_capacity(tokens.len() / 2 + 1);
    let (mut space, mut newlines) = (false, 0usize);
    for t in tokens {
        if t.kind == TokenKind::Whitespace {
            space = true;
            newlines += t.text(src).bytes().filter(|&b| b == b'\n').count();
            continue;
        }
        items.push(Item {
            tok: t,
            space_before: space,
            newlines_before: newlines,
        });
        space = false;
        newlines = 0;
    }
    let n = items.len();
    let mut prev_sig = vec![None; n];
    let mut blank_since_prev_sig = vec![false; n];
    let mut last_sig: Option<usize> = None;
    let mut blank_since = false;
    for k in 0..n {
        if items[k].newlines_before >= 2 {
            blank_since = true;
        }
        prev_sig[k] = last_sig;
        blank_since_prev_sig[k] = blank_since;
        if items[k].tok.kind != TokenKind::Comment {
            last_sig = Some(k);
            blank_since = false;
        }
    }
    let mut next_sig = vec![None; n];
    let mut upcoming: Option<usize> = None;
    for k in (0..n).rev() {
        if items[k].tok.kind != TokenKind::Comment {
            upcoming = Some(k);
        }
        next_sig[k] = upcoming;
    }

    let mut layout = Layout {
        src,
        items,
        close_of: vec![None; n],
        open_of: vec![None; n],
        multiline: vec![false; n],
        op_style: vec![None; n],
        prev_sig,
        blank_since_prev_sig,
        next_sig,
    };
    let mut stack: Vec<usize> = Vec::new();
    for k in 0..n {
        match layout.kind(k) {
            TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => stack.push(k),
            TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => {
                if let Some(o) = stack.pop() {
                    layout.close_of[o] = Some(k);
                    layout.open_of[k] = Some(o);
                }
            }
            TokenKind::Pipe | TokenKind::Semicolon => {
                if let Some(&o) = stack.last() {
                    layout.multiline[o] = true;
                }
            }
            TokenKind::Op => layout.op_style[k] = Some(layout.compute_op_style(k)),
            _ => {}
        }
    }
    for k in 0..n {
        if layout.kind(k) == TokenKind::Ident
            && word_in_ci(GRAPH_OPERATORS, layout.text(k))
            && layout.prev_sig[k].is_some_and(|p| layout.kind(p) == TokenKind::Pipe)
        {
            layout.keep_arrows(k);
        }
    }
    if layout.has_double_minus() {
        return Err(FormatError::WouldChangeMeaning);
    }
    // Literal calls are copied whole and never laid out.
    let mut literal_until = vec![None; n];
    for k in 0..n.saturating_sub(1) {
        if layout.kind(k) == TokenKind::Ident
            && layout.kind(k + 1) == TokenKind::LParen
            && word_in_ci(LITERAL_CALLS, layout.text(k))
            && let Some(close) = layout.close_of[k + 1]
        {
            literal_until[k + 1] = Some(close);
            for i in k + 1..=close {
                layout.multiline[i] = false;
            }
        }
    }

    let mut out = String::with_capacity(src.len() + src.len() / 4);
    let mut level = 0usize;
    let mut k = 0;
    while k < n {
        if k > 0 {
            match layout.sep(k, level) {
                Sep::None => {}
                Sep::Space => out.push(' '),
                Sep::Newline { count, level } => {
                    while out.ends_with(' ') {
                        out.pop();
                    }
                    for _ in 0..count {
                        out.push_str(eol);
                    }
                    for _ in 0..level {
                        out.push_str(INDENT);
                    }
                }
            }
        }
        if let Some(close) = literal_until[k] {
            out.push_str(&src[layout.items[k].tok.start..layout.items[close].tok.end]);
            k = close + 1;
            continue;
        }
        let text = layout.text(k);
        if layout.kind(k) == TokenKind::Comment {
            // Trailing blanks of a comment are not content.
            out.push_str(text.trim_end());
        } else {
            out.push_str(text);
        }
        if layout.is_multiline_open(k) {
            level += 1;
        } else if layout.is_multiline_close(k) {
            level = level.saturating_sub(1);
        }
        k += 1;
    }
    while out.ends_with([' ', '\t']) {
        out.pop();
    }
    if !out.is_empty() && src.ends_with('\n') {
        out.push_str(eol);
    }
    let out_tokens = lex(&directives::normalize(&out));
    let before_iter = layout
        .items
        .iter()
        .map(|it| significant_entry(src, &it.tok));
    let after_iter = significant_iter(&out, &out_tokens);
    if !before_iter.eq(after_iter) {
        return Err(FormatError::WouldChangeMeaning);
    }
    Ok(out)
}

#[inline]
fn significant_entry<'a>(s: &'a str, t: &Token) -> (TokenKind, &'a str) {
    let text = t.text(s);
    let text = if t.kind == TokenKind::Comment {
        text.trim_end()
    } else {
        text
    };
    (t.kind, text)
}

/// Zero-alloc streaming iterator of non-whitespace `(kind, text)` pairs
/// (comments without trailing whitespace): what formatting must keep.
fn significant_iter<'a, 't>(
    s: &'a str,
    tokens: &'t [Token],
) -> impl Iterator<Item = (TokenKind, &'a str)> + 't
where
    'a: 't,
{
    tokens
        .iter()
        .filter(|t| t.kind != TokenKind::Whitespace)
        .map(move |t| significant_entry(s, t))
}

#[cfg(test)]
fn same_tokens(a: &str, b: &str) -> bool {
    let ta = lex(&directives::normalize(a));
    let tb = lex(&directives::normalize(b));
    significant_iter(a, &ta).eq(significant_iter(b, &tb))
}

// ---------------------------------------------------------------------------
// Time range chip
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TimeRange {
    Last15Minutes,
    LastHour,
    Last24Hours,
    Last7Days,
    Last30Days,
    /// Inclusive ISO-8601 bounds, written with `between(datetime(a) .. datetime(b))`.
    Custom {
        from: String,
        to: String,
    },
}

impl TimeRange {
    /// The `ago()` span this writes, for the presets.
    pub fn span(&self) -> Option<&'static str> {
        Some(match self {
            TimeRange::Last15Minutes => "15m",
            TimeRange::LastHour => "1h",
            TimeRange::Last24Hours => "24h",
            TimeRange::Last7Days => "7d",
            TimeRange::Last30Days => "30d",
            TimeRange::Custom { .. } => return None,
        })
    }

    fn from_seconds(secs: u64) -> Option<TimeRange> {
        Some(match secs {
            900 => TimeRange::Last15Minutes,
            3_600 => TimeRange::LastHour,
            86_400 => TimeRange::Last24Hours,
            604_800 => TimeRange::Last7Days,
            2_592_000 => TimeRange::Last30Days,
            _ => return None,
        })
    }

    /// The stage text (without its `|`) that writes this range on `column`.
    pub fn filter(&self, column: &str) -> String {
        let col = quote_identifier(column);
        match self {
            TimeRange::Custom { from, to } => format!(
                "where {col} between ({} .. {})",
                Literal::DateTime(from.clone()).to_kql(),
                Literal::DateTime(to.clone()).to_kql()
            ),
            preset => format!("where {col} > ago({})", preset.span().unwrap_or("1h")),
        }
    }
}

/// Seconds in a plain timespan literal (`15m`, `1h`, `1d`, `90s`, `2days`).
fn timespan_seconds(text: &str) -> Option<u64> {
    let digits = text.find(|c: char| !c.is_ascii_digit())?;
    let n: u64 = text[..digits].parse().ok()?;
    let suffix = &text[digits..];
    let unit = if suffix.eq_ignore_ascii_case("s")
        || suffix.eq_ignore_ascii_case("second")
        || suffix.eq_ignore_ascii_case("seconds")
    {
        1
    } else if suffix.eq_ignore_ascii_case("m")
        || suffix.eq_ignore_ascii_case("minute")
        || suffix.eq_ignore_ascii_case("minutes")
    {
        60
    } else if suffix.eq_ignore_ascii_case("h")
        || suffix.eq_ignore_ascii_case("hour")
        || suffix.eq_ignore_ascii_case("hours")
    {
        3_600
    } else if suffix.eq_ignore_ascii_case("d")
        || suffix.eq_ignore_ascii_case("day")
        || suffix.eq_ignore_ascii_case("days")
    {
        86_400
    } else {
        return None;
    };
    n.checked_mul(unit)
}

/// The recognized time filter of stage 1: its column and range.
fn recognize(src: &str, toks: &[Token]) -> Option<(String, TimeRange)> {
    let is_word = |i: usize, w: &str| {
        toks.get(i)
            .is_some_and(|t| t.kind == TokenKind::Ident && t.text(src) == w)
    };
    let kind = |i: usize| toks.get(i).map(|t| t.kind);
    if !(is_word(0, "where") || is_word(0, "filter")) {
        return None;
    }
    let (column, i) = name_at(src, toks, 1)?;
    let op = toks.get(i)?;
    if op.kind == TokenKind::Op && matches!(op.text(src), ">" | ">=") {
        // ago(span) or now() - span
        let span_at = if is_word(i + 1, "ago")
            && kind(i + 2) == Some(TokenKind::LParen)
            && kind(i + 4) == Some(TokenKind::RParen)
        {
            (i + 3, i + 5)
        } else if is_word(i + 1, "now")
            && kind(i + 2) == Some(TokenKind::LParen)
            && kind(i + 3) == Some(TokenKind::RParen)
            && toks
                .get(i + 4)
                .is_some_and(|t| t.kind == TokenKind::Op && t.text(src) == "-")
        {
            (i + 5, i + 6)
        } else {
            return None;
        };
        let (at, end) = span_at;
        if end != toks.len() || kind(at) != Some(TokenKind::Number) {
            return None;
        }
        let range = TimeRange::from_seconds(timespan_seconds(toks[at].text(src))?)?;
        return Some((column, range));
    }
    if is_word(i, "between") && kind(i + 1) == Some(TokenKind::LParen) {
        let bound = |j: usize| -> Option<(String, usize)> {
            if !is_word(j, "datetime") || kind(j + 1) != Some(TokenKind::LParen) {
                return None;
            }
            let close = (j + 2..toks.len()).find(|&c| toks[c].kind == TokenKind::RParen)?;
            let inner = src.get(toks[j + 1].end..toks[close].start)?.trim();
            if inner.is_empty() {
                return None;
            }
            Some((inner.to_string(), close + 1))
        };
        let (from, next) = bound(i + 2)?;
        if !toks
            .get(next)
            .is_some_and(|t| t.kind == TokenKind::Op && t.text(src) == "..")
        {
            return None;
        }
        let (to, next) = bound(next + 1)?;
        if kind(next) != Some(TokenKind::RParen) || next + 1 != toks.len() {
            return None;
        }
        return Some((column, TimeRange::Custom { from, to }));
    }
    None
}

/// The tabular statement around `offset`, in the query Run would take there.
fn tabular(src: &str, offset: usize) -> Option<Statement> {
    script_at(src, offset).statements.into_iter().find(|s| {
        s.start <= offset
            && offset <= s.end
            && s.kind == StatementKind::Tabular
            && !s.stages.is_empty()
    })
}

/// The time range of the statement around `offset`, when stage 1 is a filter
/// the chip writes: `where col > ago(span)` with a preset span (`1d` reads as
/// 24 hours), `> now() - span`, `>=`, or `between (datetime(a) ..
/// datetime(b))`.
pub fn detect_time_range(src: &str, offset: usize) -> Option<(String, TimeRange)> {
    statement_time_range(src, &tabular(src, offset)?)
}

/// [`detect_time_range`] of a statement that is already parsed.
pub fn statement_time_range(src: &str, st: &Statement) -> Option<(String, TimeRange)> {
    let stage = st.stages.get(1)?;
    recognize(src, &significant_in(src, stage.start, stage.end))
}

/// Writes `range` on `column` into the statement around `offset`: replaces a
/// filter [`detect_time_range`] recognizes in stage 1, else inserts a new
/// stage right after the source. An unrecognized filter is never removed.
/// Returns the script unchanged when there is no tabular expression.
pub fn apply_time_range(src: &str, offset: usize, column: &str, range: TimeRange) -> String {
    let Some(st) = tabular(src, offset) else {
        return src.to_string();
    };
    let filter = range.filter(column);
    if let Some(stage) = st.stages.get(1)
        && recognize(src, &significant_in(src, stage.start, stage.end)).is_some()
    {
        let mut out = src.to_string();
        out.replace_range(stage.start..stage.end, &filter);
        return out;
    }
    let source = &st.stages[0];
    let multiline =
        src[source.end..st.end].contains('\n') || src[st.start..source.end].contains('\n');
    let insert = if multiline {
        let eol = if src.contains("\r\n") { "\r\n" } else { "\n" };
        format!("{eol}| {filter}")
    } else {
        format!(" | {filter}")
    };
    let mut out = src.to_string();
    out.insert_str(source.end, &insert);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// (input, formatted)
    const CORPUS: &[(&str, &str)] = &[
        // 1. spec example on one line
        (
            "Events | where Timestamp > ago(7d) | where Severity == \"Error\" | summarize count() by Service | top 10 by count_",
            "Events\n| where Timestamp > ago(7d)\n| where Severity == \"Error\"\n| summarize count() by Service\n| top 10 by count_",
        ),
        // 2. operator spacing
        ("T|where a==1 and b!=2", "T\n| where a == 1 and b != 2"),
        // 3. commas
        ("T | project a,b ,  c", "T\n| project a, b, c"),
        // 4. extra spaces collapse
        ("T   |   take    10", "T\n| take 10"),
        // 5. extend with arithmetic and unary minus
        (
            "T | extend x=a+b*2, y = -1, z=a-b",
            "T\n| extend x = a + b*2, y = -1, z = a - b",
        ),
        // 6. kind= stays tight, hints too
        (
            "A | join kind = inner hint.strategy = shuffle (B) on k",
            "A\n| join kind=inner hint.strategy=shuffle (B) on k",
        ),
        // 7. nested pipeline in join
        (
            "A | join kind=leftouter (B | where x == 1 | project k) on k | take 5",
            "A\n| join kind=leftouter (\n    B\n    | where x == 1\n    | project k\n) on k\n| take 5",
        ),
        // 8. nested joins
        (
            "A | join (B | join (C | where c > 1) on c) on b",
            "A\n| join (\n    B\n    | join (\n        C\n        | where c > 1\n    ) on c\n) on b",
        ),
        // 9. let statements on their own lines
        (
            "let a = 5; let b = 'x'; T | where n > a",
            "let a = 5;\nlet b = 'x';\nT\n| where n > a",
        ),
        // 10. let function with tabular body
        (
            "let f = (n:int) { T | take n }; f(3)",
            "let f = (n:int) {\n    T\n    | take n\n};\nf(3)",
        ),
        // 11. let function with scalar body
        ("let f = (x: long) {x*2};", "let f = (x:long) { x*2 };"),
        // 12. trailing comments stay on their line
        (
            "T // source\n| where a == 1 // filter\n| take 1",
            "T // source\n| where a == 1 // filter\n| take 1",
        ),
        // 13. own-line comment between stages
        (
            "T\n// keep errors\n| where e",
            "T\n// keep errors\n| where e",
        ),
        // 14. comment mid-stage continues with indent
        (
            "T | summarize c = count(), // total\n  d = dcount(u) by k",
            "T\n| summarize c = count(), // total\n    d = dcount(u) by k",
        ),
        // 15. strings are untouched, including pipes and spaces
        (
            "T | where s == 'a | b  c' and t == \"x;y\"",
            "T\n| where s == 'a | b  c' and t == \"x;y\"",
        ),
        // 16. verbatim strings
        (
            "T | where p == @'C:\\  dir' | where q==@\"a\"\"b\"",
            "T\n| where p == @'C:\\  dir'\n| where q == @\"a\"\"b\"",
        ),
        // 17. multi-line ``` string kept byte-identical
        (
            "print s = ```line 1\n   | line 2\n```",
            "print s = ```line 1\n   | line 2\n```",
        ),
        // 18. obfuscated strings
        ("T | where k == h'secret'", "T\n| where k == h'secret'"),
        // 19. datetime literal content untouched
        (
            "T | where t > datetime(2024-01-01 10:00) and t < datetime( 2024-02-01 )",
            "T\n| where t > datetime(2024-01-01 10:00) and t < datetime( 2024-02-01 )",
        ),
        // 20. dynamic literal untouched
        (
            "print d = dynamic({\"a\":1,  \"b\":[1,2]})",
            "print d = dynamic({\"a\":1,  \"b\":[1,2]})",
        ),
        // 21. blank lines between statements preserved
        ("let a = 1;\n\n\nT | take a", "let a = 1;\n\n\nT\n| take a"),
        // 22. blank line between query blocks preserved
        ("T | take 1\n\nU | take 2", "T\n| take 1\n\nU\n| take 2"),
        // 23. wildcards keep their spacing
        ("T | project-away col* , x_*", "T\n| project-away col*, x_*"),
        // 24. count(*) and arg_max(x, *)
        (
            "T | summarize count(*), arg_max(ts,*) by k",
            "T\n| summarize count(*), arg_max(ts, *) by k",
        ),
        // 25. between range
        (
            "T | where x between(1..10)",
            "T\n| where x between(1 .. 10)",
        ),
        // 26. in lists keep the space after in
        ("T | where s in ('a','b')", "T\n| where s in ('a', 'b')"),
        // 27. negated word operators
        (
            "T | where s !has 'x' and t !in ('a')",
            "T\n| where s !has 'x' and t !in ('a')",
        ),
        // 28. =~ and !~
        (
            "T|where a=~'x' or b!~'y'",
            "T\n| where a =~ 'x' or b !~ 'y'",
        ),
        // 29. cross-cluster dots tight
        (
            "cluster( 'c' ).database('d').T | take 1",
            "cluster('c').database('d').T\n| take 1",
        ),
        // 30. $left/$right
        (
            "A | join B on $left.a==$right.b",
            "A\n| join B on $left.a == $right.b",
        ),
        // 31. union with nested pipes
        (
            "union (T | take 1), (U | take 2)",
            "union (\n    T\n    | take 1\n), (\n    U\n    | take 2\n)",
        ),
        // 32. range with negative start
        ("range i from -5 to 5 step 1", "range i from -5 to 5 step 1"),
        // 33. datatable
        (
            "datatable(a:int,b:string)[1,'x',2,'y']",
            "datatable(a:int, b:string)[1, 'x', 2, 'y']",
        ),
        // 34. render with properties
        (
            "T | summarize c=count() by bin(ts,1h) | render timechart with (title='x')",
            "T\n| summarize c = count() by bin(ts, 1h)\n| render timechart with (title = 'x')",
        ),
        // 35. multi-line stage joins into one line
        (
            "T\n| summarize\n    c = count()\n    by k",
            "T\n| summarize c = count() by k",
        ),
        // 36. set statements
        (
            "set notruncation;\nT | take 1",
            "set notruncation;\nT\n| take 1",
        ),
        // 37. comment-only script
        ("// nothing here", "// nothing here"),
        // 38. leading comment then statement
        ("// header\nT | take 1", "// header\nT\n| take 1"),
        (
            "// sqlly timespan: P1D\n// sqlly endpoint: search\nT | take 1",
            "// sqlly timespan: P1D\n// sqlly endpoint: search\nT\n| take 1",
        ),
        // 39. comment after semicolon
        (
            "let a = 1; // one\nT | take a",
            "let a = 1; // one\nT\n| take a",
        ),
        // 40. materialize in let
        (
            "let m = materialize(T | summarize c = count() by k); m | take 1",
            "let m = materialize(\n    T\n    | summarize c = count() by k\n);\nm\n| take 1",
        ),
        // 41. toscalar nested pipe in an expression
        (
            "T | extend total = toscalar(T | count)",
            "T\n| extend total = toscalar(\n    T\n    | count\n)",
        ),
        // 42. mv-expand and project-rename
        (
            "T | mv-expand d.items | project-rename new=old",
            "T\n| mv-expand d.items\n| project-rename new = old",
        ),
        // 43. parse with kind and flags
        (
            "T | parse kind = regex flags = Ui s with 'a' x:string",
            "T\n| parse kind=regex flags=Ui s with 'a' x:string",
        ),
        // 44. bracketed names
        (
            "T | project ['my col'] , d['k']",
            "T\n| project ['my col'], d['k']",
        ),
        // 45. timespans and arithmetic
        (
            "T | where ts > now()-1h and d < 2d*3",
            "T\n| where ts > now() - 1h and d < 2d*3",
        ),
        // 46. lambda arrow
        (
            "T | scan with (step s: x>1 => c=1;)",
            "T\n| scan with (\n    step s: x > 1 => c = 1;\n)",
        ),
        // 47. pipe inside a comment does not split
        ("T | take 1 // a | b", "T\n| take 1 // a | b"),
        // 48. trailing semicolon
        ("T | take 1;", "T\n| take 1;"),
        // 49. comment inside nested group
        (
            "A | join (B // right side\n | where x) on k",
            "A\n| join (\n    B // right side\n    | where x\n) on k",
        ),
        // 50. trailing whitespace inside a comment is dropped
        (
            "T // note   
| take 1",
            "T // note
| take 1",
        ),
        // 51. empty input
        ("", ""),
    ];

    #[test]
    fn corpus_formats_as_expected_and_is_idempotent() {
        assert!(CORPUS.len() >= 40);
        for (i, (input, expected)) in CORPUS.iter().enumerate() {
            let got = format_kql(input).unwrap_or_else(|e| panic!("case {}: {e:?}", i + 1));
            assert_eq!(&got, expected, "case {}", i + 1);
            let again = format_kql(&got).unwrap();
            assert_eq!(again, got, "case {} is not idempotent", i + 1);
        }
    }

    #[test]
    fn trailing_newline_and_crlf() {
        assert_eq!(format_kql("T | take 1\n").unwrap(), "T\n| take 1\n");
        let crlf = "let a = 1;\r\n\r\nT | where x == 'a' // c\r\n| take a\r\n";
        let got = format_kql(crlf).unwrap();
        assert_eq!(
            got,
            "let a = 1;\r\n\r\nT\r\n| where x == 'a' // c\r\n| take a\r\n"
        );
        assert_eq!(format_kql(&got).unwrap(), got);
    }

    #[test]
    fn refuses_rather_than_guessing() {
        assert_eq!(
            format_kql("T | where s == 'open"),
            Err(FormatError::UnrecognizedToken { offset: 15 })
        );
        assert!(matches!(
            format_kql("T | where x → 1"),
            Err(FormatError::UnrecognizedToken { .. })
        ));
        assert_eq!(
            format_kql(".show tables"),
            Err(FormatError::ManagementCommand { offset: 0 })
        );
        assert!(matches!(
            format_kql("T | take 1;\n.drop table T"),
            Err(FormatError::ManagementCommand { .. })
        ));
    }

    #[test]
    fn every_token_survives_the_corpus_slices() {
        // Formatting any prefix of the corpus either refuses or keeps tokens.
        for (input, _) in CORPUS {
            for end in (0..=input.len()).filter(|&e| input.is_char_boundary(e)) {
                let part = &input[..end];
                if let Ok(out) = format_kql(part) {
                    assert!(same_tokens(part, &out), "{part:?}");
                    assert_eq!(format_kql(&out).unwrap(), out, "{part:?}");
                }
            }
        }
    }

    const Q: &str = "Events\n| where Severity == 'Error'\n| take 10";

    #[test]
    fn time_range_insert() {
        let out = apply_time_range(Q, 0, "Timestamp", TimeRange::LastHour);
        assert_eq!(
            out,
            "Events\n| where Timestamp > ago(1h)\n| where Severity == 'Error'\n| take 10"
        );
        assert_eq!(
            detect_time_range(&out, 0),
            Some(("Timestamp".into(), TimeRange::LastHour))
        );
        // Single-line statements stay on one line.
        let out = apply_time_range("T | take 1", 0, "Time Generated", TimeRange::Last7Days);
        assert_eq!(out, "T | where ['Time Generated'] > ago(7d) | take 1");
        let out = apply_time_range("T", 0, "ts", TimeRange::Last15Minutes);
        assert_eq!(out, "T | where ts > ago(15m)");
        // Into the second statement, after the prelude.
        let src = "let x = 1;\nT\n| take x";
        let out = apply_time_range(src, 11, "ts", TimeRange::Last30Days);
        assert_eq!(out, "let x = 1;\nT\n| where ts > ago(30d)\n| take x");
        // The query after a blank line, not the first one of the text.
        let src = "A | take 1\n\nB | take 2\n\n--\nselect a from C";
        assert_eq!(
            apply_time_range(src, 12, "ts", TimeRange::LastHour),
            "A | take 1\n\nB | where ts > ago(1h) | take 2\n\n--\nselect a from C"
        );
        assert_eq!(
            apply_time_range(src, src.len(), "ts", TimeRange::LastHour),
            src
        );
        // A let and a place outside the text are left alone.
        let src = "let x = 1;\nT\n| take x";
        assert_eq!(apply_time_range(src, 0, "ts", TimeRange::LastHour), src);
        assert_eq!(apply_time_range(src, 99, "ts", TimeRange::LastHour), src);
    }

    #[test]
    fn time_range_replace_and_custom() {
        let src = "Events\n| where Timestamp > ago(1h)\n| take 10";
        let out = apply_time_range(src, 0, "Timestamp", TimeRange::Last24Hours);
        assert_eq!(out, "Events\n| where Timestamp > ago(24h)\n| take 10");
        let custom = TimeRange::Custom {
            from: "2026-01-01T00:00:00Z".into(),
            to: "2026-01-02T00:00:00Z".into(),
        };
        let out = apply_time_range(&out, 0, "Timestamp", custom.clone());
        assert_eq!(
            out,
            "Events\n| where Timestamp between (datetime(2026-01-01T00:00:00Z) .. datetime(2026-01-02T00:00:00Z))\n| take 10"
        );
        assert_eq!(
            detect_time_range(&out, 0),
            Some(("Timestamp".into(), custom))
        );
        let back = apply_time_range(&out, 0, "Timestamp", TimeRange::LastHour);
        assert_eq!(back, src);
        // The formatter keeps the written filter recognizable.
        assert_eq!(
            detect_time_range(&format_kql(&out).unwrap(), 0),
            detect_time_range(&out, 0)
        );
    }

    #[test]
    fn time_range_detect_equivalents_and_unknowns() {
        let d = |s: &str| detect_time_range(s, 0);
        assert_eq!(
            d("T | where ts > ago(1d)"),
            Some(("ts".into(), TimeRange::Last24Hours))
        );
        assert_eq!(
            d("T | where ts >= ago(60m)"),
            Some(("ts".into(), TimeRange::LastHour))
        );
        assert_eq!(
            d("T | where ts > now() - 7d"),
            Some(("ts".into(), TimeRange::Last7Days))
        );
        assert_eq!(
            d("T | where ['a b'] > ago(900s)"),
            Some(("a b".into(), TimeRange::Last15Minutes))
        );
        assert_eq!(
            d("T | where ts between(datetime(2026-01-01)..datetime(2026-02-01)) "),
            Some((
                "ts".into(),
                TimeRange::Custom {
                    from: "2026-01-01".into(),
                    to: "2026-02-01".into()
                }
            ))
        );
        for unknown in [
            "T | where ts > ago(2h)",
            "T | where ts > ago(1h) and x == 1",
            "T | where ts < ago(1h)",
            "T | take 1 | where ts > ago(1h)",
            "T | where ts > ago(1h1m)",
            "T",
            "let a = 1;",
        ] {
            assert_eq!(d(unknown), None, "{unknown}");
        }
        // An unrecognized filter is kept; the chip's filter goes in front of it.
        let src = "T | where ts > ago(2h) | take 1";
        assert_eq!(
            apply_time_range(src, 0, "ts", TimeRange::LastHour),
            "T | where ts > ago(1h) | where ts > ago(2h) | take 1"
        );
    }

    #[test]
    fn hyphenated_operators_the_lexer_does_not_list_survive() {
        for (src, want) in [
            (
                "T | project-by-names \"a*\"",
                "T\n| project-by-names \"a*\"",
            ),
            // A live cluster refuses `- ->` and `] - >`.
            (
                "E|make-graph s-->t with N on id|graph-match(x)-[e*1..3]->(y)<--(z)where x.id=='a' project a=x.id,b=1-2",
                "E\n| make-graph s-->t with N on id\n| graph-match(x)-[e*1..3]->(y)<--(z)where x.id == 'a' project a = x.id, b = 1 - 2",
            ),
            (
                "E | make-graph s --> t with N on id | graph-shortest-paths (x)-[e*1..5]-(y) project y.id",
                "E\n| make-graph s --> t with N on id\n| graph-shortest-paths (x)-[e*1..5]-(y) project y.id",
            ),
            (
                "G | graph-mark-components | take 1",
                "G\n| graph-mark-components\n| take 1",
            ),
        ] {
            let out = format_kql(src).unwrap();
            assert_eq!(out, want);
            assert_eq!(format_kql(&out).unwrap(), out, "idempotent");
        }
        // A glued `word-word` after a prefix word is left as written, and
        // real arithmetic is still spaced.
        assert_eq!(
            format_kql("T | summarize by-x").unwrap(),
            "T\n| summarize by-x"
        );
        assert_eq!(
            format_kql("T | extend z=a-b").unwrap(),
            "T\n| extend z = a - b"
        );
    }

    #[test]
    fn t_sql_and_commands_next_to_kql_are_kept_byte_for_byte() {
        let sql = "--\nselect  a -- why\nfrom T   where b=1 -- and c = 2";
        assert_eq!(format_kql(sql).unwrap(), sql);
        let command = ".ingest inline into table T <|\n1,a  b//c\n2, d";
        let src = format!("T|take 1\n\n{sql}\n\nU|take 2\n\n{command}\n\nV|take 3\n");
        let want = format!("T\n| take 1\n\n{sql}\n\nU\n| take 2\n\n{command}\n\nV\n| take 3\n");
        assert_eq!(format_kql(&src).unwrap(), want);
        assert_eq!(format_kql(&want).unwrap(), want);
        let crlf = src.replace('\n', "\r\n");
        assert_eq!(format_kql(&crlf).unwrap(), want.replace('\n', "\r\n"));
        // Offsets of errors are those of the whole text.
        let src = format!("{sql}\n\nT | where x → 1");
        assert_eq!(
            format_kql(&src),
            Err(FormatError::UnrecognizedToken {
                offset: src.find('→').unwrap()
            })
        );
    }

    #[test]
    fn a_selection_inside_t_sql_or_ingest_rows_is_refused() {
        let src = "T|take 1\n\n--\nselect  a from  T\n\n.ingest inline into table T <|\n1,a//b";
        let part = |needle: &str| {
            let at = src.find(needle).unwrap();
            format_kql_part(src, at..at + needle.len())
        };
        assert_eq!(part("T|take 1").unwrap(), "T\n| take 1");
        assert_eq!(
            part("select  a from  T"),
            Err(FormatError::WouldChangeMeaning)
        );
        assert_eq!(
            part("take 1\n\n--\nsel"),
            Err(FormatError::WouldChangeMeaning)
        );
        assert_eq!(
            part("--\nselect  a from  T").unwrap(),
            "--\nselect  a from  T"
        );
        assert_eq!(
            part("1,a//b"),
            Err(FormatError::ManagementCommand { offset: 0 })
        );
    }

    #[test]
    fn a_double_minus_is_never_pulled_apart() {
        // Part of a T-SQL query, without its mark.
        for part in ["select a -- why\nfrom T", "-- note\nT | take 1"] {
            assert_eq!(format_kql(part), Err(FormatError::WouldChangeMeaning));
        }
    }

    #[test]
    fn literals_and_operator_names_with_a_hyphen_stay_whole() {
        for (src, want) in [
            (
                "print date(2024-01-01), double(-1.5), uuid(74be27de-1e4e-49d9-b579-fe0b331d3642)",
                "print date(2024-01-01), double(-1.5), uuid(74be27de-1e4e-49d9-b579-fe0b331d3642)",
            ),
            (
                "T|sort by a granny-asc,b granny-desc",
                "T\n| sort by a granny-asc, b granny-desc",
            ),
            (
                "macro-expand Clusters as X (X.T|count)",
                "macro-expand Clusters as X (\n    X.T\n    | count\n)",
            ),
        ] {
            let out = format_kql(src).unwrap();
            assert_eq!(out, want);
            assert_eq!(format_kql(&out).unwrap(), out, "idempotent");
        }
    }

    #[test]
    fn directive_lines_are_kept_as_written() {
        let src = "-- sqlly grid: lock, a=1\nT|take 1";
        let out = format_kql(src).unwrap();
        assert_eq!(out, "-- sqlly grid: lock, a=1\nT\n| take 1");
        assert_eq!(format_kql(&out).unwrap(), out);
        // And a command under a directive is still refused.
        assert!(matches!(
            format_kql("-- sqlly grid: lock\n.show tables"),
            Err(FormatError::ManagementCommand { .. })
        ));
    }
}
