//! Procedural layout: splitting a statement's items into [`Unit`]s — the
//! lines of a routine header, `BEGIN` / `END`, `IF` / `ELSE` / `WHILE`
//! heads, and the statements of a body — and giving each its indent.
//!
//! The clause emitter only knows queries: on its own it glues a routine
//! header, `AS`, and `BEGIN` onto one line and prints every statement of the
//! body at column 0. The [`Scanner`] runs ahead of it. It keeps the stack of
//! open blocks across the `;`-separated statements of a batch, so a body
//! statement is indented under the `BEGIN` that an earlier statement opened.
//!
//! T-SQL needs no `;` between statements, so there the scanner also finds
//! the statement starts inside one `;`-delimited run. The other dialects
//! terminate every body statement, and only the block words (`BEGIN`,
//! `THEN`, `ELSE`, `LOOP`, …) split a statement.
//!
//! Units are decided from tokens alone, never from line breaks, so
//! formatting the formatter's own output finds the same units.

use super::casing::{fold_ascii_lower, word_in_sorted};
use super::tree::{Item, word_text};
use crate::sqllex::{IdentQuote, ParamStyle, TokenKind};
use crate::sqlmodel::Dialect;

/// How a unit's nodes are laid out.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(super) enum Layout {
    /// One flowing line (wrapped when long): headers, block words, DDL, and
    /// statements whose words would be mistaken for query clauses
    /// (`FETCH NEXT FROM c`, `GRANT SELECT ON t`).
    Flat,
    /// The query-block layout: clause detection, lists, one-line shortcuts.
    Auto,
}

/// A run of a statement's items that starts its own line at `indent`.
pub(super) struct Unit {
    pub(super) start: usize,
    pub(super) end: usize,
    pub(super) indent: usize,
    pub(super) layout: Layout,
}

#[derive(Clone, Copy)]
enum Frame {
    /// `BEGIN … END`; the body sits one level in from `indent`. `exception`
    /// is set once a PL/SQL `EXCEPTION` section opened in it.
    Block { indent: usize, exception: bool },
    /// T-SQL `IF` / `ELSE` / `WHILE`, which owns the one statement after it.
    /// `filled` once that statement started.
    Ctl {
        indent: usize,
        is_if: bool,
        filled: bool,
    },
    /// A declaration section: PL/SQL `DECLARE`, or the `IS` / `AS` part of
    /// a routine or package, closed by `BEGIN` or `END`.
    Decl { indent: usize },
    /// The body of `IF … THEN`, `LOOP`, `WHILE … DO`, `REPEAT`, closed by
    /// `END IF` / `END LOOP` / ….
    Nest { indent: usize },
}

pub(super) struct Scanner {
    dialect: Dialect,
    frames: Vec<Frame>,
}

/// A unit under construction: where it starts (code position), its indent,
/// its head word, and the layout when the scanner already knows it.
struct Start<'a> {
    pos: usize,
    indent: usize,
    head: &'a str,
    layout: Option<Layout>,
}

/// What the T-SQL walk remembers about the unit it is inside.
#[derive(Default)]
struct UnitState<'a> {
    /// Code position of the unit's first word.
    start: usize,
    head: &'a str,
    indent: usize,
    /// `INSERT …` still waiting for its `SELECT` / `EXEC` / `VALUES`.
    insert_wait: bool,
    /// `UPDATE …` still waiting for its `SET`.
    set_wait: bool,
    /// `WITH cte AS (…)` still waiting for the statement it feeds.
    cte_pending: bool,
    /// `GRANT` / `REVOKE` / `DENY` has already seen its `TO` or `FROM`
    /// target at paren depth 0 outside `CASE`.
    grant_saw_target: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum RoutineKind {
    Procedure,
    Function,
    Trigger,
}

struct Header {
    kind: RoutineKind,
    params_started: bool,
    seen_returns: bool,
    seen_on: bool,
    in_with: bool,
}

/// Zero-allocation view of the non-comment code tokens of one statement.
struct Code<'a, 'i> {
    items: &'i [Item<'a>],
    code: &'i [usize],
}

impl<'a, 'i> Code<'a, 'i> {
    #[inline]
    fn new(items: &'i [Item<'a>], code: &'i [usize]) -> Self {
        Self { items, code }
    }

    #[inline]
    fn len(&self) -> usize {
        self.code.len()
    }

    /// Raw word text at `p` (not lowercased); empty out of range or for a non-word.
    #[inline]
    fn word_raw(&self, p: usize) -> &'a str {
        match self.code.get(p) {
            Some(&k) => {
                let t = &self.items[k].tok;
                match t.kind {
                    TokenKind::Keyword | TokenKind::Ident(IdentQuote::None) => t.text,
                    _ => "",
                }
            }
            None => "",
        }
    }

    #[inline]
    fn word_eq(&self, p: usize, lower: &str) -> bool {
        let w = self.word_raw(p);
        !w.is_empty() && w.eq_ignore_ascii_case(lower)
    }

    /// Fold the word at `p` into ASCII lowercase in `buf`; returns `""` when
    /// out of range, non-word, or longer than `N` bytes.
    #[inline]
    fn word_folded<'b, const N: usize>(&self, p: usize, buf: &'b mut [u8; N]) -> &'b str {
        let w = self.word_raw(p);
        if w.is_empty() {
            return "";
        }
        fold_ascii_lower(w, buf).unwrap_or("")
    }

    #[inline]
    fn kind(&self, p: usize) -> Option<TokenKind> {
        self.code.get(p).map(|&k| self.items[k].tok.kind)
    }

    #[inline]
    fn is_param(&self, p: usize) -> bool {
        matches!(
            self.kind(p),
            Some(TokenKind::ParamMarker(ParamStyle::AtName))
        )
    }

    #[inline]
    fn is_op(&self, p: usize, text: &str) -> bool {
        self.code.get(p).is_some_and(|&k| {
            let t = &self.items[k].tok;
            t.kind == TokenKind::Operator && t.text == text
        })
    }

    /// First position in `from..to` at paren depth 0, outside any
    /// `CASE … END`, whose word is one of `words` (ASCII lowercase).
    fn find_top(&self, from: usize, to: usize, words: &[&str]) -> Option<usize> {
        let mut depth = 0usize;
        let mut case_depth = 0usize;
        for p in from..to.min(self.len()) {
            let k = self.code[p];
            match self.items[k].tok.kind {
                TokenKind::LParen => depth += 1,
                TokenKind::RParen => depth = depth.saturating_sub(1),
                _ if depth == 0 => {
                    let w = self.word_raw(p);
                    if !w.is_empty() {
                        if case_depth == 0 && words.iter().any(|&cand| w.eq_ignore_ascii_case(cand))
                        {
                            return Some(p);
                        }
                        if w.eq_ignore_ascii_case("case") {
                            case_depth += 1;
                        } else if w.eq_ignore_ascii_case("end") {
                            case_depth = case_depth.saturating_sub(1);
                        }
                    }
                }
                _ => {}
            }
        }
        None
    }
}

