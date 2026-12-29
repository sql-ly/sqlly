//! The rule that a connection takes data changes only through an approved
//! change request, for the write paths that never pass the driver's statement
//! policy (bulk copies, vendor restore tools, DACPAC deployments).

use sqlly_core::{ConnectionProfile, DisplayMessage, StudioError, StudioResult};

/// Why a direct write is refused on `profile`, when it needs approved requests.
pub(crate) fn direct_write_refusal(profile: &ConnectionProfile) -> Option<DisplayMessage> {
    profile.require_approved_changes.then(|| {
        DisplayMessage::new(
            "services.errors.approved_changes_only",
            "this connection only accepts data changes through an approved change request",
        )
    })
}

pub(crate) fn ensure_direct_writes(profile: &ConnectionProfile) -> StudioResult<()> {
    match direct_write_refusal(profile) {
        Some(message) => Err(StudioError::PermissionDeniedMessage(message)),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_core::{SecretProvider, SecretRef};

    fn profile() -> ConnectionProfile {
        ConnectionProfile::sql_login(
            "p",
            "127.0.0.1",
            "sa",
            SecretRef {
                provider: SecretProvider::InMemory,
                key: "pw".into(),
            },
        )
    }

    #[test]
    fn only_the_approved_request_rule_refuses_here() {
        let mut p = profile();
        assert!(ensure_direct_writes(&p).is_ok());
        p.require_approved_changes = true;
        let error = ensure_direct_writes(&p).unwrap_err();
        assert!(
            matches!(error, StudioError::PermissionDeniedMessage(_)),
            "{error:?}"
        );
        assert!(error.to_string().contains("approved change request"));
    }

    #[test]
    fn row_editing_names_the_approved_request_rule() {
        let mut p = profile();
        p.require_approved_changes = true;
        let message = crate::row_editing::policy_block_message(&p).expect("blocked");
        assert_eq!(
            message.key(),
            Some("services.row_editing.policy.approved_changes")
        );
    }

    // Refused before anything is dialled, so no server is needed.
    #[tokio::test]
    async fn a_bulk_copy_into_the_connection_is_refused() {
        let mut p = profile();
        p.require_approved_changes = true;
        let error = crate::transfer::sink::open_sink(&p)
            .await
            .err()
            .expect("refused");
        assert!(error.to_string().contains("approved change request"));
    }
}
