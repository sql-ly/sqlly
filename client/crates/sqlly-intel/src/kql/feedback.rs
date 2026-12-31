//! What an IntelliSense feedback report from a Kusto tab records so a
//! maintainer can replay it against [`super::complete`]: the language and
//! engine, which cluster and database (host and name only), the statement
//! and caret, the stage the caret was in, the schema of the tables the
//! statement names (names and types only), whether values were sampled, the
//! items offered and the one chosen, and the diagnostics on screen.
//!
//! Never recorded: tokens, credentials, connection strings, query results or
//! sampled values. String literals are masked by [`redact_kql`] unless the
//! user chooses to send them.
//!
//! The app embeds a [`KqlFeedbackContext`] in its feedback snapshot next to a
//! [`FeedbackLanguage`] tag; reports without the tag are SQL, so older
//! reports keep parsing.

use serde::{Deserialize, Serialize};
use sqlly_lang::kql::lexer::{TokenKind, lex};

use super::analysis::parsed;
use super::complete::{KqlCompletion, KqlCompletionOptions, complete};
use super::diagnostics::{KqlDiagnostic, KqlSeverity};
use super::schema::{KqlSchema, KqlTable};
use super::values::{KqlValueCatalog, SampledValue, SampledValues};
use crate::intellisense::CompletionItem;

/// The query language of the tab a report came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum FeedbackLanguage {
    #[default]
    Sql,
    Kql,
}

/// One offered completion, as the report stores it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KqlOfferedItem {
    pub label: String,
    pub kind: String,
    pub detail: String,
    pub score: i32,
}

/// One diagnostic shown in the editor when the report was captured.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KqlShownDiagnostic {
    pub code: String,
    pub severity: String,
    pub message: String,
    /// Byte range in the statement.
    pub start: usize,
    pub end: usize,
}

/// The KQL part of a feedback report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct KqlFeedbackContext {
    /// Format version of this block.
    pub version: u32,
    /// The connection's engine kind as the app names it (`kusto`).
    pub engine: String,
    /// The cluster's host name only (`help.kusto.windows.net`): no scheme,
    /// user info, path or query string.
    pub cluster: String,
    pub database: String,
    /// The statement around the caret (string literals masked unless the
    /// user chose to reveal them).
    pub statement: String,
    /// Caret offset inside `statement`.
    pub cursor: usize,
    pub stage_index: usize,
    pub stage_operator: String,
    /// False when the columns at the caret were a best guess.
    pub exact_scope: bool,
    /// The tables, views and functions the statement names, names and types only.
    pub schema: Vec<KqlTable>,
    /// Whether the popup included sampled column values.
    pub values_sampled: bool,
    /// The sampling query that was pending or answered, if any (table and
    /// column names, the user's own time filter, no values).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value_query: Option<String>,
    pub offered: Vec<KqlOfferedItem>,
    /// Index into `offered` of the highlighted item.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chosen: Option<usize>,
    pub diagnostics: Vec<KqlShownDiagnostic>,
    /// Why the engine offered what it did.
    pub reason: String,
}

/// Format version written by [`capture`].
pub const KQL_FEEDBACK_VERSION: u32 = 1;

/// `https://user:pw@help.kusto.windows.net:443/db?x=y` → `help.kusto.windows.net`.
pub fn cluster_host(uri: &str) -> String {
    let s = uri.trim();
    // A connection string: keep only its Data Source.
    if let Some(at) = s.to_ascii_lowercase().find("data source=") {
        let rest = &s[at + "data source=".len()..];
        return cluster_host(rest.split(';').next().unwrap_or(""));
    }
    let s = s.split_once("://").map_or(s, |(_, rest)| rest);
    let s = s.split(['/', '?', '#', ';']).next().unwrap_or("");
    let s = s.rsplit_once('@').map_or(s, |(_, host)| host);
    let s = match s.rsplit_once(':') {
        Some((host, port)) if port.chars().all(|c| c.is_ascii_digit()) => host,
        _ => s,
    };
    s.to_ascii_lowercase()
}

/// `text` with every string literal's contents replaced by `x` characters of
/// the same byte length (so offsets still line up) and comments kept as-is.
/// Obfuscated `h"…"` strings are always masked, even when literals are
/// revealed elsewhere.
pub fn redact_kql(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    for t in lex(text) {
        let tok = &text[t.start..t.end];
        let is_string = t.kind == TokenKind::String
            || (t.kind == TokenKind::Unknown
                && tok.starts_with(['"', '\'', '@', 'h', 'H', '`', '~'])
                && tok.len() > 1);
        if !is_string {
            continue;
        }
        out.push_str(&text[at..t.start]);
        out.push_str(&mask_literal(tok));
        at = t.end;
    }
    out.push_str(&text[at..]);
    out
}

