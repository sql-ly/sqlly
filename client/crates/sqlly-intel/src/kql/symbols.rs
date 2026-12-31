//! Go to definition, find references and rename inside one KQL document.
//!
//! A name is resolved the way the analysis sees it at its own position:
//! `let` names, function and query parameters by where they are visible,
//! tables and stored functions by the schema, columns by the stage that made
//! them. Two columns with one name are two symbols when different stages
//! made them. Nothing here runs while you type: the editor asks when a menu
//! item, a key or a click does.

use sqlly_lang::kql::lexer::TokenKind;
use sqlly_lang::kql::pipeline::StatementKind;

use super::analysis::{
    ColumnOrigin, Env, Located, PipelineScopes, Scope, StageSpan, all_pipelines, items,
    join_right_scope, locate, parsed, pipeline_scopes, unquote, wildcard_match,
};
use super::complete::quote_name;
use super::diagnostics::{KqlEdit, diagnostics};
use super::schema::{KqlEntityKind, KqlSchema};
use super::vocabulary::vocabulary;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KqlSymbolKind {
    /// A `let` name, or a name given with `as`.
    Let,
    /// A parameter of a `let` function or of `declare query_parameters`.
    Parameter,
    /// A table, view or external table of the database.
    Table,
    /// A stored function.
    Function,
    Column,
}

