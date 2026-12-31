use super::*;

/// Per-`AppView` debounced autosave timer task. Inserting a new task drops and
/// cancels the prior timer so rapid typing never accumulates detached tasks.
#[derive(Default)]
struct SessionAutosaveTasks(
    std::cell::RefCell<std::collections::HashMap<gpui::EntityId, gpui::Task<()>>>,
);

impl gpui::Global for SessionAutosaveTasks {}

/// Debounce window for edit-driven workspace session autosave.
const SESSION_AUTOSAVE_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(5000);

/// Serializes session writes so concurrent saves never race on
/// `write_atomic`, and holds the number of the newest snapshot written to
/// each session file, so a late write never replaces a newer one.
#[cfg(not(target_arch = "wasm32"))]
static SESSION_WRITE_LOCK: std::sync::Mutex<std::collections::BTreeMap<std::path::PathBuf, u64>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

#[cfg(not(target_arch = "wasm32"))]
static SESSION_WRITE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// How long quitting waits for its last writes, all together. Windows ends an
/// app that has not answered a shutdown after five seconds.
#[cfg(not(target_arch = "wasm32"))]
const LEAVING_SAVE_LIMIT: std::time::Duration = std::time::Duration::from_secs(3);

/// Closing every window one after the other is a way to quit: the tabs of a
/// window closed this recently still belong to the last session save.
#[cfg(not(target_arch = "wasm32"))]
const CLOSED_TOGETHER: std::time::Duration = std::time::Duration::from_secs(10);

/// The tabs of workbench windows closed while others were still open.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Default)]
struct ClosedWindows(Vec<(std::time::Instant, Vec<crate::workspace_session::TabState>)>);

#[cfg(not(target_arch = "wasm32"))]
impl gpui::Global for ClosedWindows {}

/// Set once the handler that saves on quit is registered.
#[cfg(not(target_arch = "wasm32"))]
struct SavesOnQuit;

#[cfg(not(target_arch = "wasm32"))]
impl gpui::Global for SavesOnQuit {}

/// Set after "Delete all data", until the app has quit.
#[cfg(not(target_arch = "wasm32"))]
pub(super) struct SessionDeleted;

#[cfg(not(target_arch = "wasm32"))]
impl gpui::Global for SessionDeleted {}

pub(super) fn restored_tab_connection_target(
    state: &crate::workspace_session::TabState,
    connection_exists: impl Fn(uuid::Uuid) -> bool,
) -> Option<crate::tabs::TabConnectionTarget> {
    let profile_id = uuid::Uuid::parse_str(state.connection_id.as_deref()?).ok()?;
    connection_exists(profile_id).then(|| crate::tabs::TabConnectionTarget {
        profile_id,
        database: state
            .database
            .clone()
            .filter(|database| !database.is_empty()),
    })
}

