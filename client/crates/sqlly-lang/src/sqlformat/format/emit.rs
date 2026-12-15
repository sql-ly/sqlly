//! The formatter core: walks statements, clauses, and nodes, driving the
//! writer while applying every layout, casing, and quoting option.

use std::ops::Range;

use super::FormatDecline;
use super::Options;
use super::casing::{
    CAT_CLAUSES, CAT_DDL, CAT_DML, CAT_JOINS, CAT_SET_OPS, CAT_TRANSACTION, CAT_WORD_OPERATORS,
    TYPE_WORDS, fold_ascii_lower, is_keyword_anywhere, plain_identifier_ok, reserved_needs_quotes,
    safe_to_unquote, word_in_sorted, write_keyword_case, write_quoted_plain,
};
use super::limits::{FormatLimits, Nesting, measure_nesting};
use super::procedural::{Layout, Scanner};
use super::segment::{
    BatchSeparator, Clause, ClauseKind, Statement, collapse_control_regions, find_alias_pos,
    find_case_end, segment_clauses, split_commas, split_statements_items,
};
use super::tree::{Item, Node, ParenKind, build_tree, word_text};
use super::writer::{
    AlignTag, LastTok, OutLine, Writer, push_multiline, push_spaces, push_verbatim,
    reindent_block_comment,
};
use crate::sqlformat::prefs::{
    BooleanOperatorPlacement, CaseExpressionStyle, ClauseBodyPlacement, CommaStyle, CommentStyle,
    CteStyle, DdlStyle, DmlStyle, FunctionArgStyle, FunctionCase, IdentifierQuoting, InListStyle,
    JoinLayout, KeywordCase, MajorClausePlacement, OnClausePlacement, OrderGroupLayout,
    SelectListStyle, SemicolonStyle, SubqueryStyle, ValuesStyle,
};
use crate::sqllex::{CommentShape, IdentQuote, TokenKind};
use crate::sqlmodel::{DatabaseType, is_reserved_in_dialect, is_reserved_word};

/// Where a word sits, for casing decisions. System vs user distinction is
/// resolved once in [`Formatter::infer_role`] so built-in catalog lookups
/// never run twice per word.
#[derive(Clone, Copy, PartialEq)]
enum WordRole {
    Keyword,
    SystemFunction,
    UserFunction,
    SystemType,
    UserType,
    Identifier,
}

struct AlignedValues {
    buf: String,
    widths: Vec<usize>,
    /// `(byte_range_in_buf, char_len)` for every cell across all tuples.
    cells: Vec<(Range<usize>, usize)>,
    /// Range into `cells` for each `Node::Paren` tuple in order.
    tuple_ranges: Vec<Range<usize>>,
}

#[derive(Clone, Copy)]
struct Ctx {
    /// Indent (units) for clause keywords of the current query block.
    clause_indent: usize,
    /// Extra columns for aligned subqueries.
    clause_extra: usize,
    /// Statement is top-level (blank-line-before-clauses applies).
    top_level: bool,
}

impl Ctx {
    fn cont_indent(&self, o: &Options) -> usize {
        self.clause_indent + cont_units(o)
    }
}

/// Continuation indent in units: `continuation_indent_size` is expressed in
/// spaces; convert to whole indent units (at least 1).
fn cont_units(o: &Options) -> usize {
    let unit = o.indent_unit_width().max(1);
    (o.p.continuation_indent_size() as usize)
        .div_ceil(unit)
        .max(1)
}

pub(super) struct Formatter<'a, 'o, 'p> {
    src: &'a str,
    o: &'o Options<'p>,
    w: Writer<'o, 'p>,
    /// Depth of CREATE TABLE bodies — unquoted idents matching a type word
    /// get data-type casing there.
    ddl_body_depth: usize,
    /// The previous emitted token was `::` — the next word is a cast target.
    after_cast_op: bool,
    /// The previous emitted token was `.` — the next word is the member of
    /// a qualified name (`o.type`), an identifier whatever it is spelled.
    after_dot: bool,
    /// Open `BEGIN` / `IF` / `LOOP` blocks, carried across statements.
    scanner: Scanner,
    /// The nesting and output-size limits the run stops at (see
    /// [`super::limits`]).
    limits: FormatLimits,
    /// Set when a unit nested past `limits.max_depth`; nothing after it is
    /// laid out.
    too_deep: Option<Nesting>,
    /// While set, a compact rendering stops once its character count passes
    /// this cap, or a line breaks, and is abandoned (see
    /// [`Self::render_compact_into_buf`]).
    compact_cap: Option<usize>,
    compact_lines_floor: usize,
    compact_abandoned: bool,
    /// Reusable scratch buffer holding the last successful compact rendering.
    compact_buf: String,
    compact_last: LastTok,
}

impl<'a, 'o, 'p> Formatter<'a, 'o, 'p> {
    pub(super) fn new(src: &'a str, o: &'o Options<'p>) -> Self {
        Self {
            src,
            o,
            w: Writer::new(o, src.len() + src.len() / 4),
            ddl_body_depth: 0,
            after_cast_op: false,
            after_dot: false,
            scanner: Scanner::new(o.dialect),
            limits: FormatLimits::DEFAULT,
            too_deep: None,
            compact_cap: None,
            compact_lines_floor: 0,
            compact_abandoned: false,
            compact_buf: String::new(),
            compact_last: LastTok::None,
        }
    }

    /// Make [`Self::run`] stop with `Err` when a procedural unit nests deeper
    /// than `limits.max_depth` (its block indent plus its own parentheses
    /// and `CASE`, checked before the unit is laid out) or the output would
    /// be longer than `limits.max_output_bytes`.
    pub(super) fn with_limits(mut self, limits: FormatLimits) -> Self {
        self.limits = limits;
        self
    }

    /// Lay out `items`; `Err` when a limit stopped the run.
    pub(super) fn run(mut self, items: Vec<Item<'a>>) -> Result<String, FormatDecline> {
        // `GO` batch separators are T-SQL (other dialects keep `go` a word);
        // a lone `/` line ends a PL/SQL block in Oracle scripts.
        let mut items = if self.o.p.respect_control_comments {
            collapse_control_regions(self.src, items, &self.o.p.control_comment_prefix)
        } else {
            items
        };
        if !self.o.p.keep_inline_comments_inline {
            // Every line comment goes on a line of its own, so read each one
            // as if it already stood alone: the statement and block layout
            // then comes out the same as when the output is formatted again.
            for item in items.iter_mut().skip(1) {
                if item.tok.kind == TokenKind::Comment(CommentShape::Line) && !item.verbatim {
                    item.newlines_before = item.newlines_before.max(1);
                }
            }
        }
        let statements = split_statements_items(&items, self.o.dialect);
        let multi = statements.len() > 1;
        for (si, stmt) in statements.iter().enumerate() {
            if stmt.range.is_empty() && stmt.semicolon.is_none() && stmt.separator.is_none() {
                continue;
            }
            if si > 0 {
                let first_item = (!stmt.range.is_empty()).then(|| &items[stmt.range.start]);
                let observed = first_item
                    .or(stmt.semicolon.as_ref())
                    .or(stmt.separator.as_ref().map(|s| &s.go))
                    .map(|i| i.newlines_before)
                    .unwrap_or(1);
                let blanks = observed.saturating_sub(1) as usize;
                let max = self.o.p.max_consecutive_blank_lines() as usize;
                self.w.newline(0, 0);
                self.w.blank_lines(blanks.min(max));
            }
            let has_body = !stmt.range.is_empty() || stmt.semicolon.is_some();
            if has_body {
                self.emit_statement_body(stmt, &mut items[stmt.range.clone()], multi);
            }
            if let Some(sep) = &stmt.separator {
                self.scanner.reset();
                self.emit_batch_separator(sep, &items[sep.trailing_comments.clone()], has_body);
            }
            if let Some(nesting) = self.too_deep {
                return Err(FormatDecline::TooDeep {
                    depth: nesting.depth,
                    limit: self.limits.max_depth,
                    offset: nesting.over_at.unwrap_or(0),
                });
            }
        }
        let max_output = self.limits.max_output_bytes;
        self.w
            .finish(max_output)
            .map_err(|bytes| FormatDecline::OutputTooLarge {
                bytes,
                limit: max_output,
            })
    }

    // -- statement level ---------------------------------------------------

