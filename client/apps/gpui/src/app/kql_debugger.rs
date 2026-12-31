//! Wiring for the per-tab KQL pipeline debugger panel: toggle (toolbar,
//! palette, shortcut), events, and the right-hand split beside the editor.

use super::*;
use crate::kql_debugger::{KqlDebuggerEvent, KqlDebuggerPanel, MAX_PANEL_WIDTH, MIN_PANEL_WIDTH};

/// Whether `tab` is a query editor tab the debugger can sit beside: tool
/// tabs (DDL viewer, security simulator, SQL to KQL Translator, Extent
/// X-ray) and notebooks have no KQL statement of their own to debug.
pub(super) fn tab_hosts_kql_debugger(tab: &QueryTab) -> bool {
    !tab.is_tool_tab() && !tab.is_notebook()
}

impl AppView {
    /// Whether the active tab can host the debugger (a Kusto connection).
    pub(super) fn kql_debugger_available(&self) -> bool {
        KqlDebuggerPanel::available_for(self.active_profile.as_ref())
            && self.active_tab().is_some_and(tab_hosts_kql_debugger)
    }

    pub(super) fn handle_toggle_kql_debugger_action(
        &mut self,
        _action: &ToggleKqlDebugger,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let active = self.active_tab;
        // One shortcut for "debug this tab"; its engine picks the debugger.
        if self.plsql_debugger_available() {
            self.toggle_plsql_debugger(active, window, cx);
        } else {
            self.toggle_kql_debugger(active, window, cx);
        }
    }

    pub(super) fn toggle_kql_debugger(
        &mut self,
        tab_idx: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self
            .tabs
            .get(tab_idx)
            .is_some_and(|t| t.kql_debugger.is_some())
        {
            self.close_kql_debugger(tab_idx, cx);
            return;
        }
        if !self.kql_debugger_available() {
            self.set_status(
                StatusLevel::Info,
                crate::localization::text("kql_debugger.shell.not_kusto_status"),
            );
            cx.notify();
            return;
        }
        if self.connection_is_gone(tab_idx, cx) {
            self.refuses_other_connection(tab_idx, cx);
            return;
        }
        let Some(editor) = self.tabs.get(tab_idx).map(|t| t.editor.clone()) else {
            return;
        };
        let (profile, executor) = self.kql_debugger_connection(cx);
        let panel = cx.new(|cx| KqlDebuggerPanel::new(editor, executor, profile, cx));
        cx.subscribe(&panel, Self::handle_kql_debugger_event)
            .detach();
        let focus = panel.read(cx).focus_handle().clone();
        if let Some(tab) = self.tabs.get_mut(tab_idx) {
            tab.kql_debugger = Some(panel);
        }
        window.focus(&focus, cx);
        cx.notify();
    }

    /// The active tab's connection and the executor that routes it (a
    /// relay or proxied profile runs through its own session, never the
    /// in-process services).
    fn kql_debugger_connection(
        &self,
        cx: &Context<Self>,
    ) -> (
        Option<ConnectionProfile>,
        std::sync::Arc<dyn sqlly_services::QueryExecutor>,
    ) {
        let profile = self.connection_to_debug_on(self.active_tab, cx);
        let executor = match &profile {
            Some(p) => self.services_for_profile(p).queries,
            None => self.services.queries.clone(),
        };
        (profile, executor)
    }

    /// Hand the active tab's panel the connection as it is now. The panel
    /// is opened once but the tab's cluster and database can change under
    /// it; without this it would keep sending to (and showing results as if
    /// from) the connection it was opened on.
    fn sync_kql_debugger_connection(
        &self,
        panel: &Entity<KqlDebuggerPanel>,
        cx: &mut Context<Self>,
    ) {
        let (profile, executor) = self.kql_debugger_connection(cx);
        let same_profile = panel.read(cx).connection_is(profile.as_ref());
        if !same_profile {
            panel.update(cx, |p, cx| p.set_connection(profile, executor, cx));
        } else if !panel.read(cx).executor_is(&executor) {
            panel.update(cx, |p, _| p.set_executor(executor));
        }
    }

