//! Hover cards and signature help for KQL: an operator's syntax and purpose,
//! a function's overloads, a column's type and the stage it came from, a
//! table's columns, and the meaning of a join kind or chart type.
//!
//! [`hover_at`] returns a [`KqlHover`]; [`KqlHover::into_hover_info`] maps it
//! onto the editor's existing `HoverInfo` cards, so no new card renderer is
//! needed to show it.

use sqlly_lang::kql::dialect::{Construct, KqlDialect, Support};
use sqlly_lang::kql::lexer::TokenKind;

use super::analysis::{ColumnOrigin, Env, ScopeColumn, all_pipelines, parsed};
use super::schema::{KqlEntityKind, KqlSchema, KqlTable};
use super::vocabulary::{
    BAG_EXPANSION_KINDS, JOIN_KINDS, KeywordDoc, OperatorDoc, PARSE_KINDS, PLUGINS, RENDER_CHARTS,
    RENDER_PROPERTIES, UNION_KINDS, vocabulary,
};
use crate::intellisense::builtins::{BuiltinFunction, WordDoc};
use crate::intellisense::hover::{HoverColumn, HoverInfo, MAX_HOVER_COLUMNS};
use crate::intellisense::{RoutineKind, SignatureHelp};
use crate::redis_complete::CommandDoc;

/// What a KQL hover describes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KqlHover {
    Operator(OperatorDoc),
    Function(Box<BuiltinFunction>),
    /// A column in scope at the hovered stage, with where it came from.
    Column {
        column: ScopeColumn,
        /// "StormEvents", or "extend (stage 3)".
        origin: String,
        /// False when an earlier operator was not fully modelled.
        exact: bool,
    },
    Table(KqlTable),
    /// A fixed word: join kind, chart type, plugin, render property.
    Word {
        word: KeywordDoc,
        context: &'static str,
        /// Why it will not run on the connected service, when that is known.
        note: Option<String>,
    },
}

impl KqlHover {
    /// The editor's hover card for this hover.
    pub fn into_hover_info(self) -> HoverInfo {
        match self {
            KqlHover::Operator(op) => HoverInfo::Command(Box::new(CommandDoc {
                name: op.name,
                syntax: op.syntax,
                summary: op.summary,
                group: "tabular operator".into(),
                since: None,
                complexity: None,
                deprecated_since: None,
                badges: Vec::new(),
            })),
            KqlHover::Function(f) => HoverInfo::Builtin(f),
            KqlHover::Column {
                column,
                origin,
                exact,
            } => HoverInfo::Column {
                table_qualified_name: origin.clone(),
                column: HoverColumn {
                    name: column.name,
                    data_type: column.ty.name().to_string(),
                    nullable: None,
                    is_primary_key: false,
                    description: (!exact)
                        .then(|| "Inferred: an earlier stage was not fully analysed.".to_string()),
                },
            },
            KqlHover::Table(t) => {
                let more = t.columns.len().saturating_sub(MAX_HOVER_COLUMNS);
                HoverInfo::Table {
                    qualified_name: t.name.clone(),
                    is_view: matches!(
                        t.kind,
                        KqlEntityKind::MaterializedView | KqlEntityKind::Function
                    ),
                    description: t.description.clone(),
                    columns: t
                        .columns
                        .iter()
                        .take(MAX_HOVER_COLUMNS)
                        .map(|c| HoverColumn {
                            name: c.name.clone(),
                            data_type: c.ty.name().to_string(),
                            nullable: None,
                            is_primary_key: false,
                            description: None,
                        })
                        .collect(),
                    more_columns: more,
                }
            }
            KqlHover::Word {
                word,
                context,
                note,
            } => HoverInfo::Constant {
                doc: WordDoc {
                    name: word.name.to_string(),
                    doc: with_note(word.doc, note.as_deref()),
                    syntax: None,
                },
                slot: Some(context.to_string()),
            },
        }
    }
}

fn origin_text(column: &ScopeColumn) -> String {
    match &column.origin {
        ColumnOrigin::Table {
            table,
            column: original,
        } if *original == column.name => table.clone(),
        ColumnOrigin::Table {
            table,
            column: original,
        } => format!("{table}.{original}"),
        ColumnOrigin::Stage { index, operator } => format!("{operator} (stage {})", index + 1),
    }
}

fn find_word(list: &'static [KeywordDoc], word: &str) -> Option<KeywordDoc> {
    list.iter()
        .find(|k| k.name.eq_ignore_ascii_case(word))
        .copied()
}

