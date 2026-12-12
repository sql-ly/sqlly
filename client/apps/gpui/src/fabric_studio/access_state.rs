//! Access and connections section state, kept free of GPUI so it is tested
//! directly. Holds typed data only; words are chosen at render time.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use sqlly_fabric::ResourceKey;
use sqlly_fabric::access::{AccessMatrix, AccessReport, AdminShares, access_matrix};
use sqlly_fabric::connections::{
    ConnectionUse, ConnectionsReport, UsageCoverage, connection_usage, usage_coverage,
};
use sqlly_fabric::definition::DecodedDefinition;

use super::state::{Load, StudioState};

/// The two halves of the section.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AccessView {
    #[default]
    Workspaces,
    Connections,
}

#[derive(Debug)]
pub struct AccessState {
    pub view: AccessView,
    /// The Admin APIs switch. Off until the user turns it on: the admin
    /// endpoints need a Fabric administrator.
    pub admin_apis: bool,
    pub report: AccessLoad,
    pub connections: ConnectionsLoad,
    /// Narrows the matrix to principals whose name, UPN, app ID or object
    /// ID contains this text.
    pub principal_filter: String,
    /// Bumped whenever the reports, the Admin APIs switch or the filter
    /// change, so the section's grids are rebuilt only then. Change the
    /// fields above through the methods below, which bump it.
    pub rev: u64,
}

pub type AccessLoad = Load<AccessReport>;
pub type ConnectionsLoad = Load<ConnectionsReport>;

impl Default for AccessState {
    fn default() -> Self {
        Self {
            view: AccessView::default(),
            admin_apis: false,
            report: Load::NotLoaded,
            connections: Load::NotLoaded,
            principal_filter: String::new(),
            rev: 0,
        }
    }
}

/// What the Admin APIs switch asks the view to do next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdminToggle {
    /// Nothing to fetch: the change was applied locally.
    Done,
    /// Read the live report again with the admin calls included.
    ReloadLive,
}

impl AccessState {
    /// Requests in flight when the state was set aside never report back.
    pub fn settle_loading(&mut self) {
        if self.report.is_loading() {
            self.report = Load::NotLoaded;
        }
        if self.connections.is_loading() {
            self.connections = Load::NotLoaded;
        }
        self.rev += 1;
    }

    /// Replaces both reports (a load started, finished or failed).
    pub fn set_reports(&mut self, report: AccessLoad, connections: ConnectionsLoad) {
        self.report = report;
        self.connections = connections;
        self.rev += 1;
    }

    pub fn set_filter(&mut self, filter: String) {
        if self.principal_filter != filter {
            self.principal_filter = filter;
            self.rev += 1;
        }
    }

    pub fn load_sample(&mut self, now: DateTime<Utc>) {
        self.report = Load::Ready(sqlly_fabric::sample_access::sample_access(
            now,
            self.admin_apis,
        ));
        self.connections = Load::Ready(sqlly_fabric::sample_access::sample_connections(now));
        self.rev += 1;
    }

    pub fn is_loading(&self) -> bool {
        self.report.is_loading() || self.connections.is_loading()
    }

    /// Turns the Admin APIs switch on or off. Off drops item shares at once;
    /// on re-reads the sample locally, or asks for a live reload when a live
    /// report is shown (nothing is fetched before the first Load).
    pub fn set_admin(&mut self, on: bool, sample: bool, _now: DateTime<Utc>) -> AdminToggle {
        self.admin_apis = on;
        self.rev += 1;
        match (&mut self.report, on) {
            (Load::Ready(report), false) => {
                report.shares = AdminShares::Off;
                AdminToggle::Done
            }
            (Load::Ready(report), true) if sample => {
                report.shares = sqlly_fabric::sample_access::sample_shares();
                AdminToggle::Done
            }
            (Load::Ready(_), true) => AdminToggle::ReloadLive,
            _ => AdminToggle::Done,
        }
    }

    pub fn matrix(&self) -> Option<AccessMatrix> {
        self.report
            .ready()
            .map(|r| access_matrix(r, &self.principal_filter))
    }
}

/// Definitions that finished loading, for "Used by".
pub fn loaded_definitions(
    definitions: &BTreeMap<ResourceKey, Load<std::sync::Arc<DecodedDefinition>>>,
) -> Vec<(ResourceKey, &DecodedDefinition)> {
    definitions
        .iter()
        .filter_map(|(k, d)| d.ready().map(|d| (k.clone(), d.as_ref())))
        .collect()
}

