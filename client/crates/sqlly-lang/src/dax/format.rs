//! DAX formatter. Calls that fit stay on one line; longer ones put each
//! argument on its own line. Only whitespace changes: the result is compared
//! with the input token by token, and a layout that would differ is refused.

use std::ops::Range;

use super::lexer::{Token, TokenKind, lex};
use super::query::{QueryLanguage, queries};

/// Lines longer than this are broken.
const WIDTH: usize = 90;
const INDENT: usize = 4;
/// Calls nested deeper than this are left alone.
const MAX_DEPTH: usize = 200;

/// Why the text was left as it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FormatError {
    /// A string, name or comment has no end, or brackets do not pair up.
    Unbalanced,
    /// MDX or a metadata query, which this does not lay out.
    NotDax,
    /// Nested too deeply to lay out.
    TooDeep,
    /// The layout would not read back as the same tokens.
    WouldChangeMeaning,
}

/// Lay out `src`: whole queries, or a fragment such as one measure's formula.
pub fn format_dax(src: &str) -> Result<String, FormatError> {
    let all = lex(src);
    if all.iter().any(|t| t.kind == TokenKind::Unterminated) {
        return Err(FormatError::Unbalanced);
    }
    if queries(src)
        .iter()
        .any(|q| matches!(q.language, QueryLanguage::Mdx | QueryLanguage::Dmv))
    {
        return Err(FormatError::NotDax);
    }
    let toks: Vec<Token> = all
        .into_iter()
        .filter(|t| t.kind != TokenKind::Whitespace)
        .collect();
    let close = pair_brackets(&toks)?;
    let space = (0..toks.len())
        .map(|i| i > 0 && space_between(src, &toks, i))
        .collect();
    let mut writer = Writer {
        src,
        toks: &toks,
        close,
        space,
        out: String::with_capacity(src.len() + src.len() / 4),
        column: 0,
        break_next: false,
    };
    writer.script();
    let mut out = writer.out;
    out.truncate(out.trim_end().len());
    if src.ends_with('\n') && !out.is_empty() {
        out.push('\n');
    }
    if same_tokens(src, &out) {
        Ok(out)
    } else {
        Err(FormatError::WouldChangeMeaning)
    }
}

fn same_tokens(a: &str, b: &str) -> bool {
    fn words(s: &str) -> Vec<(TokenKind, &str)> {
        lex(s)
            .iter()
            .filter(|t| t.kind != TokenKind::Whitespace)
            .map(|t| (t.kind, t.text(s).trim_end()))
            .collect()
    }
    words(a) == words(b)
}

/// For every opening bracket, the index of its closing one.
fn pair_brackets(toks: &[Token]) -> Result<Vec<usize>, FormatError> {
    let mut close = vec![usize::MAX; toks.len()];
    let mut open: Vec<usize> = Vec::new();
    for (i, token) in toks.iter().enumerate() {
        let wanted = match token.kind {
            TokenKind::LParen | TokenKind::LBrace => {
                open.push(i);
                if open.len() > MAX_DEPTH {
                    return Err(FormatError::TooDeep);
                }
                continue;
            }
            TokenKind::RParen => TokenKind::LParen,
            TokenKind::RBrace => TokenKind::LBrace,
            _ => continue,
        };
        let start = open.pop().ok_or(FormatError::Unbalanced)?;
        if toks[start].kind != wanted {
            return Err(FormatError::Unbalanced);
        }
        close[start] = i;
    }
    if open.is_empty() {
        Ok(close)
    } else {
        Err(FormatError::Unbalanced)
    }
}

/// Words that are followed by a space even before `(`, and after which `-`
/// is a sign.
const KEYWORDS: &[&str] = &[
    "AND", "ASC", "AT", "BY", "COLUMN", "DEFINE", "DESC", "EVALUATE", "FUNCTION", "IN", "MEASURE",
    "NOT", "OR", "ORDER", "RETURN", "START", "TABLE", "VAR",
];