/// [`redact_kql`] for a text held in two parts around the caret. Each part
/// alone can start or end inside a string (the caret is often in one), which
/// would flip what counts as quoted for the rest of it; so the whole text is
/// redacted and then split back at the same byte (redaction keeps lengths).
pub fn redact_kql_split(before: &str, after: &str) -> (String, String) {
    let whole = format!("{before}{after}");
    let mut red = redact_kql(&whole);
    let tail = red.split_off(before.len());
    (red, tail)
}

/// A lint message with the literal text it quotes masked. The lint writes
/// literal values (the user's own, or sampled row data) between double
/// quotes and names (columns, tables) between single quotes, so only the
/// former are masked.
fn redact_message(message: &str) -> String {
    let mut out = String::with_capacity(message.len());
    let mut quoted = false;
    for c in message.chars() {
        if c == '"' {
            quoted = !quoted;
            out.push(c);
        } else if quoted {
            out.push('x');
        } else {
            out.push(c);
        }
    }
    out
}

fn mask_literal(tok: &str) -> String {
    let body = tok.trim_start_matches(['h', 'H', '@']);
    let prefix = tok.len() - body.len();
    let fence = body.starts_with("```") || body.starts_with("~~~");
    let (open, close) = if fence {
        let close = if body.len() >= 6 && body.ends_with(&body[..3]) {
            3
        } else {
            0
        };
        (prefix + 3, close)
    } else {
        let open = tok.find(['"', '\'']).map_or(0, |q| q + 1);
        let quote = tok[..open].chars().last();
        let close =
            usize::from(open > 0 && tok.len() > open && tok.ends_with(quote.unwrap_or('"')));
        (open, close)
    };
    let body_end = tok.len() - close;
    let mut out = String::with_capacity(tok.len());
    out.push_str(&tok[..open.min(body_end)]);
    for c in tok[open.min(body_end)..body_end].chars() {
        // Keep line breaks so a masked multi-line string keeps its shape.
        if c == '\n' || c == '\r' {
            out.push(c);
        } else {
            for _ in 0..c.len_utf8() {
                out.push('x');
            }
        }
    }
    out.push_str(&tok[body_end..]);
    out
}

/// What the editor knows when the user presses F2 on a Kusto tab.
pub struct KqlCaptureInput<'a> {
    pub text: &'a str,
    pub cursor: usize,
    pub engine: &'a str,
    /// The connection's cluster URI as configured (only the host is kept).
    pub cluster_uri: &'a str,
    pub schema: &'a KqlSchema,
    /// What the popup showed and which row was highlighted.
    pub offered: &'a [CompletionItem],
    pub selected: Option<usize>,
    pub completion: &'a KqlCompletion,
    pub diagnostics: &'a [KqlDiagnostic],
    /// Mask string literals (the dialog's default).
    pub mask_literals: bool,
}

/// What a report says instead of a value that was looked up in a database.
pub const LOOKED_UP_VALUE: &str = "<sampled value>";