    pub(super) fn close_kql_debugger(&mut self, tab_idx: usize, cx: &mut Context<Self>) {
        let Some(panel) = self
            .tabs
            .get_mut(tab_idx)
            .and_then(|t| t.kql_debugger.take())
        else {
            return;
        };
        panel.update(cx, |p, cx| p.release(cx));
        cx.notify();
    }

    fn handle_kql_debugger_event(
        &mut self,
        panel: Entity<KqlDebuggerPanel>,
        event: &KqlDebuggerEvent,
        cx: &mut Context<Self>,
    ) {
        match event {
            KqlDebuggerEvent::OpenInNewTab(kql) => {
                self.new_tab(cx, Some(kql.clone()));
                cx.notify();
            }
            KqlDebuggerEvent::ReplaceQuery(text) => {
                // What-if Apply: the panel re-validated the stage against the
                // current text; the edit is one undo step.
                let Some(idx) = self
                    .tabs
                    .iter()
                    .position(|t| t.kql_debugger.as_ref() == Some(&panel))
                else {
                    return;
                };
                let editor = self.tabs[idx].editor.clone();
                self.tabs[idx].dirty = true;
                editor.update(cx, |e, cx| e.replace_document(text.clone(), cx));
                self.schedule_session_autosave(cx);
                self.set_status(
                    StatusLevel::Success,
                    crate::localization::text("kql_debugger.what_if.applied_status"),
                );
                cx.notify();
            }
            KqlDebuggerEvent::Closed => {
                if let Some(idx) = self
                    .tabs
                    .iter()
                    .position(|t| t.kql_debugger.as_ref() == Some(&panel))
                {
                    self.close_kql_debugger(idx, cx);
                }
            }
        }
    }

    /// The debugger split (divider + panel) for `tab_idx`, if open.
    pub(super) fn kql_debugger_section(
        &self,
        tab_idx: usize,
        pane_tag: &'static str,
        cx: &mut Context<Self>,
    ) -> Option<gpui::Div> {
        let tab = self.tabs.get(tab_idx)?;
        let panel = tab.kql_debugger.clone()?;
        let width = tab.kql_debugger_width;
        // `active_profile` is the active tab's connection: only that tab's
        // panel can be synced from it.
        if tab_idx == self.active_tab {
            self.sync_kql_debugger_connection(&panel, cx);
        }
        let this = cx.entity();
        let divider = PaneDivider::vertical(
            format!("kql-debugger-divider-{pane_tag}"),
            CollapseDirection::Right,
        )
        .label(crate::localization::text(
            "kql_debugger.shell.divider_label",
        ))
        .on_drag_start({
            let this = this.clone();
            move |pos: f32, _window, app| {
                this.update(app, |this, cx| {
                    let width = this
                        .tabs
                        .get(tab_idx)
                        .map_or(crate::kql_debugger::DEFAULT_PANEL_WIDTH, |t| {
                            t.kql_debugger_width
                        });
                    this.kql_debugger_drag = Some((tab_idx, pos, width));
                    cx.notify();
                });
            }
        })
        .on_toggle(move |_toggle, _window, app| {
            this.update(app, |this, cx| this.close_kql_debugger(tab_idx, cx));
        });
        Some(
            div()
                .flex()
                .flex_row()
                .h_full()
                .flex_shrink_0()
                .child(divider)
                .child(div().w(px(width)).h_full().child(panel)),
        )
    }

    /// Divider drag: the panel sits on the right, so dragging left widens it.
    pub(super) fn drag_kql_debugger(&mut self, x: f32, cx: &mut Context<Self>) {
        let Some((tab_idx, start, width0)) = self.kql_debugger_drag else {
            return;
        };
        let width = (width0 + start - x).clamp(MIN_PANEL_WIDTH, MAX_PANEL_WIDTH);
        if let Some(tab) = self.tabs.get_mut(tab_idx) {
            tab.kql_debugger_width = width;
        }
        cx.notify();
    }

