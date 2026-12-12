//! Scopes (the columns between two stages), the analysis environment and pipeline splitting.

use super::*;

/// Where a column in scope came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ColumnOrigin {
    /// A column of a table, view or function, under its own name.
    Table { table: String, column: String },
    /// Created or renamed by a pipeline stage.
    Stage { index: usize, operator: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopeColumn {
    pub name: String,
    pub ty: KqlType,
    pub origin: ColumnOrigin,
}

/// The columns flowing between two stages.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Scope {
    /// Shared between the scopes of consecutive stages: most stages (`where`,
    /// `sort`, `take`, …) pass their columns through unchanged, so a scope is
    /// cloned per stage without copying a wide table's column list. Mutate
    /// through [`Scope::columns_mut`].
    pub columns: Arc<Vec<ScopeColumn>>,
    /// False once any stage was not fully modelled (an unknown operator, a
    /// plugin, an unknown table): the columns are a best guess.
    pub exact: bool,
    /// The table the pipeline reads, when it reads exactly one.
    pub source_table: Option<String>,
    /// The source expression as written (`T`, `cluster('c').database('d').T`),
    /// for building a value-sampling request against the same table.
    pub source_expr: Option<String>,
}

impl Scope {
    pub(super) fn unknown() -> Self {
        Scope {
            exact: false,
            ..Scope::default()
        }
    }

    pub fn column(&self, name: &str) -> Option<&ScopeColumn> {
        self.columns.iter().find(|c| c.name == name)
    }

    /// The column list for editing (copied first when another scope shares it).
    pub(super) fn columns_mut(&mut self) -> &mut Vec<ScopeColumn> {
        Arc::make_mut(&mut self.columns)
    }

    pub(super) fn push(&mut self, column: ScopeColumn) {
        let columns = self.columns_mut();
        if let Some(existing) = columns.iter_mut().find(|c| c.name == column.name) {
            *existing = column;
        } else {
            columns.push(column);
        }
    }

    pub(super) fn remove(&mut self, name: &str) {
        if self.column(name).is_some() {
            self.columns_mut().retain(|c| c.name != name);
        }
    }
}

/// What a `let` name stands for in later statements.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LetBinding {
    Tabular(Scope),
    Scalar(KqlType),
    Function,
}

/// Everything stage analysis reads besides the tokens.
pub struct Env<'a> {
    pub text: &'a str,
    pub toks: &'a [Token],
    pub schema: &'a KqlSchema,
    pub lets: HashMap<String, LetBinding>,
    pub vocab: &'static KqlVocabulary,
}

impl<'a> Env<'a> {
    pub fn new(text: &'a str, parsed: &'a Parsed, schema: &'a KqlSchema) -> Self {
        Env {
            text,
            toks: &parsed.toks,
            schema,
            lets: HashMap::new(),
            vocab: vocabulary(),
        }
    }

    pub fn tok_text(&self, i: usize) -> &'a str {
        self.toks[i].text(self.text)
    }

    pub(super) fn is(&self, i: usize, kind: TokenKind) -> bool {
        self.toks.get(i).is_some_and(|t| t.kind == kind)
    }

    pub(super) fn is_word(&self, i: usize, word: &str) -> bool {
        self.toks.get(i).is_some_and(|t| {
            t.kind == TokenKind::Ident && t.text(self.text).eq_ignore_ascii_case(word)
        })
    }

    pub(super) fn is_op(&self, i: usize, op: &str) -> bool {
        self.toks
            .get(i)
            .is_some_and(|t| t.kind == TokenKind::Op && t.text(self.text) == op)
    }

    /// Index of the bracket closing the one opened at `open`, or `end`.
    pub(in crate::kql) fn matching_close(&self, open: usize, end: usize) -> usize {
        let mut depth = 0i32;
        for i in open..end {
            match self.toks[i].kind {
                TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => depth += 1,
                TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => {
                    depth -= 1;
                    if depth == 0 {
                        return i;
                    }
                }
                _ => {}
            }
        }
        end
    }

    /// A column or table name at token `i`: a plain identifier or a
    /// bracketed `['name']`. Returns the name and the index after it.
    pub fn name_at(&self, i: usize, end: usize) -> Option<(String, usize)> {
        let t = self.toks.get(i)?;
        if i >= end {
            return None;
        }
        match t.kind {
            TokenKind::Ident => Some((t.text(self.text).to_string(), i + 1)),
            TokenKind::LBracket
                if self.is(i + 1, TokenKind::String) && self.is(i + 2, TokenKind::RBracket) =>
            {
                Some((unquote(self.tok_text(i + 1)), i + 3))
            }
            _ => None,
        }
    }
}

