use super::*;
use crate::lance::model::{LanceCheckout, LanceSection};
use crate::schema_tree::lance_menu::{self, LanceMenuAction};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LanceTableTarget {
    pub profile_id: uuid::Uuid,
    pub table: String,
    pub version: Option<u64>,
    pub checkout: Option<LanceCheckout>,
}

impl LanceTableTarget {
    fn new(
        profile: &ConnectionProfile,
        table: &str,
        version: Option<u64>,
        checkout: Option<&LanceCheckout>,
    ) -> Self {
        Self {
            profile_id: profile.id.0,
            table: table.to_string(),
            version: checkout.map_or(version, LanceCheckout::main_version),
            checkout: checkout.cloned(),
        }
    }

    fn matches(&self, view: &crate::lance::LanceTableView) -> bool {
        self.profile_id == view.profile().id.0
            && self.table == view.table()
            && self.version == view.requested_version()
            && self.checkout.as_ref() == view.checkout()
    }
}

/// Where an explorer action lands inside the Lance table tab.
pub(crate) fn lance_action_section(action: LanceMenuAction) -> Option<LanceSection> {
    Some(match action {
        LanceMenuAction::Browse => LanceSection::Data,
        LanceMenuAction::Overview => LanceSection::Overview,
        LanceMenuAction::InspectSchema => LanceSection::Schema,
        LanceMenuAction::RunSearch => LanceSection::SearchLab,
        LanceMenuAction::CompareVersions => LanceSection::TimeMachine,
        LanceMenuAction::CreateIndex => LanceSection::Indexes,
        LanceMenuAction::Export => LanceSection::Export,
        LanceMenuAction::OpenSource => LanceSection::Media,
        LanceMenuAction::OpenRef | LanceMenuAction::OpenVersion => LanceSection::Data,
        LanceMenuAction::NewSqlQuery
        | LanceMenuAction::NewTable
        | LanceMenuAction::ExplainSql
        | LanceMenuAction::CopySelectSql
        | LanceMenuAction::CopyPythonCode => return None,
    })
}