    pub(super) fn kql_debugger_tooltip() -> SharedString {
        let hint = crate::keybindings::shortcut_hint("view.toggleKqlDebugger");
        if hint.is_empty() {
            crate::localization::text("kql_debugger.shell.toolbar_tooltip").into()
        } else {
            crate::localization::format(
                "kql_debugger.shell.toolbar_shortcut_tooltip",
                &[("shortcut", &hint)],
            )
            .into()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::AppView;
    use super::tab_hosts_kql_debugger;
    use crate::extent_xray::ExtentXrayView;
    use gpui::{AppContext as _, TestAppContext};

    fn open_app(cx: &mut TestAppContext) -> (gpui::Entity<AppView>, &mut gpui::VisualTestContext) {
        crate::ensure_test_tokio_runtime();
        cx.dispatcher.allow_parking();
        cx.update(|cx| {
            if cx.try_global::<gpui_component::Theme>().is_none() {
                gpui_component::init(cx);
            }
            let status = crate::update_status::handle(cx);
            status.update(cx, |s, _| {
                s.state = crate::update_status::UpdateCheckState::Checking;
            });
        });
        let (root, vcx) = cx.add_window_view(|window, cx| {
            let services = sqlly_services::Services::new();
            let app = cx.new(|cx| AppView::new(services, window, cx));
            gpui_component::Root::new(app, window, cx)
        });
        let app = vcx.update(|_, cx| {
            root.read(cx)
                .view()
                .clone()
                .downcast::<AppView>()
                .expect("root hosts the AppView")
        });
        (app, vcx)
    }

    /// The debugger is for query tabs: the SQL to KQL Translator and Extent
    /// X-ray tool tabs never offer it.
    #[gpui::test]
    fn tool_tabs_never_host_the_debugger(cx: &mut TestAppContext) {
        let (app, cx) = open_app(cx);
        cx.update(|_, cx| {
            app.update(cx, |this, cx| {
                this.new_tab(cx, Some("StormEvents | take 1".into()));
                assert!(tab_hosts_kql_debugger(&this.tabs[this.active_tab]));
                this.open_sql_to_kql_tab(cx);
                assert!(this.tabs[this.active_tab].sql_to_kql.is_some());
                assert!(!tab_hosts_kql_debugger(&this.tabs[this.active_tab]));
                assert!(!this.kql_debugger_available());
                let executor = this.services.queries.clone();
                let view = cx.new(|cx| {
                    ExtentXrayView::new(executor, None, "db".into(), "StormEvents".into(), cx)
                });
                this.new_tab(cx, None);
                let idx = this.active_tab;
                this.tabs[idx].extent_xray = Some(view);
                assert!(this.tabs[idx].is_extent_xray());
                assert!(!tab_hosts_kql_debugger(&this.tabs[idx]));
                assert!(!this.kql_debugger_available());
                // Neither tool tab shows Run or the query connection pickers.
                assert!(this.active_tab_hides_command_bar());
                this.select_tab(idx - 1, cx);
                assert!(this.tabs[this.active_tab].sql_to_kql.is_some());
                assert!(this.active_tab_hides_command_bar());
            })
        });
    }

    /// A panel opened on one database must follow the tab to another: it
    /// sends to the new one and shows nothing it fetched from the old one.
    #[gpui::test]
    fn the_debugger_follows_the_tabs_connection(cx: &mut TestAppContext) {
        let (app, cx) = open_app(cx);
        cx.update(|window, cx| {
            app.update(cx, |this, cx| {
                this.new_tab(cx, Some("StormEvents | take 1".into()));
                let idx = this.active_tab;
                let kusto = |database: &str| {
                    let mut p = sqlly_core::ConnectionProfile::azure_sql_entra_browser(
                        "help",
                        "help.kusto.windows.net",
                        database,
                    );
                    p.database_type = sqlly_core::DatabaseType::Kusto;
                    p
                };
                let first = kusto("Samples");
                let mut second = first.clone();
                second.database = Some("Other".into());
                this.active_profile = Some(first.clone());
                this.toggle_kql_debugger(idx, window, cx);
                let panel = this.tabs[idx].kql_debugger.clone().expect("panel opened");
                assert!(panel.read(cx).connection_is(Some(&first)));
                this.active_profile = Some(second.clone());
                assert!(this.kql_debugger_section(idx, "test", cx).is_some());
                assert!(panel.read(cx).connection_is(Some(&second)));
                assert!(!panel.read(cx).connection_is(Some(&first)));
                // Disconnected: the panel has nothing to send to.
                this.active_profile = None;
                assert!(this.kql_debugger_section(idx, "test", cx).is_some());
                assert!(panel.read(cx).connection_is(None));
            })
        });
    }

    /// A tab whose connection was deleted does not debug on the window's.
    #[gpui::test]
    fn no_debugging_for_a_deleted_connection(cx: &mut TestAppContext) {
        let (app, cx) = open_app(cx);
        cx.update(|window, cx| {
            app.update(cx, |this, cx| {
                let mut kusto = sqlly_core::ConnectionProfile::azure_sql_entra_browser(
                    "help",
                    "help.kusto.windows.net",
                    "Samples",
                );
                kusto.database_type = sqlly_core::DatabaseType::Kusto;
                this.active_profile = Some(kusto.clone());
                this.new_tab(cx, Some("StormEvents | take 1".into()));
                let idx = this.active_tab;
                this.toggle_kql_debugger(idx, window, cx);
                let panel = this.tabs[idx].kql_debugger.clone().expect("panel opened");
                assert!(panel.read(cx).connection_is(Some(&kusto)));
                this.tabs[idx].connection_target = Some(crate::tabs::TabConnectionTarget {
                    profile_id: uuid::Uuid::new_v4(),
                    database: None,
                });
                assert!(this.kql_debugger_section(idx, "test", cx).is_some());
                assert!(panel.read(cx).connection_is(None));
                this.toggle_kql_debugger(idx, window, cx);
                this.toggle_kql_debugger(idx, window, cx);
                assert!(this.tabs[idx].kql_debugger.is_none());
                let status = &this.status_message;
                assert!(status.starts_with("Nothing was run."), "{status}");
            })
        });
    }

    /// The translator never connects, so the status bar must not describe
    /// the previous query tab's server, database and environment as its own;
    /// back on the query tab they return.
    #[gpui::test]
    fn the_translator_tab_shows_no_connection_in_the_status_bar(cx: &mut TestAppContext) {
        let (app, cx) = open_app(cx);
        cx.update(|_, cx| {
            app.update(cx, |this, cx| {
                this.new_tab(cx, Some("StormEvents | take 1".into()));
                let query_tab = this.active_tab;
                let mut profile = sqlly_core::ConnectionProfile::azure_sql_entra_browser(
                    "help",
                    "help.kusto.windows.net",
                    "Samples",
                );
                profile.environment = sqlly_core::ConnectionEnvironment::Dev;
                this.active_profile = Some(profile);
                assert_eq!(
                    this.status_bar_profile().map(|p| p.name.as_str()),
                    Some("help")
                );
                this.open_sql_to_kql_tab(cx);
                assert!(this.tabs[this.active_tab].sql_to_kql.is_some());
                assert!(this.status_bar_profile().is_none());
                let state = crate::status_bar::resolve_with_identities(
                    this.status_bar_profile(),
                    &crate::schema_tree::GroupIdentities::default(),
                );
                assert!(state.environment.is_none(), "no Dev badge");
                assert!(state.connection.server_display().is_empty());
                assert!(state.connection.database_display().is_empty());
                this.select_tab(query_tab, cx);
                assert_eq!(
                    this.status_bar_profile().map(|p| p.name.as_str()),
                    Some("help")
                );
            })
        });
    }
}
