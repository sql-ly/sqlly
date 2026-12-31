//! What a script defines for itself: measures, columns, tables, functions
//! and variables, and the names it gives to columns it makes up.

use sqlly_lang::dax::lexer::{Token, TokenKind, lex};
use sqlly_lang::dax::unquote;

/// The script's own tokens and names.
pub(super) struct Script<'a> {
    pub text: &'a str,
    /// Without whitespace and comments.
    pub tokens: Vec<Token>,
    pub variables: Vec<String>,
    /// `(table, name)` of query-scoped measures.
    pub measures: Vec<(String, String)>,
    pub columns: Vec<(String, String)>,
    pub tables: Vec<String>,
    pub functions: Vec<String>,
}

impl<'a> Script<'a> {
    pub fn new(text: &'a str) -> Script<'a> {
        let tokens: Vec<Token> = lex(text)
            .into_iter()
            .filter(|t| !t.kind.is_trivia())
            .collect();
        let mut out = Script {
            text,
            variables: Vec::new(),
            measures: Vec::new(),
            columns: Vec::new(),
            tables: Vec::new(),
            functions: Vec::new(),
            tokens,
        };
        for i in 0..out.tokens.len() {
            let next = |n: usize| out.tokens.get(i + n);
            let name_at = |n: usize| next(n).map(|t| unquote(t.text(text)));
            let is = |word: &str| out.tokens[i].is_word(text, word);
            let kind = next(1).map(|t| t.kind);
            let is_name = matches!(kind, Some(TokenKind::Ident | TokenKind::QuotedName));
            if is("VAR") && kind == Some(TokenKind::Ident) {
                out.variables.extend(name_at(1));
            } else if (is("MEASURE") || is("COLUMN")) && is_name {
                if next(2).is_some_and(|t| t.kind == TokenKind::Bracketed)
                    && let (Some(table), Some(name)) = (name_at(1), name_at(2))
                {
                    if is("MEASURE") {
                        out.measures.push((table, name));
                    } else {
                        out.columns.push((table, name));
                    }
                }
            } else if is("TABLE") && is_name {
                out.tables.extend(name_at(1));
            } else if is("FUNCTION") && kind == Some(TokenKind::Ident) {
                out.functions.extend(name_at(1));
            }
        }
        out
    }

    /// Whether the script itself writes `name` as text, which is how DAX
    /// names the columns a query makes up (`ADDCOLUMNS(T, "Name", …)`).
    pub fn names_column(&self, name: &str) -> bool {
        self.tokens.iter().any(|t| {
            t.kind == TokenKind::String
                && t.text(self.text)
                    .trim_matches('"')
                    .replace("\"\"", "\"")
                    .eq_ignore_ascii_case(name)
        })
    }

    pub fn has_table(&self, name: &str) -> bool {
        let same = |t: &String| t.eq_ignore_ascii_case(name);
        self.tables.iter().any(same) || self.variables.iter().any(same)
    }

    /// Whether the text calls one of `functions`.
    pub fn calls(&self, starts_with: &str) -> bool {
        self.tokens.iter().any(|t| {
            t.kind == TokenKind::Ident
                && t.text(self.text)
                    .get(..starts_with.len())
                    .is_some_and(|w| w.eq_ignore_ascii_case(starts_with))
        })
    }
}
