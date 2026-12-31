use super::*;
use crate::sql_to_kql::{SqlToKqlEvent, SqlToKqlView};
use sqlly_lang::sqlmodel::DatabaseType;

/// The saved Kusto connection a translated tab is pinned to when the active
/// connection is not one. The most recently connected cluster is the one the
/// user is working in. With no such history a single saved cluster is the
/// only candidate; with several, picking one could send Run to the wrong
/// (possibly production) cluster, so the tab stays unbound.
pub(super) fn translated_tab_connection(
    profiles: Vec<ConnectionProfile>,
) -> Option<ConnectionProfile> {
    let mut kusto: Vec<ConnectionProfile> = profiles
        .into_iter()
        .filter(|p| p.database_type.is_kql())
        .collect();
    if let Some(recent) = kusto
        .iter()
        .filter(|p| p.status.last_connected_at.is_some())
        .max_by_key(|p| p.status.last_connected_at)
    {
        return Some(recent.clone());
    }
    if kusto.len() == 1 { kusto.pop() } else { None }
}

/// The language a tab's editor speaks: the tab's own language when it has
/// one (translated KQL), else its connection's, else T-SQL. A KQL tab on a
/// KQL connection takes that connection's exact dialect.
pub(super) fn tab_language(
    language_override: Option<DatabaseType>,
    connection: Option<DatabaseType>,
) -> DatabaseType {
    match (language_override, connection) {
        (Some(lang), Some(conn)) if lang.is_kql() && conn.is_kql() => conn,
        (Some(lang), _) => lang,
        (None, conn) => conn.unwrap_or(DatabaseType::SqlServer),
    }
}

/// KQL text must never be sent to a connection that does not speak KQL.
/// With no connection at all Run reports that itself.
pub(super) fn kql_text_on_foreign_connection(
    language_override: Option<DatabaseType>,
    connection: Option<DatabaseType>,
) -> bool {
    language_override.is_some_and(|lang| lang.is_kql())
        && connection.is_some_and(|conn| !conn.is_kql())
}

impl AppView {
    pub(super) fn handle_sql_to_kql_translator(
        &mut self,
        _action: &SqlToKqlTranslator,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_sql_to_kql_tab(cx);
    }

    /// Open the SQL to KQL translator, or switch to it when one is already
    /// open. It is local and connection-free, so one tab serves the window.
    pub(super) fn open_sql_to_kql_tab(&mut self, cx: &mut Context<Self>) {
        if let Some(existing) = self.tabs.iter().position(|t| t.sql_to_kql.is_some()) {
            self.active_tab = existing;
            self.record_tab_activation(existing);
            self.retarget_same_buffer_view(cx);
            self.sync_toolbar_to_active_tab();
            cx.notify();
            return;
        }

        let sql_editor = self.make_cell_editor(None, cx);
        // The translator's SQL is kept in the session; save it as it changes.
        cx.subscribe(
            &sql_editor,
            |this, _, event: &crate::editor::SqlEditorEvent, cx| {
                if matches!(event, crate::editor::SqlEditorEvent::Change) {
                    this.schedule_session_autosave(cx);
                }
            },
        )
        .detach();
        let view = cx.new(|cx| SqlToKqlView::new(sql_editor, None, cx));
        cx.subscribe(&view, Self::handle_sql_to_kql_event).detach();

        let editor = cx.new(SqlEditor::new);
        let results = cx.new(ResultsView::new);
        self.tab_counter += 1;
        let mut tab = QueryTab::new(
            format!("tab-{}", self.tab_counter),
            crate::localization::text("sql_to_kql.tab_title"),
            editor,
            results,
        );
        tab.auto_named = false;
        tab.sql_to_kql = Some(view);
        self.tabs.push(tab);
        self.active_tab = self.tabs.len() - 1;
        self.record_tab_activation(self.active_tab);
        self.retarget_same_buffer_view(cx);
        self.sync_toolbar_to_active_tab();
        cx.notify();
    }

