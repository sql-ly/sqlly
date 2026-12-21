//! What a reply means, and how a failure reads. Pure.

use sqlly_core::{DisplayMessage, StudioError};

use super::decode::StatementReply;

const RUNNING: &str = "333334";
const CANCELLED: &str = "000604";
const BATCH_FAILED: &str = "100132";

/// What one HTTP reply says about a statement.
#[derive(Debug)]
pub enum Reply {
    Done(Box<StatementReply>),
    /// Accepted, not finished. The handle is the query id.
    Running {
        handle: Option<String>,
    },
    /// Too many requests. On a submit the statement was not accepted; on a
    /// status request it has not finished.
    Busy(String),
    /// Worth asking again: the service failed, or its reply was cut short.
    Transient(String),
    Unauthorized(String),
    Failed(ServerError),
}

/// An error as Snowflake reported it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServerError {
    pub status: u16,
    pub code: String,
    pub sql_state: String,
    pub message: String,
    pub handle: Option<String>,
}

fn filled(value: Option<String>) -> Option<String> {
    value.filter(|v| !v.trim().is_empty())
}

/// Read a reply to a submit or status request.
pub fn classify(status: u16, body: &[u8]) -> Reply {
    let parsed = serde_json::from_slice::<StatementReply>(body);
    if status == 200 || status == 202 {
        let reply = match parsed {
            Ok(reply) => reply,
            Err(error) => return Reply::Transient(format!("the reply is not complete: {error}")),
        };
        let running = status == 202
            || (reply.code.as_deref() == Some(RUNNING) && reply.result_set_meta_data.is_none());
        if running {
            return Reply::Running {
                handle: filled(reply.statement_handle),
            };
        }
        return Reply::Done(Box::new(reply));
    }
    let reply = parsed.unwrap_or_default();
    let message = filled(reply.message).unwrap_or_else(|| {
        let text = String::from_utf8_lossy(body);
        let text: String = text.trim().chars().take(500).collect();
        if text.is_empty() {
            format!("HTTP {status} with no explanation")
        } else {
            format!("HTTP {status}: {text}")
        }
    });
    match status {
        401 => Reply::Unauthorized(message),
        429 => Reply::Busy(message),
        500..=599 => Reply::Transient(message),
        _ => Reply::Failed(ServerError {
            status,
            code: reply.code.unwrap_or_default(),
            sql_state: reply.sql_state.unwrap_or_default(),
            message,
            handle: filled(reply.statement_handle),
        }),
    }
}

/// A statement as sent, and where it sits in the user's text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Segment {
    pub sent_start: usize,
    pub source_start: usize,
    pub len: usize,
}

/// The text of one request, joined from the user's statements.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SentText {
    pub text: String,
    pub segments: Vec<Segment>,
}

impl SentText {
    pub fn join(units: &[sqlly_lang::seclex::ExecUnit]) -> Self {
        let mut sent = Self::default();
        for unit in units {
            if !sent.text.is_empty() {
                sent.text.push_str(";\n");
            }
            sent.segments.push(Segment {
                sent_start: sent.text.len(),
                source_start: unit.start,
                len: unit.text.len(),
            });
            sent.text.push_str(&unit.text);
        }
        sent
    }

    /// The byte offset in the user's text a message points at, with the
    /// failing statement's index.
    fn locate(&self, error: &ServerError) -> Option<(usize, usize)> {
        let message = &error.message;
        let index = if self.segments.len() > 1 {
            let (line, position) = numbers_after(message, "at line ", ", position ")?;
            let at = offset_of(&self.text, line, position);
            self.segments
                .iter()
                .rposition(|s| s.sent_start <= at)
                .unwrap_or(0)
        } else {
            0
        };
        let segment = self.segments.get(index)?;
        let statement = &self.text[segment.sent_start..segment.sent_start + segment.len];
        let inner = numbers_after(message, "error line ", " at position ")
            .map(|(line, position)| offset_of(statement, line, position));
        let offset = match inner {
            Some(offset) => offset,
            None if self.segments.len() > 1 => 0,
            None => return None,
        };
        Some((segment.source_start + offset, index))
    }
}

/// `…<before>12<between>34…` as `(12, 34)`.
fn numbers_after(text: &str, before: &str, between: &str) -> Option<(usize, usize)> {
    let digits = |s: &str| s.bytes().take_while(u8::is_ascii_digit).count();
    let mut rest = text;
    while let Some(at) = rest.find(before) {
        rest = &rest[at + before.len()..];
        let first = digits(rest);
        if let Some(after) = rest[first..].strip_prefix(between)
            && let (Ok(a), Ok(b)) = (rest[..first].parse(), after[..digits(after)].parse())
        {
            return Some((a, b));
        }
    }
    None
}

