//! A script as the rules see it: the tokens that matter, with matching
//! parentheses joined up, and the parts that cannot be read.

use sqlly_lang::sqlformat::{SqlDialect, detect_sql_dialect, lex_dialect_for, script_tokens_for};
use sqlly_lang::sqllex::{CommentShape, IdentQuote, StringShape, TokenKind, unquote_identifier};

use super::{NotChecked, NotCheckedReason};
use crate::dbt::template::{Expr, TagKind, parse_expr, scan_tags, statement_parts};

/// Marks a parenthesis whose partner is missing.
pub(super) const NONE: usize = usize::MAX;

#[derive(Debug, Clone, Copy)]
pub(super) struct Tok<'a> {
    pub kind: TokenKind,
    pub start: usize,
    pub end: usize,
    pub text: &'a str,
    /// For `(`, the index of its `)`; for `)`, of its `(`.
    pub partner: usize,
    /// A line break stands between this token and the one before it.
    pub starts_line: bool,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct Comment<'a> {
    pub start: usize,
    pub end: usize,
    pub text: &'a str,
}

/// What a `{{ … }}` tag stands for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Tag {
    /// `ref()`, `source()` or `this`: a table.
    Relation,
    /// `var()` or `env_var()`: one value.
    Value,
    Opaque,
}

pub(super) struct Script<'a> {
    pub toks: Vec<Tok<'a>>,
    pub comments: Vec<Comment<'a>>,
    /// Never `AutoDetect`.
    pub sql: SqlDialect,
    pub not_checked: Vec<NotChecked>,
    /// Where template branches and loops stand, in order.
    pub branches: Vec<usize>,
    pub has_errors: bool,
}

fn tag_of(text: &str) -> Tag {
    let inner = text
        .trim_start_matches("{{")
        .trim_end_matches("}}")
        .trim_matches('-')
        .trim();
    match parse_expr(inner) {
        Ok(expr) => match expr.call_name() {
            Some("ref" | "source") => Tag::Relation,
            Some("var" | "env_var") => Tag::Value,
            Some(_) => Tag::Opaque,
            None if inner == "this" => Tag::Relation,
            None if matches!(expr, Expr::Str(_) | Expr::Num(_) | Expr::Bool(_)) => Tag::Value,
            None => Tag::Opaque,
        },
        Err(_) => Tag::Opaque,
    }
}

impl<'a> Script<'a> {
    pub fn read(text: &'a str, dialect: SqlDialect) -> Self {
        let sql = match dialect {
            SqlDialect::AutoDetect => detect_sql_dialect(text),
            fixed => fixed,
        };
        let dialect = lex_dialect_for(text, sql);
        let mut script = Self {
            toks: Vec::with_capacity(text.len() / 6),
            comments: Vec::new(),
            sql,
            not_checked: Vec::new(),
            branches: Vec::new(),
            has_errors: false,
        };
        let mut open: Vec<usize> = Vec::new();
        // Where the statement being read starts.
        let mut first = 0;
        for token in script_tokens_for(text, dialect, sql == SqlDialect::Databricks) {
            let (start, end) = (token.span.start, token.span.end);
            match token.kind {
                TokenKind::Whitespace => continue,
                TokenKind::Comment(shape) => {
                    script.comment(start, end, token.text, shape);
                    continue;
                }
                TokenKind::Error(_) => {
                    script.has_errors = true;
                    script.miss(start, end, NotCheckedReason::Unreadable);
                }
                TokenKind::StringLit(StringShape::Verbatim)
                    if token.text.starts_with("{{") && tag_of(token.text) == Tag::Opaque =>
                {
                    script.miss(start, end, NotCheckedReason::TemplateExpression);
                }
                TokenKind::StringLit(shape) if script.takes_body(first, token.text, shape) => {
                    script.miss(start, end, NotCheckedReason::RoutineBody);
                }
                _ => {}
            }
            let index = script.toks.len();
            let starts_line = script
                .toks
                .last()
                .is_none_or(|t| text[t.end..start].contains('\n'));
            let mut partner = NONE;
            match token.kind {
                TokenKind::LParen => open.push(index),
                TokenKind::RParen => {
                    if let Some(other) = open.pop() {
                        partner = other;
                        script.toks[other].partner = index;
                    }
                }
                // A statement ends every parenthesis left open in it.
                TokenKind::Semicolon => {
                    open.clear();
                    first = index + 1;
                }
                _ => {}
            }
            script.toks.push(Tok {
                kind: token.kind,
                start,
                end,
                text: token.text,
                partner,
                starts_line,
            });
        }
        script
    }

    /// Whether the string `text`, the next token of the statement that starts
    /// at `first`, holds the code of a routine.
    fn takes_body(&self, first: usize, text: &str, shape: StringShape) -> bool {
        let back = |n: usize, word: &str| {
            self.toks
                .len()
                .checked_sub(n)
                .is_some_and(|i| self.toks[i].is_word(word))
        };
        // `DO $$…`, `DO LANGUAGE plpgsql $$…`.
        let block = back(1, "DO") || (back(3, "DO") && back(2, "LANGUAGE"));
        match shape {
            StringShape::DollarQuoted => {
                text.contains('\n') || block || back(1, "AS") || back(1, "IMMEDIATE")
            }
            // A name such as 'MODULE_PATHNAME' has no spaces. In T-SQL and
            // MySQL a string after AS is an alias.
            StringShape::Plain | StringShape::National | StringShape::Escape => {
                text.contains(char::is_whitespace)
                    && !matches!(self.sql, SqlDialect::Tsql | SqlDialect::Mysql)
                    && (block || (back(1, "AS") && self.creates_routine(first)))
            }
            StringShape::OracleQ | StringShape::Verbatim => false,
        }
    }

