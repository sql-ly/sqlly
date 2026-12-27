//! What can go wrong, in terms a person can act on.

use std::fmt;

use crate::say;
use crate::text::Text;

pub type Result<T> = std::result::Result<T, SsrsError>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SsrsError {
    Invalid(Text),
    /// It is no longer what the plan was made for.
    Changed(Text),
    Connection(String),
    Unauthorized(Text),
    Forbidden(Text),
    /// Refused before anything was sent, until the user says yes.
    InsecureAuth {
        scheme: &'static str,
    },
    NotFound {
        path: String,
    },
    AlreadyExists {
        path: String,
    },
    /// A SOAP fault or REST error, with the server's own code and words.
    Server {
        code: String,
        message: String,
    },
    Protocol(String),
    Unsupported(Text),
    Io(String),
    Cancelled,
    /// The item was written and a later step of the same change was not.
    HalfWritten(Box<SsrsError>),
}

impl SsrsError {
    pub fn is_not_found(&self) -> bool {
        matches!(self, Self::NotFound { .. })
    }

    /// Errors that will repeat for every item, so there is no point going on
    /// with this server.
    pub fn is_fatal_for_server(&self) -> bool {
        if let Self::HalfWritten(error) = self {
            return error.is_fatal_for_server();
        }
        matches!(
            self,
            Self::Connection(_)
                | Self::Unauthorized(_)
                | Self::InsecureAuth { .. }
                | Self::Cancelled
        )
    }

    /// The server, or this program before asking it, said no. After any other
    /// error on a write nobody knows whether the server did it.
    pub fn is_refusal(&self) -> bool {
        match self {
            Self::Server { code, .. } => !code.is_empty(),
            Self::Invalid(_)
            | Self::Changed(_)
            | Self::Unauthorized(_)
            | Self::Forbidden(_)
            | Self::InsecureAuth { .. }
            | Self::NotFound { .. }
            | Self::AlreadyExists { .. }
            | Self::Unsupported(_) => true,
            Self::Connection(_)
            | Self::Protocol(_)
            | Self::Io(_)
            | Self::Cancelled
            | Self::HalfWritten(_) => false,
        }
    }

    pub fn text(&self) -> Text {
        match self {
            Self::Invalid(text) | Self::Changed(text) | Self::Unsupported(text) => text.clone(),
            Self::Connection(detail) => say!(
                "errors.connection",
                "could not reach the report server: {detail}",
                detail = detail
            ),
            Self::Unauthorized(detail) => say!(
                "errors.unauthorized",
                "the report server refused the sign-in: {detail}",
                detail = detail.clone()
            ),
            Self::Forbidden(detail) => say!(
                "errors.forbidden",
                "not allowed: {detail}",
                detail = detail.clone()
            ),
            Self::InsecureAuth { scheme } => say!(
                "errors.insecure_auth",
                "{scheme} sign-in over plain http:// lets anyone on the network path read or relay it. Use https://, or allow it for this server",
                scheme = *scheme
            ),
            Self::NotFound { path } => {
                say!("errors.not_found", "{path} was not found", path = path)
            }
            Self::AlreadyExists { path } => {
                say!(
                    "errors.already_exists",
                    "{path} already exists",
                    path = path
                )
            }
            Self::Protocol(detail) => say!(
                "errors.protocol",
                "unexpected answer from the report server: {detail}",
                detail = detail
            ),
            Self::Server { message, .. } => message.into(),
            Self::Io(detail) => detail.into(),
            Self::Cancelled => say!("errors.cancelled", "cancelled"),
            Self::HalfWritten(error) => error.text(),
        }
    }
}

impl fmt::Display for SsrsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.text().fmt(f)
    }
}

impl std::error::Error for SsrsError {}

impl From<std::io::Error> for SsrsError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error.to_string())
    }
}
