//! Hover cards and signature help for DAX.

use sqlly_lang::dax::lexer::TokenKind;
use sqlly_lang::dax::unquote;

use super::analysis::Script;
use super::functions::function;
use super::schema::{DaxColumn, DaxSchema, DaxTable};
use crate::intellisense::hover::{HoverColumn, HoverInfo, MAX_HOVER_COLUMNS};
use crate::intellisense::{RoutineKind, SignatureHelp};

fn hover_column(column: &DaxColumn) -> HoverColumn {
    HoverColumn {
        name: column.name.clone(),
        data_type: column.data_type.clone(),
        nullable: None,
        is_primary_key: false,
        description: column.description.clone(),
    }
}

fn column_card(table: &DaxTable, column: &DaxColumn) -> HoverInfo {
    HoverInfo::Column {
        table_qualified_name: table.name.clone(),
        column: hover_column(column),
    }
}

fn table_card(table: &DaxTable) -> HoverInfo {
    HoverInfo::Table {
        qualified_name: table.name.clone(),
        is_view: false,
        description: table.description.clone(),
        columns: table
            .columns
            .iter()
            .take(MAX_HOVER_COLUMNS)
            // A formula per line would bury the list; hover the name for it.
            .map(|c| HoverColumn {
                description: None,
                ..hover_column(c)
            })
            .collect(),
        more_columns: table.columns.len().saturating_sub(MAX_HOVER_COLUMNS),
    }
}

/// The card for the word or name at `offset`, with the bytes it covers.
pub fn hover_at(
    text: &str,
    offset: usize,
    schema: &DaxSchema,
) -> Option<(HoverInfo, (usize, usize))> {
    let script = Script::new(text);
    let at = script
        .tokens
        .iter()
        .position(|t| t.start <= offset && offset < t.end)?;
    let token = script.tokens[at];
    let span = (token.start, token.end);
    let name = unquote(token.text(text));
    let info = match token.kind {
        TokenKind::Bracketed => {
            let table = at
                .checked_sub(1)
                .map(|p| script.tokens[p])
                .filter(|p| {
                    p.kind == TokenKind::QuotedName
                        || (p.kind == TokenKind::Ident && p.end == token.start)
                })
                .and_then(|p| schema.table(&unquote(p.text(text))));
            match table {
                Some(table) => column_card(table, table.column(&name)?),
                None => {
                    let (table, measure) = schema.measure(&name)?;
                    column_card(table, measure)
                }
            }
        }
        TokenKind::QuotedName => table_card(schema.table(&name)?),
        TokenKind::Ident => {
            let called = script
                .tokens
                .get(at + 1)
                .is_some_and(|t| t.kind == TokenKind::LParen);
            match function(&name).filter(|_| called) {
                Some(f) => HoverInfo::Builtin(Box::new(f.clone())),
                None => table_card(schema.table(&name)?),
            }
        }
        _ => return None,
    };
    Some((info, span))
}

/// Signature help for the call the caret is inside.
pub fn signature_help_at(text: &str, cursor: usize) -> Option<SignatureHelp> {
    let before = text.get(..cursor)?;
    let script = Script::new(before);
    if script
        .tokens
        .last()
        .is_some_and(|t| t.kind == TokenKind::Unterminated && before[t.start..].starts_with("/*"))
    {
        return None;
    }
    let mut depth = 0usize;
    let mut argument = 0usize;
    let mut open = None;
    for (i, token) in script.tokens.iter().enumerate().rev() {
        match token.kind {
            TokenKind::RParen | TokenKind::RBrace => depth += 1,
            TokenKind::LBrace if depth == 0 => return None,
            TokenKind::LParen if depth == 0 => {
                open = Some(i);
                break;
            }
            TokenKind::LParen | TokenKind::LBrace => depth -= 1,
            TokenKind::Comma | TokenKind::Semicolon if depth == 0 => argument += 1,
            _ => {}
        }
    }
    let open = open?;
    let callee = script.tokens[open.checked_sub(1)?];
    let function = function(callee.text(before))?;
    let signature = function.signatures.first()?;
    let (label, parameter_ranges) = signature.label(&function.name);
    Some(SignatureHelp {
        label,
        parameters: signature.params.iter().map(|p| p.name.clone()).collect(),
        parameter_ranges,
        parameter_docs: vec![String::new(); signature.params.len()],
        active_parameter: signature.param_for_arg(argument),
        kind: RoutineKind::Function,
        open_paren: script.tokens[open].start,
        summary: Some(function.summary.clone()),
        overload_index: 0,
        overload_count: 1,
        active_values: Vec::new(),
    })
}
