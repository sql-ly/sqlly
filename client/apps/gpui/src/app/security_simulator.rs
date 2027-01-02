use super::*;
use crate::security_simulator::{SecuritySimulatorEvent, SecuritySimulatorView};
use crate::tool_dialog::ToolDialogContext;

/// What a simulator reads: the saved connection, and the server, login, database and tunnel it had
/// when the simulator was opened. Editing the connection does not change an open simulator.
fn simulator_scope(profile: &ConnectionProfile) -> (uuid::Uuid, String) {
    (profile.id.0, profile.session_identity())
}

impl AppView {
    pub(super) fn handle_security_simulator(
        &mut self,
        _action: &SecuritySimulator,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_security_simulator_tab(self.active_profile.clone(), None, window, cx);
    }

    pub(super) fn handle_explain_query_access(
        &mut self,
        _action: &ExplainQueryAccess,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let selected_or_full_sql = self.active_tab().and_then(|tab| {
            if tab.ddl_view.is_some()
                || tab.security_simulator.is_some()
                || tab.is_notebook()
                || tab.snapshot_only
            {
                return None;
            }
            let ed = tab.editor.read(cx);
            ed.selected_text()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| {
                    let full = ed.text().to_string();
                    (!full.trim().is_empty()).then_some(full)
                })
        });
        self.open_security_simulator_tab(
            self.active_profile.clone(),
            selected_or_full_sql,
            window,
            cx,
        );
    }

    pub(super) fn open_security_simulator_tab(
        &mut self,
        profile_override: Option<ConnectionProfile>,
        initial_sql: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let profile = profile_override.or_else(|| self.active_profile.clone());

        // Reuse an open simulator only on the same server and database: it keeps reading those.
        let scope = profile.as_ref().map(simulator_scope);
        if let Some(existing_idx) = self.tabs.iter().position(|t| {
            t.security_simulator
                .as_ref()
                .is_some_and(|sim| sim.read(cx).profile().map(simulator_scope) == scope)
        }) {
            self.active_tab = existing_idx;
            if let Some(sql) = initial_sql
                && let Some(sim) = self.tabs[existing_idx].security_simulator.clone()
            {
                sim.update(cx, |v, cx| v.open_query_in_inspector(sql, window, cx));
            }
            self.retarget_same_buffer_view(cx);
            self.sync_toolbar_to_active_tab();
            cx.notify();
            return;
        }

        let (tool_ctx, production_locked, title, conn_target) = match &profile {
            Some(p) => {
                let services = self.services_for_profile(p);
                let prod_locked = self.production_writes_locked(p);
                let target_label = match p.database.as_deref().filter(|d| !d.trim().is_empty()) {
                    Some(db) => format!("{}/{}", p.name, db),
                    None => p.name.clone(),
                };
                let tab_title = crate::localization::format(
                    "security_simulator.tab_title_scoped",
                    &[("target", &target_label)],
                );
                let ct = crate::tabs::TabConnectionTarget {
                    profile_id: p.id.0,
                    database: p.database.clone().filter(|d| !d.is_empty()),
                };
                (
                    Some(ToolDialogContext::new(p.clone(), services)),
                    prod_locked,
                    tab_title,
                    Some(ct),
                )
            }
            None => (
                None,
                false,
                crate::localization::text("security_simulator.tab_title"),
                None,
            ),
        };

        let view = cx.new(|cx| {
            SecuritySimulatorView::new(tool_ctx, production_locked, initial_sql, window, cx)
        });
        cx.subscribe(&view, Self::handle_security_simulator_event)
            .detach();

        let editor = cx.new(SqlEditor::new);
        let results = cx.new(ResultsView::new);
        self.tab_counter += 1;
        let mut tab = QueryTab::new(format!("tab-{}", self.tab_counter), title, editor, results);
        tab.auto_named = false;
        tab.connection_target = conn_target;
        tab.security_simulator = Some(view);
        self.tabs.push(tab);
        self.active_tab = self.tabs.len() - 1;
        self.retarget_same_buffer_view(cx);
        self.sync_toolbar_to_active_tab();
        cx.notify();
    }

    pub(super) fn handle_security_simulator_event(
        &mut self,
        view: Entity<SecuritySimulatorView>,
        event: &SecuritySimulatorEvent,
        cx: &mut Context<Self>,
    ) {
        match event {
            SecuritySimulatorEvent::OpenSqlInNewTab(sql) => {
                // The window can be on another connection by now.
                if let Some(profile) = view.read(cx).profile().cloned() {
                    let title = crate::localization::text("security_simulator.tab_title");
                    self.open_page_script(&profile, &title, sql, cx);
                } else {
                    self.new_tab(cx, Some(sql.clone()));
                    cx.notify();
                }
            }
        }
    }
}
