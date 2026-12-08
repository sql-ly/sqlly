//! Input limits the formatter checks before doing any real work.
//!
//! The formatter is fast on ordinary SQL: tens of megabytes a second,
//! linear in the size of the script. Two things break that:
//!
//! * **Nesting.** The layout engine recurses once per level of parentheses
//!   (subqueries, function calls, grouping) and `CASE`, and indents once per
//!   level of `BEGIN` / `IF` / `LOOP` blocks. A few hundred levels of nested
//!   subqueries overflow a 1 MB stack (a Windows main thread, a WebAssembly
//!   module), which would crash the app or the page instead of formatting.
//! * **Size.** Formatting is linear, but a script big enough still takes
//!   seconds on the UI thread.
//!
//! So [`super::format_sql_report`] measures both up front, from the token
//! stream and without recursion, and declines with
//! [`FormatDecline::TooDeep`](super::FormatDecline::TooDeep) or
//! [`FormatDecline::TooLarge`](super::FormatDecline::TooLarge) instead of
//! starting work it cannot finish safely. The input then comes back
//! unchanged, like every other decline.

use crate::sqllex::{IdentQuote, Token, TokenKind};

/// Deepest nesting the formatter lays out: parentheses, `CASE` and
/// procedural blocks (`BEGIN … END`, `IF`, `WHILE`, `LOOP`) counted
/// together.
///
/// Chosen from measurements on a 1 MB stack, the smallest the formatter
/// runs on (a Windows main thread, a WebAssembly module). The most
/// stack-hungry shape, `IN (SELECT … WHERE x IN (SELECT …` nested over and
/// over, overflows at about 375 levels in a debug build and 830 in a
/// release build; plain parentheses at about 1,450 / 3,100, `CASE` at
/// 2,400 / 6,500. 150 levels keeps the worst shape under 40% of that stack
/// even in a debug build and formats in a couple of milliseconds. Real SQL
/// rarely nests more than 20 levels.
pub const MAX_NESTING_DEPTH: usize = 150;

/// Largest input the formatter takes, in bytes (UTF-8).
///
/// The formatter runs at roughly 20 MB a second on a script of ordinary
/// statements in a release build, so 10 MB is about half a second of work,
/// the most a synchronous format on the UI thread should cost.
pub const MAX_INPUT_BYTES: usize = 10 * 1024 * 1024;

/// Longest output the formatter produces, in bytes.
///
/// Every level of nesting indents its lines once more, so a large script
/// that also nests deeply grows enormously when laid out: 8.7 MB of
/// subqueries nested 150 deep comes to 1.28 GB of indentation. Lines keep
/// their indent as a count until the end, so this is checked before the
/// text is built. Ordinary formatting grows SQL by a factor of one to three,
/// well inside this.
pub const MAX_OUTPUT_BYTES: usize = 64 * 1024 * 1024;

/// The limits [`super::format_sql_report_with_limits`] enforces.
/// [`FormatLimits::DEFAULT`] is what every formatting surface uses; tests
/// and tools pass smaller ones.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FormatLimits {
    /// Deepest nesting laid out (see [`MAX_NESTING_DEPTH`]).
    pub max_depth: usize,
    /// Largest input in bytes (see [`MAX_INPUT_BYTES`]).
    pub max_bytes: usize,
    /// Largest output in bytes (see [`MAX_OUTPUT_BYTES`]).
    pub max_output_bytes: usize,
}

impl FormatLimits {
    pub const DEFAULT: Self = Self {
        max_depth: MAX_NESTING_DEPTH,
        max_bytes: MAX_INPUT_BYTES,
        max_output_bytes: MAX_OUTPUT_BYTES,
    };
}

impl Default for FormatLimits {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// How deep a run of tokens nests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Nesting {
    /// The deepest level reached, `base` included.
    pub(super) depth: usize,
    /// Byte offset of the token that first went past the limit.
    pub(super) over_at: Option<usize>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Opener {
    Paren,
    Case,
}

/// Words that follow `END` to name what it closes (`END CASE`, `END IF`,
/// `END LOOP`, `END TRY`, …). The word after `END` is part of the `END`,
/// never an opener of its own.
const END_TAILS: &[&str] = &[
    "case", "if", "loop", "while", "repeat", "for", "try", "catch",
];

/// The nesting of parentheses and `CASE … END` in `tokens`, starting at
/// `base` levels (a procedural unit's indent). Iterative, linear, and
/// tolerant of unbalanced input: a stray `)` or `END` closes nothing, an
/// unclosed `(` stays open to the end.
///
/// A `)` also closes any `CASE` left open inside its parentheses, matching
/// the paren tree the layout engine builds.
pub(super) fn measure_nesting<'a, 't>(
    tokens: impl IntoIterator<Item = &'t Token<'a>>,
    base: usize,
    limit: usize,
) -> Nesting
where
    'a: 't,
{
    let mut stack: Vec<Opener> = Vec::new();
    let mut out = Nesting {
        depth: base,
        over_at: None,
    };
    let mut after_end = false;
    let mut first: Option<usize> = None;
    for t in tokens {
        if t.is_trivia() {
            continue;
        }
        first.get_or_insert(t.span.start);
        // `END CASE` / `END IF`: the word after `END` belongs to it.
        if std::mem::take(&mut after_end) && END_TAILS.iter().any(|w| is_word(t, w)) {
            continue;
        }
        let opened = match t.kind {
            TokenKind::LParen => Some(Opener::Paren),
            TokenKind::RParen => {
                if let Some(open) = stack.iter().rposition(|o| *o == Opener::Paren) {
                    stack.truncate(open);
                }
                None
            }
            _ if is_word(t, "end") => {
                if stack.last() == Some(&Opener::Case) {
                    stack.pop();
                }
                after_end = true;
                None
            }
            _ if is_word(t, "case") => Some(Opener::Case),
            _ => None,
        };
        if let Some(opener) = opened {
            stack.push(opener);
            let depth = base + stack.len();
            if depth > out.depth {
                out.depth = depth;
            }
            if depth > limit && out.over_at.is_none() {
                out.over_at = Some(t.span.start);
            }
        }
    }
    // A block indent already past the limit: the run's first token is
    // where it went too deep.
    if base > limit && out.over_at.is_none() {
        out.over_at = Some(first.unwrap_or(0));
    }
    out
}

fn is_word(t: &Token<'_>, w: &str) -> bool {
    matches!(
        t.kind,
        TokenKind::Keyword | TokenKind::Ident(IdentQuote::None)
    ) && t.text.eq_ignore_ascii_case(w)
}