/// Builds the report block for a Kusto tab.
pub fn capture(input: &KqlCaptureInput<'_>) -> KqlFeedbackContext {
    let p = parsed(input.text);
    let cursor = input.cursor.min(input.text.len());
    let (start, end) = p
        .statements
        .iter()
        .find(|s| s.region_start <= cursor && cursor <= s.region_end)
        .map(|s| (s.region_start, s.region_end))
        .unwrap_or((0, input.text.len()));
    let raw = &input.text[start..end];
    let lead = raw.len() - raw.trim_start().len();
    let (start, raw) = (start + lead, raw.trim_start());
    let statement = if input.mask_literals {
        redact_kql(raw)
    } else {
        raw.to_string()
    };
    // Tables the statement names: every identifier that is a schema entry.
    let mut schema: Vec<KqlTable> = Vec::new();
    for t in lex(raw).iter().filter(|t| t.kind == TokenKind::Ident) {
        if let Some(table) = input.schema.table(t.text(raw))
            && !schema.iter().any(|s| s.name == table.name)
        {
            let mut table = table.clone();
            // Descriptions are free text the database owner wrote; leave them out.
            table.description = None;
            schema.push(table);
        }
    }
    let in_statement = |d: &&KqlDiagnostic| d.start >= start && d.end <= start + raw.len();
    KqlFeedbackContext {
        version: KQL_FEEDBACK_VERSION,
        engine: input.engine.to_string(),
        cluster: cluster_host(input.cluster_uri),
        database: input.schema.database.clone(),
        statement,
        cursor: cursor.saturating_sub(start).min(raw.len()),
        stage_index: input.completion.stage_index,
        stage_operator: input.completion.operator.clone(),
        exact_scope: input.completion.exact_scope,
        schema,
        values_sampled: input.completion.values_sampled,
        value_query: input
            .completion
            .value_request
            .as_ref()
            // The query repeats the pipeline's filters and what was typed
            // into the literal: mask it like the statement.
            .map(|r| {
                if input.mask_literals {
                    redact_kql(&r.query)
                } else {
                    r.query.clone()
                }
            }),
        offered: input
            .offered
            .iter()
            .map(|i| {
                // A sampled value is row data: neither its text nor its count.
                let sampled = i.kind == crate::intellisense::CompletionKind::Value
                    && i.detail.starts_with("sampled");
                let text = |text: &str| String::from(if sampled { LOOKED_UP_VALUE } else { text });
                KqlOfferedItem {
                    label: text(&i.label),
                    kind: format!("{:?}", i.kind).to_ascii_lowercase(),
                    detail: text(&i.detail),
                    score: i.score,
                }
            })
            .collect(),
        chosen: input.selected,
        diagnostics: input
            .diagnostics
            .iter()
            .filter(in_statement)
            .map(|d| KqlShownDiagnostic {
                code: d.code.to_string(),
                severity: match d.severity {
                    KqlSeverity::Error => "error",
                    KqlSeverity::Warning => "warning",
                    KqlSeverity::Info => "info",
                }
                .into(),
                message: if input.mask_literals {
                    redact_message(&d.message)
                } else {
                    d.message.clone()
                },
                start: d.start - start,
                end: d.end - start,
            })
            .collect(),
        reason: input.completion.reason.clone(),
    }
}

impl KqlFeedbackContext {
    /// The schema the report carried, as a completion schema.
    pub fn replay_schema(&self) -> KqlSchema {
        KqlSchema::new(self.database.clone(), self.schema.clone())
    }

