//! Model requests in the audit trail, next to exports: text that leaves this
//! computer. What it said stays in the session's list on the Privacy page.

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use sqlly_ai::outbound::{Feature, ModelSend, on_model_send};

use crate::audit_trail::{AuditAction, AuditEntry};

/// Autocomplete asks on every pause in typing. One entry stands for this long.
const AUTOMATIC_EVERY: Duration = Duration::from_secs(60 * 60);

type Last = HashMap<(Feature, String, bool), Instant>;

/// Write model requests to the audit trail from now on. Called once by each
/// program at its start.
pub fn keep_model_sends() {
    let last = Mutex::new(Last::new());
    on_model_send(move |send| {
        let entry = {
            let mut last = last.lock().unwrap_or_else(PoisonError::into_inner);
            entry_for(&send, &mut last, Instant::now())
        };
        let Some(entry) = entry else { return };
        if let Err(error) = crate::audit_trail::record(entry) {
            tracing::warn!(%error, "an AI request is missing in the audit trail");
        }
    });
}

/// `None` for a request to this computer, and for an automatic one that an
/// earlier entry stands for.
fn entry_for(send: &ModelSend, last: &mut Last, now: Instant) -> Option<AuditEntry> {
    if !send.elsewhere {
        return None;
    }
    let sent = send.held_back.is_none();
    if send.feature.is_automatic() {
        let key = (send.feature, send.host.clone(), sent);
        if last
            .get(&key)
            .is_some_and(|at| now.duration_since(*at) < AUTOMATIC_EVERY)
        {
            return None;
        }
        last.insert(key, now);
    }
    let mut subject = format!("{} request to {}", send.feature.id(), send.host);
    if let Some(model) = &send.model {
        subject.push_str(&format!(", model {model}"));
    }
    if let Some(bytes) = send.bytes {
        subject.push_str(&format!(", {bytes} bytes"));
    }
    if send.feature.is_automatic() {
        subject.push_str(", first in an hour");
    }
    let action = if sent {
        AuditAction::Export
    } else {
        AuditAction::Refusal
    };
    let entry = AuditEntry::new(action).subject(subject);
    Some(match &send.held_back {
        Some(why) => entry.reason(why.to_string()),
        None => entry,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_ai::outbound::NotSent;

    fn send(feature: Feature) -> ModelSend {
        ModelSend {
            feature,
            host: "model.test".into(),
            model: Some("m1".into()),
            bytes: Some(42),
            elsewhere: true,
            held_back: None,
        }
    }

    #[test]
    fn what_leaves_is_written_and_typing_does_not_fill_the_log() {
        let mut last = Last::new();
        let start = Instant::now();
        let chat = send(Feature::AiChat);
        for _ in 0..2 {
            let entry = entry_for(&chat, &mut last, start).unwrap();
            assert_eq!(entry.action, AuditAction::Export);
            assert_eq!(
                entry.subject.as_deref(),
                Some("ai_chat request to model.test, model m1, 42 bytes")
            );
        }

        let typing = send(Feature::AiAutocomplete);
        assert!(entry_for(&typing, &mut last, start).is_some());
        assert!(entry_for(&typing, &mut last, start).is_none());
        assert!(entry_for(&typing, &mut last, start + AUTOMATIC_EVERY).is_some());

        let held = ModelSend {
            held_back: Some(NotSent::Declined),
            ..chat.clone()
        };
        let entry = entry_for(&held, &mut last, start).unwrap();
        assert_eq!(entry.action, AuditAction::Refusal);
        assert_eq!(entry.reason, Some(NotSent::Declined.to_string()));

        let here = ModelSend {
            elsewhere: false,
            ..chat
        };
        assert!(entry_for(&here, &mut last, start).is_none());
    }
}
