//! Token helpers over the project lexer for the view designer's SELECT
//! reader: significant tokens with their source offsets, depth-aware
//! splitting, identifier values per dialect, and a token-level equivalence
//! key used to prove a structured rewrite says exactly what the source said.

use sqlly_lang::sqllex::{IdentQuote, StrictLexer, TokenKind, unquote_identifier};
use sqlly_lang::sqlmodel::{DatabaseType, Dialect};

/// One significant (non-whitespace, non-comment) token.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Tok<'a> {
    pub kind: TokenKind,
    pub text: &'a str,
    pub start: usize,
    pub end: usize,
    /// Whitespace or a comment separated this token from the previous one.
    pub space_before: bool,
}

pub(crate) struct Lexed<'a> {
    pub toks: Vec<Tok<'a>>,
    pub had_comment: bool,
    pub error: bool,
}

pub(crate) fn lex(src: &str, dialect: Dialect) -> Lexed<'_> {
    let mut toks = Vec::new();
    let mut had_comment = false;
    let mut error = false;
    let mut space = false;
    for token in StrictLexer::tokenize(src, dialect) {
        match token.kind {
            TokenKind::Whitespace => space = true,
            TokenKind::Comment(_) => {
                had_comment = true;
                space = true;
            }
            kind => {
                if matches!(kind, TokenKind::Error(_)) {
                    error = true;
                }
                toks.push(Tok {
                    kind,
                    text: token.text,
                    start: token.span.start,
                    end: token.span.end,
                    space_before: space,
                });
                space = false;
            }
        }
    }
    Lexed {
        toks,
        had_comment,
        error,
    }
}

/// The tokens as one line of SQL: original token text, a single space
/// wherever the source had whitespace or a comment. Comments never survive,
/// so a `--` comment can't swallow the rest of a one-line statement.
pub(crate) fn join(toks: &[Tok<'_>]) -> String {
    let mut out = String::new();
    for (i, t) in toks.iter().enumerate() {
        if i > 0 && t.space_before {
            out.push(' ');
        }
        out.push_str(t.text);
    }
    out
}

/// An unquoted word equal to `word` (keyword or plain identifier).
pub(crate) fn is_word(t: &Tok<'_>, word: &str) -> bool {
    matches!(
        t.kind,
        TokenKind::Keyword | TokenKind::Ident(IdentQuote::None)
    ) && t.text.eq_ignore_ascii_case(word)
}

pub(crate) fn word_at(toks: &[Tok<'_>], i: usize, word: &str) -> bool {
    toks.get(i).is_some_and(|t| is_word(t, word))
}

/// A token that can name something: an identifier (quoted or not) or a
/// keyword used as a name.
pub(crate) fn is_name(t: &Tok<'_>) -> bool {
    matches!(t.kind, TokenKind::Keyword | TokenKind::Ident(_))
}

pub(crate) fn is_quoted(t: &Tok<'_>) -> bool {
    matches!(
        t.kind,
        TokenKind::Ident(IdentQuote::Bracket)
            | TokenKind::Ident(IdentQuote::DoubleQuote)
            | TokenKind::Ident(IdentQuote::Backtick)
    )
}

/// PostgreSQL folds unquoted names to lower case; the other supported
/// engines compare names case-insensitively, so their spelling is kept.
pub(crate) fn folds_lower(db: DatabaseType) -> bool {
    db.family() == Dialect::Postgres
}

/// The name a token denotes: quotes stripped, unquoted names folded the way
/// the engine folds them.
pub(crate) fn ident_value(db: DatabaseType, t: &Tok<'_>) -> String {
    if is_quoted(t) {
        unquote_identifier(t.text).into_owned()
    } else if folds_lower(db) {
        t.text.to_lowercase()
    } else {
        t.text.to_string()
    }
}

/// Whether two resolved names denote the same object on this engine.
pub(crate) fn names_eq(db: DatabaseType, a: &str, b: &str) -> bool {
    if folds_lower(db) {
        a == b
    } else {
        a.eq_ignore_ascii_case(b)
    }
}

/// Index of the `)` matching the `(` at `open`, if any.
pub(crate) fn matching_paren(toks: &[Tok<'_>], open: usize) -> Option<usize> {
    let mut depth = 0i32;
    for (i, t) in toks.iter().enumerate().skip(open) {
        match t.kind {
            TokenKind::LParen => depth += 1,
            TokenKind::RParen => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}

/// Remove parentheses that wrap the whole run (`((a = b))` → `a = b`).
pub(crate) fn strip_parens<'t, 'a>(mut toks: &'t [Tok<'a>]) -> &'t [Tok<'a>] {
    while toks.len() >= 2
        && toks[0].kind == TokenKind::LParen
        && matching_paren(toks, 0) == Some(toks.len() - 1)
    {
        toks = &toks[1..toks.len() - 1];
    }
    toks
}

/// Split at every depth-0 comma.
pub(crate) fn split_commas<'t, 'a>(toks: &'t [Tok<'a>]) -> Vec<&'t [Tok<'a>]> {
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut start = 0;
    for (i, t) in toks.iter().enumerate() {
        match t.kind {
            TokenKind::LParen => depth += 1,
            TokenKind::RParen => depth -= 1,
            TokenKind::Comma if depth == 0 => {
                out.push(&toks[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    out.push(&toks[start..]);
    out
}

/// True when a depth-0 token satisfies `pred`.
pub(crate) fn any_top_level(toks: &[Tok<'_>], pred: impl Fn(&Tok<'_>) -> bool) -> bool {
    let mut depth = 0i32;
    for t in toks {
        match t.kind {
            TokenKind::LParen => depth += 1,
            TokenKind::RParen => depth -= 1,
            _ if depth == 0 && pred(t) => return true,
            _ => {}
        }
    }
    false
}

/// A comparison key for SQL text: one entry per significant token, with
/// keywords upper-cased, names reduced to the value the engine would look
/// up, and `!=` spelled `<>`. Two texts with equal keys say the same thing
/// token for token; literals compare exactly (so `'x'` never equals `N'x'`).
pub(crate) fn equivalence_key(db: DatabaseType, sql: &str) -> Vec<String> {
    let lexed = lex(sql, db.family());
    let toks = &lexed.toks;
    let next_to_dot = |i: usize| {
        (i > 0 && toks[i - 1].kind == TokenKind::Dot)
            || toks.get(i + 1).is_some_and(|t| t.kind == TokenKind::Dot)
    };
    toks.iter()
        .enumerate()
        .filter(|(_, t)| t.kind != TokenKind::Semicolon)
        .map(|(i, t)| match t.kind {
            // A keyword spelled as part of a dotted name (`t.Date`) is a name.
            TokenKind::Keyword if !next_to_dot(i) => t.text.to_ascii_uppercase(),
            TokenKind::Keyword | TokenKind::Ident(_) => {
                let value = ident_value(db, t);
                if folds_lower(db) {
                    format!("id:{value}")
                } else {
                    format!("id:{}", value.to_lowercase())
                }
            }
            TokenKind::Operator if t.text == "!=" => "<>".to_string(),
            _ => t.text.to_string(),
        })
        .collect()
}

/// Whether two SQL texts are the same statement token for token (see
/// [`equivalence_key`]).
pub(crate) fn sql_equivalent(db: DatabaseType, a: &str, b: &str) -> bool {
    equivalence_key(db, a) == equivalence_key(db, b)
}