/// Words after which the statement still needs an operand, so a statement
/// keyword right behind them is a name, not the start of a statement.
/// Sorted lowercase.
const OPERAND_EXPECTED: &[&str] = &[
    "and", "as", "between", "by", "case", "distinct", "from", "having", "in", "into", "is", "join",
    "like", "not", "or", "select", "set", "table", "top", "values", "when", "where",
];

/// T-SQL `SET` options, which the keyword tables leave as plain names.
/// Sorted lowercase.
const SET_OPTIONS: &[&str] = &[
    "ansi_defaults",
    "ansi_null_dflt_off",
    "ansi_null_dflt_on",
    "ansi_nulls",
    "ansi_padding",
    "ansi_warnings",
    "arithabort",
    "arithignore",
    "concat_null_yields_null",
    "cursor_close_on_commit",
    "datefirst",
    "dateformat",
    "deadlock_priority",
    "fmtonly",
    "forceplan",
    "identity_insert",
    "implicit_transactions",
    "language",
    "lock_timeout",
    "nocount",
    "noexec",
    "numeric_roundabort",
    "parseonly",
    "quoted_identifier",
    "remote_proc_transactions",
    "rowcount",
    "showplan_all",
    "showplan_text",
    "showplan_xml",
    "statistics",
    "textsize",
    "xact_abort",
];

/// Options of `DECLARE c CURSOR … FOR`. Sorted lowercase.
const CURSOR_OPTIONS: &[&str] = &[
    "dynamic",
    "fast_forward",
    "forward_only",
    "global",
    "insensitive",
    "keyset",
    "local",
    "optimistic",
    "read_only",
    "scroll",
    "scroll_locks",
    "static",
    "type_warning",
];

/// Routine options of a T-SQL `WITH` header line. Sorted lowercase.
const ROUTINE_OPTIONS: &[&str] = &[
    "called",
    "caller",
    "encryption",
    "inline",
    "input",
    "native_compilation",
    "owner",
    "recompile",
    "schemabinding",
    "self",
];

impl Scanner {
    pub(super) fn new(dialect: Dialect) -> Self {
        Self {
            dialect,
            frames: Vec::new(),
        }
    }

    /// A batch separator ends every open block.
    pub(super) fn reset(&mut self) {
        self.frames.clear();
    }

    /// Indent a lone `;` (a statement with no code) sits at.
    pub(super) fn body_indent(&self) -> usize {
        match self.frames.last() {
            Some(Frame::Block { indent, exception }) => indent + if *exception { 2 } else { 1 },
            Some(Frame::Ctl { indent, .. })
            | Some(Frame::Decl { indent })
            | Some(Frame::Nest { indent }) => indent + 1,
            None => 0,
        }
    }