/// The name under the caret and what it stands for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KqlSymbol {
    pub name: String,
    pub kind: KqlSymbolKind,
    /// Byte range of the name as written, brackets included.
    pub start: usize,
    pub end: usize,
    /// Whether this document defines it. A table, a stored function and a
    /// table's column are defined by the cluster.
    pub defined_here: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KqlDefinition {
    /// Byte range of the defining name in this document.
    Document { start: usize, end: usize },
    /// An object of the database; for a column, the table it belongs to.
    Stored { name: String, kind: KqlEntityKind },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KqlReference {
    pub start: usize,
    pub end: usize,
    /// One-based line and its text, trimmed.
    pub line: usize,
    pub line_text: String,
    pub is_definition: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KqlReferences {
    pub symbol: KqlSymbol,
    /// In text order.
    pub references: Vec<KqlReference>,
}

/// Why a rename was not made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenameRefusal {
    /// There is no name at the caret that this document can tell apart.
    NoSymbol,
    /// The new name is empty or holds a line break.
    InvalidName,
    /// The new name already means something where the old one is used.
    Taken,
    /// Some uses cannot be told apart for certain, or the query would no
    /// longer hold together, so nothing was changed.
    Unsafe,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Id {
    /// Index into [`Document::bindings`].
    Binding(usize),
    /// A table or stored function, as the schema spells it.
    Stored(String),
    /// A column of a table, under its own name.
    TableColumn(String, String),
    /// A column made by the name at this token.
    Made(usize),
}

struct Binding {
    name: String,
    token: usize,
    /// Tokens the name is visible in.
    from: usize,
    to: usize,
    kind: KqlSymbolKind,
}

struct Document<'a> {
    /// One for each query, with the names that query binds.
    envs: Vec<Env<'a>>,
    /// The text and tokens, which are the same in all of `envs`.
    env: Env<'a>,
    parsed: &'a super::analysis::Parsed,
    pipelines: &'a [PipelineScopes],
    bindings: Vec<Binding>,
}

/// Stage operators whose `name = expression` makes a column.
const ASSIGNS: &[&str] = &[
    "extend",
    "project",
    "project-rename",
    "project-smart",
    "summarize",
    "make-series",
    "mv-expand",
    "mv-apply",
    "serialize",
    "print",
    "top-nested",
];

/// Words written `word=value` that set an option rather than name a column.
const OPTIONS: &[&str] = &[
    "kind",
    "bagexpansion",
    "with_itemindex",
    "withsource",
    "isfuzzy",
    "default",
    "strategy",
    "shufflekey",
    "num_partitions",
];

/// Options whose value names a new column.
const NAMING_OPTIONS: &[&str] = &["with_itemindex", "withsource", "with_match_id"];

impl<'a> Document<'a> {
    fn op(&self, i: usize, op: &str) -> bool {
        self.env
            .toks
            .get(i)
            .is_some_and(|t| t.kind == TokenKind::Op && t.text(self.env.text) == op)
    }

    fn word(&self, i: usize, word: &str) -> bool {
        self.env.toks.get(i).is_some_and(|t| {
            t.kind == TokenKind::Ident && t.text(self.env.text).eq_ignore_ascii_case(word)
        })
    }

    fn kind(&self, i: usize) -> Option<TokenKind> {
        self.env.toks.get(i).map(|t| t.kind)
    }

    /// The name whose tokens hold byte `offset` (its end included), as
    /// `(first token, name, token after)`.
    fn name_at_offset(&self, offset: usize) -> Option<(usize, String, usize)> {
        let toks = self.env.toks;
        let last = toks.partition_point(|t| t.start <= offset);
        // A caret between two tokens may touch either.
        [last.checked_sub(1), last.checked_sub(2)]
            .into_iter()
            .flatten()
            .filter(|&i| toks[i].end >= offset)
            .find_map(|i| {
                let first = match toks[i].kind {
                    TokenKind::Ident | TokenKind::LBracket => i,
                    TokenKind::String => i.checked_sub(1)?,
                    TokenKind::RBracket => i.checked_sub(2)?,
                    _ => return None,
                };
                let (name, next) = self.env.name_at(first, toks.len())?;
                (next > i).then_some((first, name, next))
            })
    }

    /// Which query the token at `i` belongs to.
    fn query(&self, i: usize) -> usize {
        self.parsed
            .statements
            .partition_point(|s| s.first <= i)
            .checked_sub(1)
            .map_or(0, |n| self.parsed.statements[n].query)
    }

    /// The tokens of the query the token at `i` belongs to. No name of a
    /// query reaches another one: each runs on its own.
    fn query_tokens(&self, i: usize) -> (usize, usize) {
        let query = self.query(i);
        let statements = &self.parsed.statements;
        let first = |n: usize| statements.get(n).map(|s| s.first);
        let start = statements.partition_point(|s| s.query < query);
        let end = statements.partition_point(|s| s.query <= query);
        (
            if start == 0 {
                0
            } else {
                first(start).unwrap_or(0)
            },
            first(end).unwrap_or(self.env.toks.len()),
        )
    }

    /// What the names of the query around the token at `i` stand for.
    fn env_at(&self, i: usize) -> &Env<'a> {
        self.envs.get(self.query(i)).unwrap_or(&self.env)
    }

    fn locate(&self, i: usize) -> Option<Located> {
        locate(self.env_at(i), self.parsed, self.env.toks[i].start)
    }

    fn collect_bindings(&mut self) {
        let end = self.env.toks.len();
        let mut found = Vec::new();
        for st in &self.parsed.statements {
            if st.kind != StatementKind::Declare
                || !self.word(st.first + 1, "query_parameters")
                || self.kind(st.first + 2) != Some(TokenKind::LParen)
            {
                continue;
            }
            let close = self.env.matching_close(st.first + 2, st.last);
            let visible = (st.last, self.query_tokens(st.first).1);
            self.parameters(st.first + 2, close, visible, &mut found);
        }
        let mut braces: Vec<usize> = Vec::new();
        for i in 0..end {
            match self.env.toks[i].kind {
                TokenKind::LBrace => braces.push(i),
                TokenKind::RBrace => {
                    braces.pop();
                }
                _ => {}
            }
            let block_end = || {
                let query_end = self.query_tokens(i).1;
                braces.last().map_or(query_end, |&open| {
                    self.env.matching_close(open, end).min(query_end)
                })
            };
            let starts = || {
                i == 0
                    || matches!(
                        self.kind(i - 1),
                        Some(TokenKind::Semicolon | TokenKind::LBrace)
                    )
                    || self.parsed.statements.iter().any(|s| s.first == i)
            };
            if self.word(i, "let") && starts() {
                self.let_binding(i, block_end(), &mut found);
            } else if i > 0 && self.word(i, "as") && self.kind(i - 1) == Some(TokenKind::Pipe) {
                let block_end = block_end();
                // `| as Name`, `| as hint.materialized=true Name`
                let stage_end = (i + 1..block_end)
                    .find(|&k| {
                        matches!(
                            self.kind(k),
                            Some(TokenKind::Pipe | TokenKind::Semicolon | TokenKind::RParen)
                        )
                    })
                    .unwrap_or(block_end);
                if let Some(token) = stage_end.checked_sub(1).filter(|&t| t > i)
                    && let Some((name, _)) = self.env.name_at(token, stage_end)
                {
                    found.push(Binding {
                        name,
                        token,
                        from: stage_end,
                        to: block_end,
                        kind: KqlSymbolKind::Let,
                    });
                }
            }
        }
        self.bindings = found;
    }

    fn let_binding(&self, at: usize, block_end: usize, found: &mut Vec<Binding>) {
        let Some((name, after)) = self.env.name_at(at + 1, block_end) else {
            return;
        };
        if !self.op(after, "=") {
            return;
        }
        let mut depth = 0i32;
        let body_end = (after + 1..block_end)
            .find(|&k| {
                match self.env.toks[k].kind {
                    TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => depth += 1,
                    TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => depth -= 1,
                    TokenKind::Semicolon if depth == 0 => return true,
                    _ => {}
                }
                false
            })
            .unwrap_or(block_end);
        found.push(Binding {
            name,
            token: at + 1,
            from: body_end,
            to: block_end,
            kind: KqlSymbolKind::Let,
        });
        let open = after + 1 + usize::from(self.word(after + 1, "view"));
        if self.kind(open) != Some(TokenKind::LParen) {
            return;
        }
        let close = self.env.matching_close(open, body_end);
        if self.kind(close + 1) == Some(TokenKind::LBrace) {
            let body = (close + 1, self.env.matching_close(close + 1, body_end));
            self.parameters(open, close, body, found);
        }
    }

    /// The `name:type` parameters between `open` and `close`.
    fn parameters(
        &self,
        open: usize,
        close: usize,
        visible: (usize, usize),
        found: &mut Vec<Binding>,
    ) {
        for item in items(&self.env, open + 1, close) {
            let token = item.expr.0;
            if let Some((name, next)) = self.env.name_at(token, item.expr.1)
                && self.op(next, ":")
            {
                found.push(Binding {
                    name,
                    token,
                    from: visible.0,
                    to: visible.1,
                    kind: KqlSymbolKind::Parameter,
                });
            }
        }
    }

    /// Whether the name at `i` makes a column in its stage.
    fn makes_column(&self, i: usize, next: usize, stage: &StageSpan) -> bool {
        let operator = stage.operator.as_str();
        if i >= 2
            && self.op(i - 1, "=")
            && NAMING_OPTIONS.iter().any(|option| self.word(i - 2, option))
        {
            return true;
        }
        if self.op(next, "=") {
            return ASSIGNS.contains(&operator)
                && !OPTIONS.iter().any(|option| self.word(i, option))
                && self.kind(i.wrapping_sub(1)) != Some(TokenKind::Dot);
        }
        match operator {
            "datatable" | "externaldata" => self.op(next, ":"),
            "range" => i == stage.first + 1,
            "parse" | "parse-where" => {
                (stage.first + 1..i).any(|k| self.word(k, "with")) && !self.op(i - 1, ":")
            }
            _ => false,
        }
    }

    /// What the name at tokens `[i, next)` stands for; `None` when that
    /// cannot be told.
    fn resolve(&self, i: usize, name: &str, next: usize, nesting: usize) -> Option<Id> {
        if nesting > 8 {
            return None;
        }
        if let Some(b) = self.bindings.iter().position(|b| b.token == i) {
            return Some(Id::Binding(b));
        }
        let located = self.locate(i);
        let after_dot = i > 0 && self.kind(i - 1) == Some(TokenKind::Dot);
        if after_dot {
            let left = i >= 2 && self.word(i - 2, "$left");
            if !left && !(i >= 2 && self.word(i - 2, "$right")) {
                return None;
            }
            let loc = located?;
            let scope = if left {
                self.input(i, &loc)
            } else {
                join_right_scope(self.env_at(i), &loc.stages[loc.stage], loc.nesting)
            };
            return self.column(i, name, &scope, &loc, nesting);
        }
        if let Some(loc) = &located {
            let stage = &loc.stages[loc.stage];
            if self.makes_column(i, next, stage) {
                return Some(Id::Made(i));
            }
            // The operator word itself, or an option such as `kind=`.
            if (loc.stage > 0 && i == stage.first) || self.op(next, "=") {
                return None;
            }
            if self.kind(next) != Some(TokenKind::LParen) {
                let input = self.input(i, loc);
                if input.column(name).is_some() {
                    return self.column(i, name, &input, loc, nesting);
                }
                if matches!(stage.operator.as_str(), "join" | "lookup")
                    && (stage.first + 1..i).any(|k| self.word(k, "on"))
                {
                    let right = join_right_scope(self.env_at(i), stage, loc.nesting);
                    return self.column(i, name, &right, loc, nesting);
                }
            }
        }
        let visible = self
            .bindings
            .iter()
            .rposition(|b| b.name == name && b.from <= i && i < b.to);
        if let Some(b) = visible {
            return Some(Id::Binding(b));
        }
        if self.op(next, ":") {
            return None;
        }
        self.env
            .schema
            .table(name)
            .filter(|t| t.name == name)
            .map(|t| Id::Stored(t.name.clone()))
    }

    /// The columns flowing into the located stage of the token at `i`.
    fn input(&self, i: usize, loc: &Located) -> Scope {
        let mut scopes = pipeline_scopes(
            self.env_at(i),
            &loc.stages,
            loc.stage,
            loc.implicit_input.as_ref(),
            loc.nesting,
        );
        scopes.swap_remove(loc.stage)
    }

    fn column(
        &self,
        i: usize,
        name: &str,
        scope: &Scope,
        loc: &Located,
        nesting: usize,
    ) -> Option<Id> {
        let (index, operator) = match &scope.column(name)?.origin {
            ColumnOrigin::Table { table, column } => {
                return Some(Id::TableColumn(table.clone(), column.clone()));
            }
            ColumnOrigin::Stage { index, operator } => (*index, operator.as_str()),
        };
        // The stage that made the column: in this pipeline, else in the last
        // one before it that has such a stage (a `let` it reads).
        let own = loc.stages.iter().take(loc.stage);
        let query_start = self.query_tokens(i).0;
        let others = self
            .pipelines
            .iter()
            .rev()
            .flat_map(|p| p.stages.iter())
            .filter(|s| s.first >= query_start && s.end <= i);
        for stage in own
            .chain(others)
            .filter(|s| s.index == index && s.operator == operator)
        {
            let mut mentioned = None;
            for (token, next) in self.named(name, stage.first, stage.end) {
                if self.makes_column(token, next, stage) {
                    return Some(Id::Made(token));
                }
                mentioned.get_or_insert((token, next));
            }
            // `by bin(Start, 1h)` keeps the name of the column it reads.
            if let Some((token, next)) = mentioned
                && token != i
            {
                return self.resolve(token, name, next, nesting + 1);
            }
        }
        None
    }

    /// Tokens in `[first, end)` that spell `name`, with the token after.
    fn named(&self, name: &str, first: usize, end: usize) -> Vec<(usize, usize)> {
        (first..end)
            .filter_map(|i| {
                let (found, next) = self.env.name_at(i, end)?;
                (found == name).then_some((i, next))
            })
            .collect()
    }

    fn span(&self, first: usize, next: usize) -> (usize, usize) {
        (self.env.toks[first].start, self.env.toks[next - 1].end)
    }

    fn definition(&self, id: &Id) -> Option<usize> {
        match id {
            Id::Binding(b) => Some(self.bindings[*b].token),
            Id::Made(token) => Some(*token),
            Id::Stored(_) | Id::TableColumn(..) => None,
        }
    }

    fn symbol(&self, id: &Id, name: &str, span: (usize, usize)) -> KqlSymbol {
        let kind = match id {
            Id::Binding(b) => self.bindings[*b].kind,
            Id::Stored(table) => match self.env.schema.table(table).map(|t| t.kind) {
                Some(KqlEntityKind::Function) => KqlSymbolKind::Function,
                _ => KqlSymbolKind::Table,
            },
            Id::TableColumn(..) | Id::Made(_) => KqlSymbolKind::Column,
        };
        KqlSymbol {
            name: name.to_string(),
            kind,
            start: span.0,
            end: span.1,
            defined_here: self.definition(id).is_some(),
        }
    }
}

