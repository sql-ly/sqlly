//! Output writing and alignment: the line [`Writer`], [`AlignTag`]-driven
//! alignment passes, and multi-line/block-comment emission helpers.

use super::Options;
use crate::sqlformat::prefs::IndentStyle;

pub(super) const SPACES_64: &str =
    "                                                                ";
const TABS_16: &str = "\t\t\t\t\t\t\t\t\t\t\t\t\t\t\t\t";

#[inline]
pub(super) fn str_char_len(s: &str) -> usize {
    if s.is_ascii() {
        s.len()
    } else {
        s.chars().count()
    }
}

#[inline]
pub(super) fn push_spaces(out: &mut String, mut count: usize) {
    while count >= SPACES_64.len() {
        out.push_str(SPACES_64);
        count -= SPACES_64.len();
    }
    if count > 0 {
        out.push_str(&SPACES_64[..count]);
    }
}

#[inline]
pub(super) fn push_tabs(out: &mut String, mut count: usize) {
    while count >= TABS_16.len() {
        out.push_str(TABS_16);
        count -= TABS_16.len();
    }
    if count > 0 {
        out.push_str(&TABS_16[..count]);
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub(super) enum AlignTag {
    Comparison = 0,
    Alias = 1,
    DataType = 2,
    Nullability = 3,
    SetAssign = 4,
    Comment = 5,
}

impl AlignTag {
    #[inline]
    const fn bit(self) -> u8 {
        1u8 << (self as u8)
    }
}

#[derive(Clone, Copy, Default)]
pub(super) struct OutLine {
    /// Indent in units (tabs or `indent_width` spaces each).
    pub(super) indent: usize,
    /// Extra columns of spaces after the unit indent (paren alignment).
    pub(super) extra: usize,
    /// Byte range into [`Writer::text_buf`].
    pub(super) text_start: usize,
    pub(super) text_end: usize,
    /// Character count of `text_buf[text_start..text_end]`.
    pub(super) char_len: usize,
    /// Index range into [`Writer::aligns`].
    pub(super) aligns_start: usize,
    pub(super) aligns_end: usize,
    /// Set when a trailing line comment was appended after the line was
    /// finished — nothing more may follow it on this line.
    pub(super) ends_in_line_comment: bool,
}

impl OutLine {
    #[inline]
    pub(super) fn is_empty(&self) -> bool {
        self.text_start == self.text_end
    }

    #[inline]
    pub(super) fn width(&self, unit_width: usize) -> usize {
        self.indent * unit_width + self.extra + self.char_len
    }
}

/// Last significant thing written, for unary-operator detection.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum LastTok {
    None,
    Word,     // keyword that ends nothing (SELECT, AND, WHEN, …)
    Operand,  // identifier, number, string, `)`, param — an expression tail
    Operator, // symbol operator
    Open,     // `(` or `,`
}

pub(super) struct Writer<'o, 'p> {
    pub(super) o: &'o Options<'p>,
    pub(super) lines: Vec<OutLine>,
    /// Flat arena holding every line's body text.
    pub(super) text_buf: String,
    /// Flat arena holding `(tag, char_offset_in_line, align_scope)` marks.
    pub(super) aligns: Vec<(AlignTag, usize, u32)>,
    /// Bitmask of [`AlignTag`]s actually emitted during this run.
    pub(super) align_tags_used: u8,
    pub(super) cur: OutLine,
    pub(super) started: bool,
    pub(super) pending_space: bool,
    /// Next push joins with no separator regardless of `pending_space`.
    pub(super) force_join: bool,
    pub(super) pending_blank_lines: usize,
    pub(super) align_scope: u32,
    pub(super) last: LastTok,
}

impl<'o, 'p> Writer<'o, 'p> {
    pub(super) fn new(o: &'o Options<'p>, capacity_hint: usize) -> Self {
        Self {
            o,
            lines: Vec::with_capacity((capacity_hint / 32).max(16)),
            text_buf: String::with_capacity(capacity_hint),
            aligns: Vec::new(),
            align_tags_used: 0,
            cur: OutLine::default(),
            started: false,
            pending_space: false,
            force_join: false,
            pending_blank_lines: 0,
            align_scope: 0,
            last: LastTok::None,
        }
    }

    #[inline]
    pub(super) fn cur_is_empty(&self) -> bool {
        self.cur.is_empty()
    }

    #[inline]
    pub(super) fn cur_width(&self) -> usize {
        self.cur.width(self.o.indent_unit_width())
    }

    #[inline]
    fn begin_push(&mut self) {
        if !self.force_join && self.pending_space && !self.cur.is_empty() {
            self.text_buf.push(' ');
            self.cur.char_len += 1;
        }
        self.force_join = false;
        self.pending_space = false;
    }

    #[inline]
    pub(super) fn push(&mut self, seg: &str) {
        self.begin_push();
        self.text_buf.push_str(seg);
        self.cur.char_len += str_char_len(seg);
        self.cur.text_end = self.text_buf.len();
        self.started = true;
    }

    /// Write directly into the active line's text arena without an
    /// intermediate `String` allocation.
    #[inline]
    pub(super) fn push_with(&mut self, f: impl FnOnce(&mut String)) {
        self.begin_push();
        let start = self.text_buf.len();
        f(&mut self.text_buf);
        let added = &self.text_buf[start..];
        self.cur.char_len += str_char_len(added);
        self.cur.text_end = self.text_buf.len();
        self.started = true;
    }

    #[inline]
    pub(super) fn space(&mut self) {
        self.pending_space = true;
    }

    /// Suppress the separator before the next push.
    #[inline]
    pub(super) fn join(&mut self) {
        self.force_join = true;
    }

    pub(super) fn mark(&mut self, tag: AlignTag) {
        let mut pos = self.cur.char_len;
        if !self.force_join && self.pending_space && !self.cur.is_empty() {
            pos += 1;
        }
        self.aligns.push((tag, pos, self.align_scope));
        self.cur.aligns_end = self.aligns.len();
        self.align_tags_used |= tag.bit();
    }

    #[inline]
    pub(super) fn new_scope(&mut self) {
        self.align_scope += 1;
    }

    /// Finish the current line and start a new one at `indent` units +
    /// `extra` columns. On a still-empty line this just moves the indent, so
    /// callers can request breaks unconditionally.
    pub(super) fn newline(&mut self, indent: usize, extra: usize) {
        self.pending_space = false;
        self.force_join = false;
        if self.cur.is_empty() {
            self.cur.indent = indent;
            self.cur.extra = extra;
            return;
        }
        let done = self.cur;
        let text_pos = self.text_buf.len();
        let align_pos = self.aligns.len();
        self.cur = OutLine {
            indent,
            extra,
            text_start: text_pos,
            text_end: text_pos,
            char_len: 0,
            aligns_start: align_pos,
            aligns_end: align_pos,
            ends_in_line_comment: false,
        };
        // Blank lines queued since the last flush belong *before* the line
        // being completed now (they were requested before its content).
        for _ in 0..self.pending_blank_lines {
            self.lines.push(OutLine::default());
        }
        self.pending_blank_lines = 0;
        self.lines.push(done);
    }

    /// Append ` text` to the last finished line (a trailing line comment that
    /// travels with the code it followed), optionally tagged for alignment.
    /// False when there is no finished line or it already ends in a line
    /// comment, which the appended text would swallow.
    pub(super) fn append_to_previous_line(&mut self, text: &str, tag: Option<AlignTag>) -> bool {
        let scope = self.align_scope;
        let Some(prev) = self.lines.last_mut() else {
            return false;
        };
        if prev.is_empty() || prev.ends_in_line_comment {
            return false;
        }
        if let Some(tag) = tag {
            let col = prev.char_len + 1;
            if prev.aligns_end == self.aligns.len() {
                self.aligns.push((tag, col, scope));
                prev.aligns_end = self.aligns.len();
            } else {
                let new_start = self.aligns.len();
                self.aligns
                    .extend_from_within(prev.aligns_start..prev.aligns_end);
                self.aligns.push((tag, col, scope));
                prev.aligns_start = new_start;
                prev.aligns_end = self.aligns.len();
            }
            self.align_tags_used |= tag.bit();
            if self.cur.is_empty() {
                self.cur.aligns_start = self.aligns.len();
                self.cur.aligns_end = self.aligns.len();
            }
        }
        if prev.text_end == self.text_buf.len() {
            self.text_buf.push(' ');
            self.text_buf.push_str(text);
            prev.text_end = self.text_buf.len();
        } else {
            let old = self.text_buf[prev.text_start..prev.text_end].to_string();
            let new_start = self.text_buf.len();
            self.text_buf.push_str(&old);
            self.text_buf.push(' ');
            self.text_buf.push_str(text);
            prev.text_start = new_start;
            prev.text_end = self.text_buf.len();
        }
        prev.char_len += 1 + str_char_len(text);
        prev.ends_in_line_comment = true;
        if self.cur.is_empty() {
            self.cur.text_start = self.text_buf.len();
            self.cur.text_end = self.text_buf.len();
        }
        true
    }

    /// Queue `n` blank lines to be emitted when the current line is flushed.
    #[inline]
    pub(super) fn blank_lines(&mut self, n: usize) {
        if self.started {
            self.pending_blank_lines = self.pending_blank_lines.max(n);
        }
    }

    /// Break before a segment of `len` chars if it would overflow the line.
    #[inline]
    pub(super) fn maybe_wrap(&mut self, len: usize, cont_indent: usize, cont_extra: usize) {
        if !self.o.p.wrap_long_lines {
            return;
        }
        let sep = if self.pending_space && !self.force_join {
            1
        } else {
            0
        };
        if !self.cur.is_empty() && self.cur_width() + sep + len > self.o.max_line() {
            self.newline(cont_indent, cont_extra);
        }
    }

    /// The output text, or `Err` with its length when that is more than
    /// `max_bytes`. Lines keep their indent as a count until here, so a
    /// deeply nested script whose indentation would run to gigabytes is
    /// caught before any of it is built.
    pub(super) fn finish(mut self, max_bytes: usize) -> Result<String, usize> {
        if !self.cur.is_empty() {
            for _ in 0..self.pending_blank_lines {
                self.lines.push(OutLine::default());
            }
            self.pending_blank_lines = 0;
            self.lines.push(self.cur);
        }
        if self.align_tags_used != 0 {
            apply_alignment(
                &mut self.lines,
                &mut self.text_buf,
                &mut self.aligns,
                self.align_tags_used,
                self.o.indent_unit_width(),
            );
        }
        let unit = self.o.indent_unit();
        let unit_len = unit.len();
        let line_break = if self.o.crlf { "\r\n" } else { "\n" };
        let len = self
            .lines
            .iter()
            .map(|l| {
                let body_len = l.text_end - l.text_start;
                let body = if body_len == 0 {
                    0
                } else {
                    l.indent
                        .saturating_mul(unit_len)
                        .saturating_add(l.extra)
                        .saturating_add(body_len)
                };
                body.saturating_add(line_break.len())
            })
            .fold(0usize, usize::saturating_add)
            .saturating_sub(line_break.len());
        if len > max_bytes {
            return Err(len);
        }
        let mut out = String::with_capacity(len);
        let use_tabs = self.o.indent_style == IndentStyle::Tabs;
        for (i, line) in self.lines.iter().enumerate() {
            if i > 0 {
                out.push_str(line_break);
            }
            if !line.is_empty() {
                if use_tabs {
                    push_tabs(&mut out, line.indent);
                    push_spaces(&mut out, line.extra);
                } else {
                    push_spaces(&mut out, line.indent * unit_len + line.extra);
                }
                out.push_str(&self.text_buf[line.text_start..line.text_end]);
            }
        }
        Ok(out)
    }
}

/// Pad tagged line groups so tags line up. Groups are runs of consecutive
/// lines sharing a scope id and carrying the same tag.
fn apply_alignment(
    lines: &mut [OutLine],
    text_buf: &mut String,
    aligns: &mut [(AlignTag, usize, u32)],
    tags_used: u8,
    unit_width: usize,
) {
    let tags = [
        AlignTag::Comparison,
        AlignTag::Alias,
        AlignTag::DataType,
        AlignTag::Nullability,
        AlignTag::SetAssign,
        AlignTag::Comment,
    ];
    let mut scratch = String::new();
    for tag in tags {
        if (tags_used & tag.bit()) == 0 {
            continue;
        }
        let mut i = 0;
        while i < lines.len() {
            let Some(scope) = align_entry(&lines[i], aligns, tag) else {
                i += 1;
                continue;
            };
            let mut j = i + 1;
            while j < lines.len() && align_entry(&lines[j], aligns, tag) == Some(scope) {
                j += 1;
            }
            if j - i > 1 {
                let max_col = (i..j)
                    .map(|k| align_col(&lines[k], aligns, tag, unit_width))
                    .max()
                    .unwrap_or(0);
                for line in lines[i..j].iter_mut() {
                    pad_to(
                        line,
                        text_buf,
                        aligns,
                        tag,
                        max_col,
                        unit_width,
                        &mut scratch,
                    );
                }
            }
            i = j;
        }
    }
}

#[inline]
fn align_entry(line: &OutLine, aligns: &[(AlignTag, usize, u32)], tag: AlignTag) -> Option<u32> {
    if line.aligns_start == line.aligns_end {
        return None;
    }
    aligns[line.aligns_start..line.aligns_end]
        .iter()
        .find(|(t, _, _)| *t == tag)
        .map(|(_, _, s)| *s)
}

#[inline]
fn align_col(
    line: &OutLine,
    aligns: &[(AlignTag, usize, u32)],
    tag: AlignTag,
    unit_width: usize,
) -> usize {
    let pos = aligns[line.aligns_start..line.aligns_end]
        .iter()
        .find(|(t, _, _)| *t == tag)
        .map(|(_, p, _)| *p)
        .unwrap_or(0);
    line.indent * unit_width + line.extra + pos
}

fn pad_to(
    line: &mut OutLine,
    text_buf: &mut String,
    aligns: &mut [(AlignTag, usize, u32)],
    tag: AlignTag,
    col: usize,
    unit_width: usize,
    scratch: &mut String,
) {
    let pos = aligns[line.aligns_start..line.aligns_end]
        .iter()
        .find(|(t, _, _)| *t == tag)
        .map(|(_, p, _)| *p)
        .unwrap_or(0);
    let cur = line.indent * unit_width + line.extra + pos;
    if cur >= col {
        return;
    }
    let pad = col - cur;
    let body = &text_buf[line.text_start..line.text_end];
    let byte_pos = char_to_byte(body, pos);
    scratch.clear();
    scratch.reserve(body.len() + pad);
    scratch.push_str(&body[..byte_pos]);
    push_spaces(scratch, pad);
    scratch.push_str(&body[byte_pos..]);
    let new_start = text_buf.len();
    text_buf.push_str(scratch);
    line.text_start = new_start;
    line.text_end = text_buf.len();
    line.char_len += pad;
    for (_, p, _) in aligns[line.aligns_start..line.aligns_end].iter_mut() {
        if *p >= pos {
            *p += pad;
        }
    }
}

fn char_to_byte(s: &str, char_pos: usize) -> usize {
    if s.is_ascii() {
        return char_pos.min(s.len());
    }
    s.char_indices()
        .nth(char_pos)
        .map(|(b, _)| b)
        .unwrap_or(s.len())
}

/// Write a block comment that may span lines. Its first line goes where the
/// writer is; the rest must come out with their own text untouched, or the
/// safety check sees a changed comment and refuses the whole script.
///
/// `source_prefix` is the whitespace the comment sat behind on its own source
/// line (`None` when code came before it). Continuation lines that share that
/// prefix move with the comment to the current indent; any other line is
/// written from column zero exactly as it was.
pub(super) fn push_multiline(w: &mut Writer, text: &str, source_prefix: Option<&str>) {
    let indent = w.cur.indent;
    let extra = w.cur.extra;
    let mut lines = text.split('\n');
    if let Some(first) = lines.next() {
        w.push(first.trim_end());
    }
    for line in lines {
        let line = line.trim_end();
        if w.cur.is_empty() {
            // The line before this one was blank: `newline` would only move
            // the indent and the blank line would be lost.
            w.lines.push(OutLine::default());
        }
        match source_prefix.and_then(|prefix| line.strip_prefix(prefix)) {
            Some(rest) => {
                w.newline(indent, extra);
                w.push(rest);
            }
            None => {
                w.newline(0, 0);
                w.push(line);
            }
        }
    }
}

/// Write `text` exactly as it is, line breaks aside: a template tag or a
/// client-tool line. Lines after the first start at column zero, and
/// nothing is trimmed (a `COPY` data row's trailing tab is a value).
pub(super) fn push_verbatim(w: &mut Writer, text: &str) {
    for (i, line) in text.split('\n').enumerate() {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if i > 0 {
            if w.cur.is_empty() {
                // `newline` would only move the indent and lose the blank
                // line.
                w.lines.push(OutLine::default());
            }
            w.newline(0, 0);
        }
        w.push(line);
    }
}

pub(super) fn reindent_block_comment(
    text: &str,
    indent: usize,
    extra: usize,
    o: &Options,
) -> String {
    if !text.contains('\n') {
        return text.to_string();
    }
    let unit = o.indent_unit();
    let mut prefix = String::with_capacity(indent * unit.len() + extra);
    if o.indent_style == IndentStyle::Tabs {
        push_tabs(&mut prefix, indent);
        push_spaces(&mut prefix, extra);
    } else {
        push_spaces(&mut prefix, indent * unit.len() + extra);
    }
    let mut out = String::with_capacity(text.len() + prefix.len() * 4);
    for (i, line) in text.split('\n').enumerate() {
        if i == 0 {
            out.push_str(line.trim_end());
        } else {
            out.push('\n');
            let body = line.trim();
            out.push_str(&prefix);
            if body.starts_with('*') {
                out.push(' ');
            }
            out.push_str(body);
        }
    }
    out
}