    /// The translator never runs anything, so its tab shows no query command
    /// bar (connection, Run, transaction controls) under the tab strip.
    pub(super) fn active_tab_hides_command_bar(&self) -> bool {
        // A Lance tab is its own workbench and never shows the query bar.
        self.active_tab().is_some_and(|tab| tab.is_lance())
            || self.split.is_none()
                && self
                    .active_tab()
                    // Tool tabs have no SQL editor to run (DDL view, Security
                    // Simulator, Fabric Studio, the translator, and Extent X-ray,
                    // which loads through its own buttons), so none offers Run or
                    // the query connection pickers. A split keeps the bar so both
                    // panes stay put when focus moves between them.
                    .is_some_and(|tab| tab.is_tool_tab())
    }

    /// The connection the status bar describes: none while the translator,
    /// Fabric Studio, Report Servers or an access review is the active tab.
    /// None of them uses the active connection, so the previous query tab's server, database and
    /// environment there would read as its own.
    pub(super) fn status_bar_profile(&self) -> Option<&ConnectionProfile> {
        if self.active_tab().is_some_and(|tab| {
            tab.sql_to_kql.is_some()
                || tab.fabric_studio.is_some()
                || tab.is_report_servers()
                || tab.is_kusto_studio()
                || tab.access_review_view().is_some()
        }) {
            return None;
        }
        self.active_profile.as_ref()
    }

    /// A new tab holding translated KQL must not inherit a SQL Server (or
    /// other) active connection. It keeps the active connection when that
    /// one speaks KQL; otherwise it is pinned to the saved Kusto connection
    /// [`translated_tab_connection`] picks (idle until Run, like a restored
    /// pin) or left unbound. Either way the tab is marked as holding KQL, so
    /// its editor speaks KQL whatever connection is active and Run refuses
    /// to send it to a SQL database.
    pub(super) fn bind_translated_tab_to_kusto(&mut self, cx: &mut Context<Self>) {
        let active_kql = self
            .active_profile
            .as_ref()
            .map(|p| p.database_type)
            .filter(|t| t.is_kql());
        let kusto = if active_kql.is_some() {
            None
        } else {
            translated_tab_connection(crate::connection::ConnectionStore::global().list())
        };
        let Some(tab) = self.tabs.get_mut(self.active_tab) else {
            return;
        };
        if active_kql.is_none() {
            tab.connection_target = kusto.as_ref().map(|p| crate::tabs::TabConnectionTarget {
                profile_id: p.id.0,
                database: p.database.clone(),
            });
            tab.restored_connection_inert = tab.connection_target.is_some();
            tab.connection_unchosen = true;
        }
        let database_type = active_kql
            .or(kusto.map(|p| p.database_type))
            .unwrap_or(sqlly_lang::sqlmodel::DatabaseType::Kusto);
        tab.language_override = Some(database_type);
        tab.editor
            .clone()
            .update(cx, |e, cx| e.set_database_type(database_type, cx));
    }

    /// Tell the user a translated KQL tab will not run on a SQL connection.
    pub(super) fn report_kql_tab_needs_kusto_connection(&mut self, cx: &mut Context<Self>) {
        self.set_status(
            StatusLevel::Info,
            crate::localization::text("sql_to_kql.status.kql_tab_needs_kusto_connection"),
        );
        cx.notify();
    }

    /// Whether running tab `tab_idx` would send KQL to a connection that
    /// does not speak it: the tab came from the translator and its
    /// connection (its pin, else the active one) is a SQL database.
    pub(super) fn kql_tab_on_foreign_connection(&self, tab_idx: usize, cx: &Context<Self>) -> bool {
        self.tabs.get(tab_idx).is_some_and(|tab| {
            kql_text_on_foreign_connection(
                tab.language_override,
                self.tab_connection_database_type(tab, cx),
            )
        })
    }

    /// Refuse Run for a translated tab on a non-KQL connection, saying why.
    /// Returns `true` when the run was refused.
    pub(super) fn refuse_kql_tab_on_foreign_connection(
        &mut self,
        tab_idx: usize,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.kql_tab_on_foreign_connection(tab_idx, cx) {
            return false;
        }
        self.pending.run_statement_offset = None;
        self.report_kql_tab_needs_kusto_connection(cx);
        true
    }