fn with_document<T>(
    text: &str,
    schema: &KqlSchema,
    read: impl FnOnce(&Document<'_>) -> Option<T>,
) -> Option<T> {
    let text = &*super::kql_text(text);
    let parsed = parsed(text);
    let analysis = all_pipelines(text, schema);
    let envs = analysis
        .query_lets
        .iter()
        .map(|lets| {
            let mut env = Env::new(text, &parsed, schema);
            env.lets = lets.clone();
            env
        })
        .collect();
    let mut document = Document {
        envs,
        env: Env::new(text, &parsed, schema),
        parsed: &parsed,
        pipelines: &analysis.pipelines,
        bindings: Vec::new(),
    };
    document.collect_bindings();
    read(&document)
}

/// The name at byte `offset` and what it stands for.
pub fn symbol_at(text: &str, offset: usize, schema: &KqlSchema) -> Option<KqlSymbol> {
    with_document(text, schema, |doc| {
        let (first, name, next) = doc.name_at_offset(offset)?;
        let id = doc.resolve(first, &name, next, 0)?;
        Some(doc.symbol(&id, &name, doc.span(first, next)))
    })
}

/// Where the name at `offset` is defined.
pub fn definition_at(text: &str, offset: usize, schema: &KqlSchema) -> Option<KqlDefinition> {
    with_document(text, schema, |doc| {
        let (first, name, next) = doc.name_at_offset(offset)?;
        let id = doc.resolve(first, &name, next, 0)?;
        if let Some(token) = doc.definition(&id) {
            let (_, after) = doc.env.name_at(token, doc.env.toks.len())?;
            let (start, end) = doc.span(token, after);
            return Some(KqlDefinition::Document { start, end });
        }
        let (Id::Stored(table) | Id::TableColumn(table, _)) = id else {
            return None;
        };
        let table = schema.table(&table)?;
        Some(KqlDefinition::Stored {
            name: table.name.clone(),
            kind: table.kind,
        })
    })
}

/// The references to one symbol, and how many uses of the same name could
/// not be told apart from it.
fn find(doc: &Document<'_>, offset: usize) -> Option<(Id, KqlReferences, usize)> {
    let (first, name, next) = doc.name_at_offset(offset)?;
    let id = doc.resolve(first, &name, next, 0)?;
    let definition = doc.definition(&id);
    let text = doc.env.text;
    let mut references = Vec::new();
    let mut uncertain = 0;
    let (mut line, mut counted) = (1, 0);
    // The query's own names end with it; an object of the database can be
    // used in every query.
    let (from, to) = match id {
        Id::Binding(_) | Id::Made(_) => doc.query_tokens(first),
        Id::Stored(_) | Id::TableColumn(..) => (0, doc.env.toks.len()),
    };
    for (token, after) in doc.named(&name, from, to) {
        let member = token > 0
            && doc.kind(token - 1) == Some(TokenKind::Dot)
            && !(token > 1 && (doc.word(token - 2, "$left") || doc.word(token - 2, "$right")));
        match doc.resolve(token, &name, after, 0) {
            Some(found) if found == id => {}
            Some(_) => continue,
            None => {
                // A key of a dynamic value or a call is another thing.
                if !member && doc.kind(after) != Some(TokenKind::LParen) {
                    uncertain += 1;
                }
                continue;
            }
        }
        let (start, end) = doc.span(token, after);
        line += text[counted..start].bytes().filter(|b| *b == b'\n').count();
        counted = start;
        let line_start = text[..start].rfind('\n').map_or(0, |at| at + 1);
        let line_end = text[start..].find('\n').map_or(text.len(), |at| start + at);
        references.push(KqlReference {
            start,
            end,
            line,
            line_text: text[line_start..line_end].trim().to_string(),
            is_definition: definition == Some(token),
        });
    }
    let symbol = doc.symbol(&id, &name, doc.span(first, next));
    Some((id, KqlReferences { symbol, references }, uncertain))
}

/// Every use of the symbol at `offset`, its definition included.
pub fn references_at(text: &str, offset: usize, schema: &KqlSchema) -> Option<KqlReferences> {
    with_document(text, schema, |doc| find(doc, offset).map(|(_, r, _)| r))
}

/// The edits that rename the symbol at `offset` everywhere in the document,
/// in text order.
pub fn rename_edits(
    text: &str,
    offset: usize,
    new_name: &str,
    schema: &KqlSchema,
) -> Result<Vec<KqlEdit>, RenameRefusal> {
    let new_name = new_name.trim();
    if new_name.is_empty() || new_name.chars().any(char::is_control) {
        return Err(RenameRefusal::InvalidName);
    }
    let planned = with_document(text, schema, |doc| {
        let (id, found, uncertain) = find(doc, offset)?;
        Some(plan_rename(doc, &id, &found, uncertain, new_name).map(|edits| (found, edits)))
    });
    let (found, edits) = planned.ok_or(RenameRefusal::NoSymbol)??;
    // Implicit names (`sum_Total`) can hang on the old one. When the query
    // was readable before, it has to be just as readable after.
    if found.symbol.defined_here {
        let mut renamed = text.to_string();
        for edit in edits.iter().rev() {
            renamed.replace_range(edit.start..edit.end, &edit.text);
        }
        let broken = |text: &str| {
            diagnostics(text, schema)
                .iter()
                .filter(|d| matches!(d.code, "KQL001" | "KQL002"))
                .count()
        };
        if broken(&renamed) > broken(text) {
            return Err(RenameRefusal::Unsafe);
        }
    }
    Ok(edits)
}

fn plan_rename(
    doc: &Document<'_>,
    id: &Id,
    found: &KqlReferences,
    uncertain: usize,
    new_name: &str,
) -> Result<Vec<KqlEdit>, RenameRefusal> {
    if new_name == found.symbol.name {
        return Ok(Vec::new());
    }
    if uncertain > 0 {
        return Err(RenameRefusal::Unsafe);
    }
    let toks = doc.env.toks;
    let uses: Vec<usize> = found
        .references
        .iter()
        .map(|r| toks.partition_point(|t| t.start < r.start))
        .collect();
    match id {
        Id::Binding(_) => plan_let_rename(doc, found, &uses, new_name)?,
        Id::Stored(_) => {
            if plainly_used(doc, new_name, (0, toks.len())) {
                return Err(RenameRefusal::Taken);
            }
        }
        Id::TableColumn(..) | Id::Made(_) => {
            plan_column_rename(doc, &found.symbol.name, &uses, new_name)?;
        }
    }
    let text = quote_name(new_name);
    Ok(found
        .references
        .iter()
        .map(|r| KqlEdit {
            start: r.start,
            end: r.end,
            text: text.clone(),
        })
        .collect())
}

/// Whether `name` is written in `tokens` other than as a member (`a.name`).
fn plainly_used(doc: &Document<'_>, name: &str, tokens: (usize, usize)) -> bool {
    doc.named(name, tokens.0, tokens.1)
        .into_iter()
        .any(|(i, _)| i == 0 || doc.kind(i - 1) != Some(TokenKind::Dot))
}

/// Checks the new name of a `let` or a parameter. A column wins over a `let`
/// of the same name, so the new name must not be a column anywhere the old
/// one is used, and that takes columns that are known.
fn plan_let_rename(
    doc: &Document<'_>,
    found: &KqlReferences,
    uses: &[usize],
    new_name: &str,
) -> Result<(), RenameRefusal> {
    let Some(&any) = uses.first() else {
        return Ok(());
    };
    // Any plain use of the new name would start to mean this symbol.
    if plainly_used(doc, new_name, doc.query_tokens(any))
        || doc.env.schema.table(new_name).is_some()
    {
        return Err(RenameRefusal::Taken);
    }
    for (&i, reference) in uses.iter().zip(&found.references) {
        if reference.is_definition {
            continue;
        }
        let next = toks_after(doc, i);
        if doc.kind(next) == Some(TokenKind::LParen) {
            // A call never reads a column, but it may find a built-in one.
            if vocabulary().function(new_name).is_some() {
                return Err(RenameRefusal::Taken);
            }
            continue;
        }
        let loc = doc.locate(i).ok_or(RenameRefusal::Unsafe)?;
        let stage = &loc.stages[loc.stage];
        let operator = stage.operator.as_str();
        if loc.stage == 0 && loc.implicit_input.is_none() {
            // The source comes before any column, except in these.
            if matches!(operator, "find" | "search") {
                return Err(RenameRefusal::Unsafe);
            }
            continue;
        }
        let joins = matches!(operator, "join" | "lookup");
        let after_on = (stage.first + 1..i).any(|k| doc.word(k, "on"));
        // The place of a table.
        if operator == "union" || (joins && !after_on) {
            continue;
        }
        let mut scopes = vec![doc.input(i, &loc)];
        if joins {
            scopes.push(join_right_scope(doc.env_at(i), stage, loc.nesting));
        }
        if scopes.iter().any(|s| s.column(new_name).is_some()) {
            return Err(RenameRefusal::Taken);
        }
        // `project n` may name its column after the `let`.
        let alone = (i == stage.first + 1
            || doc.kind(i - 1) == Some(TokenKind::Comma)
            || doc.word(i - 1, "by"))
            && (next >= stage.end
                || doc.kind(next) == Some(TokenKind::Comma)
                || doc.word(next, "by"));
        let names_columns = matches!(operator, "project" | "extend" | "distinct" | "summarize");
        if scopes.iter().any(|s| !s.exact) || (alone && names_columns) {
            return Err(RenameRefusal::Unsafe);
        }
    }
    Ok(())
}

/// Checks the new name of a column: from each use on the columns have to be
/// known and free of it, and nothing else may rely on either name.
fn plan_column_rename(
    doc: &Document<'_>,
    old_name: &str,
    uses: &[usize],
    new_name: &str,
) -> Result<(), RenameRefusal> {
    let mut unsafe_here = false;
    for &i in uses {
        let Some(loc) = doc.locate(i) else {
            unsafe_here = true;
            continue;
        };
        let scopes = pipeline_scopes(
            doc.env_at(i),
            &loc.stages,
            loc.stages.len() - 1,
            loc.implicit_input.as_ref(),
            loc.nesting,
        );
        // Nothing flows into a source, so there is nothing to know there.
        let source = loc.stage == 0 && loc.implicit_input.is_none();
        let own = &scopes[if source { 1 } else { loc.stage }..];
        // A subquery's columns can reach the stages around it.
        let around = doc.pipelines.iter().flat_map(|p| {
            p.stages
                .iter()
                .filter(move |s| s.first <= i && i < s.end)
                .flat_map(move |s| &p.scopes[s.index + 1..])
        });
        if own
            .iter()
            .chain(around)
            .any(|s| s.column(new_name).is_some())
        {
            return Err(RenameRefusal::Taken);
        }
        unsafe_here |= own.iter().any(|s| !s.exact);
        // `on Key` names a column of both sides; one side alone cannot change.
        let stage = &loc.stages[loc.stage];
        unsafe_here |= matches!(stage.operator.as_str(), "join" | "lookup")
            && (stage.first + 1..i).any(|k| doc.word(k, "on"))
            && doc.kind(i.wrapping_sub(1)) != Some(TokenKind::Dot);
        // A column wins over a `let` of that name, so a use of the `let`
        // would start to read the column.
        let (from, to) = doc.query_tokens(i);
        for (token, after) in doc.named(new_name, from, to) {
            let member = token > 0 && doc.kind(token - 1) == Some(TokenKind::Dot);
            if member || doc.kind(after) == Some(TokenKind::LParen) {
                continue;
            }
            match doc.resolve(token, new_name, after, 0) {
                Some(Id::TableColumn(..) | Id::Made(_) | Id::Stored(_)) => {}
                Some(Id::Binding(_)) | None => return Err(RenameRefusal::Taken),
            }
        }
    }
    if unsafe_here || named_by_text(doc, old_name, new_name) {
        return Err(RenameRefusal::Unsafe);
    }
    Ok(())
}

/// Whether the script picks columns by a text one of the two names fits: a
/// pattern (`project-away Dam*`) or `column_ifexists("Damage", 0)`.
fn named_by_text(doc: &Document<'_>, old_name: &str, new_name: &str) -> bool {
    let toks = doc.env.toks;
    let glued = |a: usize, b: usize| {
        let part = |i: usize| {
            matches!(toks[i].kind, TokenKind::Ident | TokenKind::Number) || doc.op(i, "*")
        };
        part(a) && part(b) && toks[a].end == toks[b].start
    };
    (0..toks.len()).any(|i| {
        if doc.op(i, "*") {
            let (mut first, mut last) = (i, i);
            while first > 0 && glued(first - 1, first) {
                first -= 1;
            }
            while last + 1 < toks.len() && glued(last, last + 1) {
                last += 1;
            }
            let pattern = &doc.env.text[toks[first].start..toks[last].end];
            return wildcard_match(pattern, old_name) != wildcard_match(pattern, new_name);
        }
        if !(doc.word(i, "column_ifexists") || doc.word(i, "columnifexists"))
            || doc.kind(i + 2) != Some(TokenKind::String)
        {
            return false;
        }
        let name = unquote(toks[i + 2].text(doc.env.text));
        name == old_name || name == new_name
    })
}

/// The token after the name at `i`.
fn toks_after(doc: &Document<'_>, i: usize) -> usize {
    doc.env
        .name_at(i, doc.env.toks.len())
        .map_or(i + 1, |(_, next)| next)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kql::tests::{at, schema};

    fn refs(marked: &str) -> Vec<String> {
        let (text, cursor) = at(marked);
        references_at(&text, cursor, &schema())
            .map(|r| {
                r.references
                    .iter()
                    .map(|r| {
                        format!(
                            "{}{}{}",
                            r.line,
                            if r.is_definition { "=" } else { ":" },
                            &text[r.start..r.end]
                        )
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    fn rename(marked: &str, to: &str) -> Result<String, RenameRefusal> {
        let (mut text, cursor) = at(marked);
        let edits = rename_edits(&text, cursor, to, &schema())?;
        for edit in edits.iter().rev() {
            text.replace_range(edit.start..edit.end, &edit.text);
        }
        Ok(text)
    }

    #[test]
    fn let_names_are_found_where_they_are_visible() {
        assert_eq!(
            refs("let n = 5;\nStormEvents\n| where DamageProperty > {c}n // n\n| take n"),
            ["1=n", "3:n", "4:n"]
        );
        // A function parameter is not the outer name it hides.
        assert_eq!(
            refs("let n = 5;\nlet f = (n:long) { StormEvents | take n };\nf({c}n)"),
            ["1=n", "3:n"]
        );
        assert_eq!(
            refs("let f = ({c}n:long) { StormEvents | take n };\nlet n = 1;\nf(n)"),
            ["1=n", "1:n"]
        );
        assert_eq!(
            refs("declare query_parameters(['my n']:long = 5);\nStormEvents | take ['my {c}n']"),
            ["1=['my n']", "2:['my n']"]
        );
        // A string, a comment and a member of a dynamic value are not uses.
        assert_eq!(
            refs("let {c}State = 1;\nprint 'State', State, dynamic({}).State"),
            ["1=State", "2:State"]
        );
    }

    #[test]
    fn columns_are_told_apart_by_the_stage_that_made_them() {
        let text = "StormEvents\n| extend Total = DamageProperty\n| extend Total = Total + 1\n| where {c}Total > 5";
        assert_eq!(refs(text), ["3=Total", "4:Total"]);
        let text = "StormEvents\n| extend Total = DamageProperty\n| extend Total = {c}Total + 1\n| where Total > 5";
        assert_eq!(refs(text), ["2=Total", "3:Total"]);
        assert_eq!(
            refs(
                "StormEvents | where {c}State == 'x' | join kind=inner (PopulationData) on $left.State == $right.State"
            ),
            ["1:State", "1:State"]
        );
    }

    #[test]
    fn definitions_lead_to_the_document_or_the_database() {
        let define = |marked: &str| {
            let (text, cursor) = at(marked);
            definition_at(&text, cursor, &schema()).map(|d| match d {
                KqlDefinition::Document { start, .. } => format!("@{start}"),
                KqlDefinition::Stored { name, .. } => name,
            })
        };
        assert_eq!(
            define("Storm{c}Events | take 1").as_deref(),
            Some("StormEvents")
        );
        assert_eq!(define("Top{c}States(5)").as_deref(), Some("TopStates"));
        assert_eq!(
            define("StormEvents | where St{c}ate == 'x'").as_deref(),
            Some("StormEvents")
        );
        assert_eq!(
            define("let big = StormEvents; bi{c}g | count").as_deref(),
            Some("@4")
        );
        assert_eq!(define("StormEvents | where Nope{c} == 1"), None);
        assert_eq!(define("StormEvents | ta{c}ke 1"), None);
    }

    #[test]
    fn rename_edits_every_use_and_quotes_odd_names() {
        assert_eq!(
            rename("let a = 5;\nStormEvents | take {c}a", "max rows").as_deref(),
            Ok("let ['max rows'] = 5;\nStormEvents | take ['max rows']")
        );
        assert_eq!(
            rename(
                "StormEvents | extend {c}Day = bin(StartTime, 1d) | summarize count() by Day | sort by Day asc",
                "D"
            )
            .as_deref(),
            Ok("StormEvents | extend D = bin(StartTime, 1d) | summarize count() by D | sort by D asc")
        );
    }

    #[test]
    fn rename_refuses_what_it_cannot_do_safely() {
        use RenameRefusal::*;
        let one = "let a = 5; let b = 6; StormEvents | take {c}a";
        assert_eq!(rename(one, "b"), Err(Taken));
        assert_eq!(rename(one, "StormEvents"), Err(Taken));
        assert_eq!(rename(one, " "), Err(InvalidName));
        assert_eq!(rename(one, "x\ny"), Err(InvalidName));
        assert_eq!(rename("StormEvents | take {c}5", "x"), Err(NoSymbol));
        assert_eq!(
            rename("StormEvents | extend {c}Day = 1 | take 5", "State"),
            Err(Taken)
        );
        // `sum_Loss` is named after Loss, so the query would break.
        assert_eq!(
            rename(
                "StormEvents | extend {c}Loss = DamageProperty | summarize sum(Loss) | where sum_Loss > 5",
                "Cost"
            ),
            Err(Unsafe)
        );
        // Behind a plugin nobody knows what Loss is.
        assert_eq!(
            rename(
                "StormEvents | extend {c}Loss = 1 | evaluate bag_unpack(StormSummary) | project Loss2 = 1 | where Loss > 5",
                "Cost"
            ),
            Err(Unsafe)
        );
    }
    #[test]
    fn a_let_is_not_renamed_to_a_column_or_where_columns_are_unknown() {
        use RenameRefusal::*;
        // In `where` the column State would win over the let.
        assert_eq!(
            rename(
                "let {c}wanted = 'x';\nStormEvents | where EventType == wanted",
                "State"
            ),
            Err(Taken)
        );
        assert_eq!(
            rename(
                "let {c}n = 1;\nStormEvents | join kind=inner (PopulationData) on State | where Population > n",
                "Population"
            ),
            Err(Taken)
        );
        for unknown in [
            "let {c}n = 1;\nNope | where a > n",
            "let {c}n = 1;\nStormEvents | evaluate bag_unpack(StormSummary) | where a > n",
            "let {c}n = 1;\nStormEvents | project n",
        ] {
            assert_eq!(rename(unknown, "m"), Err(Unsafe), "{unknown}");
        }
        assert_eq!(
            rename("let {c}f = (x:long) { x };\nprint f(1)", "strlen"),
            Err(Taken)
        );
        // A table's place and a call take no column.
        assert_eq!(
            rename(
                "let {c}t = Nope | take 5;\nlet f = (x:long) { x };\nt | union t | extend y = f(1)",
                "u"
            )
            .as_deref(),
            Ok("let u = Nope | take 5;\nlet f = (x:long) { x };\nu | union u | extend y = f(1)")
        );
        assert_eq!(
            rename("let {c}n = 1;\nStormEvents | where DamageProperty > n", "m").as_deref(),
            Ok("let m = 1;\nStormEvents | where DamageProperty > m")
        );
    }

    #[test]
    fn a_column_is_not_renamed_to_a_let_or_by_guess() {
        use RenameRefusal::*;
        assert_eq!(
            rename(
                "let limit1 = 5;\nStormEvents | extend {c}Loss = 1 | where DamageProperty > limit1",
                "limit1"
            ),
            Err(Taken)
        );
        // The new name comes in later.
        assert_eq!(
            rename(
                "StormEvents | project {c}Loss = 1, State | extend Cost = 2 | where Loss > 0",
                "Cost"
            ),
            Err(Taken)
        );
        for guess in [
            "Nope | extend {c}Loss = 1 | where Loss > 0",
            "StormEvents | extend {c}Loss = 1 | project-away Lo*",
            "StormEvents | extend {c}Loss = 1 | extend x = column_ifexists('Loss', 0)",
        ] {
            assert_eq!(rename(guess, "Cost"), Err(Unsafe), "{guess}");
        }
    }

    #[test]
    fn a_name_ends_with_its_query() {
        let text = "let {c}n = 1;\nprint n\n\nlet n = 2;\nprint n";
        assert_eq!(refs(text), ["1=n", "2:n"]);
        assert_eq!(
            rename(text, "m").as_deref(),
            Ok("let m = 1;\nprint m\n\nlet n = 2;\nprint n")
        );
        // Each query reads its own `t`.
        let text = "let t = StormEvents | extend A = 1;\nt | where {c}A > 0\n\n\
                    let t = PopulationData | extend A = 2;\nt | where A > 0";
        assert_eq!(refs(text), ["1=A", "2:A"]);
    }
}
