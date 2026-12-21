//! Reading the API's errors, and deciding what may be sent again. Pure.

use std::time::Duration;

use serde_json::Value;
use sqlly_core::StudioError;

/// Attempts for one HTTP call, the first included.
pub const MAX_ATTEMPTS: u32 = 5;

/// Longest error text kept from a body that is not JSON.
const MAX_RAW_ERROR_CHARS: usize = 500;

/// A refusal the server put into words.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ApiError {
    /// HTTP status; 0 for an error reported inside a job.
    pub status: u16,
    pub reason: String,
    pub message: String,
}

/// 1-based position of an error in the submitted text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SqlPosition {
    pub line: u32,
    pub column: u32,
}

impl ApiError {
    /// Read an error body; text that is not the documented envelope (a
    /// proxy's HTML page, a cut-off body) is shown as it came.
    pub fn from_body(status: u16, body: &str) -> Self {
        let parsed: Value = serde_json::from_str(body).unwrap_or(Value::Null);
        let error = &parsed["error"];
        let text = |value: &Value| value.as_str().unwrap_or_default().to_string();
        let mut reason = text(&error["errors"][0]["reason"]);
        if reason.is_empty() {
            reason = text(&error["status"]);
        }
        let mut message = text(&error["message"]);
        if message.is_empty() {
            let raw: String = body.trim().chars().take(MAX_RAW_ERROR_CHARS).collect();
            message = if raw.is_empty() {
                format!("HTTP {status}")
            } else {
                format!("HTTP {status}: {raw}")
            };
        }
        Self {
            status,
            reason,
            message,
        }
    }

    /// Read a job's `ErrorProto`.
    pub fn from_proto(proto: &Value) -> Option<Self> {
        let message = proto.get("message").and_then(Value::as_str);
        let reason = proto.get("reason").and_then(Value::as_str);
        if message.is_none() && reason.is_none() {
            return None;
        }
        let reason = reason.unwrap_or_default().to_string();
        Some(Self {
            status: 0,
            message: message.map_or_else(|| reason.clone(), str::to_string),
            reason,
        })
    }

    pub fn is_unauthenticated(&self) -> bool {
        self.status == 401
    }

    pub fn is_not_found(&self) -> bool {
        self.status == 404
    }

    /// Our own job id is taken: an earlier send of the same request arrived.
    pub fn is_duplicate(&self) -> bool {
        self.status == 409 && matches!(self.reason.as_str(), "duplicate" | "ALREADY_EXISTS")
    }

    pub fn is_denied(&self) -> bool {
        matches!(
            self.reason.as_str(),
            "accessDenied" | "PERMISSION_DENIED" | "forbidden"
        )
    }

    /// Whether sending the same HTTP call again can help. Job failures
    /// (`jobBackendError` and the like) need a new job, so they are not
    /// here: running a statement again is the user's decision.
    pub fn is_retryable(&self) -> bool {
        matches!(
            self.reason.as_str(),
            "rateLimitExceeded" | "backendError" | "internalError" | "badGateway"
        ) || matches!(self.status, 429 | 500 | 502 | 503 | 504)
    }

    pub fn position(&self) -> Option<SqlPosition> {
        error_position(&self.message)
    }

    pub fn into_studio(self) -> StudioError {
        if self.is_unauthenticated() {
            StudioError::Authentication(self.message)
        } else if self.is_denied() {
            StudioError::PermissionDenied(self.message)
        } else if self.reason == "bytesBilledLimitExceeded" {
            StudioError::QueryExecutionMessage(
                sqlly_core::DisplayMessage::new(
                    "services.errors.bigquery_over_byte_cap",
                    format!(
                        "{} Nothing was billed. Raise the byte limit in the connection settings to run it.",
                        self.message
                    ),
                )
                .with_arg("detail", self.message),
            )
        } else {
            StudioError::QueryExecution(self.message)
        }
    }
}

/// The `[line:column]` BigQuery puts in a SQL error. The last one counts:
/// earlier brackets may be quoted from the query.
pub fn error_position(message: &str) -> Option<SqlPosition> {
    message.rmatch_indices('[').find_map(|(at, _)| {
        let inner = message[at + 1..].split_once(']')?.0;
        let (line, column) = inner.split_once(':')?;
        let number = |text: &str| text.trim().parse::<u32>().ok().filter(|n| *n > 0);
        Some(SqlPosition {
            line: number(line)?,
            column: number(column)?,
        })
    })
}

/// Wait before attempt `attempt + 1`: doubling from half a second, spread by
/// `jitter` (0 to 1) so parallel catalog calls do not return together.
pub fn backoff(attempt: u32, jitter: f64) -> Duration {
    let base = 500u64 << attempt.saturating_sub(1).min(5);
    Duration::from_millis(base).mul_f64(0.5 + jitter.clamp(0.0, 1.0) / 2.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const UNAUTHENTICATED: &str = r#"{"error":{"code":401,"message":"Request is missing required authentication credential.","errors":[{"message":"Login Required.","domain":"global","reason":"required","location":"Authorization","locationType":"header"}],"status":"UNAUTHENTICATED"}}"#;

    #[test]
    fn the_documented_envelope_is_read() {
        let error = ApiError::from_body(401, UNAUTHENTICATED);
        assert!(error.is_unauthenticated() && !error.is_retryable());
        assert_eq!(error.reason, "required");
        assert!(matches!(
            error.into_studio(),
            StudioError::Authentication(_)
        ));
    }

    #[test]
    fn other_bodies_are_shown_raw() {
        assert_eq!(
            ApiError::from_body(502, "<html>Bad Gateway</html>").message,
            "HTTP 502: <html>Bad Gateway</html>"
        );
        assert_eq!(ApiError::from_body(503, "").message, "HTTP 503");
        assert_eq!(
            ApiError::from_body(400, r#"{"error":{"code":4"#).message,
            r#"HTTP 400: {"error":{"code":4"#
        );
    }

    #[test]
    fn only_transport_level_failures_are_sent_again() {
        let error = |status, reason: &str| ApiError {
            status,
            reason: reason.into(),
            message: String::new(),
        };
        for retry in [
            error(403, "rateLimitExceeded"),
            error(429, ""),
            error(503, "backendError"),
        ] {
            assert!(retry.is_retryable(), "{retry:?}");
        }
        for stop in [
            error(400, "invalidQuery"),
            error(400, "jobBackendError"),
            error(400, "jobRateLimitExceeded"),
            error(403, "quotaExceeded"),
            error(409, "duplicate"),
        ] {
            assert!(!stop.is_retryable(), "{stop:?}");
        }
    }

    #[test]
    fn positions_are_read_from_the_message() {
        assert_eq!(
            error_position("Syntax error: Unexpected identifier \"a[1]\" at [3:8]"),
            Some(SqlPosition { line: 3, column: 8 })
        );
        assert_eq!(error_position("Table not found at [x:8] or [0:1]"), None);
        assert_eq!(error_position("no position"), None);
        assert_eq!(error_position("cut off at [3:"), None);
    }

    #[test]
    fn backoff_grows_and_stays_bounded() {
        assert_eq!(backoff(1, 1.0), Duration::from_millis(500));
        assert_eq!(backoff(1, 0.0), Duration::from_millis(250));
        assert_eq!(backoff(2, 1.0), Duration::from_millis(1000));
        assert!(backoff(u32::MAX, 1.0) <= Duration::from_secs(16));
    }
}