impl AppView {
    /// Snapshot the current workspace layout to the session file. Called on
    /// sidebar resize, AI toggle, tab add/remove/switch. Mirrors the Swift
    /// `WorkspaceSession.save()` which fires on layout changes.
    pub(super) fn current_workspace_session(
        &self,
        cx: &gpui::App,
    ) -> crate::workspace_session::WorkspaceSession {
        // DDL and Lance viewer tabs are session-only: their content is a point-in-time
        // fetch, so they are excluded from persistence. The selected index is
        // re-based onto the surviving query tabs.
        let persistable = |t: &crate::tabs::QueryTab| !t.is_tool_tab() && !t.is_lance();
        let selected_tab = self
            .tabs
            .iter()
            .take(self.active_tab)
            .filter(|t| persistable(t))
            .count();
        crate::workspace_session::WorkspaceSession {
            version: crate::workspace_session::CURRENT_VERSION,
            tabs: self
                .tabs
                .iter()
                .filter(|t| persistable(t))
                .map(|t| {
                    // Save editor content for unsaved tabs so it survives
                    // restart. File-backed tabs re-read from disk on restore.
                    // Notebooks persist via `notebook_path`, never `content`.
                    let content = if t.is_file_backed() || t.is_notebook() {
                        None
                    } else {
                        Some(t.editor.read(cx).text().to_string())
                    };
                    crate::workspace_session::TabState {
                        title: t.name.clone(),
                        split_mode: crate::workspace_session::SplitMode::None,
                        file_path: t.file_path.clone(),
                        content,
                        connection_id: t
                            .connection_target
                            .as_ref()
                            .map(|c| c.profile_id.to_string()),
                        database: t
                            .connection_target
                            .as_ref()
                            .and_then(|c| c.database.clone()),
                        ddl_panel_width: t.ddl_panel_width,
                        #[cfg(not(target_arch = "wasm32"))]
                        history_panel_width: t.history_panel_width,
                        #[cfg(target_arch = "wasm32")]
                        history_panel_width: crate::workspace_session::DEFAULT_HISTORY_PANEL_WIDTH,
                        pinned: t.pinned,
                        user_named: t.user_named,
                        auto_named: Some(t.auto_named),
                        auto_number: t.persisted_auto_number(),
                        #[cfg(not(target_arch = "wasm32"))]
                        result_cache_key: t.result_cache_key.clone(),
                        #[cfg(target_arch = "wasm32")]
                        result_cache_key: None,
                        notebook_path: t.notebook_path.clone(),
                        // Unsaved notebooks come back from their recovery
                        // copy; saved ones are offered the unsaved changes
                        // they had at quit.
                        notebook_id: t
                            .notebook
                            .as_ref()
                            .map(|nb| nb.read(cx).doc().id().to_string()),
                        query_params: t.query_params.persisted(cx),
                    }
                })
                .collect(),
            selected_tab,
            layout: crate::workspace_session::LayoutState {
                object_explorer_visible: self.sidebar_visible,
                results_pane_visible: self.results_visible(),
                results_pane: Some(self.results_pane),
                sidebar_width: self.sidebar_width,
                results_height: self.results_height,
                ai_assistant_visible: self.ai_visible,
                ai_assistant_width: self.ai_panel_width,
                ai_assistant_section: Some(
                    self.ai_panel
                        .read(cx)
                        .active_section()
                        .persisted_key()
                        .to_string(),
                ),
                editor_zoom: self.editor_zoom,
                // Persist the query-bar server + database selection so the
                // dropdowns come back prepopulated on next launch.
                active_connection_id: self.active_profile.as_ref().map(|p| p.id.0.to_string()),
                active_database: self
                    .active_profile
                    .as_ref()
                    .and_then(|p| p.database.clone())
                    .filter(|s| !s.is_empty()),
                project_file_picker_root: self
                    .project_file_picker_root
                    .as_ref()
                    .map(|p| p.to_string_lossy().to_string()),
                sidebar_panel: Some(self.sidebar.read(cx).panel_persist_key().to_string()),
                sql_to_kql_text: self.tabs.iter().find_map(|t| {
                    t.sql_to_kql
                        .as_ref()
                        .map(|view| view.read(cx).sql_editor().read(cx).text().to_string())
                }),
                diagnostics_height: self.log_height,
                // The split's unfocused-tab index is re-based onto the
                // persisted (session-view-free) list, same as `selected_tab`;
                // a split onto a session-only DDL or Lance tab is not persisted. A
                // same-buffer split carries no index — it re-attaches to the
                // selected tab on restore.
                cell_detail_visible: self.cell_detail_visible,
                cell_detail_width: self.cell_detail_width,
                cell_detail_height: self.cell_detail_height,
                notebook_layout: Some(self.notebook_layout.clone()),
                editor_split: self.split.as_ref().and_then(|split| {
                    let axis = match split.axis {
                        crate::editor_groups::SplitAxis::Vertical => {
                            crate::workspace_session::SplitMode::Vertical
                        }
                        crate::editor_groups::SplitAxis::Horizontal => {
                            crate::workspace_session::SplitMode::Horizontal
                        }
                    };
                    let Some(split_other) = split.other_tab() else {
                        return Some(crate::workspace_session::EditorSplit {
                            axis,
                            other_tab: 0,
                            active_first: split.active_first,
                            first_size: split.first_size,
                            same_buffer: true,
                        });
                    };
                    let tab = self.tabs.get(split_other)?;
                    if tab.is_tool_tab() || tab.is_lance() {
                        return None;
                    }
                    let other_tab = self
                        .tabs
                        .iter()
                        .take(split_other)
                        .filter(|t| persistable(t))
                        .count();
                    Some(crate::workspace_session::EditorSplit {
                        axis,
                        other_tab,
                        active_first: split.active_first,
                        first_size: split.first_size,
                        same_buffer: false,
                    })
                }),
            },
        }
        .sanitized()
    }