    pub(super) fn handle_sql_to_kql_event(
        &mut self,
        _view: Entity<SqlToKqlView>,
        event: &SqlToKqlEvent,
        cx: &mut Context<Self>,
    ) {
        match event {
            SqlToKqlEvent::OpenInNewTab(kql) => {
                self.new_tab(cx, Some(kql.clone()));
                self.bind_translated_tab_to_kusto(cx);
                cx.notify();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_core::{SecretProvider, SecretRef};

    fn profile(
        name: &str,
        engine: DatabaseType,
        connected_hours_ago: Option<i64>,
    ) -> ConnectionProfile {
        let mut p = ConnectionProfile::sql_login(
            name,
            "localhost",
            "u",
            SecretRef {
                provider: SecretProvider::InMemory,
                key: "k".into(),
            },
        );
        p.database_type = engine;
        p.status.last_connected_at =
            connected_hours_ago.map(|h| chrono::Utc::now() - chrono::Duration::hours(h));
        p
    }

    #[test]
    fn a_translated_tab_pins_the_most_recently_connected_cluster() {
        let picked = translated_tab_connection(vec![
            profile("sql", DatabaseType::SqlServer, Some(0)),
            profile("old", DatabaseType::Kusto, Some(48)),
            profile("recent", DatabaseType::Kusto, Some(1)),
            profile("never", DatabaseType::Kusto, None),
        ])
        .expect("a recent cluster");
        assert_eq!(picked.name, "recent");
    }

    #[test]
    fn a_single_saved_cluster_is_pinned_and_several_untouched_ones_are_not() {
        let one = translated_tab_connection(vec![
            profile("sql", DatabaseType::SqlServer, Some(0)),
            profile("only", DatabaseType::Kusto, None),
        ]);
        assert_eq!(one.map(|p| p.name), Some("only".to_string()));
        // Store order must not decide which cluster a Run reaches.
        let several = translated_tab_connection(vec![
            profile("prod", DatabaseType::Kusto, None),
            profile("dev", DatabaseType::Kusto, None),
        ]);
        assert!(several.is_none());
        assert!(
            translated_tab_connection(vec![profile("sql", DatabaseType::SqlServer, Some(0))])
                .is_none()
        );
    }

    #[test]
    fn a_translated_tab_keeps_speaking_kql_on_any_connection() {
        let kql = Some(DatabaseType::Kusto);
        // Unbound, with SQL Server active: still KQL, not T-SQL.
        assert_eq!(
            tab_language(kql, Some(DatabaseType::SqlServer)),
            DatabaseType::Kusto
        );
        assert_eq!(tab_language(kql, None), DatabaseType::Kusto);
        assert_eq!(
            tab_language(kql, Some(DatabaseType::Kusto)),
            DatabaseType::Kusto
        );
        // Ordinary tabs follow their connection as before.
        assert_eq!(
            tab_language(None, Some(DatabaseType::Postgres)),
            DatabaseType::Postgres
        );
        assert_eq!(tab_language(None, None), DatabaseType::SqlServer);
    }

    #[test]
    fn kql_is_never_run_against_a_sql_connection() {
        let kql = Some(DatabaseType::Kusto);
        assert!(kql_text_on_foreign_connection(
            kql,
            Some(DatabaseType::SqlServer)
        ));
        assert!(kql_text_on_foreign_connection(
            kql,
            Some(DatabaseType::Postgres)
        ));
        assert!(!kql_text_on_foreign_connection(
            kql,
            Some(DatabaseType::Kusto)
        ));
        // Not connected: Run's own "not connected" path answers.
        assert!(!kql_text_on_foreign_connection(kql, None));
        // A tab with no language of its own is never refused here.
        assert!(!kql_text_on_foreign_connection(
            None,
            Some(DatabaseType::SqlServer)
        ));
    }
}