    /// Split one statement's items into units, marking the words whose role
    /// (data type, keyword) only the routine grammar reveals.
    pub(super) fn scan<'a>(&mut self, items: &mut [Item<'a>]) -> Vec<Unit> {
        if items.is_empty() {
            return Vec::new();
        }
        // Fast path for non-T-SQL dialects at top level: check the first
        // non-comment item before allocating `code` / `starts` / `marks`.
        if self.dialect != Dialect::SqlServer && self.frames.is_empty() {
            let Some(first_idx) = items
                .iter()
                .position(|it| !matches!(it.tok.kind, TokenKind::Comment(_)))
            else {
                return vec![Unit {
                    start: 0,
                    end: items.len(),
                    indent: 0,
                    layout: Layout::Auto,
                }];
            };
            let mut buf = [0u8; 16];
            let first_lower = word_text(&items[first_idx].tok)
                .and_then(|w| fold_ascii_lower(w, &mut buf))
                .unwrap_or("");
            let needs_scan = matches!(
                first_lower,
                "end"
                    | "begin"
                    | "if"
                    | "while"
                    | "for"
                    | "loop"
                    | "repeat"
                    | "declare"
                    | "create"
                    | "alter"
                    | "fetch"
                    | "open"
                    | "return"
                    | "set"
                    | "exec"
                    | "execute"
                    | "call"
            );
            if !needs_scan {
                // `retry:` keeps its colon against the label.
                if matches!(items[first_idx].tok.kind, TokenKind::Ident(_))
                    && let Some(next_idx) = (first_idx + 1..items.len())
                        .find(|&k| !matches!(items[k].tok.kind, TokenKind::Comment(_)))
                    && items[next_idx].tok.kind == TokenKind::Operator
                    && items[next_idx].tok.text == ":"
                {
                    items[next_idx].attach = true;
                }
                let layout = if matches!(
                    first_lower,
                    "grant"
                        | "revoke"
                        | "deny"
                        | "print"
                        | "raiserror"
                        | "throw"
                        | "use"
                        | "deallocate"
                        | "close"
                        | "break"
                        | "continue"
                        | "goto"
                        | "waitfor"
                        | "commit"
                        | "rollback"
                        | "save"
                        | "dbcc"
                        | "truncate"
                        | "drop"
                ) {
                    Layout::Flat
                } else {
                    Layout::Auto
                };
                return vec![Unit {
                    start: 0,
                    end: items.len(),
                    indent: 0,
                    layout,
                }];
            }
        }

        let mut code: Vec<usize> = Vec::with_capacity(items.len());
        for (k, it) in items.iter().enumerate() {
            if !matches!(it.tok.kind, TokenKind::Comment(_)) {
                code.push(k);
            }
        }
        if code.is_empty() {
            return vec![Unit {
                start: 0,
                end: items.len(),
                indent: self.body_indent(),
                layout: Layout::Auto,
            }];
        }

        let mut marks = Marks::default();
        let starts: Vec<Start<'a>>;
        let layouts: Vec<Layout>;
        let label_colons: Vec<usize>;
        {
            let c = Code::new(items, &code);
            starts = if self.dialect == Dialect::SqlServer {
                self.scan_tsql(&c, &mut marks)
            } else {
                self.scan_generic(&c, &mut marks)
            };
            label_colons = starts
                .iter()
                .filter_map(|s| {
                    (matches!(c.kind(s.pos), Some(TokenKind::Ident(_))) && c.is_op(s.pos + 1, ":"))
                        .then_some(s.pos + 1)
                })
                .collect();
            layouts = starts
                .iter()
                .enumerate()
                .map(|(k, s)| {
                    let end_pos = starts.get(k + 1).map(|n| n.pos).unwrap_or(c.len());
                    s.layout
                        .unwrap_or_else(|| layout_for(self.dialect, &c, s.pos, end_pos, s.head))
                })
                .collect();
        }

        for &p in &marks.types {
            items[code[p]].is_cast_type = true;
        }
        for &p in &marks.keywords {
            items[code[p]].is_context_keyword = true;
            items[code[p]].is_function_name = false;
        }
        // `retry:` keeps its colon against the label.
        for pos in label_colons {
            items[code[pos]].attach = true;
        }

        let mut units: Vec<Unit> = Vec::with_capacity(starts.len());
        for (k, s) in starts.iter().enumerate() {
            let layout = layouts[k];
            // Comments on their own lines right above a unit belong to it;
            // a comment trailing the previous unit's last line stays there.
            let mut start = if k == 0 {
                0
            } else {
                let after_prev = code[s.pos - 1] + 1;
                (after_prev..code[s.pos])
                    .find(|&i| items[i].newlines_before > 0)
                    .unwrap_or(code[s.pos])
            };
            if let Some(prev) = units.last_mut() {
                prev.end = start;
            }
            // Above a closing `END` they describe the body, and sit with it.
            if s.head.eq_ignore_ascii_case("end") && start < code[s.pos] {
                units.push(Unit {
                    start,
                    end: code[s.pos],
                    indent: s.indent + 1,
                    layout: Layout::Auto,
                });
                start = code[s.pos];
            }
            units.push(Unit {
                start,
                end: items.len(),
                indent: s.indent,
                layout,
            });
        }
        units
    }

    // -- T-SQL ---------------------------------------------------------------

    fn scan_tsql<'a>(&mut self, c: &Code<'a, '_>, marks: &mut Marks) -> Vec<Start<'a>> {
        let mut out: Vec<Start<'a>> = Vec::new();
        let mut depth = 0usize;
        let mut case_depth = 0usize;
        let mut force_at = Some(0usize);
        let mut header: Option<Header> = None;
        let mut u = UnitState::default();
        let mut w_buf = [0u8; 24];

        for p in 0..c.len() {
            let kind = c.items[c.code[p]].tok.kind;
            let w_raw = c.word_raw(p);
            let w = if w_raw.is_empty() {
                ""
            } else {
                fold_ascii_lower(w_raw, &mut w_buf).unwrap_or("")
            };
            let prev = p.wrapping_sub(1);

            if let Some(h) = header.as_mut()
                && depth <= 1
            {
                mark_header_word(c, p, h, marks);
            }
            if depth == 0 && case_depth == 0 {
                let mut handled = false;
                if let Some(h) = header.as_mut() {
                    handled = true;
                    let base = u.indent;
                    let flat_at = |indent: usize, head: &'a str, out: &mut Vec<Start<'a>>| {
                        out.push(Start {
                            pos: p,
                            indent,
                            head,
                            layout: Some(Layout::Flat),
                        });
                    };
                    match w {
                        "as" if !c.word_eq(prev, "exec")
                            && !c.word_eq(prev, "execute")
                            && !c.is_param(prev) =>
                        {
                            flat_at(base, "as", &mut out);
                            header = None;
                            force_at = Some(p + 1);
                        }
                        "begin" => {
                            header = None;
                            handled = false;
                        }
                        "returns" if !h.seen_returns => {
                            h.seen_returns = true;
                            h.in_with = false;
                            flat_at(base, "returns", &mut out);
                        }
                        "with" => {
                            h.in_with = true;
                            flat_at(base, "with", &mut out);
                        }
                        "on" if h.kind == RoutineKind::Trigger && !h.seen_on => {
                            h.seen_on = true;
                            flat_at(base, "on", &mut out);
                        }
                        "for" | "after" | "instead"
                            if h.kind == RoutineKind::Trigger
                                && h.seen_on
                                && !c.word_eq(prev, "not") =>
                        {
                            h.in_with = false;
                            marks.keywords.push(p);
                            if w == "instead" && c.word_eq(p + 1, "of") {
                                marks.keywords.push(p + 1);
                            }
                            flat_at(base, w_raw, &mut out);
                        }
                        _ if c.is_param(p)
                            && !h.seen_returns
                            && (c.kind(prev) == Some(TokenKind::Comma) || !h.params_started) =>
                        {
                            h.params_started = true;
                            flat_at(base + 1, "@", &mut out);
                        }
                        _ => {}
                    }
                }
                if !handled {
                    let forced = force_at == Some(p);
                    // `DECLARE c CURSOR FOR SELECT …`: the query hangs one
                    // level under the declaration.
                    let cursor_query = u.head.eq_ignore_ascii_case("declare")
                        && w == "select"
                        && c.word_eq(prev, "for");
                    if cursor_query {
                        out.push(Start {
                            pos: p,
                            indent: u.indent + 1,
                            head: "select",
                            layout: None,
                        });
                        let indent = u.indent;
                        u = UnitState {
                            start: p,
                            head: "select",
                            indent,
                            ..UnitState::default()
                        };
                    } else {
                        let starts = !forced && tsql_starts_statement(c, p, &u);
                        if forced || starts {
                            // Statement words the keyword tables miss (`PRINT`,
                            // `WHILE`, …) are keywords here whatever their kind.
                            if starts || tsql_starts_statement(c, p, &UnitState::default()) {
                                marks.keywords.push(p);
                            }
                            force_at = None;
                            let start =
                                self.tsql_begin_unit(c, p, &mut force_at, &mut header, marks);
                            u = UnitState {
                                start: p,
                                head: start.head,
                                indent: start.indent,
                                insert_wait: start.head.eq_ignore_ascii_case("insert"),
                                set_wait: start.head.eq_ignore_ascii_case("update"),
                                cte_pending: false,
                                grant_saw_target: false,
                            };
                            out.push(start);
                        } else {
                            match w {
                                "select" | "exec" | "execute" | "values" | "default" => {
                                    u.insert_wait = false;
                                }
                                "set" => u.set_wait = false,
                                "to" | "from" => u.grant_saw_target = true,
                                _ => {}
                            }
                            if matches!(w, "select" | "insert" | "update" | "delete" | "merge") {
                                u.cte_pending = false;
                            }
                        }
                    }
                    // `WITH name AS (` / `WITH name (cols) AS (`.
                    if w == "with"
                        && c.kind(p + 1)
                            .is_some_and(|k| matches!(k, TokenKind::Ident(_) | TokenKind::Keyword))
                        && (c.word_eq(p + 2, "as") || c.kind(p + 2) == Some(TokenKind::LParen))
                    {
                        u.cte_pending = true;
                    }
                    mark_tsql_word(c, p, &u, marks);
                }
            }
            match kind {
                TokenKind::LParen => depth += 1,
                TokenKind::RParen => depth = depth.saturating_sub(1),
                _ if depth == 0 => {
                    if w == "case" && c.kind(prev) != Some(TokenKind::Dot) {
                        case_depth += 1;
                    } else if w == "end" && case_depth > 0 {
                        case_depth -= 1;
                    }
                }
                _ => {}
            }
            // `varchar(max)`: MAX is not the aggregate here.
            if w == "max"
                && c.kind(prev) == Some(TokenKind::LParen)
                && c.kind(p + 1) == Some(TokenKind::RParen)
            {
                let p2 = p.wrapping_sub(2);
                if c.word_eq(p2, "varchar")
                    || c.word_eq(p2, "nvarchar")
                    || c.word_eq(p2, "varbinary")
                {
                    marks.keywords.push(p);
                }
            }
        }
        out
    }

    /// Open the unit starting at `p`: place it against the open blocks and
    /// push the frame it opens.
    fn tsql_begin_unit<'a>(
        &mut self,
        c: &Code<'a, '_>,
        p: usize,
        force_at: &mut Option<usize>,
        header: &mut Option<Header>,
        marks: &mut Marks,
    ) -> Start<'a> {
        let mut w_buf = [0u8; 16];
        let mut next_buf = [0u8; 16];
        let w_raw = c.word_raw(p);
        let w = c.word_folded(p, &mut w_buf);
        let next = c.word_folded(p + 1, &mut next_buf);
        let flat = |indent: usize, head: &'a str| Start {
            pos: p,
            indent,
            head,
            layout: Some(Layout::Flat),
        };
        match w {
            "end" if next != "conversation" => {
                let indent = self.pop_block();
                let extra = usize::from(matches!(next, "try" | "catch"));
                if extra == 1 {
                    marks.keywords.push(p + 1);
                }
                *force_at = Some(p + 1 + extra);
                flat(indent, "end")
            }
            "else" => {
                // The IF this ELSE answers: the innermost finished IF among
                // the control frames on top of the stack.
                let mut found = None;
                for k in (0..self.frames.len()).rev() {
                    match self.frames[k] {
                        Frame::Ctl {
                            is_if: true,
                            filled: true,
                            ..
                        } => {
                            found = Some(k);
                            break;
                        }
                        Frame::Ctl { filled: true, .. } => {}
                        _ => break,
                    }
                }
                let indent = match found {
                    Some(k) => {
                        let Frame::Ctl { indent, .. } = self.frames[k] else {
                            unreachable!()
                        };
                        self.frames.truncate(k);
                        indent
                    }
                    None => self.tsql_statement_indent(false),
                };
                let else_if = next == "if";
                self.frames.push(Frame::Ctl {
                    indent,
                    is_if: else_if,
                    filled: false,
                });
                if !else_if {
                    *force_at = Some(p + 1);
                }
                flat(indent, if else_if { "if" } else { "else" })
            }
            "begin"
                if !matches!(
                    next,
                    "transaction" | "tran" | "distributed" | "dialog" | "conversation"
                ) =>
            {
                let indent = self.tsql_statement_indent(true);
                self.frames.push(Frame::Block {
                    indent,
                    exception: false,
                });
                let extra = usize::from(matches!(next, "try" | "catch"));
                if extra == 1 {
                    marks.keywords.push(p + 1);
                }
                *force_at = Some(p + 1 + extra);
                flat(indent, "begin")
            }
            "if" | "while" => {
                let indent = self.tsql_statement_indent(false);
                self.frames.push(Frame::Ctl {
                    indent,
                    is_if: w == "if",
                    filled: false,
                });
                flat(indent, w_raw)
            }
            _ => {
                let indent = self.tsql_statement_indent(false);
                if let Some(kind) = tsql_routine_kind(c, p) {
                    *header = Some(Header {
                        kind,
                        params_started: false,
                        seen_returns: false,
                        seen_on: false,
                        in_with: false,
                    });
                    return flat(indent, w_raw);
                }
                Start {
                    pos: p,
                    indent,
                    head: w_raw,
                    layout: None,
                }
            }
        }
    }

    /// Indent for a statement starting now. Finished `IF` / `WHILE` frames
    /// are dropped; an unfinished one takes this statement as its body.
    fn tsql_statement_indent(&mut self, is_begin: bool) -> usize {
        while let Some(Frame::Ctl { filled: true, .. }) = self.frames.last() {
            self.frames.pop();
        }
        match self.frames.last_mut() {
            Some(Frame::Ctl { indent, filled, .. }) => {
                *filled = true;
                // `IF x` / `BEGIN` line up; a single statement indents.
                if is_begin { *indent } else { *indent + 1 }
            }
            _ => self.body_indent(),
        }
    }

    /// Close the innermost `BEGIN` block (and any control frames inside
    /// it); the indent its `END` goes at. A stray `END` sits at column 0.
    fn pop_block(&mut self) -> usize {
        while let Some(frame) = self.frames.pop() {
            if let Frame::Block { indent, .. } | Frame::Decl { indent } = frame {
                return indent;
            }
        }
        0
    }

    // -- other dialects --------------------------------------------------------

    fn scan_generic<'a>(&mut self, c: &Code<'a, '_>, marks: &mut Marks) -> Vec<Start<'a>> {
        let n = c.len();
        let oracle = self.dialect == Dialect::Oracle;
        let mut out: Vec<Start<'a>> = Vec::new();
        let mut p = 0usize;
        // The `BEGIN` found by a routine header opens a block whatever
        // follows it.
        let mut header_begin = false;
        // A `label:` already began the unit its loop or block belongs to.
        let mut labelled = false;
        let mut w_buf = [0u8; 16];
        let mut next_buf = [0u8; 16];
        let mut p2_buf = [0u8; 16];
        while p < n {
            let w_raw = c.word_raw(p);
            let w = c.word_folded(p, &mut w_buf);
            let next = c.word_folded(p + 1, &mut next_buf);
            let flat = |indent: usize, head: &'a str| Start {
                pos: p,
                indent,
                head,
                layout: Some(Layout::Flat),
            };
            let top = self.frames.last().copied();
            let was_labelled = std::mem::take(&mut labelled);
            if !self.frames.is_empty()
                && !was_labelled
                && matches!(c.kind(p), Some(TokenKind::Ident(_)))
                && c.is_op(p + 1, ":")
                && matches!(
                    c.word_folded(p + 2, &mut p2_buf),
                    "loop" | "while" | "repeat" | "begin" | "for"
                )
            {
                out.push(flat(self.body_indent(), "label"));
                labelled = true;
                p += 2;
                continue;
            }
            let mut push = |start: Start<'a>| {
                if !was_labelled {
                    out.push(start);
                }
            };
            match w {
                "end" => {
                    let indent = match next {
                        "if" | "loop" | "while" | "repeat" | "for" => match top {
                            Some(Frame::Nest { indent }) => {
                                self.frames.pop();
                                indent
                            }
                            _ => self.body_indent(),
                        },
                        "case" => self.body_indent(),
                        _ => self.pop_block(),
                    };
                    marks.keywords.push(p);
                    if matches!(next, "if" | "loop" | "while" | "repeat" | "for" | "case") {
                        marks.keywords.push(p + 1);
                    }
                    push(flat(indent, "end"));
                    break;
                }
                "begin" if header_begin || self.generic_begin_opens() => {
                    header_begin = false;
                    let indent = match top {
                        Some(Frame::Decl { indent }) => {
                            self.frames.pop();
                            indent
                        }
                        _ => self.body_indent(),
                    };
                    self.frames.push(Frame::Block {
                        indent,
                        exception: false,
                    });
                    marks.keywords.push(p);
                    push(flat(indent, "begin"));
                    p += 1 + usize::from(next == "atomic");
                }
                "if" | "elsif" | "elseif" | "while" | "for" | "when" => {
                    let closers: &[&str] = match w {
                        "while" | "for" => &["loop", "do"],
                        _ => &["then"],
                    };
                    let in_exception = matches!(
                        top,
                        Some(Frame::Block {
                            exception: true,
                            ..
                        })
                    );
                    let applies = match w {
                        "elsif" | "elseif" => matches!(top, Some(Frame::Nest { .. })),
                        "when" => in_exception,
                        _ => true,
                    };
                    let Some(t) = applies.then(|| c.find_top(p + 1, n, closers)).flatten() else {
                        push(self.generic_statement(c, p));
                        break;
                    };
                    let indent = match (w, top) {
                        ("elsif" | "elseif", Some(Frame::Nest { indent })) => indent,
                        ("when", Some(Frame::Block { indent, .. })) => indent + 1,
                        _ => {
                            let indent = self.body_indent();
                            self.frames.push(Frame::Nest { indent });
                            indent
                        }
                    };
                    marks.keywords.push(p);
                    marks.keywords.push(t);
                    push(flat(indent, w_raw));
                    p = t + 1;
                }
                "else" if matches!(top, Some(Frame::Nest { .. })) => {
                    let Some(Frame::Nest { indent }) = top else {
                        unreachable!()
                    };
                    marks.keywords.push(p);
                    push(flat(indent, "else"));
                    p += 1;
                }
                "loop" | "repeat" if c.kind(p + 1) != Some(TokenKind::LParen) => {
                    let indent = self.body_indent();
                    self.frames.push(Frame::Nest { indent });
                    marks.keywords.push(p);
                    push(flat(indent, w_raw));
                    p += 1;
                }
                "until" if matches!(top, Some(Frame::Nest { .. })) => {
                    let Some(Frame::Nest { indent }) = top else {
                        unreachable!()
                    };
                    if c.find_top(p + 1, n, &["end"]).is_some() {
                        self.frames.pop();
                    }
                    marks.keywords.push(p);
                    push(flat(indent, "until"));
                    break;
                }
                "declare" if oracle => {
                    let indent = self.body_indent();
                    self.frames.push(Frame::Decl { indent });
                    marks.keywords.push(p);
                    push(flat(indent, "declare"));
                    p += 1;
                }
                "exception"
                    if matches!(
                        top,
                        Some(Frame::Block {
                            exception: false,
                            ..
                        })
                    ) && matches!(next, "" | "when") =>
                {
                    let Some(Frame::Block { indent, .. }) = top else {
                        unreachable!()
                    };
                    *self.frames.last_mut().expect("top frame") = Frame::Block {
                        indent,
                        exception: true,
                    };
                    marks.keywords.push(p);
                    push(flat(indent, "exception"));
                    p += 1;
                }
                "create" | "alter" | "procedure" | "function"
                    if matches!(w, "create" | "alter")
                        || matches!(top, Some(Frame::Decl { .. })) =>
                {
                    let kind_at = generic_routine_kind_at(c, p);
                    let Some(kind_at) = kind_at else {
                        push(self.generic_statement(c, p));
                        break;
                    };
                    let begin = c.find_top(kind_at + 1, n, &["begin"]);
                    // PL/SQL: `IS` / `AS` ends the header and opens the
                    // declaration section.
                    let section = (oracle
                        && !c.word_eq(kind_at, "trigger")
                        && !c.word_eq(kind_at, "event"))
                    .then(|| c.find_top(kind_at + 1, begin.unwrap_or(n), &["is", "as"]))
                    .flatten()
                    .filter(|&t| !c.word_eq(t + 1, "language") && !c.word_eq(t + 1, "external"));
                    if let Some(t) = section {
                        marks.keywords.push(t);
                        let indent = self.body_indent();
                        self.frames.push(Frame::Decl { indent });
                        push(flat(indent, w_raw));
                        p = t + 1;
                    } else if let Some(d) = oracle
                        .then(|| c.find_top(kind_at + 1, begin.unwrap_or(n), &["declare"]))
                        .flatten()
                    {
                        // A PL/SQL trigger may declare before its `BEGIN`.
                        push(flat(self.body_indent(), w_raw));
                        p = d;
                    } else if let Some(b) = begin {
                        push(flat(self.body_indent(), w_raw));
                        header_begin = true;
                        p = b;
                    } else {
                        push(self.generic_statement(c, p));
                        break;
                    }
                }
                _ => {
                    push(self.generic_statement(c, p));
                    break;
                }
            }
        }
        out
    }

    fn generic_statement<'a>(&self, c: &Code<'a, '_>, p: usize) -> Start<'a> {
        Start {
            pos: p,
            indent: self.body_indent(),
            head: c.word_raw(p),
            layout: None,
        }
    }

    /// Whether the `BEGIN` at `p` (the first word of a statement) opens a
    /// block rather than a transaction.
    fn generic_begin_opens(&self) -> bool {
        self.dialect == Dialect::Oracle || !self.frames.is_empty()
    }
}

