//! The lexed, statement-split script, cached per text.

use super::*;

/// The lexed and statement-split script. Built once per distinct text and
/// shared by every request against that text (completion, hover, signature
/// help and the lint usually ask about the same buffer back to back).
#[derive(Debug)]
pub struct Parsed {
    pub hash: u64,
    /// Every token, trivia included (comment and string detection at the caret).
    pub all: Vec<Token>,
    /// Significant tokens only, in order.
    pub toks: Vec<Token>,
    /// Token-index range of each statement in `toks`, split at depth-0 `;`
    /// and at the blank lines between queries.
    pub statements: Vec<StatementSpan>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatementSpan {
    pub kind: StatementKind,
    /// Which query of the script the statement belongs to, from 0.
    pub query: usize,
    /// Index range into `Parsed::toks`.
    pub first: usize,
    pub last: usize,
    /// Byte region the statement owns: from its first token to the `;` that
    /// ends it (or the end of the text), so a caret in trailing whitespace
    /// still belongs to it.
    pub region_start: usize,
    pub region_end: usize,
}

pub(super) fn text_hash(text: &str) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

thread_local! {
    static CACHE: RefCell<Option<Rc<Parsed>>> = const { RefCell::new(None) };
}

/// The parsed form of `text`, from the one-entry cache when the text is
/// unchanged since the last request on this thread.
pub fn parsed(text: &str) -> Rc<Parsed> {
    let hash = text_hash(text);
    if let Some(hit) = CACHE.with(|c| {
        c.borrow()
            .as_ref()
            .filter(|p| p.hash == hash && p.all.last().map_or(0, |t| t.end) == text.len())
            .cloned()
    }) {
        return hit;
    }
    let parsed = Rc::new(parse_uncached(text, hash));
    CACHE.with(|c| *c.borrow_mut() = Some(parsed.clone()));
    parsed
}

pub(super) fn parse_uncached(text: &str, hash: u64) -> Parsed {
    let all = script_tokens(text);
    let toks: Vec<Token> = all
        .iter()
        .filter(|t| !t.kind.is_trivia())
        .cloned()
        .collect();
    let mut statements = Vec::new();
    let mut depth = 0i32;
    let mut first = 0usize;
    let mut region_start = 0usize;
    let mut query = 0usize;
    let mut push =
        |query: usize, first: usize, last_excl: usize, region_start: usize, region_end: usize| {
            if first >= last_excl {
                return;
            }
            let kind = classify_statement(text, &toks[first..last_excl]);
            statements.push(StatementSpan {
                kind,
                query,
                first,
                last: last_excl,
                region_start,
                region_end,
            });
        };
    let breaks = query_breaks(text, &all);
    let mut next_break = breaks.iter().peekable();
    for (i, t) in toks.iter().enumerate() {
        if let Some(gap) = next_break.next_if(|b| b.start == t.start) {
            push(query, first, i, region_start, gap.end);
            query += 1;
            first = i;
            region_start = gap.end + 1;
        }
        match t.kind {
            TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => depth += 1,
            TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => {
                depth = (depth - 1).max(0)
            }
            TokenKind::Semicolon if depth == 0 => {
                push(query, first, i, region_start, t.start);
                first = i + 1;
                region_start = t.end;
            }
            _ => {}
        }
    }
    push(query, first, toks.len(), region_start, text.len());
    Parsed {
        hash,
        all,
        toks,
        statements,
    }
}

/// Mirror `sqlly_lang::kql::pipeline::parse_script`'s statement classification
/// directly on the already-lexed significant tokens, avoiding a second full
/// `lex(text)` and avoiding O(S^2) lookup by start offset.
fn classify_statement(text: &str, stmt_toks: &[Token]) -> StatementKind {
    let mut stray = false;
    let mut iter = stmt_toks.iter();
    while let Some(t) = iter.next() {
        match t.kind {
            TokenKind::Dot => {
                if !stray || iter.next().is_some_and(|n| n.kind == TokenKind::Ident) {
                    return StatementKind::Command;
                }
                break;
            }
            TokenKind::Op | TokenKind::Unknown => stray = true,
            _ => break,
        }
    }
    let head = &stmt_toks[0];
    if head.kind != TokenKind::Ident {
        return StatementKind::Tabular;
    }
    let word = head.text(text);
    let is = |at: usize, kind: TokenKind| stmt_toks.get(at).is_some_and(|t| t.kind == kind);
    // `let ['max rows'] = 5`
    if word.eq_ignore_ascii_case("let") && is(1, TokenKind::LBracket) && is(2, TokenKind::String) {
        return StatementKind::Let;
    }
    if !is(1, TokenKind::Ident) {
        return StatementKind::Tabular;
    }
    if word.eq_ignore_ascii_case("let") {
        StatementKind::Let
    } else if word.eq_ignore_ascii_case("set") {
        StatementKind::Set
    } else if word.eq_ignore_ascii_case("declare") {
        StatementKind::Declare
    } else if word.eq_ignore_ascii_case("alias") {
        StatementKind::Alias
    } else if word.eq_ignore_ascii_case("restrict") {
        StatementKind::Restrict
    } else if word.eq_ignore_ascii_case("pattern") {
        StatementKind::Pattern
    } else {
        StatementKind::Tabular
    }
}
