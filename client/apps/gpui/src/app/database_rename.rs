//! After a database rename runs successfully, everything that still names
//! the old database on that server follows it: query tabs pinned to it, the
//! active connection, and the saved connection's default database. When the
//! run is refused because other sessions use the database, the Rename dialog
//! comes back with a one-click "Retry and disconnect other sessions".

use super::*;

/// A rename whose run has not finished yet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PendingDatabaseRename {
    pub server_id: uuid::Uuid,
    pub old_name: String,
    pub new_name: String,
    pub database_type: sqlly_core::DatabaseType,
    /// The run already ended the other sessions first.
    pub disconnect_others: bool,
}

/// A rename and the run that carries it out. It holds for that run alone.
#[derive(Clone, Debug)]
pub(crate) struct RenameRun {
    rename: PendingDatabaseRename,
    tab_id: String,
    sql: String,
    /// The run in the tab's results, once it has begun.
    run: Option<u64>,
}

/// The new database name for something bound to (`profile_id`, `database`),
/// or `None` when the rename does not concern it.
pub(crate) fn renamed_database(
    rename: &PendingDatabaseRename,
    profile_id: uuid::Uuid,
    database: Option<&str>,
) -> Option<String> {
    (profile_id == rename.server_id && database == Some(rename.old_name.as_str()))
        .then(|| rename.new_name.clone())
}

/// The rename to offer again with "Retry and disconnect other sessions":
/// only when it failed because the database is in use and the failed run
/// did not already disconnect the other sessions.
pub(crate) fn in_use_retry_offer(
    rename: PendingDatabaseRename,
    error: &str,
) -> Option<PendingDatabaseRename> {
    (!rename.disconnect_others
        && sqlly_intel::metadata::database_ddl::is_database_in_use_error(
            rename.database_type,
            error,
        ))
    .then_some(rename)
}

impl AppView {
    /// Runs `sql`, which carries out `rename`, in the tab at `tab_idx`.
    pub(super) fn run_database_rename(
        &mut self,
        tab_idx: usize,
        rename: PendingDatabaseRename,
        sql: String,
        cx: &mut Context<Self>,
    ) {
        let Some(tab_id) = self.tabs.get(tab_idx).map(|tab| tab.id.clone()) else {
            return;
        };
        self.pending_database_rename = Some(RenameRun {
            rename,
            tab_id: tab_id.clone(),
            sql,
            run: None,
        });
        let refused = self.execute_or_refusal(tab_idx, execute::ExecuteOrigin::UserRun, cx);
        let results = self.tabs.get(tab_idx).map(|tab| tab.results.clone());
        let goes_on = results.is_some_and(|results| self.is_under_way(tab_idx, &results, cx));
        if refused.is_some() && !goes_on {
            self.forget_database_rename(&tab_id);
        }
    }

    /// What was to run in this tab is not run.
    pub(super) fn forget_database_rename(&mut self, tab_id: &str) {
        self.pending_database_rename
            .take_if(|pending| pending.tab_id == tab_id);
    }

    /// Whether the run that starts in this tab is a rename. Its text is sent as
    /// it was written, so that it is known again.
    pub(super) fn is_database_rename(&self, tab_idx: usize) -> bool {
        let tab_id = self.tabs.get(tab_idx).map(|tab| &tab.id);
        let pending = self.pending_database_rename.as_ref();
        pending.is_some_and(|pending| Some(&pending.tab_id) == tab_id && pending.run.is_none())
    }

    /// `sql` passed every question in this tab. Only the rename itself, on its
    /// own server, keeps the rename.
    pub(super) fn keep_database_rename_for(&mut self, tab_id: &str, sql: &str, server: uuid::Uuid) {
        let text = |sql: &str| sql.trim().trim_end_matches(';').trim_end().to_string();
        self.pending_database_rename.take_if(|pending| {
            pending.tab_id == tab_id
                && (pending.rename.server_id != server || text(&pending.sql) != text(sql))
        });
    }

    pub(super) fn database_rename_begins(&mut self, tab_idx: usize, run: u64) {
        let tab_id = self.tabs.get(tab_idx).map(|tab| &tab.id);
        if let Some(pending) = self.pending_database_rename.as_mut()
            && Some(&pending.tab_id) == tab_id
        {
            pending.run = Some(run);
        }
    }

    /// The rename that this run carried out, which has ended now.
    pub(super) fn take_database_rename(
        &mut self,
        tab_id: &str,
        run: u64,
    ) -> Option<PendingDatabaseRename> {
        self.pending_database_rename
            .take_if(|pending| pending.tab_id == tab_id && pending.run == Some(run))
            .map(|pending| pending.rename)
    }

    /// A rename run failed: drop the bookkeeping, and when the database was
    /// only in use, queue the retry offer for the next render.
    pub(super) fn fail_pending_database_rename(&mut self, tab_id: &str, run: u64, error: &str) {
        if let Some(rename) = self.take_database_rename(tab_id, run) {
            self.pending_rename_retry = in_use_retry_offer(rename, error);
        }
    }

