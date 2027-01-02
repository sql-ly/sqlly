//! Sending a finished result somewhere: Slack, Teams, email or a webhook.
//! These types are the contract every sender uses; the `jobs` stream owns
//! the transports.

pub mod desktop;
mod email;
mod layout;
pub mod secret;
mod slack;
mod smtp;
mod teams;
pub mod webhook;

use std::time::Duration;

use serde::{Deserialize, Serialize};

/// Where to send. Secrets (webhook URLs, SMTP passwords) are never in here:
/// `secret` names an entry in the OS credential store.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Channel {
    Slack { secret: String },
    Teams { secret: String },
    Webhook { secret: String },
    Email { secret: String, to: Vec<String> },
}

impl Channel {
    pub fn secret_name(&self) -> &str {
        match self {
            Channel::Slack { secret }
            | Channel::Teams { secret }
            | Channel::Webhook { secret }
            | Channel::Email { secret, .. } => secret,
        }
    }

    pub fn kind(&self) -> &'static str {
        match self {
            Channel::Slack { .. } => "slack",
            Channel::Teams { .. } => "teams",
            Channel::Webhook { .. } => "webhook",
            Channel::Email { .. } => "email",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Attachment {
    pub file_name: String,
    pub media_type: String,
    pub bytes: Vec<u8>,
}

/// What to send. The caller has already masked every value in it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Message {
    pub title: String,
    pub markdown: String,
    pub link: Option<String>,
    pub attachments: Vec<Attachment>,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum DeliveryError {
    #[error("the channel's secret is not in the credential store")]
    MissingSecret,
    /// The other side answered no; trying again gives the same answer.
    #[error("refused: {0}")]
    Refused(String),
    /// Nothing left this computer, so sending again cannot make a double.
    #[error("not sent: {0}")]
    NotSent(String),
    /// It may or may not have arrived. Do not send again without saying so.
    #[error("outcome unknown: {0}")]
    Unknown(String),
}

/// A failed attempt, and the wait after which it is safe and useful to try
/// again. Only set when nothing was accepted by the other side.
#[derive(Debug)]
pub(crate) struct Failed {
    pub error: DeliveryError,
    pub again_after: Option<Duration>,
}

impl From<DeliveryError> for Failed {
    fn from(error: DeliveryError) -> Self {
        Self {
            error,
            again_after: None,
        }
    }
}

const ATTEMPTS: u32 = 3;

/// Send `message` once. Tries again by itself only while nothing was sent, so
/// one call never makes two messages. After [`DeliveryError::Unknown`] the
/// caller says that a second message may be a repeat.
pub async fn deliver(channel: &Channel, message: &Message) -> Result<(), DeliveryError> {
    let secret = secret::find(channel.secret_name()).await?;
    let mut attempt = 1;
    loop {
        let result = match channel {
            Channel::Slack { .. } => slack::send(&secret, message).await,
            Channel::Teams { .. } => teams::send(&secret, message).await,
            Channel::Webhook { .. } => webhook::send(&secret, message).await,
            Channel::Email { to, .. } => email::send(&secret, to, message).await,
        };
        match result {
            Ok(()) => return Ok(()),
            Err(Failed {
                again_after: Some(wait),
                ..
            }) if attempt < ATTEMPTS => {
                attempt += 1;
                tokio::time::sleep(wait).await;
            }
            Err(failed) => return Err(failed.error),
        }
    }
}