/// Which loaded definitions name each connection's ID, and how many
/// definitions were checked out of the readable items.
pub fn connection_uses(state: &StudioState) -> Option<(Vec<ConnectionUse>, UsageCoverage)> {
    let inv = state.inventory.ready()?;
    let connections = state.access.connections.ready()?.connections.ready()?;
    let defs = loaded_definitions(&state.definitions);
    Some((
        connection_usage(connections, &defs),
        usage_coverage(&inv.items, &defs),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use sqlly_fabric::access::{Fetched, MatrixCell};

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 10, 9, 0, 0).unwrap()
    }

    #[test]
    fn sample_fills_access_and_connections_with_admin_off() {
        let mut st = StudioState::new();
        st.load_sample(now());
        let access = &st.access;
        assert!(!access.admin_apis);
        let report = access.report.ready().expect("access");
        assert_eq!(report.shares, AdminShares::Off);
        assert!(report.refused().count() >= 1);
        assert!(access.connections.ready().is_some());
        let (uses, coverage) = connection_uses(&st).expect("uses");
        assert_eq!(uses.len(), 1);
        assert!(coverage.checked > 0 && coverage.checked <= coverage.total);
    }

    /// The section's grids and "Used by" are rebuilt only when one of these
    /// revisions moves, so every change they depend on must move one.
    #[test]
    fn every_change_the_grids_are_built_from_moves_a_revision() {
        let mut st = StudioState::new();
        st.load_sample(now());
        let mut seen = (st.access.rev, st.defs_rev);
        let mut moved = |st: &StudioState, what: &str| {
            let now = (st.access.rev, st.defs_rev);
            assert_ne!(now, seen, "{what} must move a revision");
            seen = now;
        };
        st.access.set_filter("analysts".into());
        moved(&st, "the principal filter");
        st.access.set_admin(true, true, now());
        moved(&st, "the Admin APIs switch");
        st.access.set_reports(Load::Loading, Load::Loading);
        moved(&st, "a load starting");
        st.access.settle_loading();
        moved(&st, "a load set aside");
        let key = st.definitions.keys().next().cloned().expect("a definition");
        st.remove_definition(&key);
        moved(&st, "a definition forgotten");
        st.set_definition(key, Load::Loading);
        moved(&st, "a definition recorded");
        // Typing the same filter again changes nothing to rebuild.
        let before = st.access.rev;
        st.access.set_filter(st.access.principal_filter.clone());
        assert_eq!(st.access.rev, before);
    }

    #[test]
    fn admin_switch_reads_sample_shares_and_off_drops_them() {
        let mut st = StudioState::new();
        st.load_sample(now());
        assert_eq!(st.access.set_admin(true, true, now()), AdminToggle::Done);
        assert!(matches!(
            st.access.report.ready().unwrap().shares,
            AdminShares::Read { .. }
        ));
        assert_eq!(st.access.set_admin(false, true, now()), AdminToggle::Done);
        assert_eq!(st.access.report.ready().unwrap().shares, AdminShares::Off);
    }

    #[test]
    fn admin_switch_on_live_asks_for_a_reload_only_after_a_load() {
        let mut access = AccessState::default();
        assert_eq!(access.set_admin(true, false, now()), AdminToggle::Done);
        access.report = Load::Ready(sqlly_fabric::sample_access::sample_access(now(), false));
        assert_eq!(
            access.set_admin(true, false, now()),
            AdminToggle::ReloadLive
        );
    }

    #[test]
    fn principal_filter_narrows_the_matrix_and_refusals_stay_no_permission() {
        let mut st = StudioState::new();
        st.load_sample(now());
        let all = st.access.matrix().unwrap().rows.len();
        st.access.principal_filter = "analysts".into();
        let m = st.access.matrix().unwrap();
        assert_eq!(m.rows.len(), 1);
        assert!(m.rows.len() < all);
        let refused: Vec<usize> = st
            .access
            .report
            .ready()
            .unwrap()
            .workspaces
            .iter()
            .enumerate()
            .filter(|(_, w)| matches!(w.roles, Fetched::Failed(_)))
            .map(|(i, _)| i)
            .collect();
        for i in refused {
            assert_eq!(m.rows[0].cells[i], MatrixCell::NoPermission);
        }
    }

    #[test]
    fn a_mode_switch_drops_access_data() {
        let mut st = StudioState::new();
        st.load_sample(now());
        st.reset_for(super::super::state::Mode::Idle);
        assert!(matches!(st.access.report, Load::NotLoaded));
        assert!(matches!(st.access.connections, Load::NotLoaded));
    }
}