fn with_note(text: &str, note: Option<&str>) -> String {
    match note {
        Some(note) => format!("{text} {note}"),
        None => text.to_string(),
    }
}

/// One sentence on why `name` may not run on the connected service.
pub(super) fn support_note(
    dialect: KqlDialect,
    construct: Construct,
    name: &str,
) -> Option<String> {
    match dialect.support(construct, name) {
        Support::Accepted => None,
        Support::NotListed { .. } => Some(format!(
            "Microsoft's page for it does not name {}.",
            dialect.label()
        )),
        Support::Unsupported { .. } => Some(format!("Not supported in {}.", dialect.label())),
    }
}

/// The hover for the word at `offset`, with the byte span it covers. It says
/// so when the service the schema belongs to does not run the word.
pub fn hover_at(
    text: &str,
    offset: usize,
    schema: &KqlSchema,
) -> Option<(KqlHover, (usize, usize))> {
    let (mut hover, span) = plain_hover_at(text, offset, schema)?;
    let note_for = |construct, name: &str| support_note(schema.dialect, construct, name);
    match &mut hover {
        KqlHover::Operator(op) => {
            let note = note_for(Construct::Operator, &op.name);
            op.summary = with_note(&op.summary, note.as_deref());
        }
        KqlHover::Function(f) => {
            let note = note_for(Construct::Function, &f.name);
            f.summary = with_note(&f.summary, note.as_deref());
        }
        KqlHover::Word {
            word,
            context,
            note,
        } => {
            let construct = match *context {
                "join kind" => Some(Construct::JoinKind),
                "visualization" => Some(Construct::Visualization),
                "plugin" => Some(Construct::Plugin),
                _ => None,
            };
            *note = construct.and_then(|c| note_for(c, word.name));
        }
        KqlHover::Column { .. } | KqlHover::Table(_) => {}
    }
    Some((hover, span))
}

fn plain_hover_at(
    text: &str,
    offset: usize,
    schema: &KqlSchema,
) -> Option<(KqlHover, (usize, usize))> {
    let text = &*super::kql_text(text);
    let p = parsed(text);
    let pos = p.toks.partition_point(|t| t.start <= offset);
    let idx = pos.checked_sub(1)?;
    let tok = &p.toks[idx];
    if offset >= tok.end.max(tok.start + 1) {
        return None;
    }
    if tok.kind != TokenKind::Ident {
        return None;
    }
    let span = (tok.start, tok.end);
    let word = tok.text(text);
    let lower = word.to_ascii_lowercase();
    let prev = idx.checked_sub(1).map(|i| &p.toks[i]);
    let next = p.toks.get(idx + 1);
    let after_pipe = prev.is_some_and(|t| t.kind == TokenKind::Pipe);
    let vocab = vocabulary();

    if after_pipe && let Some(op) = vocab.operator(&lower) {
        return Some((KqlHover::Operator(op.clone()), span));
    }
    if next.is_some_and(|t| t.kind == TokenKind::LParen)
        && let Some(f) = vocab.function(word)
    {
        return Some((KqlHover::Function(Box::new(f.clone())), span));
    }
    // `kind=leftouter`, `render timechart`, `evaluate bag_unpack`
    let prev_text = prev
        .map(|t| t.text(text).to_ascii_lowercase())
        .unwrap_or_default();
    let before_eq = idx
        .checked_sub(2)
        .map(|i| p.toks[i].text(text).to_ascii_lowercase());
    if prev_text == "=" && before_eq.as_deref() == Some("kind") {
        for (list, ctx) in [
            (JOIN_KINDS, "join kind"),
            (UNION_KINDS, "union kind"),
            (PARSE_KINDS, "parse kind"),
        ] {
            if let Some(w) = find_word(list, word) {
                return Some((
                    KqlHover::Word {
                        word: w,
                        context: ctx,
                        note: None,
                    },
                    span,
                ));
            }
        }
    }
    if prev_text == "="
        && before_eq.as_deref() == Some("bagexpansion")
        && let Some(w) = find_word(BAG_EXPANSION_KINDS, word)
    {
        return Some((
            KqlHover::Word {
                word: w,
                context: "bag expansion",
                note: None,
            },
            span,
        ));
    }
    if prev_text == "render"
        && let Some(w) = find_word(RENDER_CHARTS, word)
    {
        return Some((
            KqlHover::Word {
                word: w,
                context: "visualization",
                note: None,
            },
            span,
        ));
    }
    if prev_text == "evaluate"
        && let Some(w) = find_word(PLUGINS, word)
    {
        return Some((
            KqlHover::Word {
                word: w,
                context: "plugin",
                note: None,
            },
            span,
        ));
    }
    if next.is_some_and(|t| t.text(text) == "=")
        && let Some(w) = find_word(RENDER_PROPERTIES, word)
        && p.toks[..idx]
            .iter()
            .rev()
            .take(40)
            .any(|t| t.text(text).eq_ignore_ascii_case("render"))
    {
        return Some((
            KqlHover::Word {
                word: w,
                context: "render property",
                note: None,
            },
            span,
        ));
    }

    // A column in scope at its stage, or a table at a source position.
    for pipeline in &all_pipelines(text, schema).pipelines {
        let stage_pos = pipeline.stages.partition_point(|s| s.first <= idx);
        let Some(stage) = stage_pos
            .checked_sub(1)
            .map(|i| &pipeline.stages[i])
            .filter(|s| idx < s.end)
        else {
            continue;
        };
        if stage.index == 0 {
            if (idx == stage.first || prev.is_some_and(|t| t.kind == TokenKind::Dot))
                && let Some(t) = schema.table(word)
            {
                return Some((KqlHover::Table(t.clone()), span));
            }
            continue;
        }
        if prev.is_some_and(|t| t.kind == TokenKind::Dot) {
            return None;
        }
        // Assignment target: describe the column the stage creates.
        let scope = if next.is_some_and(|t| t.kind == TokenKind::Op && t.text(text) == "=") {
            &pipeline.scopes[stage.index + 1]
        } else {
            &pipeline.scopes[stage.index]
        };
        if let Some(col) = scope
            .column(word)
            .or_else(|| pipeline.scopes[stage.index + 1].column(word))
        {
            return Some((
                KqlHover::Column {
                    column: col.clone(),
                    origin: origin_text(col),
                    exact: scope.exact,
                },
                span,
            ));
        }
        if let Some(t) = schema.table(word) {
            return Some((KqlHover::Table(t.clone()), span));
        }
    }
    if let Some(t) = schema.table(word) {
        return Some((KqlHover::Table(t.clone()), span));
    }
    vocab
        .operator(&lower)
        .filter(|_| idx == 0 || after_pipe)
        .map(|op| (KqlHover::Operator(op.clone()), span))
}