    /// Cancel any pending debounced session-autosave timer for this window.
    pub(super) fn cancel_session_autosave(&mut self, cx: &mut Context<Self>) {
        self.session_autosave_token = self.session_autosave_token.wrapping_add(1);
        if let Some(tasks) = cx.try_global::<SessionAutosaveTasks>() {
            tasks.0.borrow_mut().remove(&cx.entity_id());
        }
    }

    /// Debounced autosave of the workspace session after an edit. Structural
    /// events (open/close/split/…) already checkpoint directly; this closes
    /// the gap for *typing*, which previously only marked the tab dirty — so on
    /// an unclean exit (crash, kill, power loss) keystrokes since the last
    /// structural checkpoint were lost. Each edit bumps a token and replaces
    /// the stored timer task (cancelling the previous timer immediately); the
    /// save fires only if no further edit arrived within
    /// [`SESSION_AUTOSAVE_DEBOUNCE`], mirroring the query-history idle-seal
    /// debounce.
    pub(crate) fn schedule_session_autosave(&mut self, cx: &mut Context<Self>) {
        self.session_autosave_token = self.session_autosave_token.wrapping_add(1);
        let token = self.session_autosave_token;
        let entity_id = cx.entity_id();
        let weak_self = cx.weak_entity();
        let mut async_cx = cx.to_async();
        let task = cx.spawn(async move |_this, _cx| {
            async_cx
                .background_executor()
                .timer(SESSION_AUTOSAVE_DEBOUNCE)
                .await;
            weak_self
                .update(&mut async_cx, |this, cx| {
                    if this.session_autosave_token != token {
                        return;
                    }
                    this.save_workspace_session(cx);
                })
                .ok();
        });
        if !cx.has_global::<SessionAutosaveTasks>() {
            cx.set_global(SessionAutosaveTasks::default());
        }
        cx.global::<SessionAutosaveTasks>()
            .0
            .borrow_mut()
            .insert(entity_id, task);
    }

    fn prepare_active_named_workspace_update(
        &mut self,
    ) -> Option<(
        crate::workspace_session::NamedWorkspaceIndex,
        String,
        String,
        i64,
    )> {
        let active_id = self.named_workspace_index.active_workspace_id.clone()?;
        let now_ms = chrono::Utc::now().timestamp_millis();
        let Some(item) = self
            .named_workspace_index
            .workspaces
            .iter_mut()
            .find(|item| item.id == active_id)
        else {
            self.named_workspace_index.active_workspace_id = None;
            return None;
        };
        item.updated_at_unix_ms = now_ms;
        let name = item.name.clone();
        Some((self.named_workspace_index.clone(), active_id, name, now_ms))
    }

    pub(super) fn save_workspace_session(&mut self, cx: &Context<Self>) {
        #[cfg(target_arch = "wasm32")]
        {
            self.save_workspace_session_sync(cx);
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let write = self.session_write(false, cx);
            cx.background_executor()
                .spawn(async move { write() })
                .detach();
        }
    }

    /// The write of the session as it is now, to run on any thread. A queued
    /// write gives way to a later one. The `last` write of a closing app only
    /// gives way to one already on disk, and includes the windows closed just
    /// before.
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn session_write(
        &mut self,
        last: bool,
        cx: &Context<Self>,
    ) -> impl FnOnce() + Send + 'static + use<> {
        use std::sync::atomic::Ordering;