    /// A `GO` batch separator always gets its own line — never joined onto
    /// the statement before it or folded into a one-line rendering.
    fn emit_batch_separator(
        &mut self,
        sep: &BatchSeparator<'a>,
        trailing_comments: &[Item<'a>],
        after_body: bool,
    ) {
        if let Some(delimiter) = &sep.custom {
            if after_body {
                self.w.space();
            } else {
                self.w.newline(0, 0);
            }
            self.w.push(delimiter);
            self.w.last = LastTok::Operand;
            return;
        }
        self.w.newline(0, 0);
        if after_body {
            let blanks = (sep.go.newlines_before.saturating_sub(1) as usize)
                .min(self.o.p.max_consecutive_blank_lines() as usize);
            self.w.blank_lines(blanks);
        }
        self.push_cased_word(&sep.go, WordRole::Keyword);
        if let Some(count) = &sep.count {
            self.w.space();
            self.w.push(count.tok.text);
        }
        for c in trailing_comments {
            self.w.space();
            self.push_comment_text(c);
            if matches!(c.tok.kind, TokenKind::Comment(CommentShape::Line)) {
                self.w.cur.ends_in_line_comment = true;
            }
        }
        self.w.last = LastTok::Operand;
    }

    fn emit_statement_body(
        &mut self,
        stmt: &Statement<'a>,
        items: &mut [Item<'a>],
        multi_statement: bool,
    ) {
        if stmt.verbatim
            && let [item] = items
            && item.tok.kind == TokenKind::Comment(CommentShape::ClientLine)
        {
            // A client-tool line leaves the blocks the scanner tracks open.
            // `COPY … FROM stdin; -- note` rows start on the `;` line, and
            // that text must stay there.
            if item.newlines_before == 0 && self.w.cur_is_empty() {
                let text: Vec<&str> = item
                    .tok
                    .text
                    .split('\n')
                    .map(|l| l.strip_suffix('\r').unwrap_or(l))
                    .collect();
                let line_break = if self.o.crlf { "\r\n" } else { "\n" };
                if self.w.append_to_previous_line(&text.join(line_break), None) {
                    self.w.last = LastTok::Operand;
                    return;
                }
            }
            self.w.newline(0, 0);
            push_verbatim(&mut self.w, item.tok.text);
            self.w.cur.ends_in_line_comment = true;
            self.w.last = LastTok::Operand;
            return;
        }
        if stmt.verbatim {
            self.scanner.reset();
            self.w.newline(0, 0);
            self.w
                .push(self.src[stmt.src_start..stmt.src_end].trim_end());
            self.w.last = LastTok::Operand;
            return;
        }
        // The scanner tracks the blocks open across the statements of a
        // batch. `formatter:off` regions reach it folded into one comment.
        let units = self.scanner.scan(items);

        // A unit's block indent plus its own parentheses and `CASE`, checked
        // before any unit of the statement is laid out: the layout recurses
        // once per level, so this is what keeps it off the end of the stack.
        for unit in &units {
            let nesting = measure_nesting(
                items[unit.start..unit.end].iter().map(|i| &i.tok),
                unit.indent,
                self.limits.max_depth,
            );
            if nesting.over_at.is_some() {
                self.too_deep = Some(nesting);
                return;
            }
        }

        if units.is_empty() {
            // A lone `;`.
            self.w.newline(self.scanner.body_indent(), 0);
            self.w.join();
            self.w.push(";");
            return;
        }
        let multi = multi_statement || units.len() > 1 || units[0].indent > 0;
        let max_blanks = self.o.p.max_consecutive_blank_lines() as usize;
        let mut last_indent = 0;
        for (ui, unit) in units.iter().enumerate() {
            let unit_items = &items[unit.start..unit.end];
            if unit_items.is_empty() {
                continue;
            }
            last_indent = unit.indent;
            self.w.newline(unit.indent, 0);
            if ui > 0 {
                let blanks = unit_items[0].newlines_before.saturating_sub(1) as usize;
                self.w.blank_lines(blanks.min(max_blanks));
            }
            let semicolon = stmt.semicolon.is_some() && ui + 1 == units.len();
            self.emit_unit(unit_items, unit.indent, unit.layout, multi, semicolon);
        }

        if stmt.semicolon.is_some() {
            match self.o.p.semicolon_style {
                SemicolonStyle::EndOfStatement => {
                    self.w.join();
                    self.w.push(";");
                }
                SemicolonStyle::OwnLine => {
                    self.w.newline(last_indent, 0);
                    self.w.push(";");
                }
            }
        }
    }

    /// One unit of a statement (see [`Scanner`]): a whole plain statement,
    /// or a header line, block word, or body statement of a routine.
    /// `semicolon` says the statement's `;` follows this unit.
    fn emit_unit(
        &mut self,
        items: &[Item<'a>],
        indent: usize,
        layout: Layout,
        multi_statement: bool,
        semicolon: bool,
    ) {
        let nodes = build_tree(items, self.o.is_clickhouse);
        // Whole-statement one-liner shortcuts. A script of several statements
        // lays each query out in full, except a `SELECT` with no clause after
        // its list (`SELECT 1;`, `SELECT @n = COUNT(*)`): that is a constant
        // or an assignment, and breaking it in two reads as a mistake.
        let short_query = !multi_statement || is_clauseless_select(&nodes);
        let shortcut_limit = if short_query && self.o.p.keep_short_queries_on_one_line {
            Some(self.o.p.short_query_max_length().max(0) as usize)
        } else if self.o.p.major_clause_placement == MajorClausePlacement::CompactWhenShort {
            Some(self.o.max_line())
        } else {
            None
        };
        // `dml_style` on INSERT/UPDATE/DELETE/MERGE: Compact puts the whole
        // statement on one line whenever it fits the line length; Expanded
        // asks for one column/value per line, so it opts out of one-liners.
        let compact_limit = match self.o.p.dml_style {
            _ if !is_dml_statement(&nodes) => shortcut_limit,
            DmlStyle::Standard => shortcut_limit,
            DmlStyle::Compact => Some(shortcut_limit.unwrap_or(0).max(self.o.max_line())),
            DmlStyle::Expanded => None,
        };
        let lead = indent * self.o.indent_unit_width();
        // One-line block comments standing on their own line(s) above the
        // statement stay there; only the statement itself becomes a
        // one-liner (`/* x */` then `SELECT 1;`, never `/* x */ SELECT 1;`).
        let own_line_comments = nodes
            .iter()
            .take_while(|n| {
                n.is_comment()
                    && !n.contains_line_comment()
                    && matches!(n, Node::Tok(it) if !it.tok.text.contains('\n'))
            })
            .count();
        let peel = own_line_comments > 0
            && nodes
                .get(own_line_comments)
                .is_some_and(|n| n.newlines_before() > 0);
        let body = if peel {
            &nodes[own_line_comments..]
        } else {
            &nodes[..]
        };
        if let Some(limit) = compact_limit
            && let Some(char_len) = self
                .render_compact_into_buf(body, limit.saturating_sub(lead + usize::from(semicolon)))
            && lead + char_len + usize::from(semicolon) <= limit
        {
            if peel {
                let ctx = Ctx {
                    clause_indent: indent,
                    clause_extra: 0,
                    top_level: true,
                };
                for comment in &nodes[..own_line_comments] {
                    self.emit_node(comment, &ctx);
                }
                self.w.newline(indent, 0);
            }
            self.w.push(&self.compact_buf);
            return;
        }

        let ctx = Ctx {
            clause_indent: indent,
            clause_extra: 0,
            top_level: true,
        };
        match layout {
            Layout::Flat => self.emit_flow(&nodes, &ctx),
            Layout::Auto => self.emit_query_block(&nodes, &ctx),
        }
    }

    /// Render `nodes` as a single line into `self.compact_buf` when it has no
    /// line comments and fits within `max_chars` characters, returning its
    /// character length. Reuses `self.compact_buf` and `self.w.text_buf` with
    /// zero per-call heap allocations.
    fn render_compact_into_buf(&mut self, nodes: &[Node<'a>], max_chars: usize) -> Option<usize> {
        self.render_compact_core(nodes, max_chars, true)
    }

    /// Shared core for [`Self::render_compact_into_buf`] and
    /// [`Self::measure_nodes_within`]. When `copy_to_buf` is `false`, returns
    /// only the character count without copying the rendered text.
    fn render_compact_core(
        &mut self,
        nodes: &[Node<'a>],
        max_chars: usize,
        copy_to_buf: bool,
    ) -> Option<usize> {
        if nodes.iter().any(|n| n.contains_line_comment()) {
            return None;
        }
        let lines_len = self.w.lines.len();
        let text_len = self.w.text_buf.len();
        let aligns_len = self.w.aligns.len();
        let saved_align_tags = self.w.align_tags_used;
        let saved_cur = self.w.cur;
        let saved_started = self.w.started;
        let saved_pending = self.w.pending_space;
        let saved_join = self.w.force_join;
        let saved_blanks = self.w.pending_blank_lines;
        let saved_last = self.w.last;
        let saved_dot = self.after_dot;
        let saved_cast = self.after_cast_op;
        let saved_cap = self.compact_cap;
        let saved_floor = self.compact_lines_floor;
        let saved_abandoned = self.compact_abandoned;

        self.w.cur = OutLine {
            text_start: text_len,
            text_end: text_len,
            aligns_start: aligns_len,
            aligns_end: aligns_len,
            ..OutLine::default()
        };
        self.w.started = false;
        self.w.pending_space = false;
        self.w.force_join = false;
        self.w.pending_blank_lines = 0;
        self.w.last = LastTok::None;
        self.compact_lines_floor = lines_len;
        self.compact_cap = (max_chars < usize::MAX).then_some(max_chars);
        self.compact_abandoned = false;

        let ctx = Ctx {
            clause_indent: 0,
            clause_extra: 0,
            top_level: false,
        };
        self.emit_flow_compact(nodes, &ctx);

        let ok = !self.compact_abandoned
            && self.w.lines.len() == lines_len
            && self.w.cur.char_len <= max_chars;
        let char_len = self.w.cur.char_len;
        if ok && copy_to_buf {
            self.compact_buf.clear();
            self.compact_buf
                .push_str(&self.w.text_buf[self.w.cur.text_start..self.w.cur.text_end]);
            self.compact_last = self.w.last;
        }

        self.w.lines.truncate(lines_len);
        self.w.text_buf.truncate(text_len);
        self.w.aligns.truncate(aligns_len);
        self.w.align_tags_used = saved_align_tags;
        self.w.cur = saved_cur;
        self.w.started = saved_started;
        self.w.pending_space = saved_pending;
        self.w.force_join = saved_join;
        self.w.pending_blank_lines = saved_blanks;
        self.w.last = saved_last;
        self.after_dot = saved_dot;
        self.after_cast_op = saved_cast;
        self.compact_cap = saved_cap;
        self.compact_lines_floor = saved_floor;
        self.compact_abandoned = saved_abandoned;

        ok.then_some(char_len)
    }

    // -- query block (a list of clauses) ------------------------------------

    fn emit_query_block(&mut self, nodes: &[Node<'a>], ctx: &Ctx) {
        let clauses = segment_clauses(nodes);
        let preserve_breaks =
            self.o.p.major_clause_placement == MajorClausePlacement::PreserveExisting;
        self.w.new_scope();
        for (ci, clause) in clauses.iter().enumerate() {
            if ci > 0 {
                let break_here = if preserve_breaks {
                    clause.nodes[0].newlines_before() > 0
                } else {
                    true
                };
                if break_here {
                    if self.o.p.blank_line_before_major_clauses && ctx.top_level {
                        self.w.newline(ctx.clause_indent, ctx.clause_extra);
                        self.w.blank_lines(1);
                    }
                    if clause.kind == ClauseKind::MergeWhen && self.o.p.merge_section_separation {
                        self.w.newline(ctx.clause_indent, ctx.clause_extra);
                        self.w.blank_lines(1);
                    }
                    self.w.newline(ctx.clause_indent, ctx.clause_extra);
                } else {
                    self.w.space();
                }
            }
            self.emit_clause(clause, ctx);
        }
    }

    fn emit_clause(&mut self, clause: &Clause<'a, '_>, ctx: &Ctx) {
        match clause.kind {
            ClauseKind::Select => self.emit_select_clause(clause.nodes, ctx),
            ClauseKind::GroupBy | ClauseKind::OrderBy => {
                self.emit_order_group_clause(clause.nodes, ctx)
            }
            ClauseKind::Where | ClauseKind::Having => self.emit_condition_clause(clause.nodes, ctx),
            ClauseKind::From => self.emit_from_clause(clause.nodes, ctx),
            ClauseKind::UpdateSet => self.emit_update_set_clause(clause.nodes, ctx),
            ClauseKind::MergeWhen => self.emit_merge_when_clause(clause.nodes, ctx),
            ClauseKind::Values => self.emit_values_clause(clause.nodes, ctx),
            ClauseKind::With => self.emit_with_clause(clause.nodes, ctx),
            ClauseKind::Into => self.emit_into_clause(clause.nodes, ctx),
            _ => self.emit_flow(clause.nodes, ctx),
        }
    }

    // -- SELECT … INTO / FETCH … INTO ----------------------------------------

    /// `[BULK COLLECT] INTO [STRICT]` then the target list, laid out like the
    /// SELECT list. A single target (one variable, or T-SQL's new table)
    /// stays on the keyword line.
    fn emit_into_clause(&mut self, nodes: &[Node<'a>], ctx: &Ctx) {
        let mut i = 0;
        while i < nodes.len() {
            if nodes[i].is_comment()
                || ["bulk", "collect", "into", "strict"]
                    .iter()
                    .any(|w| nodes[i].is_word(w))
            {
                self.emit_node(&nodes[i], ctx);
                i += 1;
                continue;
            }
            break;
        }
        let list = &nodes[i..];
        if list.is_empty() {
            return;
        }
        let several = list.iter().any(|n| n.is_kind(TokenKind::Comma));
        self.emit_list(
            list,
            select_layout(self.o.p.select_column_layout),
            ctx,
            ListOpts {
                break_before_first: self.o.p.break_after_select && several,
                align_aliases: false,
                align_assign: false,
            },
        );
    }

    // -- SELECT --------------------------------------------------------------

    fn emit_select_clause(&mut self, nodes: &[Node<'a>], ctx: &Ctx) {
        // `SELECT [DISTINCT|ALL|TOP n]`, then the column list.
        let mut i = 0;
        let mut buf = [0u8; 16];
        while i < nodes.len() {
            if nodes[i].is_comment() {
                self.emit_node(&nodes[i], ctx);
                i += 1;
                continue;
            }
            let Some(w) = (match &nodes[i] {
                Node::Tok(item) => word_text(&item.tok).and_then(|w| fold_ascii_lower(w, &mut buf)),
                _ => None,
            }) else {
                break;
            };
            match w {
                "select" | "distinct" | "all" => {
                    self.emit_node(&nodes[i], ctx);
                    i += 1;
                }
                "top" => {
                    self.emit_node(&nodes[i], ctx);
                    i += 1;
                    // TOP n / TOP (n) [PERCENT]
                    while i < nodes.len()
                        && (matches!(
                            &nodes[i],
                            Node::Tok(it) if matches!(it.tok.kind, TokenKind::Number(_))
                        ) || matches!(&nodes[i], Node::Paren { .. })
                            || nodes[i].is_word("percent"))
                    {
                        self.emit_node(&nodes[i], ctx);
                        i += 1;
                    }
                }
                _ => break,
            }
        }
        let list = &nodes[i..];
        if list.is_empty() {
            return;
        }

        let layout = select_layout(self.o.p.select_column_layout);
        self.emit_list(
            list,
            layout,
            ctx,
            ListOpts {
                break_before_first: self.o.p.break_after_select,
                align_aliases: self.o.p.align_column_aliases,
                align_assign: false,
            },
        );
    }

    // -- GROUP BY / ORDER BY -------------------------------------------------

    fn emit_order_group_clause(&mut self, nodes: &[Node<'a>], ctx: &Ctx) {
        let mut i = 0;
        let mut seen_by = false;
        while i < nodes.len() {
            if nodes[i].is_comment() {
                self.emit_node(&nodes[i], ctx);
                i += 1;
                continue;
            }
            if let Node::Tok(item) = &nodes[i]
                && let Some(w) = word_text(&item.tok)
            {
                let is_by = w.eq_ignore_ascii_case("by");
                if w.eq_ignore_ascii_case("group")
                    || w.eq_ignore_ascii_case("order")
                    || (!seen_by && is_by)
                {
                    if is_by {
                        seen_by = true;
                    }
                    self.emit_node(&nodes[i], ctx);
                    i += 1;
                    continue;
                }
            }
            break;
        }
        let list = &nodes[i..];
        if list.is_empty() {
            return;
        }
        let layout = match self.o.p.order_group_layout {
            OrderGroupLayout::MatchSelectList => select_layout(self.o.p.select_column_layout),
            OrderGroupLayout::Inline => ListLayout::Wrap,
            OrderGroupLayout::Stacked => ListLayout::Stacked,
            OrderGroupLayout::PreserveExisting => ListLayout::PreserveSource,
        };
        self.emit_list(
            list,
            layout,
            ctx,
            ListOpts {
                break_before_first: self.o.p.break_after_select && layout == ListLayout::Stacked,
                align_aliases: false,
                align_assign: false,
            },
        );
    }

    // -- WHERE / HAVING / ON conditions ---------------------------------------

    fn emit_condition_clause(&mut self, nodes: &[Node<'a>], ctx: &Ctx) {
        let new_line = self.o.p.where_condition_placement == ClauseBodyPlacement::NewLineIndented;
        let i = self.emit_clause_keyword(nodes, ctx, new_line);
        let body = &nodes[i..];
        let item_indent = ctx.cont_indent(self.o);
        // `where_condition_placement`: the first condition starts its own
        // line at the same indent as the AND/OR lines after it.
        if new_line && !body.is_empty() {
            self.w.newline(item_indent, ctx.clause_extra);
        }
        self.emit_condition_list(body, ctx, item_indent);
    }

    /// Emit a clause's single leading keyword plus the comments attached
    /// before it; returns the index of the first body node. With
    /// `keep_trailing_comments`, comments that trailed the keyword on its
    /// source line stay on the keyword's line (the body is about to move to
    /// a line of its own).
    fn emit_clause_keyword(
        &mut self,
        nodes: &[Node<'a>],
        ctx: &Ctx,
        keep_trailing_comments: bool,
    ) -> usize {
        let mut i = 0;
        while i < nodes.len() {
            let is_kw = matches!(&nodes[i], Node::Tok(it) if word_text(&it.tok).is_some());
            self.emit_node(&nodes[i], ctx);
            i += 1;
            if is_kw {
                break;
            }
        }
        if keep_trailing_comments {
            while i < nodes.len() && nodes[i].is_comment() && nodes[i].newlines_before() == 0 {
                self.emit_node(&nodes[i], ctx);
                i += 1;
            }
        }
        i
    }

    /// Split `cond` at top-level AND/OR (skipping BETWEEN…AND pairs and
    /// CASE…END spans) and lay the groups out per
    /// `boolean_operator_placement`.
    fn emit_condition_list(&mut self, cond: &[Node<'a>], ctx: &Ctx, item_indent: usize) {
        // Indices of splitting AND/OR operators.
        let mut ops: Vec<usize> = Vec::new();
        let mut between_pending = false;
        let mut case_depth = 0usize;
        for (idx, n) in cond.iter().enumerate() {
            if n.is_word("case") {
                case_depth += 1;
            } else if n.is_word("end") && case_depth > 0 {
                case_depth -= 1;
            } else if case_depth == 0 && n.is_word("between") {
                between_pending = true;
            } else if case_depth == 0 && (n.is_word("and") || n.is_word("or")) {
                if between_pending && n.is_word("and") {
                    between_pending = false;
                    continue;
                }
                ops.push(idx);
            }
        }
        // Groups: the leading run plus one per operator.
        let mut groups: Vec<(Option<usize>, std::ops::Range<usize>)> = Vec::new();
        let mut prev_end = 0usize;
        for &op in &ops {
            groups.push((None, prev_end..op));
            prev_end = op + 1;
        }
        groups.push((None, prev_end..cond.len()));
        for (k, g) in groups.iter_mut().enumerate() {
            if k > 0 {
                g.0 = Some(ops[k - 1]);
            }
        }
        if groups.len() == 1 {
            self.emit_condition_group(&cond[groups[0].1.clone()], ctx, item_indent);
            return;
        }

        // parenthesize_mixed_boolean_logic: with both AND and OR present at
        // this level, wrap maximal AND-runs in parens.
        let op_is = |i: Option<usize>, target: &str| -> bool {
            i.is_some_and(|idx| cond[idx].is_word(target))
        };
        let has_and = groups.iter().any(|(op, _)| op_is(*op, "and"));
        let has_or = groups.iter().any(|(op, _)| op_is(*op, "or"));
        // A condition still being typed (`… AND b OR`) is left as written:
        // the parens would land differently once the operand arrives.
        let dangling = groups.last().is_some_and(|(_, range)| range.is_empty());
        let parenthesize =
            self.o.p.parenthesize_mixed_boolean_logic && has_and && has_or && !dangling;

        let placement = self.o.p.boolean_operator_placement;
        self.w.new_scope();

        let mut k = 0usize;
        while k < groups.len() {
            let (op, range) = groups[k].clone();

            // Extent of the AND-run starting at k (for parenthesizing).
            let mut run_end = k + 1;
            while parenthesize && run_end < groups.len() && op_is(groups[run_end].0, "and") {
                run_end += 1;
            }
            let wrap_run = parenthesize && run_end - k > 1 && {
                // Wrap only AND-runs that are OR operands (i.e. the run is
                // bounded by OR or by the ends).
                !op_is(op, "and")
            };

            if let Some(op_idx) = op {
                self.emit_boolean_op(&cond[op_idx], placement, item_indent, ctx);
            }

            if wrap_run {
                // The inserted parentheses are written exactly as the next
                // pass will lay out the parenthesized group it then reads (a
                // plain `( … )` flowing inline), so a second format changes
                // nothing.
                let run = range.start..groups[run_end - 1].1.end;
                self.w.push("(");
                self.w.join();
                self.w.last = LastTok::Open;
                self.emit_flow(&cond[run], ctx);
                self.w.join();
                self.w.push(")");
                self.w.last = LastTok::Operand;
                k = run_end;
            } else {
                self.emit_condition_group(&cond[range], ctx, item_indent);
                k += 1;
            }
        }
    }

    fn emit_boolean_op(
        &mut self,
        op: &Node<'a>,
        placement: BooleanOperatorPlacement,
        item_indent: usize,
        ctx: &Ctx,
    ) {
        match placement {
            BooleanOperatorPlacement::LineLeading => {
                self.w.newline(item_indent, ctx.clause_extra);
                self.emit_node(op, ctx);
            }
            BooleanOperatorPlacement::LineTrailing => {
                self.emit_node(op, ctx);
                self.w.newline(item_indent, ctx.clause_extra);
            }
            BooleanOperatorPlacement::PreserveExisting => {
                if op.newlines_before() > 0 {
                    self.w.newline(item_indent, ctx.clause_extra);
                }
                self.emit_node(op, ctx);
            }
        }
    }

    fn emit_condition_group(&mut self, grp: &[Node<'a>], ctx: &Ctx, _item_indent: usize) {
        if self.o.p.align_comparison_operators {
            let mut tagged = false;
            let mut i = 0usize;
            while i < grp.len() {
                if grp[i].is_word("case") {
                    let end = find_case_end(grp, i);
                    self.emit_case(&grp[i..end], ctx);
                    i = end;
                    continue;
                }
                if !tagged
                    && let Node::Tok(item) = &grp[i]
                    && item.tok.kind == TokenKind::Operator
                    && matches!(
                        item.tok.text,
                        "=" | "<" | ">" | "<=" | ">=" | "<>" | "!=" | "!<" | "!>"
                    )
                {
                    self.w.mark(AlignTag::Comparison);
                    tagged = true;
                }
                self.emit_node(&grp[i], ctx);
                i += 1;
            }
        } else {
            self.emit_flow(grp, ctx);
        }
    }

    // -- FROM and JOINs -------------------------------------------------------

    fn emit_from_clause(&mut self, nodes: &[Node<'a>], ctx: &Ctx) {
        // Segment into FROM+first table, then join phrases.
        let mut segments: Vec<(usize, usize)> = Vec::new();
        let mut seg_start = 0usize;
        for i in 0..nodes.len() {
            if i > 0 && self.join_phrase_start(nodes, i) {
                segments.push((seg_start, i));
                seg_start = i;
            }
        }
        segments.push((seg_start, nodes.len()));

        // `from_table_placement`: with the first table on its own indented
        // line, JOINs line up with it (and ON indents from there) so the
        // whole table list reads as one indented block under FROM.
        let table_on_new_line =
            self.o.p.from_table_placement == ClauseBodyPlacement::NewLineIndented;
        let join_indent = match self.o.p.join_layout {
            _ if table_on_new_line => ctx.cont_indent(self.o),
            JoinLayout::Aligned | JoinLayout::Compact => ctx.clause_indent,
            JoinLayout::Stacked => ctx.cont_indent(self.o),
        };
        let on_base = if table_on_new_line {
            join_indent
        } else {
            ctx.clause_indent
        };

        for (si, &(s, e)) in segments.iter().enumerate() {
            let seg = &nodes[s..e];
            if seg.is_empty() {
                continue;
            }
            if si == 0 && table_on_new_line {
                let k = self.emit_clause_keyword(seg, ctx, true);
                let rest = &seg[k..];
                if !rest.is_empty() {
                    self.w.newline(ctx.cont_indent(self.o), ctx.clause_extra);
                }
                self.emit_join_segment(rest, ctx, false, on_base);
                continue;
            }
            if si > 0 {
                let compact_ok = self.o.p.join_layout == JoinLayout::Compact
                    && !seg.iter().any(|n| n.contains_line_comment());
                if compact_ok {
                    let max_line = self.o.max_line();
                    let fits = if max_line == usize::MAX && !seg.iter().any(|n| n.is_comment()) {
                        true
                    } else {
                        let avail = max_line.saturating_sub(self.w.cur_width() + 1);
                        let len = self.measure_nodes_within(seg, avail);
                        self.w.cur_width() + 1 + len <= max_line
                    };
                    if fits {
                        self.w.space();
                    } else {
                        self.w.newline(join_indent, ctx.clause_extra);
                    }
                } else {
                    self.w.newline(join_indent, ctx.clause_extra);
                }
            }
            self.emit_join_segment(seg, ctx, si > 0, on_base);
        }
    }

    fn join_phrase_start(&self, nodes: &[Node<'a>], i: usize) -> bool {
        let Node::Tok(item) = &nodes[i] else {
            return false;
        };
        let Some(w) = word_text(&item.tok) else {
            return false;
        };
        let mut buf = [0u8; 16];
        let Some(lower) = fold_ascii_lower(w, &mut buf) else {
            return false;
        };
        let mut pbuf = [0u8; 16];
        let prev = nodes[..i]
            .iter()
            .rev()
            .find(|n| !n.is_comment())
            .and_then(|n| match n {
                Node::Tok(it) => word_text(&it.tok).and_then(|w| fold_ascii_lower(w, &mut pbuf)),
                _ => None,
            });
        match lower {
            "join" => !matches!(
                prev,
                Some(
                    "inner"
                        | "left"
                        | "right"
                        | "full"
                        | "outer"
                        | "cross"
                        | "natural"
                        | "array"
                        | "global"
                        | "any"
                        | "all"
                        | "asof"
                        | "semi"
                        | "anti"
                )
            ),
            "array" => {
                prev != Some("left")
                    && nodes[i + 1..]
                        .iter()
                        .find(|n| !n.is_comment())
                        .is_some_and(|n| n.is_word("join"))
            }
            "global" | "asof" => nodes[i + 1..]
                .iter()
                .filter(|n| !n.is_comment())
                .take(3)
                .any(|n| n.is_word("join")),
            "any" | "all" | "semi" | "anti" => {
                !matches!(prev, Some("global" | "left" | "right" | "inner" | "full"))
                    && nodes[i + 1..]
                        .iter()
                        .filter(|n| !n.is_comment())
                        .take(2)
                        .any(|n| n.is_word("join"))
            }
            "inner" | "left" | "right" | "full" | "cross" | "natural" => {
                !matches!(prev, Some("global" | "any" | "all" | "asof"))
                    && nodes[i + 1..]
                        .iter()
                        .filter(|n| !n.is_comment())
                        .take(2)
                        .any(|n| n.is_word("join") || n.is_word("outer"))
            }
            "apply" => false,
            _ => false,
        }
    }

    /// `on_base` is the indent ON lines measure from (`indent_join_on` adds
    /// one continuation step to it).
    fn emit_join_segment(&mut self, seg: &[Node<'a>], ctx: &Ctx, is_join: bool, on_base: usize) {
        let on_pos = seg.iter().position(|n| n.is_word("on"));
        let (head, on_part) = match on_pos {
            Some(p) if is_join => (&seg[..p], Some(&seg[p..])),
            _ => (seg, None),
        };
        self.emit_flow(head, ctx);
        if let Some(on_part) = on_part {
            let on_indent = if self.o.p.indent_join_on {
                on_base + cont_units(self.o)
            } else {
                on_base
            };
            match self.o.p.on_clause_placement {
                OnClausePlacement::AfterJoin => {}
                OnClausePlacement::OnNewLine => {
                    self.w.newline(on_indent, ctx.clause_extra);
                }
                OnClausePlacement::PreserveExisting => {
                    if on_part[0].newlines_before() > 0 {
                        self.w.newline(on_indent, ctx.clause_extra);
                    }
                }
            }
            self.emit_node(&on_part[0], ctx);
            let cond = &on_part[1..];
            if self.o.p.multi_condition_on {
                self.emit_condition_list(cond, ctx, on_indent + cont_units(self.o));
            } else {
                self.emit_flow(cond, ctx);
            }
        }
    }

    // -- UPDATE … SET ---------------------------------------------------------

    fn emit_update_set_clause(&mut self, nodes: &[Node<'a>], ctx: &Ctx) {
        let mut i = 0;
        while i < nodes.len() {
            let is_set = nodes[i].is_word("set");
            self.emit_node(&nodes[i], ctx);
            i += 1;
            if is_set {
                break;
            }
        }
        self.emit_list(
            &nodes[i..],
            ListLayout::Stacked,
            ctx,
            ListOpts {
                break_before_first: self.o.p.dml_style == DmlStyle::Expanded,
                align_aliases: false,
                align_assign: self.o.p.align_set_operators,
            },
        );
    }

    /// `WHEN [NOT] MATCHED [AND …] THEN UPDATE SET …` / `… THEN INSERT …` /
    /// `… THEN DELETE`. Expanded DML stacks the SET assignments one per line
    /// like an UPDATE statement's; otherwise the clause flows.
    fn emit_merge_when_clause(&mut self, nodes: &[Node<'a>], ctx: &Ctx) {
        let set_pos = nodes
            .windows(2)
            .position(|pair| pair[0].is_word("update") && pair[1].is_word("set"));
        let stacked = self.o.p.dml_style == DmlStyle::Expanded
            && set_pos.is_some_and(|p| nodes[p + 2..].iter().any(|n| n.is_kind(TokenKind::Comma)));
        let Some(set) = set_pos.filter(|_| stacked) else {
            self.emit_flow(nodes, ctx);
            return;
        };
        self.emit_flow(&nodes[..set + 2], ctx);
        self.emit_list(
            &nodes[set + 2..],
            ListLayout::Stacked,
            ctx,
            ListOpts {
                break_before_first: true,
                align_aliases: false,
                align_assign: self.o.p.align_set_operators,
            },
        );
    }

    // -- VALUES ---------------------------------------------------------------

    fn emit_values_clause(&mut self, nodes: &[Node<'a>], ctx: &Ctx) {
        let mut i = 0;
        while i < nodes.len() && !matches!(&nodes[i], Node::Paren { .. }) {
            self.emit_node(&nodes[i], ctx);
            i += 1;
        }
        let tuples = &nodes[i..];
        if tuples.is_empty() {
            return;
        }

        let stacked = self.o.p.values_style == ValuesStyle::Stacked;
        // `dml_style: Expanded` puts each value of a tuple on its own line,
        // which supersedes row alignment.
        let expanded = self.o.p.dml_style == DmlStyle::Expanded;
        let aligned = if self.o.p.align_values_rows && stacked && !expanded {
            self.prepare_aligned_values(tuples)
        } else {
            None
        };

        let tuple_indent = ctx.cont_indent(self.o);
        let mut first_tuple = true;
        let mut tuple_idx = 0usize;
        for n in tuples.iter() {
            match n {
                Node::Paren {
                    children,
                    has_close,
                    ..
                } => {
                    let ti = tuple_idx;
                    tuple_idx += 1;
                    if first_tuple {
                        if stacked {
                            self.w.newline(tuple_indent, ctx.clause_extra);
                        } else {
                            self.w.space();
                        }
                        first_tuple = false;
                    }
                    if expanded && children.iter().any(|c| c.is_kind(TokenKind::Comma)) {
                        self.emit_paren_one_per_line(children, *has_close, ctx);
                    } else if let (Some(aligned), true) = (&aligned, *has_close) {
                        self.emit_tuple_aligned(aligned, ti);
                        self.w.last = LastTok::Operand;
                    } else {
                        self.w.push("(");
                        self.w.join();
                        self.w.last = LastTok::Open;
                        self.emit_flow_compact(children, ctx);
                        if *has_close {
                            self.w.join();
                            self.w.push(")");
                            self.w.last = LastTok::Operand;
                        }
                    }
                }
                Node::Tok(item) if item.tok.kind == TokenKind::Comma => {
                    self.w.join();
                    self.w.push(",");
                    self.w.last = LastTok::Open;
                    if stacked {
                        self.w.newline(tuple_indent, ctx.clause_extra);
                    } else {
                        self.w.maybe_wrap(8, tuple_indent, ctx.clause_extra);
                        self.w.space();
                    }
                }
                other => self.emit_node(other, ctx),
            }
        }
    }

    /// Render every cell of every VALUES tuple once into a flat arena and
    /// measure the column widths in the same pass.
    fn prepare_aligned_values(&mut self, tuples: &[Node<'a>]) -> Option<AlignedValues> {
        let mut buf = String::new();
        let mut widths: Vec<usize> = Vec::new();
        let mut cells: Vec<(Range<usize>, usize)> = Vec::new();
        let mut tuple_ranges: Vec<Range<usize>> = Vec::new();
        for n in tuples {
            if let Node::Paren { children, .. } = n {
                if children.iter().any(|c| c.contains_line_comment()) {
                    return None;
                }
                let t_start = cells.len();
                for (idx, (elem, _)) in split_commas(children).into_iter().enumerate() {
                    let w = self.render_compact_into_buf(elem, usize::MAX)?;
                    let start = buf.len();
                    buf.push_str(&self.compact_buf);
                    cells.push((start..buf.len(), w));
                    if idx >= widths.len() {
                        widths.push(w);
                    } else if widths[idx] < w {
                        widths[idx] = w;
                    }
                }
                tuple_ranges.push(t_start..cells.len());
            }
        }
        if tuple_ranges.is_empty() {
            None
        } else {
            Some(AlignedValues {
                buf,
                widths,
                cells,
                tuple_ranges,
            })
        }
    }

    fn emit_tuple_aligned(&mut self, aligned: &AlignedValues, tuple_idx: usize) {
        let range = aligned.tuple_ranges[tuple_idx].clone();
        let tuple_cells = &aligned.cells[range];
        let count = tuple_cells.len();
        self.w.push_with(|out| {
            out.push('(');
            for (idx, (cell_range, char_w)) in tuple_cells.iter().enumerate() {
                out.push_str(&aligned.buf[cell_range.clone()]);
                if idx + 1 < count {
                    let pad = aligned
                        .widths
                        .get(idx)
                        .copied()
                        .unwrap_or(0)
                        .saturating_sub(*char_w);
                    out.push(',');
                    out.push(' ');
                    push_spaces(out, pad);
                }
            }
            out.push(')');
        });
    }

    // -- WITH / CTEs ----------------------------------------------------------

    fn emit_with_clause(&mut self, nodes: &[Node<'a>], ctx: &Ctx) {
        let mut i = 0;
        // Comments right before `WITH` belong to the clause: they print
        // ahead of it, not as the first CTE (which indented `WITH` itself
        // into the CTE list).
        while i < nodes.len() && nodes[i].is_comment() {
            self.emit_node(&nodes[i], ctx);
            i += 1;
        }
        while i < nodes.len() && (nodes[i].is_word("with") || nodes[i].is_word("recursive")) {
            self.emit_node(&nodes[i], ctx);
            i += 1;
        }
        let list = &nodes[i..];
        let cte_indent = if self.o.p.new_line_after_with {
            ctx.cont_indent(self.o)
        } else {
            ctx.clause_indent
        };
        if self.o.p.new_line_after_with {
            self.w.newline(cte_indent, ctx.clause_extra);
        }

        let elems = split_commas(list);
        for (ei, (elem, _)) in elems.into_iter().enumerate() {
            if ei > 0 {
                match self.o.p.comma_style {
                    CommaStyle::Leading => {
                        self.w.newline(cte_indent, ctx.clause_extra);
                        self.w.push(", ");
                        self.w.join();
                    }
                    _ => {
                        self.w.join();
                        self.w.push(",");
                        self.w.newline(cte_indent, ctx.clause_extra);
                    }
                }
            }
            if self.o.p.cte_style == CteStyle::Inline && self.emit_cte_inline(elem) {
                continue;
            }
            self.emit_flow(elem, ctx);
        }
    }

    /// `cte_style: Inline`: the whole `name AS (…)` on the current line when
    /// it has no line comment and fits the line length. False when it
    /// doesn't, so the caller falls back to the stacked layout.
    fn emit_cte_inline(&mut self, elem: &[Node<'a>]) -> bool {
        let sep = usize::from(!self.w.cur_is_empty());
        let max_line = self.o.max_line();
        let avail = max_line.saturating_sub(self.w.cur_width() + sep);
        let Some(char_len) = self.render_compact_into_buf(elem, avail) else {
            return false;
        };
        if self.w.cur_width() + sep + char_len > max_line {
            return false;
        }
        self.w.space();
        self.w.push(&self.compact_buf);
        self.w.space();
        self.w.last = LastTok::Operand;
        true
    }

    // -- generic flow ----------------------------------------------------------

    fn emit_flow(&mut self, nodes: &[Node<'a>], ctx: &Ctx) {
        let mut i = 0usize;
        while i < nodes.len() {
            if nodes[i].is_word("case") {
                let end = find_case_end(nodes, i);
                self.emit_case(&nodes[i..end], ctx);
                i = end;
                continue;
            }
            self.emit_node(&nodes[i], ctx);
            i += 1;
        }
    }

    /// Flow with no line breaks — used by compact rendering. Line comments
    /// must have been excluded by the caller.
    fn emit_flow_compact(&mut self, nodes: &[Node<'a>], ctx: &Ctx) {
        for n in nodes {
            if let Some(cap) = self.compact_cap {
                // `render_compact_core`: past the char cap, or a line break
                // happened, means no one-liner; stop here.
                if self.compact_abandoned
                    || self.w.cur.char_len > cap
                    || self.w.lines.len() > self.compact_lines_floor
                {
                    self.compact_abandoned = true;
                    return;
                }
            }
            self.emit_node_compact(n, ctx);
        }
    }

    // -- CASE ------------------------------------------------------------------

    fn emit_case(&mut self, nodes: &[Node<'a>], ctx: &Ctx) {
        let style = self.o.p.case_expression_style;
        let try_compact = match style {
            CaseExpressionStyle::Stacked => false,
            CaseExpressionStyle::Compact => !nodes.iter().any(|n| n.contains_line_comment()),
            CaseExpressionStyle::PreserveExisting => {
                !nodes.iter().any(|n| n.contains_line_comment())
                    && !nodes.iter().skip(1).any(|n| n.newlines_before() > 0)
            }
        };
        if try_compact {
            // Preserve-existing keeps a one-line CASE whatever its length.
            let max_line = self.o.max_line();
            let cap = if style == CaseExpressionStyle::PreserveExisting {
                usize::MAX
            } else {
                max_line.saturating_sub(self.w.cur_width() + 1)
            };
            if let Some(char_len) = self.render_compact_into_buf(nodes, cap) {
                let fits = style == CaseExpressionStyle::PreserveExisting
                    || self.w.cur_width() + 1 + char_len <= max_line;
                if fits {
                    self.w.push(&self.compact_buf);
                    self.w.last = LastTok::Operand;
                    return;
                }
            }
        }

        // Stacked: WHEN/ELSE one continuation in from the CASE line, END back
        // at the CASE line's indent.
        let case_indent = self.w.cur.indent;
        let case_extra = self.w.cur.extra;
        let when_indent = case_indent + cont_units(self.o);

        let mut i = 0usize;
        while i < nodes.len() {
            let n = &nodes[i];
            if i > 0 && n.is_word("case") {
                let end = find_case_end(nodes, i);
                self.emit_case(&nodes[i..end], ctx);
                i = end;
                continue;
            }
            if n.is_word("when") || n.is_word("else") {
                self.w.newline(when_indent, case_extra);
            } else if n.is_word("end") {
                self.w.newline(case_indent, case_extra);
            }
            self.emit_node(n, ctx);
            i += 1;
        }
    }

    // -- node emission ----------------------------------------------------------

    fn emit_node(&mut self, node: &Node<'a>, ctx: &Ctx) {
        match node {
            Node::Tok(item) => self.emit_item(item, ctx, false),
            Node::Paren {
                kind,
                children,
                has_close,
                ..
            } => self.emit_paren(*kind, children, *has_close, ctx, false),
        }
    }

    fn emit_node_compact(&mut self, node: &Node<'a>, ctx: &Ctx) {
        match node {
            Node::Tok(item) => self.emit_item(item, ctx, true),
            Node::Paren {
                kind,
                children,
                has_close,
                ..
            } => self.emit_paren(*kind, children, *has_close, ctx, true),
        }
    }

    fn emit_paren(
        &mut self,
        kind: ParenKind,
        children: &[Node<'a>],
        has_close: bool,
        ctx: &Ctx,
        compact: bool,
    ) {
        // Separator before `(`: function calls follow the pref; everything
        // else keeps the natural space after a word/operator.
        if kind == ParenKind::FunctionArgs && !self.o.p.space_before_function_parentheses {
            self.w.join();
        }

        if compact {
            self.w.push("(");
            self.w.join();
            self.w.last = LastTok::Open;
            if kind == ParenKind::DdlBody {
                self.ddl_body_depth += 1;
            }
            self.emit_flow_compact(children, ctx);
            if kind == ParenKind::DdlBody {
                self.ddl_body_depth -= 1;
            }
            if has_close {
                self.w.join();
                self.w.push(")");
                self.w.last = LastTok::Operand;
            }
            return;
        }

        match kind {
            ParenKind::Subquery => self.emit_subquery(children, has_close, ctx),
            ParenKind::FunctionArgs => self.emit_function_args(children, has_close, ctx),
            ParenKind::InList => self.emit_in_list(children, has_close, ctx),
            ParenKind::DdlBody => self.emit_ddl_body(children, has_close, ctx),
            ParenKind::InsertColumns => self.emit_insert_columns(children, has_close, ctx),
            ParenKind::IndexColumns
                if self.o.p.multiline_index_columns
                    && children.iter().any(|n| n.is_kind(TokenKind::Comma)) =>
            {
                self.emit_paren_one_per_line(children, has_close, ctx)
            }
            _ => {
                self.w.push("(");
                self.w.join();
                self.w.last = LastTok::Open;
                self.emit_flow(children, ctx);
                if has_close {
                    self.w.join();
                    self.w.push(")");
                    self.w.last = LastTok::Operand;
                }
            }
        }
    }

    fn emit_subquery(&mut self, children: &[Node<'a>], has_close: bool, _ctx: &Ctx) {
        // Small subqueries may inline.
        if self.o.p.keep_short_queries_on_one_line {
            let short_max = self.o.p.short_query_max_length().max(0) as usize;
            let max_line = self.o.max_line();
            let avail = short_max.min(max_line.saturating_sub(self.w.cur_width() + 2));
            if let Some(char_len) = self.render_compact_into_buf(children, avail) {
                let projected = self.w.cur_width() + 2 + char_len;
                if char_len <= short_max && projected <= max_line {
                    self.w.push("(");
                    self.w.join();
                    self.w.push(&self.compact_buf);
                    if has_close {
                        self.w.join();
                        self.w.push(")");
                    }
                    self.w.last = LastTok::Operand;
                    return;
                }
            }
        }

        let style = self.o.p.subquery_style;
        let outer_indent = self.w.cur.indent;
        let outer_extra = self.w.cur.extra;
        let (inner_indent, inner_extra) = match style {
            SubqueryStyle::Indented | SubqueryStyle::Expanded => {
                let bump = usize::from(self.o.p.indent_nested_queries);
                (outer_indent + bump, outer_extra)
            }
            SubqueryStyle::Aligned => {
                let sep = usize::from(self.w.pending_space && !self.w.force_join);
                let col = self.w.cur_width() + sep + 1;
                let unit = self.o.indent_unit_width().max(1);
                (col / unit, col % unit)
            }
        };
        self.w.push("(");
        self.w.join();
        self.w.last = LastTok::Open;
        let inner_ctx = Ctx {
            clause_indent: inner_indent,
            clause_extra: inner_extra,
            top_level: false,
        };
        if style != SubqueryStyle::Aligned {
            self.w.newline(inner_indent, inner_extra);
        }
        self.emit_query_block(children, &inner_ctx);
        if has_close {
            match style {
                SubqueryStyle::Aligned => {
                    self.w.join();
                }
                _ => {
                    self.w.newline(outer_indent, outer_extra);
                }
            }
            self.w.push(")");
            self.w.last = LastTok::Operand;
        }
    }

    fn emit_function_args(&mut self, children: &[Node<'a>], has_close: bool, ctx: &Ctx) {
        let elems = split_commas(children);
        let stacked = self.o.p.function_arg_style == FunctionArgStyle::Stacked && elems.len() >= 2;
        self.w.push("(");
        self.w.join();
        self.w.last = LastTok::Open;
        if !stacked {
            let cont = ctx.cont_indent(self.o);
            let wrap = self.o.p.function_arg_style == FunctionArgStyle::Wrap
                && self.o.p.wrap_long_lines
                && self.o.max_line() < usize::MAX;
            for (ei, (elem, _)) in elems.into_iter().enumerate() {
                if ei > 0 {
                    self.w.join();
                    self.w.push(",");
                    self.w.last = LastTok::Open;
                    if wrap {
                        let avail = self.o.max_line().saturating_sub(self.w.cur_width() + 1);
                        let len = self.measure_nodes_within(elem, avail);
                        self.w.maybe_wrap(len + 1, cont, ctx.clause_extra);
                    }
                    self.w.space();
                }
                self.emit_flow(elem, ctx);
            }
            if has_close {
                self.w.join();
                self.w.push(")");
                self.w.last = LastTok::Operand;
            }
            return;
        }
        let outer_indent = self.w.cur.indent;
        let outer_extra = self.w.cur.extra;
        let arg_indent = outer_indent + cont_units(self.o);
        for (ei, (elem, _)) in elems.into_iter().enumerate() {
            if ei > 0 {
                self.w.join();
                self.w.push(",");
                self.w.last = LastTok::Open;
            }
            self.w.newline(arg_indent, outer_extra);
            self.emit_flow(elem, ctx);
        }
        if has_close {
            self.w.newline(outer_indent, outer_extra);
            self.w.push(")");
            self.w.last = LastTok::Operand;
        }
    }

    fn emit_in_list(&mut self, children: &[Node<'a>], has_close: bool, ctx: &Ctx) {
        let elems = split_commas(children);
        let cont = ctx.cont_indent(self.o);
        let style = self.o.p.in_list_style;
        self.w.push("(");
        self.w.join();
        self.w.last = LastTok::Open;
        match style {
            InListStyle::Stacked if elems.len() > 1 => {
                let outer_indent = self.w.cur.indent;
                let outer_extra = self.w.cur.extra;
                let item_indent = outer_indent + cont_units(self.o);
                for (ei, (elem, _)) in elems.into_iter().enumerate() {
                    if ei > 0 {
                        self.w.join();
                        self.w.push(",");
                        self.w.last = LastTok::Open;
                    }
                    self.w.newline(item_indent, outer_extra);
                    self.emit_flow(elem, ctx);
                }
                if has_close {
                    self.w.newline(outer_indent, outer_extra);
                    self.w.push(")");
                    self.w.last = LastTok::Operand;
                }
                return;
            }
            InListStyle::PreserveExisting => {
                for (ei, (elem, _)) in elems.into_iter().enumerate() {
                    if ei > 0 {
                        self.w.join();
                        self.w.push(",");
                        self.w.last = LastTok::Open;
                        let broke = elem
                            .first()
                            .map(|n| n.newlines_before() > 0)
                            .unwrap_or(false);
                        if broke {
                            self.w.newline(cont, ctx.clause_extra);
                        } else {
                            self.w.space();
                        }
                    }
                    self.emit_flow(elem, ctx);
                }
            }
            _ => {
                let wrap = style == InListStyle::Wrap
                    && self.o.p.wrap_long_lines
                    && self.o.max_line() < usize::MAX;
                for (ei, (elem, _)) in elems.into_iter().enumerate() {
                    if ei > 0 {
                        self.w.join();
                        self.w.push(",");
                        self.w.last = LastTok::Open;
                        if wrap {
                            let avail = self.o.max_line().saturating_sub(self.w.cur_width() + 1);
                            let len = self.measure_nodes_within(elem, avail);
                            self.w.maybe_wrap(len + 1, cont, ctx.clause_extra);
                        }
                        self.w.space();
                    }
                    self.emit_flow(elem, ctx);
                }
            }
        }
        if has_close {
            self.w.join();
            self.w.push(")");
            self.w.last = LastTok::Operand;
        }
    }

    fn emit_insert_columns(&mut self, children: &[Node<'a>], has_close: bool, ctx: &Ctx) {
        let elems = split_commas(children);
        let one_per_line =
            self.o.p.insert_one_column_per_line || self.o.p.dml_style == DmlStyle::Expanded;
        if one_per_line && elems.len() > 1 {
            self.emit_paren_one_per_line(children, has_close, ctx);
            return;
        }
        self.w.push("(");
        self.w.join();
        self.w.last = LastTok::Open;
        let cont = ctx.cont_indent(self.o);
        let wrap = self.o.p.wrap_long_lines && self.o.max_line() < usize::MAX;
        for (ei, (elem, _)) in elems.into_iter().enumerate() {
            if ei > 0 {
                self.w.join();
                self.w.push(",");
                self.w.last = LastTok::Open;
                if wrap {
                    let avail = self.o.max_line().saturating_sub(self.w.cur_width() + 1);
                    let len = self.measure_nodes_within(elem, avail);
                    self.w.maybe_wrap(len + 1, cont, ctx.clause_extra);
                }
                self.w.space();
            }
            self.emit_flow(elem, ctx);
        }
        if has_close {
            self.w.join();
            self.w.push(")");
            self.w.last = LastTok::Operand;
        }
    }

    /// `(` then each comma-separated element on its own line one
    /// continuation in from the line holding the `(`, and `)` back at that
    /// line's indent.
    fn emit_paren_one_per_line(&mut self, children: &[Node<'a>], has_close: bool, ctx: &Ctx) {
        self.w.push("(");
        self.w.join();
        self.w.last = LastTok::Open;
        let outer_indent = self.w.cur.indent;
        let outer_extra = self.w.cur.extra;
        let item_indent = outer_indent + cont_units(self.o);
        for (ei, (elem, _)) in split_commas(children).into_iter().enumerate() {
            if ei > 0 {
                self.w.join();
                self.w.push(",");
                self.w.last = LastTok::Open;
            }
            self.w.newline(item_indent, outer_extra);
            self.emit_flow(elem, ctx);
        }
        if has_close {
            self.w.newline(outer_indent, outer_extra);
            self.w.push(")");
            self.w.last = LastTok::Operand;
        }
    }

    // -- DDL -------------------------------------------------------------------

    fn emit_ddl_body(&mut self, children: &[Node<'a>], has_close: bool, ctx: &Ctx) {
        self.ddl_body_depth += 1;
        self.emit_ddl_body_inner(children, has_close, ctx);
        self.ddl_body_depth -= 1;
    }

    fn emit_ddl_body_inner(&mut self, children: &[Node<'a>], has_close: bool, ctx: &Ctx) {
        if self.o.p.ddl_style == DdlStyle::Compact {
            let max_line = self.o.max_line();
            let avail = max_line.saturating_sub(self.w.cur_width() + 2);
            if let Some(char_len) = self.render_compact_into_buf(children, avail) {
                let projected = self.w.cur_width() + 2 + char_len;
                if projected <= max_line {
                    self.w.push("(");
                    self.w.join();
                    self.w.push(&self.compact_buf);
                    if has_close {
                        self.w.join();
                        self.w.push(")");
                    }
                    self.w.last = LastTok::Operand;
                    return;
                }
            }
        }

        let defs = split_commas(children);
        let outer_indent = self.w.cur.indent;
        let outer_extra = self.w.cur.extra;
        let def_indent = outer_indent + 1;
        self.w.push("(");
        self.w.join();
        self.w.last = LastTok::Open;
        self.w.new_scope();

        let mut seen_constraint_gap = false;
        let mut buf = [0u8; 16];
        for (di, (def, _)) in defs.into_iter().enumerate() {
            let is_table_constraint = def
                .iter()
                .find(|n| !n.is_comment())
                .and_then(|n| match n {
                    Node::Tok(i) => word_text(&i.tok).and_then(|w| fold_ascii_lower(w, &mut buf)),
                    _ => None,
                })
                .is_some_and(|w| {
                    matches!(
                        w,
                        "constraint"
                            | "primary"
                            | "foreign"
                            | "unique"
                            | "check"
                            | "key"
                            | "index"
                            | "exclude"
                    )
                });
            if di > 0 {
                match self.o.p.comma_style {
                    CommaStyle::Leading => {
                        self.w.newline(def_indent, outer_extra);
                        if self.o.p.constraints_after_columns
                            && is_table_constraint
                            && !seen_constraint_gap
                        {
                            self.w.blank_lines(1);
                            seen_constraint_gap = true;
                        }
                        self.w.push(", ");
                        self.w.join();
                    }
                    _ => {
                        self.w.join();
                        self.w.push(",");
                        self.w.newline(def_indent, outer_extra);
                        if self.o.p.constraints_after_columns
                            && is_table_constraint
                            && !seen_constraint_gap
                        {
                            self.w.blank_lines(1);
                            seen_constraint_gap = true;
                        }
                    }
                }
            } else {
                self.w.newline(def_indent, outer_extra);
            }
            self.emit_column_def(def, ctx, is_table_constraint);
        }
        if has_close {
            self.w.newline(outer_indent, outer_extra);
            self.w.push(")");
            self.w.last = LastTok::Operand;
        }
    }

    fn emit_column_def(&mut self, def: &[Node<'a>], ctx: &Ctx, is_table_constraint: bool) {
        if is_table_constraint {
            self.emit_flow(def, ctx);
            return;
        }
        let mut idx = 0;
        while idx < def.len() && def[idx].is_comment() {
            self.emit_node(&def[idx], ctx);
            idx += 1;
        }
        // Column name: the user's, even when spelled like a type or a
        // non-reserved keyword (`Text nvarchar(10)`, `Date date`).
        if idx < def.len() {
            match &def[idx] {
                Node::Tok(item)
                    if matches!(
                        item.tok.kind,
                        TokenKind::Ident(IdentQuote::None) | TokenKind::Keyword
                    ) && !is_reserved_in_dialect(self.o.dialect, item.tok.text) =>
                {
                    self.emit_word_as(item, WordRole::Identifier);
                }
                node => self.emit_node(node, ctx),
            }
            idx += 1;
        }
        // Type word (+ optional `(n)` / `(p, s)`).
        if idx < def.len() {
            if self.o.p.align_data_types {
                self.w.mark(AlignTag::DataType);
            }
            if let Node::Tok(item) = &def[idx] {
                // `LineTotal AS (Quantity * UnitPrice)`: a computed column
                // has an expression where the type would be.
                if def[idx].is_word("as") {
                    self.emit_node(&def[idx], ctx);
                    idx += 1;
                } else if word_text(&item.tok).is_some() {
                    let type_role = if matches!(item.tok.kind, TokenKind::Ident(_))
                        && !self.o.is_system_type(item.tok.text)
                    {
                        WordRole::UserType
                    } else {
                        WordRole::SystemType
                    };
                    self.emit_word_as(item, type_role);
                    idx += 1;
                    if idx < def.len()
                        && let Node::Paren {
                            children,
                            has_close,
                            ..
                        } = &def[idx]
                    {
                        self.w.join();
                        self.w.push("(");
                        self.w.join();
                        self.w.last = LastTok::Open;
                        self.emit_flow_compact(children, ctx);
                        if *has_close {
                            self.w.join();
                            self.w.push(")");
                            self.w.last = LastTok::Operand;
                        }
                        idx += 1;
                    }
                } else {
                    self.emit_node(&def[idx], ctx);
                    idx += 1;
                }
            } else {
                self.emit_node(&def[idx], ctx);
                idx += 1;
            }
        }
        // Remaining modifiers; tag NULL / NOT NULL.
        let mut tagged_null = false;
        while idx < def.len() {
            let n = &def[idx];
            if !tagged_null && self.o.p.align_nullability && (n.is_word("null") || n.is_word("not"))
            {
                self.w.mark(AlignTag::Nullability);
                tagged_null = true;
            }
            match n {
                Node::Tok(item)
                    if item.tok.kind == TokenKind::Ident(IdentQuote::None)
                        && word_in_sorted(COLUMN_MODIFIERS, item.tok.text) =>
                {
                    self.emit_word_as(item, WordRole::Keyword)
                }
                _ => self.emit_node(n, ctx),
            }
            idx += 1;
        }
    }

    // -- item emission -----------------------------------------------------------

    fn emit_item(&mut self, item: &Item<'a>, ctx: &Ctx, compact: bool) {
        match item.tok.kind {
            TokenKind::Comment(shape) => {
                // A line comment always ends its line, compact or not: joined
                // inline it would swallow the code after it.
                if compact && shape == CommentShape::Block {
                    self.w.space();
                    self.push_comment_text(item);
                    self.w.space();
                } else if compact
                    && shape == CommentShape::Template
                    // One the source had on a line of its own keeps it:
                    // a `{{ … }}` heading a statement only reads as a tag
                    // while it stands alone.
                    && item.newlines_before == 0
                    && self.w.started
                    && !self.w.cur_is_empty()
                {
                    self.w.space();
                    push_verbatim(&mut self.w, item.tok.text);
                    self.w.space();
                } else {
                    self.emit_comment(item, shape, ctx);
                }
            }
            _ => self.emit_plain_token(item),
        }
    }

    fn emit_comment(&mut self, item: &Item<'a>, shape: CommentShape, ctx: &Ctx) {
        // A comment is standalone when the source had it on its own line OR
        // the emitter just started a fresh line (a reformat pass would then
        // see it with a newline before it — treating it inline here would
        // break idempotency).
        let standalone = item.newlines_before > 0 || !self.w.started || self.w.cur_is_empty();
        // A standalone comment keeps the indent of the (empty) line the
        // emitter is already on — the list/clause emitters position that line
        // — falling back to the clause indent mid-line. Reusing the current
        // indent is what makes comment placement idempotent.
        let (ind, ext) = if self.w.cur_is_empty() {
            (self.w.cur.indent, self.w.cur.extra)
        } else {
            (ctx.clause_indent, ctx.clause_extra)
        };
        match shape {
            // Inside a statement (`VALUES (\n:r rows.sql\n)`): a line of
            // its own at column zero.
            CommentShape::ClientLine => {
                self.w.newline(0, 0);
                push_verbatim(&mut self.w, item.tok.text);
                self.w.cur.ends_in_line_comment = true;
                self.w.newline(ind, ext);
            }
            CommentShape::Template => {
                if standalone {
                    let blanks = (item.newlines_before.saturating_sub(1) as usize)
                        .min(self.o.p.max_consecutive_blank_lines() as usize);
                    self.w.newline(ind, ext);
                    self.w.blank_lines(blanks);
                    push_verbatim(&mut self.w, item.tok.text);
                    self.w.newline(ind, ext);
                } else {
                    self.w.space();
                    push_verbatim(&mut self.w, item.tok.text);
                    self.w.space();
                }
            }
            CommentShape::Line => {
                // `keep_inline_comments_inline` (with or without
                // `move_trailing_comments_with_expression`): a comment that
                // trailed code on its source line stays at the end of that
                // code's line, wherever the formatter broke the line after
                // the code (before the next list item, clause, or statement).
                if item.newlines_before == 0
                    && self.w.cur_is_empty()
                    && self.o.p.keep_inline_comments_inline
                {
                    let tag = (self.o.p.comment_style == CommentStyle::Align)
                        .then_some(AlignTag::Comment);
                    if self.w.append_to_previous_line(comment_text(item), tag) {
                        return;
                    }
                }
                if standalone {
                    let blanks = (item.newlines_before.saturating_sub(1) as usize)
                        .min(self.o.p.max_consecutive_blank_lines() as usize);
                    self.w.newline(ind, ext);
                    self.w.blank_lines(blanks);
                    self.w.push(comment_text(item));
                    self.w.cur.ends_in_line_comment = true;
                    self.w.newline(ind, ext);
                } else if self.o.p.keep_inline_comments_inline || item.verbatim {
                    if self.o.p.comment_style == CommentStyle::Align {
                        self.w.mark(AlignTag::Comment);
                    }
                    self.w.space();
                    self.w.push(comment_text(item));
                    self.w.cur.ends_in_line_comment = true;
                    let indent = self.w.cur.indent;
                    let extra = self.w.cur.extra;
                    self.w.newline(indent, extra);
                } else {
                    // Own line, after the content it followed.
                    self.w.newline(ind, ext);
                    self.w.push(comment_text(item));
                    self.w.cur.ends_in_line_comment = true;
                    self.w.newline(ind, ext);
                }
            }
            CommentShape::Block if item.verbatim => {
                if standalone {
                    self.w.newline(ind, ext);
                }
                self.w.space();
                self.w.push(item.tok.text);
                self.w.space();
            }
            // A one-line block comment at the end of a code line, where the
            // formatter broke the line after that code: it stays on the
            // code's line, like a trailing line comment.
            CommentShape::Block
                if item.newlines_before == 0
                    && item.ends_line
                    && self.w.cur_is_empty()
                    && !item.tok.text.contains('\n')
                    && self.w.append_to_previous_line(item.tok.text, None) => {}
            CommentShape::Block => {
                let multiline = item.tok.text.contains('\n');
                let reflow = self.o.p.format_inside_block_comments && multiline;
                if standalone {
                    let blanks = (item.newlines_before.saturating_sub(1) as usize)
                        .min(self.o.p.max_consecutive_blank_lines() as usize);
                    self.w.newline(ind, ext);
                    self.w.blank_lines(blanks);
                    if reflow {
                        let text = reindent_block_comment(item.tok.text, ind, ext, self.o);
                        push_multiline(&mut self.w, &text, None);
                    } else {
                        let prefix = multiline
                            .then(|| self.source_line_prefix(item.tok.span.start))
                            .flatten();
                        push_multiline(&mut self.w, item.tok.text, prefix);
                    }
                    self.w.newline(ind, ext);
                } else {
                    self.w.space();
                    if reflow {
                        let (indent, extra) = (self.w.cur.indent, self.w.cur.extra);
                        let text = reindent_block_comment(item.tok.text, indent, extra, self.o);
                        push_multiline(&mut self.w, &text, None);
                    } else {
                        push_multiline(&mut self.w, item.tok.text, None);
                    }
                    self.w.space();
                }
            }
        }
    }

    /// Write a comment's text where the writer is: a `formatter:off` region
    /// byte for byte, anything else with its line ends trimmed.
    fn push_comment_text(&mut self, item: &Item<'a>) {
        if item.verbatim {
            self.w.push(item.tok.text);
        } else {
            push_multiline(&mut self.w, item.tok.text.trim_end(), None);
        }
    }

    /// The whitespace before `offset` on its source line, when nothing else
    /// is on the line before it.
    fn source_line_prefix(&self, offset: usize) -> Option<&'a str> {
        let head = &self.src[..offset];
        let prefix = &head[head.rfind('\n').map_or(0, |i| i + 1)..];
        prefix
            .chars()
            .all(|c| c == ' ' || c == '\t')
            .then_some(prefix)
    }

    fn emit_plain_token(&mut self, item: &Item<'a>) {
        let t = &item.tok;
        if item.attach {
            // Overrides the separator every branch below asks for.
            self.w.join();
        }
        match t.kind {
            TokenKind::Comma => {
                self.w.join();
                self.w.push(",");
                self.w.space();
                self.w.last = LastTok::Open;
            }
            TokenKind::Dot => {
                self.w.join();
                self.w.push(".");
                self.w.join();
                self.w.last = LastTok::Operator;
                self.after_cast_op = false;
                self.after_dot = true;
                return;
            }
            TokenKind::Semicolon => {
                self.w.join();
                self.w.push(";");
                self.w.space();
                self.w.last = LastTok::Open;
            }
            TokenKind::Operator => {
                let sym = t.text;
                let unary_candidate = matches!(sym, "-" | "+" | "~");
                if sym == "::" {
                    self.w.join();
                    self.w.push(sym);
                    self.w.join();
                    self.w.last = LastTok::Operator;
                    self.after_cast_op = true;
                    return;
                } else if unary_candidate
                    && matches!(
                        self.w.last,
                        LastTok::None | LastTok::Word | LastTok::Operator | LastTok::Open
                    )
                {
                    self.w.space();
                    self.w.push(sym);
                    self.w.join();
                    self.w.last = LastTok::Operator;
                } else if self.o.p.spaces_around_operators {
                    self.w.space();
                    self.w.push(sym);
                    self.w.space();
                    self.w.last = LastTok::Operator;
                } else {
                    self.w.join();
                    self.w.push(sym);
                    self.w.join();
                    self.w.last = LastTok::Operator;
                }
            }
            TokenKind::Keyword | TokenKind::Ident(_) => {
                let role = self.infer_role(item);
                self.w.space();
                self.push_cased_word(item, role);
                self.w.space();
                self.w.last = match role {
                    WordRole::Identifier | WordRole::SystemFunction | WordRole::UserFunction => {
                        LastTok::Operand
                    }
                    _ => {
                        if is_expression_tail_keyword(t.text) {
                            LastTok::Operand
                        } else {
                            LastTok::Word
                        }
                    }
                };
            }
            _ => {
                self.w.space();
                self.w.push(t.text);
                self.w.space();
                self.w.last = LastTok::Operand;
            }
        }
        self.after_cast_op = false;
        self.after_dot = false;
    }

    fn emit_word_as(&mut self, item: &Item<'a>, role: WordRole) {
        self.w.space();
        self.push_cased_word(item, role);
        self.w.space();
        self.w.last = LastTok::Operand;
    }

    fn infer_role(&self, item: &Item<'a>) -> WordRole {
        if item.is_cast_type {
            return if matches!(item.tok.kind, TokenKind::Ident(_))
                && !self.o.is_system_type(item.tok.text)
            {
                WordRole::UserType
            } else {
                WordRole::SystemType
            };
        }
        if item.is_function_name {
            if self.after_dot {
                return WordRole::UserFunction;
            }
            if self.o.is_system_function(item.tok.text) {
                return WordRole::SystemFunction;
            }
            // `nvarchar(50)`, `decimal(10, 2)`: a sized type, not a call.
            if self.o.is_system_type(item.tok.text) {
                return WordRole::SystemType;
            }
            return if matches!(item.tok.kind, TokenKind::Keyword) {
                WordRole::SystemFunction
            } else {
                WordRole::UserFunction
            };
        }
        if item.is_verbatim_word {
            return WordRole::UserType;
        }
        if item.is_context_keyword {
            return WordRole::Keyword;
        }
        match item.tok.kind {
            // `o.type`, `t.key`: a keyword spelled behind a qualifier is a
            // column (or table) name. On ClickHouse, `default.orders` has a
            // case-sensitive database qualifier spelled `default`.
            TokenKind::Keyword
                if self.after_dot
                    || item.is_keyword_name
                    || (self.o.is_clickhouse && item.is_qualifier) =>
            {
                WordRole::Identifier
            }
            TokenKind::Keyword => {
                if word_in_sorted(TYPE_WORDS, item.tok.text) {
                    WordRole::SystemType
                } else {
                    WordRole::Keyword
                }
            }
            TokenKind::Ident(IdentQuote::None)
                if (self.ddl_body_depth > 0 || self.after_cast_op)
                    && (word_in_sorted(TYPE_WORDS, item.tok.text)
                        || (self.o.is_clickhouse && self.o.is_system_type(item.tok.text))) =>
            {
                WordRole::SystemType
            }
            // A reserved word the lexer's short keyword list misses (`IF`,
            // `WHILE`, `PRINT`, `CURSOR`, …) cannot be a bare name.
            TokenKind::Ident(IdentQuote::None)
                if !self.after_dot
                    && !item.is_keyword_name
                    && if self.o.is_clickhouse {
                        is_reserved_word(DatabaseType::ClickHouse, item.tok.text)
                    } else {
                        is_reserved_in_dialect(self.o.dialect, item.tok.text)
                    } =>
            {
                WordRole::Keyword
            }
            _ => WordRole::Identifier,
        }
    }

    /// Write `item` cased/quoted per `role` directly into `self.w` without
    /// allocating a per-word `String`.
    fn push_cased_word(&mut self, item: &Item<'a>, role: WordRole) {
        let t = &item.tok;
        let g = &self.o.p.keyword_group_casing;
        let surrounding = self.o.surrounding_upper;
        match role {
            // A user-defined function (`dbo.fnTotals(`, `calc_tax(`) or user
            // type (`OrderIdList`, `dbo.Money2`) keeps its spelling, and so do
            // ClickHouse functions and data types (`toStartOfHour`, `UInt64`,
            // `LowCardinality`), which are case-sensitive on the server.
            WordRole::UserFunction | WordRole::UserType => {
                self.w.push(t.text);
            }
            WordRole::SystemFunction if self.o.is_clickhouse => {
                self.w.push(t.text);
            }
            WordRole::SystemType if self.o.is_clickhouse => {
                self.w.push(t.text);
            }
            WordRole::SystemFunction => {
                let case = if g.enabled {
                    g.functions
                } else {
                    match self.o.p.function_case {
                        FunctionCase::Preserve => KeywordCase::Preserve,
                        FunctionCase::Lowercase => KeywordCase::Lowercase,
                        FunctionCase::Uppercase => KeywordCase::Uppercase,
                    }
                };
                match t.kind {
                    TokenKind::Ident(IdentQuote::None) | TokenKind::Keyword => {
                        self.w
                            .push_with(|out| write_keyword_case(out, t.text, case, surrounding));
                    }
                    _ => self.w.push(t.text),
                }
            }
            WordRole::SystemType => {
                let case = if g.enabled {
                    g.data_types
                } else {
                    self.o.p.keyword_case
                };
                match t.kind {
                    TokenKind::Ident(IdentQuote::None) | TokenKind::Keyword => {
                        self.w
                            .push_with(|out| write_keyword_case(out, t.text, case, surrounding));
                    }
                    _ => self.w.push(t.text),
                }
            }
            WordRole::Keyword => {
                let w = t.text;
                let case = if g.enabled {
                    if word_in_sorted(CAT_JOINS, w) {
                        g.joins
                    } else if word_in_sorted(CAT_SET_OPS, w) {
                        g.set_operations
                    } else if word_in_sorted(CAT_DML, w) {
                        g.dml
                    } else if word_in_sorted(CAT_DDL, w) {
                        g.ddl
                    } else if word_in_sorted(CAT_TRANSACTION, w) {
                        g.transaction
                    } else if word_in_sorted(CAT_WORD_OPERATORS, w) {
                        g.operators
                    } else if word_in_sorted(CAT_CLAUSES, w) {
                        g.clauses
                    } else {
                        g.keywords
                    }
                } else {
                    self.o.p.keyword_case
                };
                self.w
                    .push_with(|out| write_keyword_case(out, w, case, surrounding));
            }
            WordRole::Identifier => self.push_identifier_text(item),
        }
    }

    fn push_identifier_text(&mut self, item: &Item<'a>) {
        let t = &item.tok;
        let quoted = t.ident_quoted();

        // Quotes are only ever removed when the bare name still parses and
        // resolves to the same object (never off `[User]`), and only ever
        // added when they change nothing but the spelling.
        match self.o.p.identifier_quoting {
            IdentifierQuoting::PreserveExisting => {
                self.w.push(t.text);
            }
            IdentifierQuoting::QuoteOnlyWhenRequired
            | IdentifierQuoting::RemoveUnnecessaryQuotes => {
                if quoted {
                    let inner = t.ident_text();
                    if safe_to_unquote(&inner, self.o.dialect) {
                        self.w.push(&inner);
                    } else {
                        self.w.push(t.text);
                    }
                } else if self.o.p.identifier_quoting == IdentifierQuoting::QuoteOnlyWhenRequired
                    && self.after_dot
                    && reserved_needs_quotes(t.text, self.o.dialect)
                {
                    // `Shared.User`: a reserved word as the member of a
                    // qualified name is always a name, and SQL Server (among
                    // others) rejects it bare. A lone `USER` is left alone —
                    // it may be the niladic function.
                    let dialect = self.o.dialect;
                    self.w
                        .push_with(|out| write_quoted_plain(out, t.text, dialect));
                } else {
                    self.w.push(t.text);
                }
            }
            IdentifierQuoting::AlwaysQuote => {
                if quoted {
                    self.w.push(t.text);
                } else if plain_identifier_ok(t.text) && self.is_proven_name(item, t.text) {
                    let dialect = self.o.dialect;
                    self.w
                        .push_with(|out| write_quoted_plain(out, t.text, dialect));
                } else {
                    self.w.push(t.text);
                }
            }
        }
    }

    /// Whether the unquoted word `item` (spelled `inner`) is certainly a
    /// name, so `AlwaysQuote` may quote it. The member of a qualified name
    /// (`o.type`) always is, and so is a qualifier (`merge.t`) that is not a
    /// keyword to the lexer. Anything else qualifies only when no dialect
    /// uses the word as grammar: a bare `MERGE`, `UNBOUNDED`, `DAY`,
    /// `SYSDATE` or `USER` may be a keyword or niladic function, which
    /// quoting would turn into a column reference. Mirrored by the safety
    /// check (`verify::quoting_proves_name`).
    fn is_proven_name(&self, item: &Item<'a>, inner: &str) -> bool {
        if self.after_dot {
            return true;
        }
        if matches!(item.tok.kind, TokenKind::Keyword)
            || reserved_needs_quotes(inner, self.o.dialect)
        {
            return false;
        }
        item.is_qualifier || !is_keyword_anywhere(inner)
    }

    /// Width of `nodes` on one line when at most `max_chars` characters,
    /// without copying the rendered text. Anything longer (or impossible on
    /// one line) comes back as one huge width.
    fn measure_nodes_within(&mut self, nodes: &[Node<'a>], max_chars: usize) -> usize {
        self.render_compact_core(nodes, max_chars, false)
            .unwrap_or(usize::MAX / 4)
    }
}

/// A line comment's text as printed: a `formatter:off` region exactly as
/// written, any other comment without trailing whitespace.
fn comment_text<'t>(item: &Item<'t>) -> &'t str {
    if item.verbatim {
        item.tok.text
    } else {
        item.tok.text.trim_end()
    }
}

/// Column options the keyword tables leave as plain names. Only consulted
/// behind a column's name and type, where a bare name cannot stand.
/// Sorted lowercase.
const COLUMN_MODIFIERS: &[&str] = &[
    "always",
    "auto_increment",
    "autoincrement",
    "collate",
    "filestream",
    "generated",
    "hidden",
    "invisible",
    "masked",
    "persisted",
    "rowguidcol",
    "sparse",
    "stored",
    "unsigned",
    "virtual",
    "visible",
    "zerofill",
];

const CLAUSELESS_STOP_WORDS: &[&str] = &[
    "except",
    "for",
    "format",
    "from",
    "group",
    "having",
    "intersect",
    "into",
    "limit",
    "offset",
    "option",
    "order",
    "prewhere",
    "settings",
    "union",
    "where",
];

/// A `SELECT` whose list is the whole statement: no `FROM`, no filter, no
/// set operator. `SELECT 1`, `SELECT @x = 1, @y = 2`, `SELECT @@ROWCOUNT`.
fn is_clauseless_select(nodes: &[Node]) -> bool {
    let mut code = nodes.iter().filter(|n| !n.is_comment());
    if !code.next().is_some_and(|n| n.is_word("select")) {
        return false;
    }
    !code.any(|n| match n {
        Node::Tok(it) => {
            word_text(&it.tok).is_some_and(|w| word_in_sorted(CLAUSELESS_STOP_WORDS, w))
        }
        _ => false,
    })
}

/// The statement is INSERT / UPDATE / DELETE / MERGE (by its first word).
fn is_dml_statement(nodes: &[Node]) -> bool {
    nodes.iter().find(|n| !n.is_comment()).is_some_and(|n| {
        n.is_word("insert") || n.is_word("update") || n.is_word("delete") || n.is_word("merge")
    })
}

const EXPRESSION_TAIL_KEYWORDS: &[&str] = &["dual", "end", "false", "null", "rownum", "true"];

/// Keywords that terminate an expression (a following `-` is binary).
fn is_expression_tail_keyword(w: &str) -> bool {
    word_in_sorted(EXPRESSION_TAIL_KEYWORDS, w)
}

/// True when `list` is a flat run of words/literals/dots/commas (no parens,
/// no comments, no CASE, no operators, no attached tokens), so emitting the
/// already-rendered compact buffer is byte-identical to re-walking elements.
fn list_is_flat_compact(list: &[Node<'_>]) -> bool {
    let is_plain_atom = |n: &Node<'_>| {
        matches!(
            n,
            Node::Tok(it)
                if !it.attach
                    && matches!(
                        it.tok.kind,
                        TokenKind::Keyword
                            | TokenKind::Ident(_)
                            | TokenKind::Number(_)
                            | TokenKind::StringLit(_)
                            | TokenKind::ParamMarker(_)
                    )
                    && !it.tok.text.eq_ignore_ascii_case("case")
        )
    };
    let (Some(first), Some(last)) = (list.first(), list.last()) else {
        return false;
    };
    if !is_plain_atom(first) || !is_plain_atom(last) {
        return false;
    }
    list.iter().all(|n| match n {
        Node::Tok(it) if !it.attach => match it.tok.kind {
            TokenKind::Comma | TokenKind::Dot => true,
            TokenKind::Keyword
            | TokenKind::Ident(_)
            | TokenKind::Number(_)
            | TokenKind::StringLit(_)
            | TokenKind::ParamMarker(_) => !it.tok.text.eq_ignore_ascii_case("case"),
            _ => false,
        },
        _ => false,
    })
}

// ---------------------------------------------------------------------------
// List emission
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq)]
enum ListLayout {
    Stacked,
    Wrap,
    InlineWhenShort,
    PreserveSource,
}

fn select_layout(style: SelectListStyle) -> ListLayout {
    match style {
        SelectListStyle::PreserveExisting => ListLayout::PreserveSource,
        SelectListStyle::OneLineWhenShort => ListLayout::InlineWhenShort,
        SelectListStyle::Stacked => ListLayout::Stacked,
        SelectListStyle::Wrap => ListLayout::Wrap,
    }
}

struct ListOpts {
    break_before_first: bool,
    align_aliases: bool,
    align_assign: bool,
}

impl<'a, 'o, 'p> Formatter<'a, 'o, 'p> {
    fn emit_list(&mut self, list: &[Node<'a>], layout: ListLayout, ctx: &Ctx, opts: ListOpts) {
        let elems = split_commas(list);
        let count = elems.len();
        let item_indent = ctx.cont_indent(self.o);

        let layout = if layout == ListLayout::InlineWhenShort {
            let threshold = self.o.p.inline_column_threshold() as usize;
            let fits_count = threshold == 0 || count <= threshold;
            if fits_count {
                let max_line = self.o.max_line();
                let avail = max_line.saturating_sub(self.w.cur_width() + 1);
                if let Some(char_len) = self.render_compact_into_buf(list, avail)
                    && self.w.cur_width() + 1 + char_len <= max_line
                {
                    if list_is_flat_compact(list) {
                        self.w.new_scope();
                        self.w.space();
                        self.w.push(&self.compact_buf);
                        self.w.space();
                        self.w.last = self.compact_last;
                        return;
                    }
                    ListLayout::Wrap // fits on one line, so Wrap won't break it
                } else {
                    ListLayout::Stacked
                }
            } else {
                ListLayout::Stacked
            }
        } else {
            layout
        };

        self.w.new_scope();
        let wrap = layout == ListLayout::Wrap
            && self.o.p.wrap_long_lines
            && self.o.max_line() < usize::MAX;
        for (ei, (elem, _)) in elems.into_iter().enumerate() {
            let break_before = match layout {
                ListLayout::Stacked => ei > 0 || opts.break_before_first,
                ListLayout::PreserveSource => {
                    let broke = elem
                        .first()
                        .map(|n| n.newlines_before() > 0)
                        .unwrap_or(false);
                    broke && (ei > 0 || opts.break_before_first)
                }
                _ => false,
            };

            if ei > 0 {
                match self.o.p.comma_style {
                    CommaStyle::Leading if break_before => {
                        self.w.newline(item_indent, ctx.clause_extra);
                        self.w.push(", ");
                        self.w.join();
                    }
                    _ => {
                        self.w.join();
                        self.w.push(",");
                        self.w.last = LastTok::Open;
                        if break_before {
                            self.w.newline(item_indent, ctx.clause_extra);
                        } else {
                            if wrap {
                                let avail =
                                    self.o.max_line().saturating_sub(self.w.cur_width() + 1);
                                let len = self.measure_nodes_within(elem, avail);
                                self.w.maybe_wrap(len + 1, item_indent, ctx.clause_extra);
                            }
                            self.w.space();
                        }
                    }
                }
            } else if break_before {
                self.w.newline(item_indent, ctx.clause_extra);
            }

            self.emit_list_element(elem, ctx, &opts);
        }
    }

    fn emit_list_element(&mut self, elem: &[Node<'a>], ctx: &Ctx, opts: &ListOpts) {
        if opts.align_assign {
            let mut tagged = false;
            for n in elem {
                if !tagged
                    && let Node::Tok(item) = n
                    && item.tok.kind == TokenKind::Operator
                    && item.tok.text == "="
                {
                    self.w.mark(AlignTag::SetAssign);
                    tagged = true;
                }
                self.emit_node(n, ctx);
            }
            return;
        }
        if opts.align_aliases {
            let alias_pos = find_alias_pos(elem);
            let mut i = 0usize;
            while i < elem.len() {
                if elem[i].is_word("case") {
                    let end = find_case_end(elem, i);
                    self.emit_case(&elem[i..end], ctx);
                    i = end;
                    continue;
                }
                if Some(i) == alias_pos {
                    self.w.mark(AlignTag::Alias);
                }
                self.emit_node(&elem[i], ctx);
                i += 1;
            }
            return;
        }
        self.emit_flow(elem, ctx);
    }
}

#[cfg(test)]
mod sorted_table_tests {
    use super::*;

    #[test]
    fn emit_sorted_tables_are_strictly_sorted_and_lowercase() {
        for table in [
            COLUMN_MODIFIERS,
            CLAUSELESS_STOP_WORDS,
            EXPRESSION_TAIL_KEYWORDS,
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