impl AppView {
    pub(super) fn open_lance_table(
        &mut self,
        profile: ConnectionProfile,
        table: String,
        version: Option<u64>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> usize {
        self.open_lance_table_at(profile, table, version, None, window, cx)
    }

    /// Opens (or focuses) the tab for `table` at `version`, or at a tag or
    /// branch when `checkout` is set. Either way the tab is read-only and
    /// shows the historical banner.
    pub(super) fn open_lance_table_at(
        &mut self,
        profile: ConnectionProfile,
        table: String,
        version: Option<u64>,
        checkout: Option<LanceCheckout>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> usize {
        let target = LanceTableTarget::new(&profile, &table, version, checkout.as_ref());
        if let Some(index) = self.tabs.iter().position(|tab| {
            tab.lance_view
                .as_ref()
                .is_some_and(|view| target.matches(view.read(cx)))
        }) {
            self.select_tab(index, cx);
            if let Some(view) = &self.tabs[index].lance_view {
                view.update(cx, |view, cx| view.request_focus(cx));
            }
            return index;
        }

        let view = cx.new(|cx| match checkout {
            Some(checkout) => crate::lance::LanceTableView::at_checkout(
                profile.clone(),
                table.clone(),
                checkout,
                window,
                cx,
            ),
            None => crate::lance::LanceTableView::new(
                profile.clone(),
                table.clone(),
                version,
                window,
                cx,
            ),
        });
        let title = view.read(cx).tab_title();
        self.push_lance_tab(view, &profile, title, window, cx)
    }

    /// The palette's "New Lance table": the active Lance tab's connection,
    /// else the active connection, else the explorer selection's connection,
    /// when it is a Lance one.
    pub(super) fn open_lance_new_table_from_palette(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let profile = self
            .active_lance_view()
            .map(|view| view.read(cx).profile().clone())
            .or_else(|| self.active_profile.clone())
            .filter(|profile| profile.database_type.is_lance())
            .or_else(|| {
                let context = self
                    .sidebar
                    .read(cx)
                    .explorer_action_context_for_selection(cx)?;
                context
                    .profile
                    .as_deref()
                    .cloned()
                    .or_else(|| {
                        self.resolve_explorer_target(
                            context.server_id.as_ref(),
                            context.database.as_deref(),
                            cx,
                        )
                    })
                    .filter(|profile| profile.database_type.is_lance())
            });
        match profile {
            Some(profile) if profile.lance_remote.is_some() => {
                self.set_status(
                    StatusLevel::Info,
                    crate::localization::text("lance.disabled_reason.cloud_read_only"),
                );
                cx.notify();
            }
            Some(profile) if !lance_menu::profile_writable(&profile) => {
                self.set_status(
                    StatusLevel::Info,
                    crate::localization::text("lance.disabled_reason.writes_off"),
                );
                cx.notify();
            }
            Some(profile) => {
                let kind = self.status_kind;
                self.open_lance_new_table(profile, window, cx);
                if let Some(ready) = status_after_new_table_opened(kind) {
                    self.set_status(StatusLevel::Info, ready);
                }
            }
            None => {
                self.set_status_with_kind(
                    StatusLevel::Info,
                    AppStatusKind::NewLanceTableNeedsConnection,
                    crate::localization::text("lance.table.new_table_needs_connection"),
                );
                cx.notify();
            }
        }
    }

    /// Opens (or focuses) a "New Lance table" tab on `profile`: the Tables
    /// create form, with no table read until one is created.
    pub(super) fn open_lance_new_table(
        &mut self,
        profile: ConnectionProfile,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> usize {
        if let Some(index) = self.tabs.iter().position(|tab| {
            tab.lance_view.as_ref().is_some_and(|view| {
                let view = view.read(cx);
                view.is_new_table() && view.profile().id == profile.id
            })
        }) {
            self.select_tab(index, cx);
            return index;
        }
        let view =
            cx.new(|cx| crate::lance::LanceTableView::for_new_table(profile.clone(), window, cx));
        let title = view.read(cx).tab_title();
        self.push_lance_tab(view, &profile, title, window, cx)
    }

    fn push_lance_tab(
        &mut self,
        view: Entity<crate::lance::LanceTableView>,
        profile: &ConnectionProfile,
        title: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> usize {
        if self.split.is_some() {
            self.close_split(cx);
        }
        self.tab_counter += 1;
        let editor = self.make_cell_editor(None, cx);
        let results = self.make_cell_results(&editor, cx);
        cx.subscribe_in(&view, window, Self::handle_lance_table_event)
            .detach();
        let mut tab = QueryTab::new(format!("tab-{}", self.tab_counter), title, editor, results);
        tab.auto_named = false;
        tab.user_named = false;
        tab.connection_target = Some(crate::tabs::TabConnectionTarget {
            profile_id: profile.id.0,
            database: profile
                .database
                .clone()
                .filter(|database| !database.is_empty()),
        });
        tab.lance_view = Some(view.clone());
        self.tabs.push(tab);
        self.active_tab = self.tabs.len() - 1;
        self.record_tab_activation(self.active_tab);
        self.sync_toolbar_to_active_tab();
        self.save_workspace_session(cx);
        view.update(cx, |view, cx| view.request_focus(cx));
        cx.notify();
        self.active_tab
    }

    pub(super) fn open_lance_dataset_editor(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_new_connection_editor(window, cx);
        if let Some(editor) = self.overlays.connection_editor.clone() {
            editor.update(cx, |editor, cx| editor.select_lance(window, cx));
        }
    }

    pub(super) fn active_lance_view(&self) -> Option<Entity<crate::lance::LanceTableView>> {
        self.tabs.get(self.active_tab)?.lance_view.clone()
    }

    fn handle_lance_table_event(
        &mut self,
        view: &Entity<crate::lance::LanceTableView>,
        event: &crate::lance::LanceTableEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            crate::lance::LanceTableEvent::OpenVersion(version) => {
                let profile = view.read(cx).profile().clone();
                let table = view.read(cx).table().to_string();
                self.open_lance_table(profile, table, Some(*version), window, cx);
            }
            crate::lance::LanceTableEvent::OpenCheckout(checkout) => {
                let profile = view.read(cx).profile().clone();
                let table = view.read(cx).table().to_string();
                self.open_lance_table_at(profile, table, None, Some(checkout.clone()), window, cx);
            }
            crate::lance::LanceTableEvent::TablesChanged => {
                let profile_id = view.read(cx).profile().id.0;
                self.refresh_schema_after_change(profile_id, cx);
            }
            crate::lance::LanceTableEvent::OpenSql(sql) => {
                let profile = view.read(cx).profile().clone();
                self.open_lance_sql(profile, sql.clone(), cx);
            }
            crate::lance::LanceTableEvent::WriteOptInRequested => {
                let profile_id = view.read(cx).profile().id.0;
                self.open_connection_editor(profile_id, window, cx);
            }
            crate::lance::LanceTableEvent::Committed(receipt) => {
                self.set_status(
                    StatusLevel::Success,
                    crate::lance::management::commit_succeeded_text(
                        receipt.affected_rows,
                        receipt.old_version,
                        receipt.new_version,
                    ),
                );
                cx.notify();
            }
            crate::lance::LanceTableEvent::Exported(receipt) => {
                self.set_status(
                    StatusLevel::Success,
                    crate::localization::format(
                        "lance.table.export_succeeded",
                        &[
                            (
                                "row_count",
                                &crate::localization::count(receipt.rows_written),
                            ),
                            ("destination", &receipt.destination.display().to_string()),
                        ],
                    ),
                );
                cx.notify();
            }
            crate::lance::LanceTableEvent::CatalogCommitted(receipt) => {
                if view.read(cx).is_new_table() {
                    let profile = view.read(cx).profile().clone();
                    self.open_lance_table(profile, receipt.table.clone(), None, window, cx);
                }
                self.set_status(
                    StatusLevel::Success,
                    crate::localization::format(
                        "lance.table.catalog_commit_succeeded",
                        &[
                            ("summary", &receipt.summary),
                            ("table_name", &receipt.table),
                            (
                                "new_version",
                                &receipt
                                    .new_version
                                    .map_or_else(|| "?".to_string(), |version| version.to_string()),
                            ),
                        ],
                    ),
                );
                cx.notify();
            }
            crate::lance::LanceTableEvent::Restored(receipt) => {
                self.set_status(
                    StatusLevel::Success,
                    crate::localization::format(
                        "lance.table.restore_succeeded",
                        &[
                            (
                                "restored_version",
                                &receipt
                                    .restored_version
                                    .map_or_else(|| "?".to_string(), |version| version.to_string()),
                            ),
                            ("new_version", &receipt.new_version.to_string()),
                        ],
                    ),
                );
                cx.notify();
            }
        }
    }
}

impl AppView {
    /// Opens a normal SQLLY query tab bound to the Lance connection: the
    /// shared editor, history, result grid and cancellation, executing
    /// read-only DataFusion SQL through the Lance adapter.
    fn open_lance_sql(&mut self, profile: ConnectionProfile, sql: String, cx: &mut Context<Self>) {
        let name = profile.name.clone();
        self.with_explorer_target_active(Some(profile), cx, move |app, cx| {
            app.new_tab(cx, Some(sql));
            app.set_status(
                StatusLevel::Info,
                crate::localization::format(
                    "lance.sql.editor_opened",
                    &[("connection_name", &name)],
                ),
            );
            cx.notify();
        });
    }

    /// A Lance explorer menu action (table or tag/branch node).
    pub(super) fn handle_lance_explorer_action(
        &mut self,
        action: LanceMenuAction,
        context: &ExplorerActionContext,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(profile) = context.profile.as_deref().cloned().or_else(|| {
            self.resolve_explorer_target(
                context.server_id.as_ref(),
                context.database.as_deref(),
                cx,
            )
        }) else {
            return;
        };
        if action == LanceMenuAction::NewTable {
            self.open_lance_new_table(profile, window, cx);
            return;
        }
        let reference = match &context.kind {
            crate::schema_tree::NodeKind::LanceRef(node) => Some(node.clone()),
            _ => None,
        };
        let version = match &context.kind {
            crate::schema_tree::NodeKind::DatasetVersion(node) => Some(node.version),
            _ => None,
        };
        let Some(table) = reference
            .as_ref()
            .map(|node| node.table.clone())
            .or_else(|| context.table.clone())
            .or_else(|| context.name.clone())
        else {
            return;
        };
        match action {
            LanceMenuAction::NewSqlQuery | LanceMenuAction::ExplainSql => {
                let sql = lance_menu::select_sql(&table, action == LanceMenuAction::ExplainSql);
                self.open_lance_sql(profile, sql, cx);
            }
            LanceMenuAction::CopySelectSql | LanceMenuAction::CopyPythonCode => {
                let text = if action == LanceMenuAction::CopySelectSql {
                    lance_menu::select_sql(&table, false)
                } else {
                    lance_menu::python_code(&profile, &table)
                };
                cx.write_to_clipboard(gpui::ClipboardItem::new_string(text));
                self.set_status(
                    StatusLevel::Success,
                    crate::localization::text("lance.explorer.code_copied"),
                );
                cx.notify();
            }
            LanceMenuAction::CompareVersions if version.is_some() => {
                // An explorer version row: the current table's Time Machine,
                // comparing the current version with that one.
                let index = self.open_lance_table_at(profile, table, None, None, window, cx);
                if let (Some(to), Some(view)) = (
                    version,
                    self.tabs.get(index).and_then(|tab| tab.lance_view.clone()),
                ) {
                    view.update(cx, |view, cx| view.compare_versions(None, to, cx));
                }
            }
            _ => {
                let checkout = reference.as_ref().map(|node| node.checkout());
                // A version node opens that retained version read-only (with
                // the historical banner); the current head opens as head.
                let version = version.filter(|_| {
                    !matches!(
                        &context.kind,
                        crate::schema_tree::NodeKind::DatasetVersion(node) if node.is_current
                    )
                });
                let index = self.open_lance_table_at(profile, table, version, checkout, window, cx);
                let section = lance_action_section(action);
                if let Some(view) = self.tabs.get(index).and_then(|tab| tab.lance_view.clone()) {
                    view.update(cx, |view, cx| match action {
                        LanceMenuAction::CreateIndex => view.show_maintenance(cx),
                        _ => {
                            if let Some(section) = section {
                                view.show_section(section, cx);
                            }
                        }
                    });
                }
            }
        }
    }
}

/// The status once the palette opened a New Lance table tab: an earlier
/// "select a LanceDB connection first" hint is answered, so the line goes
/// back to Ready instead of contradicting the tab that just opened. Any
/// other message is left alone.
fn status_after_new_table_opened(current: AppStatusKind) -> Option<String> {
    (current == AppStatusKind::NewLanceTableNeedsConnection)
        .then(|| crate::localization::text("shell.status.ready"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opening_the_new_table_tab_clears_the_stale_connection_hint() {
        assert_eq!(
            status_after_new_table_opened(AppStatusKind::NewLanceTableNeedsConnection),
            Some(crate::localization::text("shell.status.ready"))
        );
        assert_eq!(status_after_new_table_opened(AppStatusKind::Other), None);
    }

    #[test]
    fn target_identity_includes_profile_table_and_version() {
        let profile = ConnectionProfile::sql_login(
            "local",
            "/tmp/chunks.lance",
            "",
            sqlly_core::SecretRef {
                provider: sqlly_core::SecretProvider::InMemory,
                key: String::new(),
            },
        );
        let target = LanceTableTarget::new(&profile, "chunks", Some(3), None);
        assert_eq!(target.profile_id, profile.id.0);
        assert_eq!(target.table, "chunks");
        assert_eq!(target.version, Some(3));
        assert_ne!(
            target,
            LanceTableTarget::new(&profile, "chunks", Some(4), None)
        );
        assert_ne!(
            target,
            LanceTableTarget::new(&profile, "documents", Some(3), None)
        );
        let tag = LanceCheckout::tag("release", None, 3);
        let tagged = LanceTableTarget::new(&profile, "chunks", None, Some(&tag));
        assert_eq!(tagged.version, Some(3), "a main tag pins its version");
        assert_ne!(tagged, target, "the tag tab is its own tab");
        let branch = LanceCheckout::branch("exp");
        let branched = LanceTableTarget::new(&profile, "chunks", Some(9), Some(&branch));
        assert_eq!(
            branched.version, None,
            "branch versions are not main versions"
        );
    }

    #[test]
    fn explorer_actions_land_in_their_sections() {
        assert_eq!(
            lance_action_section(LanceMenuAction::RunSearch),
            Some(LanceSection::SearchLab)
        );
        assert_eq!(
            lance_action_section(LanceMenuAction::CompareVersions),
            Some(LanceSection::TimeMachine)
        );
        assert_eq!(
            lance_action_section(LanceMenuAction::Overview),
            Some(LanceSection::Overview)
        );
        // Exporting is a read: it lands on Browse → Export.
        assert_eq!(
            lance_action_section(LanceMenuAction::Export),
            Some(LanceSection::Export)
        );
        assert_eq!(lance_action_section(LanceMenuAction::NewSqlQuery), None);
        assert_eq!(lance_action_section(LanceMenuAction::CopyPythonCode), None);
    }
}
