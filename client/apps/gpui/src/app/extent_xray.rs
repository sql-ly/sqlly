//! Wiring for the Extent X-ray tool tab: open it from a Kusto table's
//! explorer menu or from the command palette (for the table selected in
//! the explorer), one tab per table.

use super::*;
use crate::extent_xray::{ExtentXrayEvent, ExtentXrayView};

impl AppView {
    /// Command palette: X-ray the table selected in the explorer.
    pub(super) fn open_extent_xray_from_selection(&mut self, cx: &mut Context<Self>) {
        #[cfg(all(debug_assertions, not(test)))]
        if let Some((database, table)) = ExtentXrayView::demo_target() {
            let profile = self.active_profile.clone();
            self.open_extent_xray(profile, database, table, cx);
            return;
        }
        let context = self
            .sidebar
            .read(cx)
            .explorer_action_context_for_selection(cx);
        let target = context.and_then(|ctx| {
            let crate::schema_tree::NodeKind::Table { name, .. } = &ctx.kind else {
                return None;
            };
            let profile = ctx.profile.as_deref().cloned()?;
            ExtentXrayView::available_for(Some(&profile)).then(|| {
                let database = ctx
                    .database
                    .clone()
                    .or_else(|| profile.database.clone())
                    .unwrap_or_default();
                (profile, database, name.clone())
            })
        });
        let Some((profile, database, table)) = target else {
            self.set_status(
                StatusLevel::Info,
                crate::localization::text("extent_xray.shell.select_kusto_table_status"),
            );
            cx.notify();
            return;
        };
        self.open_extent_xray(Some(profile), database, table, cx);
    }

    /// Explorer menu on a Kusto table.
    pub(super) fn open_extent_xray_for_context(
        &mut self,
        context: &crate::schema_tree::ExplorerActionContext,
        cx: &mut Context<Self>,
    ) {
        let profile = context.profile.as_deref().cloned();
        let table = context.name.clone().unwrap_or_default();
        if table.is_empty() || !ExtentXrayView::available_for(profile.as_ref()) {
            self.set_status(
                StatusLevel::Info,
                crate::localization::text("extent_xray.shell.not_kusto_table_status"),
            );
            cx.notify();
            return;
        }
        let database = context
            .database
            .clone()
            .or_else(|| profile.as_ref().and_then(|p| p.database.clone()))
            .unwrap_or_default();
        self.open_extent_xray(profile, database, table, cx);
    }

    /// Open the X-ray for `table`, or switch to its tab when one is open.
    fn open_extent_xray(
        &mut self,
        profile: Option<sqlly_core::ConnectionProfile>,
        database: String,
        table: String,
        cx: &mut Context<Self>,
    ) {
        let connection_id = profile
            .as_ref()
            .map(|p| p.id.0.to_string())
            .unwrap_or_default();
        let existing = self.tabs.iter().position(|t| {
            t.extent_xray
                .as_ref()
                .is_some_and(|v| v.read(cx).targets(&connection_id, &database, &table))
        });
        if let Some(existing) = existing {
            self.active_tab = existing;
            self.record_tab_activation(existing);
            self.retarget_same_buffer_view(cx);
            self.sync_toolbar_to_active_tab();
            cx.notify();
            return;
        }
        let executor = match &profile {
            Some(p) => self.services_for_profile(p).queries.clone(),
            None => self.services.queries.clone(),
        };
        let title = crate::localization::format(
            "extent_xray.shell.tab_title",
            &[("table_name", table.as_str())],
        );
        let view = cx.new(|cx| ExtentXrayView::new(executor, profile, database, table, cx));
        cx.subscribe(&view, Self::handle_extent_xray_event).detach();
        let editor = cx.new(SqlEditor::new);
        let results = cx.new(ResultsView::new);
        self.tab_counter += 1;
        let mut tab = QueryTab::new(format!("tab-{}", self.tab_counter), title, editor, results);
        tab.auto_named = false;
        tab.extent_xray = Some(view);
        self.tabs.push(tab);
        self.active_tab = self.tabs.len() - 1;
        self.record_tab_activation(self.active_tab);
        self.retarget_same_buffer_view(cx);
        self.sync_toolbar_to_active_tab();
        cx.notify();
    }

    fn handle_extent_xray_event(
        &mut self,
        view: Entity<ExtentXrayView>,
        event: &ExtentXrayEvent,
        cx: &mut Context<Self>,
    ) {
        match event {
            ExtentXrayEvent::OpenInNewTab(script) => {
                let (profile, database) = {
                    let view = view.read(cx);
                    let (profile, database) = view.connection();
                    (profile.cloned(), database.to_string())
                };
                self.new_tab(cx, Some(script.clone()));
                // The new tab speaks KQL and is pinned to the X-ray's own
                // connection, idle until Run like a restored pin, not to
                // whatever connection was active.
                if let Some(profile) = profile
                    && let Some(tab) = self.tabs.get_mut(self.active_tab)
                {
                    tab.connection_target = Some(crate::tabs::TabConnectionTarget {
                        profile_id: profile.id.0,
                        database: Some(database).filter(|d| !d.is_empty()),
                    });
                    tab.restored_connection_inert = true;
                    tab.editor
                        .clone()
                        .update(cx, |e, cx| e.set_database_type(profile.database_type, cx));
                }
                cx.notify();
            }
        }
    }
}