    /// Re-runs completion at the reported caret against the reported schema.
    /// When the report says values were sampled, `sampled` stands in for the
    /// values the user saw (reports never carry them).
    pub fn replay(&self, sampled: &[(&str, u64)]) -> KqlCompletion {
        let schema = self.replay_schema();
        let catalog = KqlValueCatalog::new();
        let mut options = KqlCompletionOptions::new(&schema);
        let first = complete(&self.statement, self.cursor, options);
        if let Some(req) = &first.value_request
            && !sampled.is_empty()
        {
            catalog.insert(
                req.key.clone(),
                SampledValues {
                    values: sampled
                        .iter()
                        .map(|(v, n)| SampledValue {
                            value: v.to_string(),
                            count: *n,
                        })
                        .collect(),
                    sample_rows: super::values::SAMPLE_ROWS,
                },
            );
            options.values = Some(&catalog);
            return complete(&self.statement, self.cursor, options);
        }
        first
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kql::complete::complete;
    use crate::kql::diagnostics::diagnostics;
    use crate::kql::schema::{KqlColumn, KqlType};

    fn schema() -> KqlSchema {
        let mut t = KqlTable::new(
            "StormEvents",
            vec![
                KqlColumn::new("StartTime", KqlType::DateTime),
                KqlColumn::new("State", KqlType::String),
            ],
        );
        t.description = Some("private notes".into());
        KqlSchema::new(
            "Samples",
            vec![
                t,
                KqlTable::new("Unrelated", vec![KqlColumn::new("X", KqlType::Long)]),
            ],
        )
    }

    #[test]
    fn cluster_identity_keeps_only_the_host() {
        assert_eq!(
            cluster_host("https://user:secret@Help.Kusto.Windows.Net:443/Samples?token=abc"),
            "help.kusto.windows.net"
        );
        assert_eq!(
            cluster_host("help.kusto.windows.net"),
            "help.kusto.windows.net"
        );
        assert_eq!(
            cluster_host("Data Source=https://c.kusto.windows.net;Fed=True;AppKey=k"),
            "c.kusto.windows.net"
        );
    }

    #[test]
    fn redaction_masks_strings_and_keeps_offsets() {
        let text =
            "T | where a == \"secret\" and b has h'tok' | extend c = @\"C:\\x\" // note 'kept'";
        let red = redact_kql(text);
        assert_eq!(red.len(), text.len());
        assert!(!red.contains("secret") && !red.contains("tok") && !red.contains("C:\\x"));
        assert!(red.contains("// note 'kept'"));
        assert!(red.contains("\"xxxxxx\""));
        let fenced = redact_kql("print ```a\nb```");
        assert_eq!(fenced, "print ```x\nx```");
        assert_eq!(redact_kql("T | where a == \"open"), "T | where a == \"xxxx");
    }

    #[test]
    fn capture_records_what_replay_needs_and_nothing_private() {
        let text = "let x = 1;\nStormEvents | where StartTime > ago(1d) | where State == \"TE";
        let cursor = text.len();
        let schema = schema();
        let completion = complete(text, cursor, KqlCompletionOptions::new(&schema));
        let diags = diagnostics(text, &schema);
        let input = |mask_literals| KqlCaptureInput {
            text,
            cursor,
            engine: "kusto",
            cluster_uri: "https://help.kusto.windows.net/?secret=1",
            schema: &schema,
            offered: &completion.items,
            selected: Some(0),
            completion: &completion,
            diagnostics: &diags,
            mask_literals,
        };
        let ctx = capture(&input(true));
        assert_eq!(ctx.cluster, "help.kusto.windows.net");
        assert_eq!(ctx.stage_index, 2);
        assert_eq!(ctx.stage_operator, "where");
        assert_eq!(ctx.schema.len(), 1, "only tables the statement names");
        assert!(ctx.schema[0].description.is_none());
        assert!(ctx.statement.starts_with("StormEvents"));
        assert!(ctx.statement.ends_with("== \"xx"));
        assert!(ctx.value_query.as_deref().unwrap().contains("take 10000"));
        let json = serde_json::to_string(&ctx).unwrap();
        assert!(!json.contains("secret"));
        let back: KqlFeedbackContext = serde_json::from_str(&json).unwrap();
        assert_eq!(back, ctx);
        // Replay against the reported schema finds the same stage; with the
        // literal revealed, stand-in sampled values fill the popup.
        let revealed = capture(&input(false));
        assert!(revealed.statement.ends_with("== \"TE"));
        let replayed = revealed.replay(&[("TEXAS", 10), ("TENNESSEE", 5), ("IOWA", 1)]);
        assert_eq!(replayed.stage_index, 2);
        assert!(replayed.values_sampled, "{replayed:?}");
        let labels: Vec<_> = replayed
            .items
            .iter()
            .map(|i| i.label.as_str())
            .take(2)
            .collect();
        assert_eq!(labels, ["TEXAS", "TENNESSEE"]);
    }

    #[test]
    fn a_caret_inside_a_string_does_not_unmask_the_rest() {
        let (before, after) = (
            "T | where x == \"sec",
            "ret\" | where y == \"abc\" | take 1",
        );
        let (b, a) = redact_kql_split(before, after);
        assert_eq!((b.len(), a.len()), (before.len(), after.len()));
        assert_eq!(b, "T | where x == \"xxx");
        assert_eq!(a, "xxx\" | where y == \"xxx\" | take 1");
        // Redacting the tail alone is what leaked: it reads `ret"` as code
        // and ` | where y == ` as the string.
        assert_ne!(redact_kql(after), a);
    }

    #[test]
    fn masked_reports_carry_no_literal_text() {
        let text = "StormEvents | where StartTime > ago(1d) | where State contains \"secretword\" | where State == \"hid";
        let schema = schema();
        let completion = complete(text, text.len(), KqlCompletionOptions::new(&schema));
        let diags = diagnostics(text, &schema);
        assert!(diags.iter().any(|d| d.code == "KQL006"), "{diags:?}");
        assert!(
            completion
                .value_request
                .as_ref()
                .is_some_and(|r| r.query.contains("\"hid\"")),
            "{completion:?}"
        );
        let input = |mask_literals| KqlCaptureInput {
            text,
            cursor: text.len(),
            engine: "kusto",
            cluster_uri: "https://help.kusto.windows.net",
            schema: &schema,
            offered: &completion.items,
            selected: None,
            completion: &completion,
            diagnostics: &diags,
            mask_literals,
        };
        let json = serde_json::to_string(&capture(&input(true))).unwrap();
        assert!(!json.contains("secretword"), "{json}");
        assert!(!json.contains("hid"), "{json}");
        let json = serde_json::to_string(&capture(&input(false))).unwrap();
        assert!(json.contains("secretword") && json.contains("hid"));
    }

    #[test]
    fn language_defaults_to_sql_for_old_reports() {
        #[derive(Deserialize)]
        struct Report {
            #[serde(default)]
            language: FeedbackLanguage,
        }
        let old: Report = serde_json::from_str("{}").unwrap();
        assert_eq!(old.language, FeedbackLanguage::Sql);
        let new: Report = serde_json::from_str(r#"{"language":"kql"}"#).unwrap();
        assert_eq!(new.language, FeedbackLanguage::Kql);
    }
}