/// Byte offset of a 1-based line and 0-based character position, held inside
/// the text.
fn offset_of(text: &str, line: usize, position: usize) -> usize {
    let mut start = 0;
    for _ in 1..line {
        match text[start..].find('\n') {
            Some(at) => start += at + 1,
            None => break,
        }
    }
    text[start..]
        .char_indices()
        .nth(position)
        .map_or(text.len(), |(at, _)| start + at)
}

/// 1-based line and column of a byte offset.
fn line_and_column(text: &str, offset: usize) -> (usize, usize) {
    let before = text.get(..offset).unwrap_or(text);
    let line_start = before.rfind('\n').map_or(0, |at| at + 1);
    (
        before.matches('\n').count() + 1,
        before[line_start..].chars().count() + 1,
    )
}

/// The message inside the wrapper a failed batch puts around it.
fn unwrapped(error: &ServerError) -> &str {
    let message = error.message.as_str();
    if error.code != BATCH_FAILED {
        return message;
    }
    let inner = message
        .split_once(").\n")
        .map_or(message, |(_, inner)| inner);
    let inner = inner
        .rsplit_once(" in SYSTEM$MULTISTMT at")
        .map_or(inner, |(inner, _)| inner);
    if inner.trim().is_empty() {
        message
    } else {
        inner.trim()
    }
}

impl ServerError {
    /// The error for the Messages pane: where in `source` it is, what the
    /// server said, and the ids that identify it.
    pub fn into_studio(self, source: &str, sent: &SentText) -> StudioError {
        if self.code == CANCELLED {
            return StudioError::QueryCancelled;
        }
        if self.status == 403 {
            return StudioError::PermissionDeniedMessage(
                DisplayMessage::new(
                    "services.snowflake.errors.access_refused",
                    format!(
                        "Snowflake refused the request: {}. A network policy on the account can cause this.",
                        self.message
                    ),
                )
                .with_arg("detail", &self.message),
            );
        }
        let mut text = String::new();
        let located = sent.locate(&self);
        if let Some((offset, _)) = located {
            let (line, column) = line_and_column(source, offset);
            text.push_str(&format!("Line {line}, column {column}: "));
        }
        text.push_str(unwrapped(&self));
        if let Some((_, index)) = located
            && sent.segments.len() > 1
        {
            text.push_str(&format!(
                "\nStatement {} of {} failed. The statements before it ran; the ones after it did not.",
                index + 1,
                sent.segments.len()
            ));
        }
        let ids: Vec<String> = [
            ("code", self.code.as_str()),
            ("SQLSTATE", self.sql_state.as_str()),
            ("query ID", self.handle.as_deref().unwrap_or("")),
        ]
        .into_iter()
        .filter(|(_, value)| !value.is_empty())
        .map(|(name, value)| format!("{name} {value}"))
        .collect();
        if !ids.is_empty() {
            text.push_str(&format!("\nSnowflake {}", ids.join(", ")));
        }
        StudioError::QueryExecution(text)
    }
}

pub fn sign_in_refused(detail: &str) -> StudioError {
    StudioError::AuthenticationMessage(
        DisplayMessage::new(
            "services.snowflake.errors.sign_in_refused",
            format!("Snowflake refused the sign-in: {detail}. Sign in again for this connection."),
        )
        .with_arg("detail", detail),
    )
}

/// The submit went out and no answer came back. Running it again is the
/// user's decision, so this is not a connection error, which callers retry.
pub fn run_unknown(request_id: &str, detail: &str) -> StudioError {
    StudioError::QueryExecutionMessage(
        DisplayMessage::new(
            "services.snowflake.errors.run_unknown",
            format!(
                "SQLLY lost contact with Snowflake while sending the statement ({detail}), so it may or may not have run. Check the query history before running it again. Request ID {request_id}."
            ),
        )
        .with_arg("detail", detail)
        .with_arg("request_id", request_id),
    )
}

pub fn contact_lost(query_id: &str, detail: &str) -> StudioError {
    StudioError::QueryExecutionMessage(
        DisplayMessage::new(
            "services.snowflake.errors.contact_lost",
            format!(
                "SQLLY lost contact with Snowflake while the statement was running ({detail}) and asked for it to be cancelled. Query ID {query_id}."
            ),
        )
        .with_arg("detail", detail)
        .with_arg("query_id", query_id),
    )
}

pub fn unreadable(detail: &str) -> StudioError {
    StudioError::QueryExecutionMessage(
        DisplayMessage::new(
            "services.snowflake.errors.reply_unreadable",
            format!("Snowflake's reply could not be read: {detail}"),
        )
        .with_arg("detail", detail),
    )
}