#[derive(Default)]
struct Marks {
    types: Vec<usize>,
    keywords: Vec<usize>,
}

/// Position of the routine kind word of the `CREATE …` / `ALTER …` (or, in
/// a PL/SQL declaration section, bare `PROCEDURE` / `FUNCTION`) at `p`.
fn generic_routine_kind_at(c: &Code<'_, '_>, p: usize) -> Option<usize> {
    let mut buf = [0u8; 16];
    for k in p..c.len().min(p + 12) {
        match c.word_folded(k, &mut buf) {
            "procedure" | "function" | "trigger" | "event" | "package" => return Some(k),
            "table" | "view" | "index" | "type" | "sequence" | "synonym" | "database"
            | "schema" | "user" | "role" | "policy" | "rule" | "extension" | "domain" => {
                return None;
            }
            _ if c.kind(k) == Some(TokenKind::LParen) => return None,
            _ => {}
        }
    }
    None
}

/// `CREATE [OR ALTER] PROC|PROCEDURE|FUNCTION|TRIGGER` / `ALTER …` at `p`.
fn tsql_routine_kind(c: &Code<'_, '_>, p: usize) -> Option<RoutineKind> {
    let mut k = p + 1;
    let mut buf = [0u8; 16];
    match c.word_folded(p, &mut buf) {
        "create" => {
            if c.word_eq(k, "or") && c.word_eq(k + 1, "alter") {
                k += 2;
            }
        }
        "alter" => {}
        _ => return None,
    }
    match c.word_folded(k, &mut buf) {
        "proc" | "procedure" => Some(RoutineKind::Procedure),
        "function" => Some(RoutineKind::Function),
        "trigger" => Some(RoutineKind::Trigger),
        _ => None,
    }
}