        let session = self.current_workspace_session(cx);
        // One session file serves every window: fold in the other windows'
        // tabs so this save cannot drop them (tab_move.rs).
        let mut session = Self::session_with_other_windows(session, cx.entity_id(), cx);
        if last && let Some(closed) = cx.try_global::<ClosedWindows>() {
            let closed = closed
                .0
                .iter()
                .filter(|(at, _)| at.elapsed() < CLOSED_TOGETHER)
                .map(|(_, tabs)| tabs.clone())
                .collect();
            session = super::tab_move::merge_other_window_tabs(session, closed);
        }
        // Resolve the session path on the UI thread so thread-local test
        // redirects (`set_test_session_file`) are honored off-thread.
        let path = crate::workspace_session::session_file();
        let named_update = self.prepare_active_named_workspace_update();
        let named_store = self.named_workspace_store.clone();
        let seq = SESSION_WRITE_SEQ.fetch_add(1, Ordering::AcqRel) + 1;
        move || {
            let mut written = SESSION_WRITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            if written.get(&path).is_some_and(|newest| *newest > seq)
                || (!last && SESSION_WRITE_SEQ.load(Ordering::Acquire) != seq)
            {
                return;
            }
            match crate::workspace_session::save_session(&session, &path) {
                Ok(()) => {
                    written.insert(path, seq);
                }
                Err(e) => tracing::warn!(error = %e, "could not save workspace session"),
            }
            if let Some((mut index, active_id, name, now_ms)) = named_update
                && let Err(error) =
                    named_store.save(&mut index, Some(&active_id), &name, &session, now_ms)
            {
                tracing::warn!(%error, "could not update active named workspace");
            }
        }
    }

    /// Run `write` on its own thread and wait for it until `deadline`: a disk
    /// that hangs must not keep the app from closing. False when it was not
    /// done in time.
    #[cfg(not(target_arch = "wasm32"))]
    fn finish_by(deadline: std::time::Instant, write: impl FnOnce() + Send + 'static) -> bool {
        let (done, finished) = std::sync::mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("save-before-closing".into())
            .spawn(move || {
                write();
                let _ = done.send(());
            });
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        let saved = spawned.is_ok() && finished.recv_timeout(left).is_ok();
        if !saved {
            tracing::warn!("not everything was saved before closing");
        }
        saved
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn save_workspace_session_by(
        &mut self,
        deadline: std::time::Instant,
        cx: &Context<Self>,
    ) -> bool {
        let write = self.session_write(true, cx);
        Self::finish_by(deadline, write)
    }

    /// False once all data was deleted, and in a test without its own session
    /// file, which must not write the real one or the real notebook folder.
    #[cfg(not(target_arch = "wasm32"))]
    fn saves_before_closing(cx: &gpui::App) -> bool {
        #[cfg(test)]
        if crate::workspace_session::test_session_file().is_none() {
            return false;
        }
        !cx.has_global::<SessionDeleted>()
    }

    /// The last writes before `views` go away, all within one limit. The
    /// session comes first: nothing a notebook does can keep it from disk.
    #[cfg(not(target_arch = "wasm32"))]
    fn save_before_closing(
        front: &gpui::Entity<Self>,
        views: &[gpui::Entity<Self>],
        cx: &mut gpui::App,
    ) {
        let deadline = std::time::Instant::now() + LEAVING_SAVE_LIMIT;
        front.update(cx, |this, cx| {
            this.cancel_session_autosave(cx);
            this.save_workspace_session_by(deadline, cx);
        });
        let mut files = Vec::new();
        let mut renamed = false;
        for view in views {
            view.update(cx, |this, cx| {
                let before = this.notebook_ids(cx);
                files.extend(this.flush_notebooks_for_quit(cx));
                renamed |= before != this.notebook_ids(cx);
            });
        }
        // The session names each notebook by its id, to find its unsaved copy.
        if renamed {
            front.update(cx, |this, cx| this.save_workspace_session_by(deadline, cx));
        }
        Self::write_files_by(deadline, files);
        cx.set_global(ClosedWindows::default());
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn write_files_by(deadline: std::time::Instant, files: Vec<crate::notebook::view::FileWrite>) {
        if !files.is_empty() {
            Self::finish_by(deadline, move || {
                files.into_iter().for_each(|write| write())
            });
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn notebook_ids(&self, cx: &gpui::App) -> Vec<String> {
        self.tabs
            .iter()
            .filter_map(|tab| tab.notebook.as_ref())
            .map(|nb| nb.read(cx).doc().id().to_string())
            .collect()
    }

    /// Save on every way the app quits: the menu and shortcut, the restart
    /// into an update, and the system logging out or shutting down, which
    /// never reaches [`Self::handle_quit`]. Quit handlers run while the
    /// windows are still there.
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn save_when_the_app_quits(cx: &mut gpui::App) {
        if cx.has_global::<SavesOnQuit>() {
            return;
        }
        cx.set_global(SavesOnQuit);
        cx.on_app_quit(|cx| {
            sqlly_services::masked_copy::delete_unfinished_scripts();
            if Self::saves_before_closing(cx)
                && let Some(front) =
                    Self::active_app_window(cx).and_then(|window| Self::hosted_by(window, cx))
            {
                let mut views = cx
                    .windows()
                    .into_iter()
                    .filter_map(|window| window.downcast::<gpui_component::Root>())
                    .filter_map(|window| Self::hosted_by(window, cx))
                    .filter(|view| *view != front)
                    .collect::<Vec<_>>();
                // A notebook open in two windows has one recovery copy: the
                // window in front writes it last.
                views.push(front.clone());
                Self::save_before_closing(&front, &views, cx);
            }
            // Last, because it can wait for a few seconds.
            sqlly_services::safe_output::finish_copies();
            async {}
        })
        .detach();
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn hosted_by(
        window: gpui::WindowHandle<gpui_component::Root>,
        cx: &gpui::App,
    ) -> Option<gpui::Entity<Self>> {
        let root = window.read(cx).ok()?;
        root.view().clone().downcast::<Self>().ok()
    }

    /// Call before a window closes. The last workbench window takes its tabs
    /// with it: once it is gone there is nothing left to save them from, also
    /// on macOS, where the app keeps running. One closed before it leaves its
    /// tabs for that save.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn window_is_closing(window: &mut Window, cx: &mut gpui::App) {
        if !Self::saves_before_closing(cx) {
            return;
        }
        let Some(view) = window
            .root::<gpui_component::Root>()
            .flatten()
            .and_then(|root| root.read(cx).view().clone().downcast::<Self>().ok())
        else {
            return;
        };
        let others = cx.windows().into_iter().any(|other| {
            other.window_id() != window.window_handle().window_id()
                && other
                    .downcast::<gpui_component::Root>()
                    .is_some_and(|other| Self::hosted_by(other, cx).is_some())
        });
        if !others {
            Self::save_before_closing(&view, std::slice::from_ref(&view), cx);
            return;
        }
        let (files, tabs) = view.update(cx, |this, cx| {
            let files = this.flush_notebooks_for_quit(cx);
            (files, this.current_workspace_session(cx).tabs)
        });
        Self::write_files_by(std::time::Instant::now() + LEAVING_SAVE_LIMIT, files);
        let closed = &mut cx.default_global::<ClosedWindows>().0;
        closed.retain(|(at, _)| at.elapsed() < CLOSED_TOGETHER);
        closed.push((std::time::Instant::now(), tabs));
    }

    /// The user deleted all data: the quit that follows must not write the
    /// open tabs back to disk.
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn never_save_the_session_again(cx: &mut gpui::App) {
        cx.set_global(SessionDeleted);
        cx.set_global(ClosedWindows::default());
    }

    /// The browser build has no quit handler that can wait: save now.
    pub(super) fn save_in_the_browser_before_quit(&mut self, cx: &mut Context<Self>) {
        #[cfg(target_arch = "wasm32")]
        {
            for write in self.flush_notebooks_for_quit(cx) {
                write();
            }
            self.save_workspace_session(cx);
        }
        #[cfg(not(target_arch = "wasm32"))]
        let _ = cx;
    }

    /// Keep every session write waiting for `time`, as a slow disk would.
    #[cfg(test)]
    pub(super) fn hold_session_writes(time: std::time::Duration, held: impl FnOnce()) {
        let _guard = SESSION_WRITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        held();
        std::thread::sleep(time);
    }

    /// Synchronous session write to the browser's localStorage.
    #[cfg(target_arch = "wasm32")]
    pub(super) fn save_workspace_session_sync(&mut self, cx: &Context<Self>) {
        let session = self.current_workspace_session(cx);
        if let Err(e) = crate::workspace_session::save_session(
            &session,
            &crate::workspace_session::session_file(),
        ) {
            tracing::warn!(error = %e, "could not save workspace session");
        }
        if let Some((mut index, active_id, name, now_ms)) =
            self.prepare_active_named_workspace_update()
            && let Err(error) = self.named_workspace_store.save(
                &mut index,
                Some(&active_id),
                &name,
                &session,
                now_ms,
            )
        {
            tracing::warn!(%error, "could not update active named workspace");
        }
    }

    pub(super) fn apply_workspace_session(
        &mut self,
        session: crate::workspace_session::WorkspaceSession,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let session = session.sanitized();
        if let Some(profile) = self.active_profile.take() {
            self.clear_remote_services(&profile.id);
        }
        self.sidebar
            .update(cx, |sidebar, cx| sidebar.set_bound_server(None, cx));
        self.ai_panel
            .update(cx, |panel, cx| panel.set_profile(None, cx));
        self.clear_completion_catalogs(cx);
        self.silent_rollback_all_tabs(cx);
        self.forget_connections_asked(cx);
        self.tabs.clear();
        self.active_tab = 0;
        self.tab_counter = 0;
        // Tab ids restart from `tab-1`: a run outcome kept under an old id
        // would otherwise show on the new workspace's tab of the same id.
        self.tab_run_status.clear();
        self.status_run_owner = None;
        self.split = None;
        self.same_buffer_view = None;
        self.sidebar_visible = session.layout.object_explorer_visible;
        self.sidebar_width = session.layout.sidebar_width;
        self.results_pane = session.layout.effective_results_pane();
        self.results_height = session.layout.results_height;
        self.cell_detail_visible = session.layout.cell_detail_visible;
        self.cell_detail_width = session.layout.cell_detail_width;
        self.cell_detail_height = session.layout.cell_detail_height;
        self.notebook_layout = session
            .layout
            .notebook_layout
            .clone()
            .unwrap_or_default()
            .sanitized();
        self.ai_visible = session.layout.ai_assistant_visible;
        self.ai_width = session.layout.ai_assistant_width;
        self.ai_panel_width = clamp_ai_width(session.layout.ai_assistant_width);
        self.project_file_picker_root = session
            .layout
            .project_file_picker_root
            .as_deref()
            .map(PathBuf::from)
            .filter(|path| path.is_dir());
        self.sidebar.update(cx, |sidebar, cx| {
            sidebar.restore_panel(session.layout.sidebar_panel.as_deref(), cx);
        });

        let connection_store = ConnectionStore::global();
        let restore_policy = crate::preferences::TabPreferences::load().restore_policy;
        let (restore_tabs, selected) = crate::workspace_session::filter_tabs_for_restore(
            &session.tabs,
            session.selected_tab,
            restore_policy,
        );
        if restore_tabs.is_empty() {
            self.new_tab(cx, Some(super::DEFAULT_TAB_SQL.to_string()));
        } else {
            for tab_state in &restore_tabs {
                if let Some(path) = tab_state.notebook_path.as_ref() {
                    if self.notebook_tab_for_path(path).is_some() {
                        continue;
                    }
                    if crate::notebook::files::exists(path) {
                        self.open_notebook_from_path(path, cx);
                        self.offer_notebook_recovery(tab_state, cx);
                        if let Some(tab) = self.tabs.last_mut() {
                            tab.name = tab_state.title.clone();
                            tab.pinned = tab_state.pinned;
                            tab.user_named = tab_state.user_named;
                            tab.auto_named = !tab.user_named;
                            tab.ddl_panel_width = tab_state.ddl_panel_width;
                            #[cfg(not(target_arch = "wasm32"))]
                            {
                                tab.history_panel_width = tab_state.history_panel_width;
                            }
                            tab.connection_target =
                                restored_tab_connection_target(tab_state, |id| {
                                    connection_store.get(id).is_some()
                                });
                            tab.restored_connection_inert = tab.connection_target.is_some();
                            #[cfg(not(target_arch = "wasm32"))]
                            {
                                tab.result_cache_key = tab_state.result_cache_key.clone();
                            }
                        }
                    } else {
                        self.restore_missing_notebook_file(path, tab_state, cx);
                    }
                    continue;
                }
                if let Some(id) = tab_state.notebook_id.as_deref() {
                    self.restore_recovered_notebook(id, tab_state, cx);
                    continue;
                }
                let initial_text = match tab_state.file_path.as_deref() {
                    Some(path) => std::fs::read_to_string(path)
                        .ok()
                        .or_else(|| Some(String::new())),
                    None => tab_state.content.clone(),
                };
                self.new_tab(cx, initial_text);
                if let Some(tab) = self.tabs.last_mut() {
                    tab.name = tab_state.title.clone();
                    tab.file_path = tab_state.file_path.clone();
                    tab.pinned = tab_state.pinned;
                    tab.user_named = tab_state.user_named;
                    tab.apply_restored_auto_naming(tab_state);
                    tab.ddl_panel_width = tab_state.ddl_panel_width;
                    #[cfg(not(target_arch = "wasm32"))]
                    {
                        tab.history_panel_width = tab_state.history_panel_width;
                    }
                    tab.connection_target = restored_tab_connection_target(tab_state, |id| {
                        connection_store.get(id).is_some()
                    });
                    tab.restored_connection_inert = tab.connection_target.is_some();
                    tab.query_params = crate::query_params_strip::ParamStripState::from_persisted(
                        &tab_state.query_params,
                    );
                    #[cfg(not(target_arch = "wasm32"))]
                    {
                        tab.result_cache_key = tab_state.result_cache_key.clone();
                    }
                }
            }
        }
        self.active_tab = selected.min(self.tabs.len().saturating_sub(1));
        self.tab_counter = self
            .tabs
            .iter()
            .filter_map(|tab| {
                tab.auto_number
                    .or_else(|| crate::tabs::auto_title_number(&tab.name))
                    .map(|number| number as usize)
            })
            .max()
            .unwrap_or(self.tabs.len());
        self.seed_tab_navigation();
        self.sync_pinned_editor_languages(cx);

        if let Some(saved) = session.layout.editor_split {
            let axis = match saved.axis {
                crate::workspace_session::SplitMode::Vertical => {
                    Some(crate::editor_groups::SplitAxis::Vertical)
                }
                crate::workspace_session::SplitMode::Horizontal => {
                    Some(crate::editor_groups::SplitAxis::Horizontal)
                }
                crate::workspace_session::SplitMode::None => None,
            };
            if let Some(axis) = axis {
                if saved.same_buffer {
                    let split = crate::editor_groups::SplitState::new_same_buffer(
                        axis,
                        saved.active_first,
                        saved.first_size,
                    );
                    if split.is_valid(self.active_tab, self.tabs.len())
                        && let Some(tab) = self.tabs.get(self.active_tab)
                    {
                        let view = SqlEditor::new_shared_view(&tab.editor, cx);
                        cx.subscribe(&view, Self::handle_editor_event).detach();
                        self.same_buffer_view = Some(view);
                        self.split = Some(split);
                    }
                } else {
                    let split = crate::editor_groups::SplitState::new(
                        axis,
                        saved.other_tab,
                        saved.active_first,
                        saved.first_size,
                    );
                    if split.is_valid(self.active_tab, self.tabs.len()) {
                        self.split = Some(split);
                    }
                }
            }
        }
        if let Some(section) = session
            .layout
            .ai_assistant_section
            .as_deref()
            .and_then(AiSection::from_persisted_key)
        {
            self.ai_panel
                .update(cx, |panel, cx| panel.set_active_section(section, cx));
        }
        if let Some(sql) = session.layout.sql_to_kql_text.clone() {
            // Reopen the translator with its SQL, behind the restored tabs.
            let active = self.active_tab;
            self.open_sql_to_kql_tab(cx);
            if let Some(view) = self.tabs.last().and_then(|t| t.sql_to_kql.clone()) {
                view.update(cx, |v, cx| v.set_sql(sql, cx));
            }
            if active < self.tabs.len() - 1 {
                self.active_tab = active;
                // Opening the translator recorded it as the most recent
                // tab; the restored active tab is the real head, so
                // "previous tab" and the close successor start from it.
                self.record_tab_activation(active);
            }
        }
        self.set_editor_zoom(session.layout.editor_zoom, window, cx);
        self.sync_toolbar_to_active_tab();
        self.set_status(
            StatusLevel::Success,
            crate::localization::text("workspace.status.restored"),
        );
        cx.notify();
    }

    pub(super) fn open_workspace_dialog(
        &mut self,
        mode: WorkspaceDialogMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.named_workspace_index = self.named_workspace_store.load_index();
        let dialog =
            cx.new(|cx| WorkspaceDialog::new(mode, self.named_workspace_index.clone(), window, cx));
        cx.subscribe_in(&dialog, window, Self::handle_workspace_dialog_event)
            .detach();
        dialog.update(cx, |dialog, cx| dialog.focus_name(window, cx));
        self.overlays.workspace_dialog = Some(dialog);
        cx.notify();
    }

    pub(super) fn handle_workspace_dialog_event(
        &mut self,
        dialog: &Entity<WorkspaceDialog>,
        event: &WorkspaceDialogEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let now = chrono::Utc::now().timestamp_millis();
        let result = match event {
            WorkspaceDialogEvent::Save(name) => {
                let session = self.current_workspace_session(cx);
                self.named_workspace_store
                    .save(&mut self.named_workspace_index, None, name, &session, now)
                    .map(|_| crate::localization::text("workspace.status.saved"))
            }
            WorkspaceDialogEvent::Open(_) if self.has_pending_transactions() => {
                dialog.update(cx, |dialog, cx| {
                    dialog.set_error(
                        crate::localization::text("shell.transactions.workspace_blocked"),
                        cx,
                    )
                });
                return;
            }
            WorkspaceDialogEvent::Open(id) => {
                let Some(session) = self.named_workspace_store.load(id) else {
                    dialog.update(cx, |dialog, cx| {
                        dialog.set_error(
                            crate::localization::text("workspace.store.snapshot_corrupt"),
                            cx,
                        )
                    });
                    return;
                };
                match self
                    .named_workspace_store
                    .set_active(&mut self.named_workspace_index, Some(id))
                {
                    Ok(()) => {
                        self.apply_workspace_session(session, window, cx);
                        self.save_workspace_session(cx);
                        self.overlays.workspace_dialog = None;
                        return;
                    }
                    Err(error) => Err(error),
                }
            }
            WorkspaceDialogEvent::Rename { id, name } => self
                .named_workspace_store
                .rename(&mut self.named_workspace_index, id, name, now)
                .map(|_| crate::localization::text("workspace.status.renamed")),
            WorkspaceDialogEvent::Duplicate { id, name } => self
                .named_workspace_store
                .duplicate(&mut self.named_workspace_index, id, name, now)
                .map(|_| crate::localization::text("workspace.status.duplicated")),
            WorkspaceDialogEvent::Delete(id) => self
                .named_workspace_store
                .delete(&mut self.named_workspace_index, id)
                .map(|_| crate::localization::text("workspace.status.deleted")),
            #[cfg(not(target_arch = "wasm32"))]
            WorkspaceDialogEvent::ExportFile => {
                self.overlays.workspace_dialog = None;
                self.export_workspace_file(None, cx);
                return;
            }
            #[cfg(not(target_arch = "wasm32"))]
            WorkspaceDialogEvent::ImportFile => {
                self.overlays.workspace_dialog = None;
                self.import_workspace_file(cx);
                return;
            }
            WorkspaceDialogEvent::Close => {
                self.overlays.workspace_dialog = None;
                cx.notify();
                return;
            }
        };
        match result {
            Ok(message) => {
                self.set_status(StatusLevel::Success, message);
                self.named_workspace_index = self.named_workspace_store.load_index();
                dialog.update(cx, |dialog, cx| {
                    dialog.update_index(self.named_workspace_index.clone(), cx)
                });
                if matches!(event, WorkspaceDialogEvent::Save(_)) {
                    self.overlays.workspace_dialog = None;
                }
            }
            Err(error) => dialog.update(cx, |dialog, cx| dialog.set_error(error.to_string(), cx)),
        }
        cx.notify();
    }

    pub(super) fn handle_save_workspace_as(
        &mut self,
        _action: &SaveWorkspaceAs,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_workspace_dialog(WorkspaceDialogMode::SaveAs, window, cx);
    }

    pub(super) fn handle_open_workspace(
        &mut self,
        _action: &OpenWorkspace,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_workspace_dialog(WorkspaceDialogMode::Manage, window, cx);
    }

    pub(super) fn handle_manage_workspaces(
        &mut self,
        _action: &ManageWorkspaces,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_workspace_dialog(WorkspaceDialogMode::Manage, window, cx);
    }
}
