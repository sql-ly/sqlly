//! Checks as you type. Only what is certain is reported: a literal with no
//! end, brackets that do not pair up, a query with nothing to evaluate, and
//! names the model does not have. Names are not checked at all until the
//! model is loaded.

use sqlly_lang::dax::lexer::{TokenKind, lex};
use sqlly_lang::dax::{QueryLanguage, queries, unquote};

use super::analysis::Script;
use super::schema::DaxSchema;
use crate::kql::{KqlDiagnostic, KqlSeverity};

/// Diagnostics for the whole script, in text order.
pub fn diagnostics(text: &str, schema: &DaxSchema) -> Vec<KqlDiagnostic> {
    let mut out = Vec::new();
    let mut report = |start: usize, end: usize, severity, code, message: String, evidence: &str| {
        out.push(KqlDiagnostic {
            start,
            end,
            severity,
            code,
            message,
            evidence: evidence.to_string(),
            fix: None,
        });
    };
    if let Some(open) = lex(text).iter().find(|t| t.kind == TokenKind::Unterminated) {
        let what = match text.as_bytes()[open.start] {
            b'"' => "This text has no closing \"",
            b'\'' => "This table name has no closing '",
            b'[' => "This name has no closing ]",
            _ => "This comment has no closing */",
        };
        report(
            open.start,
            open.end,
            KqlSeverity::Error,
            "DAX001",
            what.to_string(),
            "",
        );
        // What follows cannot be read reliably.
        return out;
    }
    let script = Script::new(text);
    let mut open = Vec::new();
    for (i, token) in script.tokens.iter().enumerate() {
        let wanted = match token.kind {
            TokenKind::LParen | TokenKind::LBrace => {
                open.push(i);
                continue;
            }
            TokenKind::RParen => TokenKind::LParen,
            TokenKind::RBrace => TokenKind::LBrace,
            _ => continue,
        };
        if open.pop().map(|at| script.tokens[at].kind) != Some(wanted) {
            report(
                token.start,
                token.end,
                KqlSeverity::Error,
                "DAX002",
                format!("Nothing opens this {}", token.text(text)),
                "",
            );
            return out;
        }
    }
    if let Some(at) = open.first() {
        let token = script.tokens[*at];
        report(
            token.start,
            token.end,
            KqlSeverity::Error,
            "DAX002",
            format!("This {} is never closed", token.text(text)),
            "",
        );
    }
    // A bracket without its partner has its own message above.
    if let Some(found) = crate::query::safety::dax::first_non_query(text)
        .filter(|found| !matches!(found.name.as_str(), "(" | ")" | "{" | "}"))
    {
        report(
            found.start,
            found.start + found.name.len(),
            KqlSeverity::Error,
            "DAX004",
            format!(
                "{} is not part of a query, so SQLLY will not send this",
                found.name
            ),
            "",
        );
    }
    for query in queries(text) {
        if query.language != QueryLanguage::Dax {
            continue;
        }
        let part = &text[query.start..query.end];
        let evaluates = Script::new(part)
            .tokens
            .iter()
            .any(|t| t.is_word(part, "EVALUATE"));
        if !evaluates {
            let end = query.start + "DEFINE".len();
            report(
                query.start,
                end,
                KqlSeverity::Error,
                "DAX003",
                "DEFINE needs an EVALUATE after it to return anything".to_string(),
                "",
            );
        }
        if !schema.is_empty() {
            names(text, &script, schema, (query.start, query.end), &mut report);
        }
    }
    out.sort_by_key(|d| (d.start, d.end));
    out
}

fn names(
    text: &str,
    script: &Script<'_>,
    schema: &DaxSchema,
    range: (usize, usize),
    report: &mut impl FnMut(usize, usize, KqlSeverity, &'static str, String, &str),
) {
    const CHECKED: &str = "Checked against the model this tab is connected to.";
    // These return columns the script never names.
    let makes_columns = [
        "INFO.",
        "COLUMNSTATISTICS",
        "DETAILROWS",
        "CALENDAR",
        "GENERATESERIES",
        "LINEST",
    ]
    .iter()
    .any(|f| script.calls(f));
    let knows_measures = schema.measures().next().is_some();
    let tokens = &script.tokens;
    for (i, token) in tokens.iter().enumerate() {
        if token.start < range.0 || token.end > range.1 {
            continue;
        }
        let prev = i.checked_sub(1).map(|p| tokens[p]);
        match token.kind {
            TokenKind::QuotedName => {
                let name = unquote(token.text(text));
                let defines = prev.is_some_and(|p| p.is_word(text, "TABLE"));
                if !defines && schema.table(&name).is_none() && !script.has_table(&name) {
                    report(
                        token.start,
                        token.end,
                        KqlSeverity::Warning,
                        "DAX004",
                        format!("The model has no table named '{name}'"),
                        CHECKED,
                    );
                }
            }
            TokenKind::Bracketed => {
                let name = unquote(token.text(text));
                let table = prev.filter(|p| {
                    p.kind == TokenKind::QuotedName
                        || (p.kind == TokenKind::Ident && p.end == token.start)
                });
                if let Some(table) = table {
                    let table_name = unquote(table.text(text));
                    let defined = script
                        .measures
                        .iter()
                        .chain(&script.columns)
                        .any(|(_, n)| n.eq_ignore_ascii_case(&name));
                    if let Some(found) = schema.table(&table_name)
                        && !found.columns.is_empty()
                        && found.column(&name).is_none()
                        && !defined
                        && (knows_measures || !schema.has_name(&name))
                    {
                        report(
                            token.start,
                            token.end,
                            KqlSeverity::Warning,
                            "DAX005",
                            format!("'{table_name}' has no column or measure named [{name}]"),
                            CHECKED,
                        );
                    }
                } else if knows_measures
                    && !makes_columns
                    && !is_generated(&name)
                    && !schema.has_name(&name)
                    && !script.names_column(&name)
                    && !script
                        .measures
                        .iter()
                        .chain(&script.columns)
                        .any(|(_, n)| n.eq_ignore_ascii_case(&name))
                {
                    report(
                        token.start,
                        token.end,
                        KqlSeverity::Warning,
                        "DAX006",
                        format!("The model has no measure or column named [{name}]"),
                        CHECKED,
                    );
                }
            }
            _ => {}
        }
    }
}

/// `[Value]`, `[Value1]`…: the columns of a `{ … }` table.
fn is_generated(name: &str) -> bool {
    name.get(..5)
        .is_some_and(|start| start.eq_ignore_ascii_case("value"))
        && name[5..].bytes().all(|b| b.is_ascii_digit())
}