pub fn too_large(limit: usize) -> StudioError {
    let megabytes = (limit / (1024 * 1024)).to_string();
    StudioError::QueryExecutionMessage(
        DisplayMessage::new(
            "services.snowflake.errors.reply_too_large",
            format!(
                "One part of the result is larger than SQLLY reads in one piece ({megabytes} MB). Select fewer or smaller columns."
            ),
        )
        .with_arg("megabytes", megabytes),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_lang::seclex::ExecUnit;

    fn units(source: &str, texts: &[&str]) -> SentText {
        let units: Vec<ExecUnit> = texts
            .iter()
            .map(|text| {
                let start = source.find(text).unwrap();
                ExecUnit {
                    text: text.to_string(),
                    start,
                    end: start + text.len(),
                    verbatim: true,
                }
            })
            .collect();
        SentText::join(&units)
    }

    fn failed(code: &str, message: &str) -> ServerError {
        ServerError {
            status: 422,
            code: code.into(),
            sql_state: "42000".into(),
            message: message.into(),
            handle: Some("019c".into()),
        }
    }

    #[test]
    fn replies_are_told_apart() {
        assert!(matches!(classify(200, b"{}"), Reply::Done(_)));
        assert!(matches!(
            classify(202, br#"{"code":"333334","statementHandle":"h"}"#),
            Reply::Running { handle: Some(h) } if h == "h"
        ));
        assert!(matches!(
            classify(202, b"{}"),
            Reply::Running { handle: None }
        ));
        assert!(matches!(
            classify(200, b"{\"data\":[[\"1"),
            Reply::Transient(_)
        ));
        assert!(matches!(classify(401, b""), Reply::Unauthorized(_)));
        assert!(matches!(classify(429, b""), Reply::Busy(_)));
        assert!(matches!(classify(503, b"<html>"), Reply::Transient(_)));
        assert!(matches!(
            classify(422, br#"{"code":"000904","message":"no"}"#),
            Reply::Failed(e) if e.code == "000904" && e.message == "no"
        ));
        assert!(matches!(
            classify(400, b"plain text"),
            Reply::Failed(e) if e.message == "HTTP 400: plain text"
        ));
    }

    #[test]
    fn a_position_is_mapped_into_the_users_text() {
        let source = "-- note\nSELECT 1;\n  select afaf\nfrom t";
        let sent = units(source, &["select afaf\nfrom t"]);
        let error = failed(
            "000904",
            "SQL compilation error: error line 1 at position 7\ninvalid identifier 'AFAF'",
        )
        .into_studio(source, &sent)
        .to_string();
        assert!(error.contains("Line 3, column 10: "), "{error}");
        assert!(error.contains("invalid identifier 'AFAF'"), "{error}");
        assert!(
            error.contains("code 000904, SQLSTATE 42000, query ID 019c"),
            "{error}"
        );
    }

    #[test]
    fn a_failed_batch_names_its_statement() {
        let source = "select 1;\ninsert into t\n values (x);\nselect 3";
        let sent = units(
            source,
            &["select 1", "insert into t\n values (x)", "select 3"],
        );
        let error = failed(
            "100132",
            "JavaScript execution error: Uncaught Execution of multiple statements failed on statement \"insert...\" (at line 2, position 0).\nSQL compilation error: error line 2 at position 9\ninvalid identifier 'X' in SYSTEM$MULTISTMT at '    throw `Execution`'",
        )
        .into_studio(source, &sent)
        .to_string();
        assert!(
            error.contains("Line 3, column 10: SQL compilation"),
            "{error}"
        );
        assert!(error.contains("Statement 2 of 3 failed"), "{error}");
        assert!(!error.contains("MULTISTMT"), "{error}");
        assert!(!error.contains("JavaScript"), "{error}");
    }

    #[test]
    fn a_message_without_a_position_claims_none() {
        let sent = units("select 1", &["select 1"]);
        let error = failed("000606", "No active warehouse selected")
            .into_studio("select 1", &sent)
            .to_string();
        assert!(!error.contains("Line "), "{error}");
        assert!(error.contains("No active warehouse selected"), "{error}");
    }

    #[test]
    fn positions_outside_the_text_stay_inside_it() {
        assert_eq!(offset_of("ab\ncd", 9, 99), 5);
        assert_eq!(offset_of("é\nx", 2, 0), 3);
        assert_eq!(line_and_column("é\nxy", 4), (2, 2));
        assert_eq!(numbers_after("error line x", "error line ", " at "), None);
    }

    #[test]
    fn cancellation_and_refusal_keep_their_kind() {
        let sent = SentText::default();
        assert!(matches!(
            failed("000604", "SQL execution canceled").into_studio("", &sent),
            StudioError::QueryCancelled
        ));
        let refused = ServerError {
            status: 403,
            message: "no".into(),
            ..ServerError::default()
        };
        assert!(matches!(
            refused.into_studio("", &sent),
            StudioError::PermissionDeniedMessage(_)
        ));
    }
}
