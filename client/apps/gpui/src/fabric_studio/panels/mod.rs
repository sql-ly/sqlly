//! Fabric Studio sections that each live in one file: their state, their
//! loading and their drawing. This file only routes to them.

pub(super) mod agents;
mod alert_samples;
pub(super) mod capacity;
pub(super) mod devops;
pub(super) mod discover;
pub(super) mod governance;
pub(super) mod models;
pub(super) mod monitor;
pub(super) mod onelake_ops;
pub(super) mod schema;

use std::collections::HashMap;

use super::*;

/// Rows and column names a [`FabricStudioEvent::RunPanelQuery`] returned.
pub type PanelQueryResult = Result<crate::tool_dialog::ToolQuerySet, String>;

pub(super) struct Panels {
    pub(super) discover: discover::PanelState,
    pub(super) schema: schema::PanelState,
    pub(super) monitor: monitor::PanelState,
    pub(super) capacity: capacity::PanelState,
    pub(super) onelake_ops: onelake_ops::PanelState,
    pub(super) devops: devops::PanelState,
    pub(super) governance: governance::PanelState,
    pub(super) agents: agents::PanelState,
    pub(super) models: models::PanelState,
    progress: HashMap<Section, (usize, usize)>,
}

impl Panels {
    pub(super) fn new(window: &mut Window, cx: &mut Context<FabricStudioView>) -> Self {
        Self {
            discover: discover::PanelState::new(window, cx),
            schema: schema::PanelState::new(window, cx),
            monitor: monitor::PanelState::new(window, cx),
            capacity: capacity::PanelState::new(window, cx),
            onelake_ops: onelake_ops::PanelState::new(window, cx),
            devops: devops::PanelState::new(window, cx),
            governance: governance::PanelState::new(window, cx),
            agents: agents::PanelState::new(window, cx),
            models: models::PanelState::new(window, cx),
            progress: HashMap::new(),
        }
    }

    /// Drops loaded data after a new load, sample or account, so nothing
    /// crosses accounts.
    pub(super) fn reset(&mut self) {
        self.discover.reset();
        self.schema.reset();
        self.monitor.reset();
        self.capacity.reset();
        self.onelake_ops.reset();
        self.devops.reset();
        self.governance.reset();
        self.agents.reset();
        self.models.reset();
        self.progress.clear();
    }

    pub(super) fn set_progress(&mut self, section: Section, progress: Option<(usize, usize)>) {
        match progress {
            Some(p) => self.progress.insert(section, p),
            None => self.progress.remove(&section),
        };
    }

    /// `(done, total)` of the section's running sweep.
    #[allow(dead_code)]
    pub(super) fn progress(&self, section: Section) -> Option<(usize, usize)> {
        self.progress.get(&section).copied()
    }
}

pub(super) fn icon(section: Section) -> AppIcon {
    match section {
        Section::Discover => discover::ICON,
        Section::Schema => schema::ICON,
        Section::Monitor => monitor::ICON,
        Section::Capacity => capacity::ICON,
        Section::OneLake => onelake_ops::ICON,
        Section::DevOps => devops::ICON,
        Section::Governance => governance::ICON,
        Section::Agents => agents::ICON,
        Section::Models => models::ICON,
        _ => AppIcon::Inspect,
    }
}

impl FabricStudioView {
    pub(super) fn render_panel(
        &mut self,
        section: Section,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        match section {
            Section::Discover => self.render_discover(window, cx),
            Section::Schema => self.render_schema(window, cx),
            Section::Monitor => self.render_monitor(window, cx),
            Section::Capacity => self.render_capacity(window, cx),
            Section::OneLake => self.render_onelake_ops(window, cx),
            Section::DevOps => self.render_devops(window, cx),
            Section::Governance => self.render_governance(window, cx),
            Section::Agents => self.render_agents(window, cx),
            Section::Models => self.render_models(window, cx),
            _ => div().into_any_element(),
        }
    }

    pub(super) fn reload_panel(&mut self, section: Section, cx: &mut Context<Self>) {
        match section {
            Section::Discover => self.reload_discover(cx),
            Section::Schema => self.reload_schema(cx),
            Section::Monitor => self.reload_monitor(cx),
            Section::Capacity => self.reload_capacity(cx),
            Section::OneLake => self.reload_onelake_ops(cx),
            Section::DevOps => self.reload_devops(cx),
            Section::Governance => self.reload_governance(cx),
            Section::Agents => self.reload_agents(cx),
            Section::Models => self.reload_models(cx),
            _ => {}
        }
    }

    /// The answer to a [`FabricStudioEvent::RunPanelQuery`]. An answer from
    /// before a new load or account is dropped.
    pub fn apply_panel_query(
        &mut self,
        section: Section,
        request: u64,
        generation: u64,
        result: PanelQueryResult,
        cx: &mut Context<Self>,
    ) {
        if generation != self.generation {
            return;
        }
        match section {
            Section::Discover => self.apply_discover_query(request, result, cx),
            Section::Schema => self.apply_schema_query(request, result, cx),
            Section::Monitor => self.apply_monitor_query(request, result, cx),
            Section::Capacity => self.apply_capacity_query(request, result, cx),
            Section::OneLake => self.apply_onelake_ops_query(request, result, cx),
            Section::DevOps => self.apply_devops_query(request, result, cx),
            Section::Governance => self.apply_governance_query(request, result, cx),
            Section::Agents => self.apply_agents_query(request, result, cx),
            Section::Models => self.apply_models_query(request, result, cx),
            _ => {}
        }
        cx.notify();
    }
}
