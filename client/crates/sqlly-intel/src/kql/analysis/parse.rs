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
    /// Token-index range of each statement in `toks`, split at depth-0 `;`.
    pub statements: Vec<StatementSpan>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatementSpan {
    pub kind: StatementKind,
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
    let all = lex(text);
    let toks: Vec<Token> = all
        .iter()
        .filter(|t| !t.kind.is_trivia())
        .cloned()
        .collect();
    let script = parse_script(text);
    let mut statements = Vec::new();
    let mut depth = 0i32;
    let mut first = 0usize;
    let mut region_start = 0usize;
    let mut push = |first: usize, last_excl: usize, region_start: usize, region_end: usize| {
        if first >= last_excl {
            return;
        }
        let start = toks[first].start;
        let kind = script
            .statements
            .iter()
            .find(|s| s.start == start)
            .map_or(StatementKind::Tabular, |s| s.kind);
        statements.push(StatementSpan {
            kind,
            first,
            last: last_excl,
            region_start,
            region_end,
        });
    };
    for (i, t) in toks.iter().enumerate() {
        match t.kind {
            TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => depth += 1,
            TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => {
                depth = (depth - 1).max(0)
            }
            TokenKind::Semicolon if depth == 0 => {
                push(first, i, region_start, t.start);
                first = i + 1;
                region_start = t.end;
            }
            _ => {}
        }
    }
    push(first, toks.len(), region_start, text.len());
    Parsed {
        hash,
        all,
        toks,
        statements,
    }
}