fn is_keyword(word: &str) -> bool {
    KEYWORDS.iter().any(|k| k.eq_ignore_ascii_case(word))
}

/// Whether `toks[i]` is set off from the token before it.
fn space_between(src: &str, toks: &[Token], i: usize) -> bool {
    use TokenKind::*;
    let (prev, next) = (toks[i - 1], toks[i]);
    if prev.kind.is_comment() || next.kind.is_comment() {
        return true;
    }
    match (prev.kind, next.kind) {
        (LParen | LBrace, _) | (_, RParen | RBrace | Comma | Semicolon) => false,
        (Comma | Semicolon, _) => true,
        (Op, _) if is_sign(src, toks, i - 1) => false,
        (Op, _) | (_, Op) => {
            // Punctuation outside DAX's operators keeps its own spacing.
            let op = if next.kind == Op { next } else { prev };
            const SPACED: &[&str] = &[
                "+", "-", "*", "/", "^", "&", "&&", "||", "=", "==", "<>", "<", ">", "<=", ">=",
                "=>", ":=",
            ];
            SPACED.contains(&op.text(src)) || prev.end != next.start
        }
        // `COUNTROWS(`, but `NOT (` and `IN {`.
        (Ident, LParen) => is_keyword(prev.text(src)) && prev.end != next.start,
        // `Sales[Amount]` and `RETURN [Amount]` as they were written.
        (Ident | QuotedName, Bracketed) => prev.end != next.start,
        _ => true,
    }
}