/// Whether the word at `p` (paren depth 0, outside CASE) starts a new T-SQL
/// statement inside the unit `u`.
fn tsql_starts_statement(c: &Code<'_, '_>, p: usize, u: &UnitState<'_>) -> bool {
    let mut w_buf = [0u8; 16];
    let w = c.word_folded(p, &mut w_buf);
    if w.is_empty() {
        return false;
    }
    let prev = p.wrapping_sub(1);
    if matches!(
        c.kind(prev),
        Some(TokenKind::Comma | TokenKind::Operator | TokenKind::Dot)
    ) || matches!(c.kind(p + 1), Some(TokenKind::Dot))
        || c.is_op(p + 1, "=")
    {
        return false;
    }
    if matches!(w, "begin" | "end" | "else") {
        return true;
    }
    let pw_raw = c.word_raw(prev);
    // `INSERT INTO t DEFAULT VALUES` is complete; any other `VALUES` (and
    // the rest of the list) still wants its operand.
    let default_values =
        pw_raw.eq_ignore_ascii_case("values") && c.word_eq(p.wrapping_sub(2), "default");
    if !pw_raw.is_empty() && word_in_sorted(OPERAND_EXPECTED, pw_raw) && !default_values {
        return false;
    }
    // A permission statement lists statement words (`GRANT SELECT, INSERT`).
    // Once the grantee is named, the next statement word begins a new one.
    if u.head.eq_ignore_ascii_case("grant")
        || u.head.eq_ignore_ascii_case("revoke")
        || u.head.eq_ignore_ascii_case("deny")
    {
        if matches!(w, "grant" | "revoke" | "deny") {
            return !pw_raw.eq_ignore_ascii_case("with");
        }
        if !u.grant_saw_target {
            return false;
        }
    }
    let mut next_buf = [0u8; 16];
    let next = c.word_folded(p + 1, &mut next_buf);
    let mut pw_buf = [0u8; 16];
    let pw = if pw_raw.is_empty() {
        ""
    } else {
        fold_ascii_lower(pw_raw, &mut pw_buf).unwrap_or("")
    };
    match w {
        "declare" | "print" | "raiserror" | "return" | "while" | "break" | "continue" | "goto"
        | "waitfor" | "deallocate" | "use" | "commit" | "rollback" | "dbcc" | "open" | "close"
        | "revoke" | "deny" | "create" => true,
        "grant" => pw != "with",
        "save" => matches!(next, "tran" | "transaction"),
        "truncate" => next == "table",
        "throw" => {
            c.kind(p + 1).is_none()
                || c.is_param(p + 1)
                || matches!(c.kind(p + 1), Some(TokenKind::Number(_)))
        }
        "fetch" => !matches!(pw, "rows" | "row" | "only"),
        // `ELSE IF` is one head; `DROP TABLE IF EXISTS t` is not a branch.
        "if" => pw != "else" && !(next == "exists" && c.kind(p + 2) != Some(TokenKind::LParen)),
        "exec" | "execute" => !u.insert_wait && next != "as",
        "set" => {
            !matches!(pw, "update" | "delete")
                && !u.set_wait
                && !u.head.eq_ignore_ascii_case("alter")
                && !u.head.eq_ignore_ascii_case("create")
        }
        "select" => {
            !matches!(pw, "union" | "all" | "except" | "intersect" | "for")
                && !u.insert_wait
                && !u.cte_pending
        }
        "insert" => !matches!(pw, "then" | "bulk") && !u.cte_pending,
        "update" => {
            !matches!(pw, "then" | "for" | "on")
                && c.kind(p + 1) != Some(TokenKind::LParen)
                && !u.cte_pending
        }
        "delete" => !matches!(pw, "then" | "on") && !u.cte_pending,
        "merge" => next != "join" && !u.cte_pending,
        // `ALTER TABLE t ALTER COLUMN …` / `… DROP CONSTRAINT …` continue
        // the statement; `ALTER TABLE` / `DROP PROCEDURE` begin one.
        "alter" | "drop" => {
            !u.head.eq_ignore_ascii_case("alter")
                || matches!(
                    next,
                    "table"
                        | "proc"
                        | "procedure"
                        | "function"
                        | "view"
                        | "trigger"
                        | "database"
                        | "schema"
                        | "sequence"
                        | "synonym"
                        | "type"
                        | "login"
                        | "role"
                )
        }
        _ => false,
    }
}

