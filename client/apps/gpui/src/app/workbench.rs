//! Wiring for the workbench tool tabs: open one from the palette or from
//! another surface, one tab per surface.

use super::*;
use crate::workbench::{Surface, WorkbenchEvent, WorkbenchView};

impl AppView {
    pub(super) fn handle_open_workbench_page(
        &mut self,
        action: &OpenWorkbenchPage,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_workbench(action.surface, cx);
    }

    /// Open `surface`, or switch to its tab when one is open.
    pub(super) fn open_workbench(&mut self, surface: Surface, cx: &mut Context<Self>) {
        if !surface.is_released() {
            return;
        }
        let existing = self.tabs.iter().position(|t| {
            t.workbench
                .as_ref()
                .is_some_and(|v| v.read(cx).surface() == surface)
        });
        if let Some(existing) = existing {
            self.active_tab = existing;
        } else {
            let router = self.service_router.clone();
            let profile = self.active_profile.clone();
            let view = cx.new(|cx| WorkbenchView::new(surface, profile, router, cx));
            cx.subscribe(&view, Self::handle_workbench_event).detach();
            let editor = cx.new(SqlEditor::new);
            let results = cx.new(ResultsView::new);
            self.tab_counter += 1;
            let mut tab = QueryTab::new(
                format!("tab-{}", self.tab_counter),
                surface.title(),
                editor,
                results,
            );
            tab.auto_named = false;
            tab.workbench = Some(view);
            self.tabs.push(tab);
            self.active_tab = self.tabs.len() - 1;
        }
        self.record_tab_activation(self.active_tab);
        self.retarget_same_buffer_view(cx);
        self.sync_toolbar_to_active_tab();
        cx.notify();
    }

    pub(super) fn handle_workbench_event(
        &mut self,
        _: Entity<WorkbenchView>,
        event: &WorkbenchEvent,
        cx: &mut Context<Self>,
    ) {
        match event {
            WorkbenchEvent::SignIn(request) => self.sign_in_for_page(request, cx),
            WorkbenchEvent::OpenUrl(url) => cx.open_url(url),
            WorkbenchEvent::OpenSurface(surface) => self.open_workbench(*surface, cx),
            WorkbenchEvent::OpenQuery {
                profile,
                title,
                text,
            } => self.open_page_script(profile, title, text, cx),
        }
    }

    /// A script of a page, in a tab pinned to the connection it was made on.
    pub(super) fn open_page_script(
        &mut self,
        profile: &ConnectionProfile,
        title: &str,
        text: &str,
        cx: &mut Context<Self>,
    ) {
        if self.refuses_other_server(profile, cx) {
            return;
        }
        self.new_tab(cx, Some(text.to_string()));
        // Pinned to the surface's connection and idle until Run.
        if let Some(tab) = self.tabs.get_mut(self.active_tab) {
            tab.name = title.to_string();
            tab.auto_named = false;
            tab.connection_target = Some(crate::tabs::TabConnectionTarget {
                profile_id: profile.id.0,
                database: profile.database.clone().filter(|d| !d.is_empty()),
            });
            tab.restored_connection_inert = true;
            let engine = profile.database_type;
            tab.editor
                .clone()
                .update(cx, |e, cx| e.set_database_type(engine, cx));
        }
        cx.notify();
    }
}
