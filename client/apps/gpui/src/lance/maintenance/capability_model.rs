//! What a connection allows the Maintenance panel to offer. A server-managed
//! capability hides the local action and explains where it runs instead; an
//! unsupported one says why. Write permission is checked separately, so a
//! permission-gated capability here only means "needs the write opt-in".

use sqlly_lance::CapabilityState;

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
    /// Index create/drop and compaction need an embedded LanceDB catalog.
    pub catalog_actions: bool,
    pub index_maintenance: Availability,
    pub version_cleanup: Availability,
}

impl MaintenanceSupport {
    /// Before the probe answers, nothing is hidden; the backend still
    /// refuses anything the connection cannot do.
    pub fn assumed(catalog_actions: bool) -> Self {
        Self {
            catalog_actions,
            index_maintenance: Availability::supported(),
            version_cleanup: Availability::supported(),
        }
    }

    /// Compaction and index refresh are one server-side job on managed
    /// deployments, so a server-managed index capability hides both.
    pub fn table_maintenance_is_local(&self) -> bool {
        !self.index_maintenance.server_managed()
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
}
