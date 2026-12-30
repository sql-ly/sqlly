use super::*;
use crate::access_review::{AccessReviewEvent, AccessReviewView};

/// Where the tab keeps its reviews. Tests get none: no environment variable moves the real folder
/// on Windows, so they would open the library of whoever runs them.
pub(super) fn review_library() -> Option<sqlly_services::access_review::ReviewStore> {
    if cfg!(test) {
        return None;
    }
    sqlly_services::access_review::ReviewStore::default_user_store()
}

impl AppView {
    pub(super) fn handle_access_review(
        &mut self,
        _action: &AccessReview,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let preselect = self.active_profile.as_ref().map(|p| p.id.0);
        self.open_access_review_tab(preselect, window, cx);
    }

    /// Opens the single Access Review tab, or brings it forward with the connection added to its
    /// scope. It spans servers, so it is not bound to one connection.
    pub(super) fn open_access_review_tab(
        &mut self,
        preselect: Option<uuid::Uuid>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let existing = self
            .tabs
            .iter()
            .enumerate()
            .find_map(|(n, t)| t.access_review.clone().map(|view| (n, view)));
        let profiles = ConnectionStore::global().list();
        if let Some((n, view)) = existing {
            view.update(cx, |v, cx| {
                v.set_connections(profiles, cx);
                if let Some(id) = preselect {
                    v.include_connection(id, cx);
                }
            });
            self.active_tab = n;
        } else {
            let router = self.service_router.clone();
            let view = cx.new(|cx| {
                AccessReviewView::new(router, profiles, preselect, review_library(), window, cx)
            });
            let handle = window.window_handle();
            cx.subscribe(&view, move |this, view, event, cx| {
                this.handle_access_review_event(view, event, handle, cx);
            })
            .detach();
            let editor = cx.new(SqlEditor::new);
            let results = cx.new(ResultsView::new);
            self.tab_counter += 1;
            let mut tab = QueryTab::new(
                format!("tab-{}", self.tab_counter),
                crate::localization::text("access_review.tab_title"),
                editor,
                results,
            );
            tab.auto_named = false;
            tab.access_review = Some(view);
            self.tabs.push(tab);
            self.active_tab = self.tabs.len() - 1;
        }
        self.retarget_same_buffer_view(cx);
        self.sync_toolbar_to_active_tab();
        cx.notify();
    }

    fn handle_access_review_event(
        &mut self,
        view: Entity<AccessReviewView>,
        event: &AccessReviewEvent,
        window: gpui::AnyWindowHandle,
        cx: &mut Context<Self>,
    ) {
        match event {
            AccessReviewEvent::PrepareConnections {
                generation,
                profiles,
            } => {
                self.prepare_review_connections(
                    view,
                    *generation,
                    profiles.clone(),
                    Vec::new(),
                    cx,
                );
            }
            AccessReviewEvent::BringForward => {
                let has_it = |t: &QueryTab| t.access_review.as_ref() == Some(&view);
                if let Some(n) = self.tabs.iter().position(has_it) {
                    self.select_tab(n, cx);
                    self.retarget_same_buffer_view(cx);
                    self.sync_toolbar_to_active_tab();
                    cx.notify();
                    // The click came from another window, which may still be in its update.
                    cx.defer(move |cx| {
                        let _ = window.update(cx, |_, window, _| window.activate_window());
                    });
                }
            }
        }
    }

    /// Loads the password or token of each connection in turn. When one is refused the chain
    /// stops with the reason in the status bar, and the tab still offers Cancel.
    fn prepare_review_connections(
        &mut self,
        view: Entity<AccessReviewView>,
        generation: u64,
        mut waiting: Vec<ConnectionProfile>,
        mut ready: Vec<ConnectionProfile>,
        cx: &mut Context<Self>,
    ) {
        if waiting.is_empty() {
            view.update(cx, |v, cx| v.collect_from(generation, ready, cx));
            return;
        }
        let mut next = waiting.remove(0);
        // The tab's copy may be older than the last edit.
        if let Some(saved) = ConnectionStore::global().get(next.id.0) {
            next = saved;
        }
        // Without its tunnel the same address can be a different server.
        if let Err(why) = ConnectionStore::resolve_tunnel_profile(&mut next) {
            self.set_status(StatusLevel::Error, why);
            cx.notify();
            return;
        }
        self.with_entra_sql_token(next, cx, move |app, profile, cx| {
            ready.push(profile);
            app.prepare_review_connections(view, generation, waiting, ready, cx);
        });
    }
}