/// Marks inside a routine header: parameter and return types, parameter
/// modifiers, `WITH` options.
fn mark_header_word(c: &Code<'_, '_>, p: usize, h: &Header, marks: &mut Marks) {
    let w_raw = c.word_raw(p);
    if w_raw.is_empty() {
        return;
    }
    let prev = p.wrapping_sub(1);
    let after_param = c.is_param(prev) || (c.word_eq(prev, "as") && c.is_param(p.wrapping_sub(2)));
    let after_returns = c.word_eq(prev, "returns");
    if (after_param || after_returns)
        && !w_raw.eq_ignore_ascii_case("as")
        && c.kind(p + 1) != Some(TokenKind::Dot)
        && c.kind(prev) != Some(TokenKind::Dot)
    {
        marks.types.push(p);
    } else if w_raw.eq_ignore_ascii_case("output")
        || w_raw.eq_ignore_ascii_case("out")
        || w_raw.eq_ignore_ascii_case("readonly")
        || w_raw.eq_ignore_ascii_case("varying")
        || (h.in_with && word_in_sorted(ROUTINE_OPTIONS, w_raw))
    {
        marks.keywords.push(p);
    }
}

/// Marks inside a T-SQL body: `DECLARE` types, `SET` options, `THROW`.
fn mark_tsql_word(c: &Code<'_, '_>, p: usize, u: &UnitState<'_>, marks: &mut Marks) {
    let w_raw = c.word_raw(p);
    if w_raw.is_empty() {
        return;
    }
    let prev = p.wrapping_sub(1);
    let mut head_buf = [0u8; 16];
    let head = fold_ascii_lower(u.head, &mut head_buf).unwrap_or("");
    match head {
        "declare" if c.word_eq(u.start + 2, "cursor") => {
            if word_in_sorted(CURSOR_OPTIONS, w_raw) {
                marks.keywords.push(p);
            }
        }
        "fetch" => {
            let mut w_buf = [0u8; 16];
            if p == u.start + 1
                && matches!(
                    fold_ascii_lower(w_raw, &mut w_buf).unwrap_or(""),
                    "next" | "prior" | "first" | "last" | "absolute" | "relative"
                )
            {
                marks.keywords.push(p);
            }
        }
        "set" if c.word_eq(u.start + 1, "transaction") => marks.keywords.push(p),
        "declare" => {
            let after_var =
                c.is_param(prev) || (c.word_eq(prev, "as") && c.is_param(p.wrapping_sub(2)));
            if after_var
                && !w_raw.eq_ignore_ascii_case("as")
                && c.kind(p + 1) != Some(TokenKind::Dot)
                && c.kind(p + 1) != Some(TokenKind::LParen)
            {
                marks.types.push(p);
            }
        }
        "set" => {
            let pw = c.word_raw(prev);
            if (pw.eq_ignore_ascii_case("set") && word_in_sorted(SET_OPTIONS, w_raw))
                || (pw.eq_ignore_ascii_case("statistics")
                    && (w_raw.eq_ignore_ascii_case("io")
                        || w_raw.eq_ignore_ascii_case("time")
                        || w_raw.eq_ignore_ascii_case("xml")
                        || w_raw.eq_ignore_ascii_case("profile")))
                || ((w_raw.eq_ignore_ascii_case("on") || w_raw.eq_ignore_ascii_case("off"))
                    && c.kind(p + 1).is_none())
            {
                marks.keywords.push(p);
            }
        }
        "throw" if w_raw.eq_ignore_ascii_case("throw") => marks.keywords.push(p),
        _ => {}
    }
}