/// Signature help for the function call the caret is inside.
pub fn signature_help_at(text: &str, cursor: usize, schema: &KqlSchema) -> Option<SignatureHelp> {
    let text = &*super::kql_text(text);
    let p = parsed(text);
    let env = Env::new(text, &p, schema);
    // Walk back from the caret to the innermost unclosed `(`.
    let end = p.toks.partition_point(|t| t.end <= cursor);
    let mut depth = 0i32;
    let mut arg = 0usize;
    let mut open = None;
    for i in (0..end).rev() {
        match p.toks[i].kind {
            TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => depth += 1,
            TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => {
                if depth == 0 {
                    if p.toks[i].kind == TokenKind::LParen {
                        open = Some(i);
                    }
                    break;
                }
                depth -= 1;
            }
            TokenKind::Comma if depth == 0 => arg += 1,
            TokenKind::Pipe | TokenKind::Semicolon if depth == 0 => return None,
            _ => {}
        }
    }
    let open = open?;
    if open == 0 || p.toks[open - 1].kind != TokenKind::Ident {
        return None;
    }
    let callee = env.tok_text(open - 1);
    let function = vocabulary().function(callee)?;
    let overload_index = function.best_signature(arg);
    let signature = &function.signatures[overload_index];
    let (label, parameter_ranges) = function.label(overload_index);
    let parameters = signature.params.iter().map(|p| p.name.clone()).collect();
    let parameter_docs = signature
        .params
        .iter()
        .map(|p| {
            if p.ty.is_empty() {
                p.doc.clone()
            } else {
                format!("{} — {}", p.ty, p.doc)
            }
        })
        .collect();
    let active_parameter = signature.param_for_arg(arg);
    Some(SignatureHelp {
        label: format!("{label} → {}", signature.returns),
        parameters,
        parameter_ranges,
        parameter_docs,
        active_parameter,
        kind: RoutineKind::Function,
        open_paren: p.toks[open].start,
        summary: Some(function.summary.clone()),
        overload_index,
        overload_count: function.signatures.len(),
        active_values: Vec::new(),
    })
}