/// The value of a KQL string literal (quotes, `@` and `h` prefixes removed,
/// escapes decoded).
pub fn unquote(literal: &str) -> String {
    let s = literal
        .strip_prefix('h')
        .or_else(|| literal.strip_prefix('H'))
        .unwrap_or(literal);
    let (verbatim, s) = match s.strip_prefix('@') {
        Some(rest) => (true, rest),
        None => (false, s),
    };
    let Some(quote) = s.chars().next().filter(|c| *c == '"' || *c == '\'') else {
        return literal.to_string();
    };
    let body = s[1..].strip_suffix(quote).unwrap_or(&s[1..]);
    if verbatim {
        let doubled: String = [quote, quote].iter().collect();
        return body.replace(&doubled, &quote.to_string());
    }
    let mut out = String::with_capacity(body.len());
    let mut chars = body.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('r') => out.push('\r'),
                Some(other) => out.push(other),
                None => {}
            }
        } else {
            out.push(c);
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Pipelines
// ---------------------------------------------------------------------------

/// One stage of a pipeline: the tokens between two depth-0 pipes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StageSpan {
    pub index: usize,
    /// Token index range into `Parsed::toks` (exclusive end).
    pub first: usize,
    pub end: usize,
    /// Byte region from just after the previous pipe to the next pipe.
    pub region_start: usize,
    pub region_end: usize,
    /// Lower-cased operator word; the first word of the source for stage 0.
    pub operator: String,
}

/// Splits the token range `[first, end)` at depth-0 pipes. `region_start`
/// and `region_end` bound the bytes the pipeline owns.
pub fn split_pipeline(
    env: &Env<'_>,
    first: usize,
    end: usize,
    region_start: usize,
    region_end: usize,
) -> Vec<StageSpan> {
    let mut stages = Vec::new();
    let mut depth = 0i32;
    let mut begin = first;
    let mut begin_offset = region_start;
    let push = |b: usize, e: usize, rs: usize, re: usize, stages: &mut Vec<StageSpan>| {
        let operator = if b < e && env.toks[b].kind == TokenKind::Ident {
            env.tok_text(b).to_ascii_lowercase()
        } else {
            String::new()
        };
        stages.push(StageSpan {
            index: stages.len(),
            first: b,
            end: e,
            region_start: rs,
            region_end: re,
            operator,
        });
    };
    for i in first..end {
        let t = &env.toks[i];
        match t.kind {
            TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => depth += 1,
            TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => {
                depth = (depth - 1).max(0)
            }
            TokenKind::Pipe if depth == 0 => {
                push(begin, i, begin_offset, t.start, &mut stages);
                begin = i + 1;
                begin_offset = t.end;
            }
            _ => {}
        }
    }
    push(begin, end, begin_offset, region_end, &mut stages);
    stages
}

impl Env<'_> {
    /// Whether the group opened at token `open` (inside a stage whose
    /// operator is `operator`) holds a tabular expression, and whether that
    /// expression reads the enclosing input.
    pub(super) fn tabular_group(&self, open: usize, operator: &str, close: usize) -> Option<bool> {
        let t = &self.toks[open];
        if t.kind == TokenKind::LBrace {
            return Some(false);
        }
        if t.kind != TokenKind::LParen || open == 0 {
            return None;
        }
        let has_pipe = || {
            let mut depth = 0i32;
            for i in open + 1..close.min(self.toks.len()) {
                match self.toks[i].kind {
                    TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => depth += 1,
                    TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => depth -= 1,
                    TokenKind::Pipe if depth == 0 => return true,
                    _ => {}
                }
            }
            false
        };
        let prev = &self.toks[open - 1];
        let prev_text = prev.text(self.text).to_ascii_lowercase();
        match prev.kind {
            TokenKind::Ident => {
                let after_param = open >= 2 && self.is_op(open - 2, "=");
                match prev_text.as_str() {
                    "on" => (operator == "mv-apply").then_some(true),
                    "with" => (operator == "facet").then_some(true),
                    "in" | "in~" => has_pipe().then_some(false),
                    "fork" => Some(true),
                    "join" | "lookup" | "union" | "materialize" | "toscalar" | "view" => {
                        Some(false)
                    }
                    _ if after_param && matches!(operator, "join" | "lookup" | "union") => {
                        Some(false)
                    }
                    _ if operator == "partition" => Some(true),
                    _ => None,
                }
            }
            TokenKind::Op if prev_text == "!in" || prev_text == "!in~" => {
                has_pipe().then_some(false)
            }
            TokenKind::Comma if operator == "union" => Some(false),
            _ => has_pipe().then_some(false),
        }
    }
}