/// Layout for a unit the scanner placed without deciding how it reads.
fn layout_for(dialect: Dialect, c: &Code<'_, '_>, start: usize, end: usize, head: &str) -> Layout {
    let has_query = || c.find_top(start + 1, end, &["select"]).is_some();
    let mut head_buf = [0u8; 16];
    let head = fold_ascii_lower(head, &mut head_buf).unwrap_or("");
    match head {
        // `FETCH … INTO @a, @b` wraps its variable list like a SELECT … INTO;
        // a single target keeps the whole FETCH on one line.
        "fetch"
            if c.find_top(start + 1, end, &["into"]).is_some_and(|into| {
                (into + 1..end).any(|p| c.kind(p) == Some(TokenKind::Comma))
            }) =>
        {
            Layout::Auto
        }
        "grant" | "revoke" | "deny" | "fetch" | "print" | "raiserror" | "throw" | "use"
        | "deallocate" | "close" | "break" | "continue" | "goto" | "waitfor" | "commit"
        | "rollback" | "save" | "dbcc" | "truncate" | "drop" | "begin" | "end" => Layout::Flat,
        "declare" | "open" | "return" | "set" | "exec" | "execute" | "call" => {
            if has_query() {
                Layout::Auto
            } else {
                Layout::Flat
            }
        }
        "create" | "alter" => {
            // `CREATE VIEW v AS SELECT …`, `CREATE TABLE t AS SELECT …`.
            let as_query = (start + 1..end).any(|p| {
                c.word_eq(p, "as")
                    && (c.word_eq(p + 1, "select")
                        || c.word_eq(p + 1, "with")
                        || (c.kind(p + 1) == Some(TokenKind::LParen)
                            && (c.word_eq(p + 2, "select") || c.word_eq(p + 2, "with"))))
            });
            // A trigger / event / rule whose body is one statement.
            let has_body = dialect != Dialect::SqlServer
                && (start..end.min(start + 8)).any(|p| {
                    c.word_eq(p, "trigger") || c.word_eq(p, "event") || c.word_eq(p, "rule")
                });
            // An index's filter reads as a clause (`… WHERE active = 1`).
            let is_index = (start..end.min(start + 6)).any(|p| c.word_eq(p, "index"));
            if as_query || has_body || is_index {
                Layout::Auto
            } else {
                Layout::Flat
            }
        }
        _ => Layout::Auto,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn procedural_sorted_tables_are_strictly_sorted_and_lowercase() {
        for table in [
            OPERAND_EXPECTED,
            SET_OPTIONS,
            CURSOR_OPTIONS,
            ROUTINE_OPTIONS,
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