    /// `CREATE [OR REPLACE …] FUNCTION` or `PROCEDURE` at `first`.
    fn creates_routine(&self, first: usize) -> bool {
        self.is(first, "CREATE")
            && (first + 1..first + 6).any(|i| self.is_any(i, &["FUNCTION", "PROCEDURE"]))
    }

    fn miss(&mut self, start: usize, end: usize, reason: NotCheckedReason) {
        self.not_checked.push(NotChecked { start, end, reason });
    }

    fn comment(&mut self, start: usize, end: usize, text: &'a str, shape: CommentShape) {
        match shape {
            CommentShape::Line | CommentShape::Block => {
                self.comments.push(Comment { start, end, text });
            }
            CommentShape::ClientLine => {}
            CommentShape::Template => {
                for tag in scan_tags(text) {
                    let inner = &text[tag.inner.clone()];
                    match tag.kind {
                        TagKind::Comment => self.comments.push(Comment {
                            start,
                            end,
                            text: inner,
                        }),
                        TagKind::Expression => {
                            let config = parse_expr(inner)
                                .is_ok_and(|expr| expr.call_name() == Some("config"));
                            if !config {
                                self.miss(start, end, NotCheckedReason::TemplateExpression);
                            }
                        }
                        TagKind::Statement => {
                            // `set x = …` and `do …` put no text in the SQL.
                            let (word, rest) = statement_parts(inner);
                            let silent = word == "do" || (word == "set" && rest.contains('='));
                            if !silent {
                                self.branches.push(start);
                            }
                        }
                    }
                }
            }
        }
    }

    pub fn len(&self) -> usize {
        self.toks.len()
    }

    /// The bare word at `i` (keyword or unquoted name) when it is not part
    /// of a dotted name.
    pub fn word(&self, i: usize) -> Option<&'a str> {
        let tok = self.toks.get(i)?;
        let bare = matches!(
            tok.kind,
            TokenKind::Keyword | TokenKind::Ident(IdentQuote::None)
        );
        let dotted = i > 0 && self.toks[i - 1].kind == TokenKind::Dot;
        (bare && !dotted).then_some(tok.text)
    }

    pub fn is(&self, i: usize, word: &str) -> bool {
        self.word(i).is_some_and(|w| w.eq_ignore_ascii_case(word))
    }

    pub fn is_any(&self, i: usize, words: &[&str]) -> bool {
        self.word(i)
            .is_some_and(|w| words.iter().any(|x| w.eq_ignore_ascii_case(x)))
    }

    /// [`Self::is_any`] of the token before `i`.
    pub fn after_any(&self, i: usize, words: &[&str]) -> bool {
        i > 0 && self.is_any(i - 1, words)
    }

    pub fn kind(&self, i: usize) -> Option<TokenKind> {
        self.toks.get(i).map(|t| t.kind)
    }

    pub fn is_text(&self, i: usize, text: &str) -> bool {
        self.toks.get(i).is_some_and(|t| t.text == text)
    }

    /// The index after the token at `i`, stepping over a whole `( … )`. A
    /// parenthesis that is never closed counts as one token.
    pub fn next(&self, i: usize) -> usize {
        match self.toks.get(i) {
            Some(t) if t.kind == TokenKind::LParen && t.partner != NONE => t.partner + 1,
            _ => i + 1,
        }
    }

    /// `(` followed by a query.
    pub fn opens_query(&self, i: usize) -> bool {
        self.kind(i) == Some(TokenKind::LParen) && self.is_any(i + 1, &["SELECT", "WITH"])
    }

    /// An identifier that is quoted, or a bare one that is no keyword.
    pub fn is_name(&self, i: usize) -> bool {
        matches!(self.kind(i), Some(TokenKind::Ident(_)))
    }

    /// A bare word on a new line in T-SQL, which needs no semicolon between
    /// statements: it may be the next one, not an alias.
    pub fn may_start_statement(&self, tok: &Tok<'_>) -> bool {
        self.sql == SqlDialect::Tsql
            && tok.starts_line
            && tok.kind == TokenKind::Ident(IdentQuote::None)
    }

    /// The name at `i` without its quotes.
    pub fn name(&self, i: usize) -> String {
        self.toks.get(i).map_or_else(String::new, |t| match t.kind {
            TokenKind::Ident(IdentQuote::None) | TokenKind::Keyword => t.text.to_string(),
            _ => unquote_identifier(t.text).into_owned(),
        })
    }

    pub fn tag(&self, i: usize) -> Option<Tag> {
        let t = self.toks.get(i)?;
        if t.kind != TokenKind::StringLit(StringShape::Verbatim) {
            return None;
        }
        Some(if t.text.starts_with("{{") {
            tag_of(t.text)
        } else {
            Tag::Opaque
        })
    }

    /// Whether a template branch or loop stands between two offsets.
    pub fn branches_between(&self, start: usize, end: usize) -> bool {
        let at = self.branches.partition_point(|&b| b < start);
        self.branches.get(at).is_some_and(|&b| b < end)
    }
}

impl Tok<'_> {
    pub fn is_word(&self, word: &str) -> bool {
        matches!(
            self.kind,
            TokenKind::Keyword | TokenKind::Ident(IdentQuote::None)
        ) && self.text.eq_ignore_ascii_case(word)
    }
}
