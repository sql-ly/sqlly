//! Server errors and sign-in failures as text a person can act on.

use sqlly_core::{DisplayMessage, StudioError};
use tokio_postgres::error::{DbError, ErrorPosition};

/// `query_canceled`.
pub const CANCELLED: &str = "57014";

/// An `ErrorResponse` from the server.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServerError {
    pub severity: String,
    pub code: String,
    pub message: String,
    pub detail: Option<String>,
    pub hint: Option<String>,
    /// 1-based, in characters of the statement that was sent.
    pub position: Option<u32>,
}

impl From<&DbError> for ServerError {
    fn from(error: &DbError) -> Self {
        Self {
            severity: error.severity().to_string(),
            code: error.code().code().to_string(),
            message: error.message().to_string(),
            detail: error.detail().map(str::to_string),
            hint: error.hint().map(str::to_string),
            position: match error.position() {
                Some(ErrorPosition::Original(position)) => Some(*position),
                _ => None,
            },
        }
    }
}

impl ServerError {
    /// The server's words, then its detail and hint. `position` is where the
    /// error sits in the user's text; the editor reads the `POSITION:` line
    /// and underlines the place.
    pub fn render(&self, position: Option<usize>) -> String {
        let mut text = format!("{}: {}", self.severity, self.message.trim_end());
        if !self.code.is_empty() {
            text.push_str(&format!(" (SQLSTATE {})", self.code));
        }
        let detail = self.detail.as_deref().map(str::trim).unwrap_or_default();
        if !detail.is_empty() {
            text.push_str(&format!("\nDETAIL: {detail}"));
        }
        let hint = self.hint.as_deref().map(str::trim).unwrap_or_default();
        if !hint.is_empty() {
            text.push_str(&format!("\nHINT: {hint}"));
        }
        // The server names a view that does not exist on Serverless.
        if self.message.contains("stl_load_errors") {
            text.push_str(
                "\nSQLly: SELECT * FROM sys_load_error_detail ORDER BY start_time DESC works on provisioned clusters and on Serverless.",
            );
        }
        if let Some(position) = position {
            text.push_str(&format!("\nPOSITION: {position}"));
        }
        text
    }
}

/// Redshift answers some users with authentication requests that
/// PostgreSQL does not have, and the protocol library can only report their
/// number. Say what the number means and what works instead.
pub fn explain_sign_in(error: StudioError) -> StudioError {
    let text = error.to_string();
    let asked = |code: &str| text.contains(&format!("unknown authentication tag `{code}`"));
    if asked("13") {
        return StudioError::AuthenticationMessage(DisplayMessage::new(
            "services.redshift.sign_in.sha256",
            "Authentication failed: this database user has a SHA-256 password, and SQLly cannot sign in with that method yet. Sign in with AWS IAM, or ask an administrator to set the password again with an MD5 hash.",
        ));
    }
    if asked("14") {
        return StudioError::AuthenticationMessage(DisplayMessage::new(
            "services.redshift.sign_in.identity_provider",
            "Authentication failed: the server asked for an identity provider token, and SQLly cannot sign in with that method yet. Sign in with AWS IAM or with a database password.",
        ));
    }
    error
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detail_hint_and_position_are_kept() {
        let error = ServerError {
            severity: "ERROR".into(),
            code: "42703".into(),
            message: "column \"x\" does not exist in t".into(),
            detail: Some(" error: 8001\n code: 8001 ".into()),
            hint: Some(String::new()),
            position: Some(8),
        };
        assert_eq!(
            error.render(Some(20)),
            "ERROR: column \"x\" does not exist in t (SQLSTATE 42703)\nDETAIL: error: 8001\n code: 8001\nPOSITION: 20"
        );
    }

    #[test]
    fn a_failed_load_points_at_the_view_both_deployments_have() {
        let error = ServerError {
            severity: "ERROR".into(),
            message:
                "Load into table 't' failed. Check 'stl_load_errors' system table for details."
                    .into(),
            ..Default::default()
        };
        assert!(error.render(None).contains("sys_load_error_detail"));
    }

    #[test]
    fn unsupported_sign_in_methods_are_named() {
        let key = |text: &str| match explain_sign_in(StudioError::Authentication(text.into())) {
            StudioError::AuthenticationMessage(message) => message.key().map(str::to_string),
            _ => None,
        };
        assert_eq!(
            key("error: unknown authentication tag `13`").as_deref(),
            Some("services.redshift.sign_in.sha256")
        );
        assert_eq!(
            key("error: unknown authentication tag `14`").as_deref(),
            Some("services.redshift.sign_in.identity_provider")
        );
        assert_eq!(key("password authentication failed for user \"a\""), None);
    }
}
