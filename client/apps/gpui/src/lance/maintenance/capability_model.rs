//! What a connection allows the Maintenance panel to offer. A server-managed
//! capability hides the local action and explains where it runs instead; an
//! unsupported one says why. Write permission is checked separately, so a
//! permission-gated capability here only means "needs the write opt-in".

use sqlly_lance::CapabilityState;
use sqlly_lance::jobs::RemoteMaintenanceState;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Availability {
    pub state: CapabilityState,
    /// The engine's own reason, shown verbatim beside the localized label.
    pub reason: Option<String>,
}

impl Availability {
    pub fn new(state: CapabilityState, reason: Option<String>) -> Self {
        Self { state, reason }
    }

    pub fn supported() -> Self {
        Self::new(CapabilityState::Supported, None)
    }

    /// The local action can be offered. `PermissionDenied` still offers it:
    /// the form explains the read-only profile and refuses to preview.
    pub fn offers_local_action(&self) -> bool {
        matches!(
            self.state,
            CapabilityState::Supported | CapabilityState::PermissionDenied
        )
    }

    pub fn server_managed(&self) -> bool {
        self.state == CapabilityState::ServerManaged
    }

    /// The note shown instead of a hidden action, if any.
    pub fn notice(&self) -> Option<CapabilityNotice> {
        match self.state {
            CapabilityState::Supported | CapabilityState::PermissionDenied => None,
            CapabilityState::ServerManaged => Some(CapabilityNotice::ServerManaged),
            CapabilityState::Unsupported => Some(CapabilityNotice::Unsupported),
            CapabilityState::Unknown => Some(CapabilityNotice::Unknown),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapabilityNotice {
    ServerManaged,
    Unsupported,
    Unknown,
}

impl CapabilityNotice {
    pub fn key(self) -> &'static str {
        match self {
            Self::ServerManaged => "lance.maintenance.capability_server_managed",
            Self::Unsupported => "lance.maintenance.capability_unsupported",
            Self::Unknown => "lance.maintenance.capability_unknown",
        }
    }
}

/// The connection's maintenance support, loaded once with the schema.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaintenanceSupport {
    /// Index create/drop/optimize and compaction are available on local
    /// embedded LanceDB tables and standalone raw `.lance` datasets.
    pub catalog_actions: bool,
    pub index_maintenance: Availability,
    pub version_cleanup: Availability,
    /// Managed LanceDB Cloud / Enterprise connection where compaction and
    /// index builds run on the server.
    pub is_managed: bool,
    /// Engine-provided guidance for remote or server-managed maintenance.
    pub remote_guidance: Option<String>,
}

impl MaintenanceSupport {
    /// Before the probe answers, nothing is hidden; the backend still
    /// refuses anything the connection cannot do.
    pub fn assumed(catalog_actions: bool) -> Self {
        Self {
            catalog_actions,
            index_maintenance: Availability::supported(),
            version_cleanup: Availability::supported(),
            is_managed: false,
            remote_guidance: None,
        }
    }

    /// Compaction and index refresh are one server-side job on managed
    /// deployments, so a server-managed index capability hides both.
    pub fn table_maintenance_is_local(&self) -> bool {
        !self.index_maintenance.server_managed()
    }
}

/// Visual tone for the remote maintenance state banner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteStateTone {
    Info,
    Success,
    Warning,
}

/// Localized key and tone for a [`RemoteMaintenanceState`].
pub fn remote_state_tone(state: &RemoteMaintenanceState) -> RemoteStateTone {
    match state {
        RemoteMaintenanceState::ServerManaged => RemoteStateTone::Info,
        RemoteMaintenanceState::Healthy => RemoteStateTone::Success,
        RemoteMaintenanceState::IndexingInProgress { .. }
        | RemoteMaintenanceState::CompactionRecommended { .. }
        | RemoteMaintenanceState::Unavailable { .. } => RemoteStateTone::Warning,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_managed_hides_the_action_and_explains_it() {
        let managed = Availability::new(
            CapabilityState::ServerManaged,
            Some("the server cleans up".into()),
        );
        assert!(!managed.offers_local_action());
        assert!(managed.server_managed());
        assert_eq!(managed.notice(), Some(CapabilityNotice::ServerManaged));
    }

    #[test]
    fn permission_gated_actions_stay_visible_for_the_write_check() {
        let gated = Availability::new(CapabilityState::PermissionDenied, None);
        assert!(gated.offers_local_action());
        assert_eq!(gated.notice(), None);
        assert!(Availability::supported().offers_local_action());
    }

    #[test]
    fn unsupported_and_unknown_are_labelled_not_hidden_silently() {
        for (state, notice) in [
            (CapabilityState::Unsupported, CapabilityNotice::Unsupported),
            (CapabilityState::Unknown, CapabilityNotice::Unknown),
        ] {
            let availability = Availability::new(state, None);
            assert!(!availability.offers_local_action());
            assert_eq!(availability.notice(), Some(notice));
        }
    }

    #[test]
    fn server_managed_index_maintenance_hides_local_table_maintenance() {
        let mut support = MaintenanceSupport::assumed(true);
        assert!(support.table_maintenance_is_local());
        support.index_maintenance = Availability::new(CapabilityState::ServerManaged, None);
        assert!(!support.table_maintenance_is_local());
    }

    #[test]
    fn remote_state_tones_distinguish_healthy_managed_and_actionable() {
        assert_eq!(
            remote_state_tone(&RemoteMaintenanceState::ServerManaged),
            RemoteStateTone::Info
        );
        assert_eq!(
            remote_state_tone(&RemoteMaintenanceState::Healthy),
            RemoteStateTone::Success
        );
        assert_eq!(
            remote_state_tone(&RemoteMaintenanceState::IndexingInProgress { unindexed_rows: 42 }),
            RemoteStateTone::Warning
        );
        assert_eq!(
            remote_state_tone(&RemoteMaintenanceState::CompactionRecommended {
                num_fragments: 20,
                num_small_fragments: 15,
                num_deleted_rows: Some(100),
            }),
            RemoteStateTone::Warning
        );
        assert_eq!(
            remote_state_tone(&RemoteMaintenanceState::Unavailable {
                reason: "not exposed".into(),
            }),
            RemoteStateTone::Warning
        );
    }
}
