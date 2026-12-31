//! What the editor offers to do about the text at the caret: the fixes of
//! the lint findings there, and pulling a literal out into a `let`.

use sqlly_lang::kql::lexer::TokenKind;
use sqlly_lang::kql::pipeline::StatementKind;

use super::analysis::{Env, bind_lets, locate, parsed, pipeline_scopes};
use super::diagnostics::{KqlDiagnostic, KqlEdit, KqlQuickFix};
use super::schema::KqlSchema;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KqlCodeActionKind {
    /// The fix of a lint finding, whose title is already a sentence.
    Fix,
    /// Moves the literal at the caret into a `let` ahead of its query.
    ExtractLet,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KqlCodeAction {
    pub kind: KqlCodeActionKind,
    /// For [`KqlCodeActionKind::ExtractLet`], the name of the new `let`.
    pub fix: KqlQuickFix,
}

/// The actions at byte `offset`, given the document's lint findings.
pub fn code_actions(
    text: &str,
    offset: usize,
    schema: &KqlSchema,
    findings: &[KqlDiagnostic],
) -> Vec<KqlCodeAction> {
    let mut out: Vec<KqlCodeAction> = findings
        .iter()
        .filter(|d| d.start <= offset && offset <= d.end)
        .filter_map(|d| d.fix.clone())
        .map(|fix| KqlCodeAction {
            kind: KqlCodeActionKind::Fix,
            fix,
        })
        .collect();
    if let Some(fix) = extract_let(text, offset, schema) {
        out.push(KqlCodeAction {
            kind: KqlCodeActionKind::ExtractLet,
            fix,
        });
    }
    out
}

/// Stages whose text is patterns, names or settings rather than expressions,
/// where a `let` name does not work in place of a literal.
const LITERAL_ONLY: &[&str] = &[
    "parse",
    "parse-where",
    "parse-kv",
    "render",
    "evaluate",
    "externaldata",
    "datatable",
    "make-graph",
    "graph-match",
    "getschema",
    // The defaults in its `declare` must be literals.
    "scan",
];

fn extract_let(text: &str, offset: usize, schema: &KqlSchema) -> Option<KqlQuickFix> {
    let text = &*super::kql_text(text);
    let parsed = parsed(text);
    let toks = &parsed.toks;
    let i = toks
        .partition_point(|t| t.start <= offset)
        .checked_sub(1)
        .filter(|&i| {
            matches!(toks[i].kind, TokenKind::Number | TokenKind::String) && offset <= toks[i].end
        })?;
    // `['name']` is a name.
    if toks[i].kind == TokenKind::String && i > 0 && toks[i - 1].kind == TokenKind::LBracket {
        return None;
    }
    // `hint.strategy = 'broadcast'` takes the word itself.
    if i > 3 && toks[i - 1].text(text) == "=" && toks[i - 4].text(text) == "hint" {
        return None;
    }
    let n = parsed
        .statements
        .iter()
        .position(|s| s.first <= i && i < s.last)?;
    if parsed.statements[n].kind != StatementKind::Tabular {
        return None;
    }
    let mut env = Env::new(text, &parsed, schema);
    bind_lets(&mut env, &parsed, toks[i].start);
    let located = locate(&env, &parsed, toks[i].start)?;
    let stage = &located.stages[located.stage];
    if LITERAL_ONLY.contains(&stage.operator.as_str())
        || (located.stage == 0 && stage.operator != "print")
    {
        return None;
    }
    let columns = &pipeline_scopes(
        &env,
        &located.stages,
        located.stage,
        located.implicit_input.as_ref(),
        located.nesting,
    )[located.stage];
    // A column nobody knows of may have the new name, and would win over it.
    if located.stage > 0 && !columns.exact {
        return None;
    }
    // The text inside `datetime(…)` or `dynamic(…)` is part of a literal.
    let in_literal = (stage.first..i).any(|k| {
        toks[k].kind == TokenKind::LParen
            && k > 0
            && matches!(
                toks[k - 1].text(text).to_ascii_lowercase().as_str(),
                "datetime"
                    | "date"
                    | "timespan"
                    | "time"
                    | "guid"
                    | "uuid"
                    | "uniqueid"
                    | "dynamic"
                    | "int"
                    | "long"
                    | "real"
                    | "double"
                    | "decimal"
                    | "bool"
                    | "boolean"
            )
            && env.matching_close(k, stage.end) > i
    });
    if in_literal {
        return None;
    }
    // A new `let` goes right before the query, after the ones it has.
    let at = toks[parsed.statements[n].first].start;
    let name = (1..)
        .map(|k| {
            if k == 1 {
                "value".to_string()
            } else {
                format!("value{k}")
            }
        })
        .find(|name| {
            !toks
                .iter()
                .any(|t| t.kind == TokenKind::Ident && t.text(text) == name)
                && schema.table(name).is_none()
                // A column of that name would win over the `let`.
                && columns.column(name).is_none()
        })?;
    let literal = toks[i].text(text);
    Some(KqlQuickFix {
        title: name.clone(),
        edits: vec![
            KqlEdit {
                start: at,
                end: at,
                text: format!("let {name} = {literal};\n"),
            },
            KqlEdit {
                start: toks[i].start,
                end: toks[i].end,
                text: name,
            },
        ],
        changes_semantics: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kql::diagnostics;
    use crate::kql::tests::{at, schema};

    fn actions(marked: &str) -> Vec<(KqlCodeActionKind, String)> {
        let (text, cursor) = at(marked);
        let schema = schema();
        let findings = diagnostics(&text, &schema);
        code_actions(&text, cursor, &schema, &findings)
            .into_iter()
            .map(|action| {
                let mut out = text.clone();
                for edit in action.fix.edits.iter().rev() {
                    out.replace_range(edit.start..edit.end, &edit.text);
                }
                (action.kind, out)
            })
            .collect()
    }

    #[test]
    fn a_literal_moves_into_a_let_next_to_its_query() {
        use KqlCodeActionKind::ExtractLet;
        assert_eq!(
            actions("let value = 1;\nStormEvents | where State == 'TE{c}XAS' | take value"),
            [(
                ExtractLet,
                "let value = 1;\nlet value2 = 'TEXAS';\nStormEvents | where State == value2 | take value"
                    .to_string()
            )]
        );
        // SQLLY's own lines stay on top.
        assert_eq!(
            actions("// sqlly timespan: P1D\nStormEvents | where State == 'TE{c}XAS'")[0].1,
            "// sqlly timespan: P1D\nlet value = 'TEXAS';\nStormEvents | where State == value"
        );
        for none in [
            "StormEvents | where ['Event Narra{c}tive'] != ''",
            "StormEvents | where StartTime > datetime(20{c}24)",
            "StormEvents | parse Source with 'a{c}' Rest",
            "StormEvents | summarize hint.strategy = 'shu{c}ffle' count() by State",
            "StormEvents | scan declare (n:long = {c}2) with (step s: true => n = 1;)",
            "StormEvents | where Sta{c}te == 'x'",
            // The table may have a column called `value`.
            "Unknown | where a == '{c}x'",
            "StormEvents | evaluate bag_unpack(StormSummary) | where a == '{c}x'",
            ".show table T details | where a == '{c}x'",
        ] {
            assert!(actions(none).is_empty(), "{none}");
        }
    }

    #[test]
    fn the_fix_of_a_finding_is_offered_on_the_finding() {
        let found = actions("Storm{c}events | take 1");
        assert_eq!(
            found,
            [(KqlCodeActionKind::Fix, "StormEvents | take 1".to_string())]
        );
        assert!(actions("Stormevents | ta{c}ke 1").is_empty());
    }
}
