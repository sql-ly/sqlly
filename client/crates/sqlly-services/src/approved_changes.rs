//! The rules that a connection allows SELECT only, or takes data changes only
//! through an approved change request, for the write paths that never pass the
//! driver's statement policy (bulk copies, vendor restore tools, DACPAC
//! deployments).

use sqlly_core::{ConnectionProfile, DisplayMessage, StudioError, StudioResult};

/// Why a direct write is refused on `profile`, if it is.
pub(crate) fn direct_write_refusal(profile: &ConnectionProfile) -> Option<DisplayMessage> {
    if profile.block_all_but_select || profile.enforce_read_only {
        return Some(DisplayMessage::new(
            "services.row_editing.policy.select_only",
            "this connection allows SELECT statements only",
        ));
    }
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
    fn the_approved_request_rule_refuses_here() {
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

    #[tokio::test]
    async fn a_select_only_connection_takes_no_direct_writes() {
        for set in [
            (|p| p.block_all_but_select = true) as fn(&mut ConnectionProfile),
            // Handed out by a team server with a read-only grant.
            |p| p.enforce_read_only = true,
        ] {
            let mut p = profile();
            set(&mut p);
            let copy = crate::transfer::sink::open_sink(&p).await.err();
            for error in [
                ensure_direct_writes(&p).unwrap_err(),
                copy.expect("refused"),
            ] {
                assert!(
                    matches!(error, StudioError::PermissionDeniedMessage(_)),
                    "{error:?}"
                );
                assert!(error.to_string().contains("SELECT statements only"));
            }
        }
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