/// Whether the `-` / `+` at `i` is a sign, not an operator between values.
fn is_sign(src: &str, toks: &[Token], i: usize) -> bool {
    use TokenKind::*;
    if !matches!(toks[i].text(src), "-" | "+") {
        return false;
    }
    match toks[..i].iter().rev().find(|t| !t.kind.is_comment()) {
        None => true,
        Some(before) => match before.kind {
            Op | LParen | LBrace | Comma | Semicolon => true,
            Ident => is_keyword(before.text(src)),
            _ => false,
        },
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Section {
    Define,
    /// One `MEASURE`, `VAR`, `COLUMN`, `TABLE` or `FUNCTION` of a `DEFINE`.
    Definition,
    Evaluate,
    /// `ORDER BY` / `START AT`.
    Tail,
    /// Text outside any query: a formula on its own.
    Fragment,
}

struct Writer<'a> {
    src: &'a str,
    toks: &'a [Token],
    close: Vec<usize>,
    space: Vec<bool>,
    out: String,
    column: usize,
    /// A block comment that had its line to itself keeps it.
    break_next: bool,
}

impl Writer<'_> {
    fn is(&self, i: usize, word: &str) -> bool {
        self.toks.get(i).is_some_and(|t| t.is_word(self.src, word))
    }

    fn is_op(&self, i: usize, op: &str) -> bool {
        self.toks
            .get(i)
            .is_some_and(|t| t.kind == TokenKind::Op && t.text(self.src) == op)
    }

    /// The index after `i`, stepping over a bracketed group.
    fn after(&self, i: usize) -> usize {
        if self.close[i] == usize::MAX {
            i + 1
        } else {
            self.close[i] + 1
        }
    }

    /// The first index past the comments at `i`.
    fn past_comments(&self, mut i: usize) -> usize {
        while self.toks.get(i).is_some_and(|t| t.kind.is_comment()) {
            i += 1;
        }
        i
    }

    /// The script's sections, each with the range it covers.
    fn sections(&self) -> Vec<(Section, Range<usize>)> {
        let mut found: Vec<(Section, usize)> = Vec::new();
        let mut in_define = false;
        // Inside `= VAR … RETURN …`, whose `VAR`s belong to the definition.
        let mut in_let = false;
        let mut i = 0;
        while i < self.toks.len() {
            let section = if self.is(i, "DEFINE") {
                in_define = true;
                in_let = false;
                Some(Section::Define)
            } else if self.is(i, "EVALUATE") {
                in_define = false;
                Some(Section::Evaluate)
            } else if (self.is(i, "ORDER") && self.is(i + 1, "BY"))
                || (self.is(i, "START") && self.is(i + 1, "AT"))
            {
                Some(Section::Tail)
            } else if in_define
                && !in_let
                && ["MEASURE", "COLUMN", "TABLE", "FUNCTION", "VAR"]
                    .iter()
                    .any(|w| self.is(i, w))
            {
                Some(Section::Definition)
            } else {
                None
            };
            if let Some(section) = section {
                found.push((section, i));
            } else if in_define && ((!in_let && self.is_op(i, "=")) || self.is(i, "RETURN")) {
                in_let = self.is(self.past_comments(i + 1), "VAR");
            }
            i = self.after(i);
        }
        if found.first().is_none_or(|(_, at)| *at > 0) && !self.toks.is_empty() {
            found.insert(0, (Section::Fragment, 0));
        }
        // Comments on their own lines right above a section belong to it.
        for n in 1..found.len() {
            let floor = found[n - 1].1 + usize::from(found[n - 1].0 != Section::Fragment);
            while found[n].1 > floor && self.owns_line(found[n].1 - 1) {
                found[n].1 -= 1;
            }
        }
        let ends: Vec<usize> = found
            .iter()
            .skip(1)
            .map(|(_, at)| *at)
            .chain([self.toks.len()])
            .collect();
        found
            .into_iter()
            .zip(ends)
            .map(|((section, start), end)| (section, start..end))
            .filter(|(_, range)| !range.is_empty())
            .collect()
    }

    fn script(&mut self) {
        let mut previous = None;
        for (section, range) in self.sections() {
            let indent = if section == Section::Definition {
                INDENT
            } else {
                0
            };
            if previous.is_some() {
                self.new_line(indent);
                if section == Section::Define
                    || (section == Section::Evaluate && previous != Some(Section::Definition))
                {
                    self.blank_line();
                }
            }
            // The comments above the section.
            let start = self.past_comments(range.start).min(range.end);
            for i in range.start..start {
                self.emit(i, indent);
            }
            if start > range.start && start < range.end {
                self.new_line(indent);
            }
            match section {
                Section::Fragment => self.expression(start..range.end, 0),
                Section::Tail => self.expression(start..range.end, 0),
                Section::Definition => self.binding(start..range.end, indent),
                Section::Define | Section::Evaluate => {
                    if start < range.end {
                        self.emit(start, 0);
                    }
                    let mut body = start + 1;
                    body = self.trailing_comments(body, range.end, 0);
                    if body < range.end {
                        self.new_line(0);
                        self.expression(body..range.end, 0);
                    }
                }
            }
            previous = Some(section);
        }
    }

    /// `VAR x = value`, `MEASURE T[m] = value`, `RETURN value`: the value
    /// goes on its own line when it does not fit beside its name.
    fn binding(&mut self, range: Range<usize>, indent: usize) {
        let mut value = range.start + 1;
        if !self.is(range.start, "RETURN") {
            while value < range.end && !self.is_op(value, "=") {
                value = self.after(value);
            }
            value += 1;
        }
        let value = value.min(range.end);
        for i in range.start..value {
            self.emit(i, indent);
        }
        let value = self.trailing_comments(value, range.end, indent);
        if value >= range.end {
            return;
        }
        if self.fits(value..range.end, true) {
            self.expression(value..range.end, indent);
        } else {
            self.new_line(indent + INDENT);
            self.expression(value..range.end, indent + INDENT);
        }
    }

    /// Emit comments that sit at the end of the line just written, and
    /// return the index after them.
    fn trailing_comments(&mut self, mut i: usize, end: usize, indent: usize) -> usize {
        while i < end && self.toks[i].kind.is_comment() && !self.owns_line(i) {
            self.emit(i, indent);
            i += 1;
        }
        i
    }

    fn expression(&mut self, range: Range<usize>, indent: usize) {
        // `VAR … VAR … RETURN …` is a block, one binding per line.
        let mut starts = Vec::new();
        let mut i = range.start;
        while i < range.end {
            if self.is(i, "VAR") || self.is(i, "RETURN") {
                starts.push(i);
            }
            i = self.after(i);
        }
        if let Some(&first) = starts.first() {
            if first > range.start {
                self.expression(range.start..first, indent);
            }
            for (n, &start) in starts.iter().enumerate() {
                let end = starts.get(n + 1).copied().unwrap_or(range.end);
                if start > range.start {
                    self.new_line(indent);
                }
                self.binding(start..end, indent);
            }
            return;
        }
        let fits = self.fits(range.clone(), !self.at_line_start());
        let mut i = range.start;
        while i < range.end {
            if self.close[i] != usize::MAX {
                self.group(i, indent);
            } else {
                if !fits && i > range.start && (self.is_op(i, "&&") || self.is_op(i, "||")) {
                    self.new_line(indent);
                }
                self.emit(i, indent);
            }
            i = self.after(i);
        }
    }

    fn group(&mut self, open: usize, indent: usize) {
        let close = self.close[open];
        let fits = self.fits(open..close + 1, !self.at_line_start() && self.space[open]);
        self.emit(open, indent);
        if fits || close == open + 1 {
            for i in open + 1..=close {
                self.emit(i, indent);
            }
            return;
        }
        let inner = indent + INDENT;
        let mut start = self.trailing_comments(open + 1, close, inner);
        while start < close {
            let mut end = start;
            while end < close
                && !matches!(self.toks[end].kind, TokenKind::Comma | TokenKind::Semicolon)
            {
                end = self.after(end);
            }
            self.new_line(inner);
            self.expression(start..end, inner);
            start = end;
            if end < close {
                self.emit(end, inner);
                start = self.trailing_comments(end + 1, close, inner);
            }
        }
        self.new_line(indent);
        self.emit(close, indent);
    }

    /// Whether the range can follow on the current line in one piece.
    fn fits(&self, range: Range<usize>, spaced: bool) -> bool {
        let mut width = self.column + usize::from(spaced);
        for i in range.clone() {
            let text = self.toks[i].text(self.src);
            if self.toks[i].kind.is_comment()
                || text.contains('\n')
                || self.is(i, "VAR")
                || self.is(i, "RETURN")
            {
                return false;
            }
            width += text.chars().count() + usize::from(i > range.start && self.space[i]);
            if width > WIDTH {
                return false;
            }
        }
        true
    }

    /// Whether nothing but blanks stands before the comment on its line.
    fn owns_line(&self, i: usize) -> bool {
        let token = self.toks[i];
        token.kind.is_comment()
            && self.src[..token.start]
                .rsplit('\n')
                .next()
                .is_some_and(|line| line.trim().is_empty())
    }

    fn emit(&mut self, i: usize, indent: usize) {
        let token = self.toks[i];
        let after_line_comment = i > 0 && self.toks[i - 1].kind == TokenKind::LineComment;
        if i > 0 && (after_line_comment || self.break_next || self.owns_line(i)) {
            if !self.at_line_start() {
                self.new_line(indent);
            }
        } else if self.space[i] && !self.at_line_start() {
            self.push(" ");
        }
        self.break_next = token.kind == TokenKind::BlockComment
            && self.src[token.end..]
                .split('\n')
                .next()
                .is_some_and(|rest| rest.trim().is_empty());
        self.push(token.text(self.src).trim_end());
    }

    fn push(&mut self, text: &str) {
        self.out.push_str(text);
        self.column = match text.rfind('\n') {
            Some(at) => text[at + 1..].chars().count(),
            None => self.column + text.chars().count(),
        };
    }

    /// End the line. A line that holds nothing yet is only re-indented.
    fn new_line(&mut self, indent: usize) {
        self.out.truncate(self.out.trim_end_matches(' ').len());
        if !self.out.is_empty() && !self.out.ends_with('\n') {
            self.out.push('\n');
        }
        self.out.extend(std::iter::repeat_n(' ', indent));
        self.column = indent;
    }

    fn blank_line(&mut self) {
        if !self.out.is_empty() {
            self.out.push('\n');
        }
    }

    fn at_line_start(&self) -> bool {
        self.out.len() == self.out.trim_end_matches(' ').len() + self.column
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(src: &str, expected: &str) {
        let out = format_dax(src).unwrap();
        assert_eq!(out, expected, "\n{out}");
        assert_eq!(format_dax(&out).unwrap(), out, "not idempotent");
    }

    #[test]
    fn short_calls_stay_on_one_line() {
        check(
            "evaluate   topn( 10,'Sales' ,[Amount]*-1 ,desc)order by [Amount] desc",
            "evaluate\ntopn(10, 'Sales', [Amount] * -1, desc)\norder by [Amount] desc",
        );
    }

    #[test]
    fn long_calls_break_one_argument_per_line() {
        check(
            "DEFINE MEASURE Sales[Margin %] = VAR a = [Total Sales] VAR b = [Total Cost] RETURN DIVIDE(a - b, a) VAR Cut = 10\nEVALUATE SUMMARIZECOLUMNS('Date'[Calendar Year], 'Product'[Category], \"Sales\", [Total Sales], \"Margin\", [Margin %]) ORDER BY 'Date'[Calendar Year] EVALUATE {1}",
            "DEFINE
    MEASURE Sales[Margin %] =
        VAR a = [Total Sales]
        VAR b = [Total Cost]
        RETURN DIVIDE(a - b, a)
    VAR Cut = 10
EVALUATE
SUMMARIZECOLUMNS(
    'Date'[Calendar Year],
    'Product'[Category],
    \"Sales\",
    [Total Sales],
    \"Margin\",
    [Margin %]
)
ORDER BY 'Date'[Calendar Year]

EVALUATE
{1}",
        );
    }

    #[test]
    fn comments_keep_their_place() {
        check(
            "// top\nEVALUATE // here\n/* block */\nFILTER(T, // the table\n  // own line\n  T[a] > 1 -- last\n)\n",
            "// top
EVALUATE // here
/* block */
FILTER(
    T, // the table
    // own line
    T[a] > 1 -- last
)
",
        );
    }

    #[test]
    fn long_conditions_break_before_the_operator() {
        check(
            "CALCULATE([Total Sales], FILTER(ALL('Product'), 'Product'[Category] = \"Bikes\" && 'Product'[Color] = \"Red\" || 'Product'[Color] = \"Black\"))",
            "CALCULATE(
    [Total Sales],
    FILTER(
        ALL('Product'),
        'Product'[Category] = \"Bikes\"
        && 'Product'[Color] = \"Red\"
        || 'Product'[Color] = \"Black\"
    )
)",
        );
    }

    #[test]
    fn text_that_cannot_be_laid_out_is_refused() {
        assert_eq!(format_dax("EVALUATE (T"), Err(FormatError::Unbalanced));
        assert_eq!(format_dax("EVALUATE (T}"), Err(FormatError::Unbalanced));
        assert_eq!(format_dax("ROW(\"a, 1)"), Err(FormatError::Unbalanced));
        assert_eq!(
            format_dax("SELECT * FROM $SYSTEM.DBSCHEMA_CATALOGS"),
            Err(FormatError::NotDax)
        );
        assert_eq!(format_dax(&"(".repeat(1000)), Err(FormatError::TooDeep));
        assert_eq!(format_dax(""), Ok(String::new()));
    }
}