    /// Reopen the Rename dialog with the retry button (needs a window, so it
    /// runs from render like the other queued prompts).
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn materialize_rename_retry(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.overlays.database_dialog.is_some() {
            return;
        }
        let Some(rename) = self.pending_rename_retry.take() else {
            return;
        };
        let is_active = self.active_profile.as_ref().is_some_and(|p| {
            p.id.0 == rename.server_id && p.database.as_deref() == Some(rename.old_name.as_str())
        });
        self.open_database_dialog(
            crate::database_dialog::DatabaseDialogMode::Rename {
                name: rename.old_name.clone(),
                is_active,
            },
            Some(rename.server_id),
            None,
            window,
            cx,
        );
        if let Some(dialog) = self.overlays.database_dialog.clone() {
            dialog.update(cx, |dialog, cx| {
                dialog.offer_disconnect_retry(&rename.old_name, &rename.new_name, window, cx)
            });
        }
    }

    pub(super) fn apply_database_rename(
        &mut self,
        rename: &PendingDatabaseRename,
        cx: &mut Context<Self>,
    ) {
        for tab_idx in 0..self.tabs.len() {
            let target = self.tabs[tab_idx].connection_target.as_mut();
            if let Some(target) = target
                && let Some(new_name) =
                    renamed_database(rename, target.profile_id, target.database.as_deref())
            {
                target.database = Some(new_name);
                self.connection_changed(tab_idx, cx);
            }
        }
        for results in self.tabs.iter().map(|tab| tab.results.clone()) {
            results.update(cx, |results, _| {
                if let Some(from) = results.rows_came_from()
                    && let Some(new_name) =
                        renamed_database(rename, from.id.0, from.database.as_deref())
                {
                    results.note_rows_database(new_name);
                }
                results.rename_staged_database(|place| {
                    renamed_database(rename, place.id.0, place.database.as_deref())
                });
            });
        }
        if let Some(profile) = self.active_profile.as_mut()
            && let Some(new_name) =
                renamed_database(rename, profile.id.0, profile.database.as_deref())
        {
            profile.database = Some(new_name);
        }
        self.ai_panel.update(cx, |panel, _| {
            if let Some(on) = panel.run_profile()
                && let Some(new_name) = renamed_database(rename, on.id.0, on.database.as_deref())
            {
                panel.database_was_renamed(new_name);
            }
        });
        let store = ConnectionStore::global();
        if let Some(mut saved) = store.get(rename.server_id)
            && let Some(new_name) = renamed_database(rename, saved.id.0, saved.database.as_deref())
        {
            saved.database = Some(new_name);
            store.update(rename.server_id, saved);
        }
        self.set_status(
            StatusLevel::Success,
            crate::localization::format(
                "shell.tools.database_renamed",
                &[
                    ("old_name", &rename.old_name),
                    ("new_name", &rename.new_name),
                ],
            ),
        );
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pending(db: sqlly_core::DatabaseType, disconnect_others: bool) -> PendingDatabaseRename {
        PendingDatabaseRename {
            server_id: uuid::Uuid::new_v4(),
            old_name: "shop".into(),
            new_name: "shop_v2".into(),
            database_type: db,
            disconnect_others,
        }
    }

    #[test]
    fn only_the_renamed_database_on_the_same_server_follows() {
        let server = uuid::Uuid::new_v4();
        let other = uuid::Uuid::new_v4();
        let rename = PendingDatabaseRename {
            server_id: server,
            ..pending(sqlly_core::DatabaseType::Postgres, false)
        };
        assert_eq!(
            renamed_database(&rename, server, Some("shop")),
            Some("shop_v2".to_string())
        );
        assert_eq!(renamed_database(&rename, server, Some("postgres")), None);
        assert_eq!(renamed_database(&rename, server, None), None);
        assert_eq!(renamed_database(&rename, other, Some("shop")), None);
        assert_eq!(renamed_database(&rename, server, Some("Shop")), None);
    }

    #[test]
    fn in_use_failures_offer_the_disconnecting_retry_once() {
        use sqlly_core::DatabaseType::{Postgres, SqlServer};
        let pg_in_use = "ERROR: database \"shop\" is being accessed by other users";
        let offer = in_use_retry_offer(pending(Postgres, false), pg_in_use).unwrap();
        assert_eq!(offer.new_name, "shop_v2", "the chosen name is kept");
        assert!(
            in_use_retry_offer(
                pending(SqlServer, false),
                "The database could not be exclusively locked to perform the operation. (code: 5030)"
            )
            .is_some()
        );
        // Already disconnecting: nothing more to offer.
        assert!(in_use_retry_offer(pending(Postgres, true), pg_in_use).is_none());
        // Any other failure: no offer.
        assert!(
            in_use_retry_offer(
                pending(Postgres, false),
                "ERROR: database \"shop_v2\" already exists"
            )
            .is_none()
        );
        assert!(
            in_use_retry_offer(pending(SqlServer, false), "Login failed for user 'x'.").is_none()
        );
    }
}
