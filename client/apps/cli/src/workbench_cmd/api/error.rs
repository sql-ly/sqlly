//! What went wrong, in the envelope every SQLly command uses.

use axum::Json;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::Value;
use sqlly_services::mcp::rate_limit::parse_retry_after_ms;

use crate::agent::{Envelope, ErrorBody};

#[derive(Debug)]
pub struct ApiError {
    pub status: StatusCode,
    pub code: &'static str,
    pub message: String,
    retry_after_seconds: Option<u64>,
}

impl ApiError {
    pub fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
            retry_after_seconds: None,
        }
    }

    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "bad_request", message)
    }

    pub fn unknown_query() -> Self {
        Self::new(
            StatusCode::NOT_FOUND,
            "unknown_query",
            "No query with this id is running or kept.",
        )
    }

    /// Sorts the text of a refused or failed read.
    pub fn from_host(message: String) -> Self {
        if let Some(wait) = parse_retry_after_ms(&message) {
            let seconds = wait.div_ceil(1000).max(1);
            let mut error = Self::new(
                StatusCode::TOO_MANY_REQUESTS,
                "rate_limited",
                format!("Too many requests. Try again in {seconds} s."),
            );
            error.retry_after_seconds = Some(seconds);
            return error;
        }
        if let Some(reason) = message.strip_prefix("refused:") {
            return Self::new(StatusCode::FORBIDDEN, "refused", reason.trim());
        }
        if message.starts_with("unknown connection") {
            return Self::new(
                StatusCode::NOT_FOUND,
                "unknown_connection",
                "No saved connection has this name or id, or several share the name.",
            );
        }
        if message.starts_with("connect to a database first") {
            return Self::new(
                StatusCode::BAD_REQUEST,
                "database_required",
                "This connection does not name a database. Pass `database`.",
            );
        }
        if message.starts_with("Request cancelled") {
            return Self::cancelled();
        }
        Self::new(StatusCode::UNPROCESSABLE_ENTITY, "failed", message)
    }

    pub fn cancelled() -> Self {
        Self::new(
            StatusCode::CONFLICT,
            "cancelled",
            "The query was cancelled.",
        )
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = Envelope::<Value> {
            ok: false,
            data: None,
            error: Some(ErrorBody {
                code: self.code,
                message: self.message,
                hint: None,
            }),
        };
        let mut response = (self.status, Json(body)).into_response();
        let headers = response.headers_mut();
        if let Some(seconds) = self.retry_after_seconds {
            headers.insert(header::RETRY_AFTER, HeaderValue::from(seconds));
        }
        if self.status == StatusCode::UNAUTHORIZED {
            headers.insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
        }
        response
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refusals_waits_and_failures_are_told_apart() {
        for (message, status, code) in [
            (
                "refused: marked Production",
                StatusCode::FORBIDDEN,
                "refused",
            ),
            (
                "rate_limited: retry_after_ms=1500 class=query",
                StatusCode::TOO_MANY_REQUESTS,
                "rate_limited",
            ),
            (
                "unknown connection; call list_connections",
                StatusCode::NOT_FOUND,
                "unknown_connection",
            ),
            (
                "syntax error at or near \"FORM\"",
                StatusCode::UNPROCESSABLE_ENTITY,
                "failed",
            ),
        ] {
            let error = ApiError::from_host(message.to_string());
            assert_eq!((error.status, error.code), (status, code), "{message}");
        }
        let wait = ApiError::from_host("rate_limited: retry_after_ms=1500 class=query".into());
        assert_eq!(wait.into_response().headers()[header::RETRY_AFTER], "2");
    }
}
