use super::*;
use crate::fabric_studio::{FabricStudioEvent, FabricStudioView, LiveAccess};

impl AppView {
    pub(super) fn handle_fabric_studio(
        &mut self,
        _action: &FabricStudio,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_fabric_studio_tab(window, cx);
    }

    /// Opens (or focuses) the single Fabric Studio tab. It is not bound to a
    /// database connection: it signs in with an Entra account of its own.
    pub(super) fn open_fabric_studio_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(existing) = self.tabs.iter().position(|t| t.fabric_studio.is_some()) {
            self.active_tab = existing;
            self.retarget_same_buffer_view(cx);
            self.sync_toolbar_to_active_tab();
            cx.notify();
            return;
        }

        let accounts = self.fabric_studio_accounts();
        let live = LiveAccess {
            accounts,
            provider: self.entra_sql_token_provider.clone(),
        };
        let view = cx.new(|cx| FabricStudioView::new(Some(live), window, cx));
        cx.subscribe_in(&view, window, Self::handle_fabric_studio_event)
            .detach();

        let editor = cx.new(SqlEditor::new);
        let results = cx.new(ResultsView::new);
        self.tab_counter += 1;
        let mut tab = QueryTab::new(
            format!("tab-{}", self.tab_counter),
            crate::localization::text("fabric_studio.tab_title"),
            editor,
            results,
        );
        tab.auto_named = false;
        tab.fabric_studio = Some(view);
        self.tabs.push(tab);
        self.active_tab = self.tabs.len() - 1;
        self.retarget_same_buffer_view(cx);
        self.sync_toolbar_to_active_tab();
        cx.notify();
    }

    fn fabric_studio_accounts(&self) -> Vec<sqlly_core::EntraAccountBinding> {
        self.entra_accounts_registry
            .list()
            .into_iter()
            .map(|a| sqlly_core::EntraAccountBinding {
                account_id: a.id.0.clone(),
                tenant_id: a.tenant_id.clone(),
                username: Some(a.username.clone()),
            })
            .collect()
    }

    /// Pushes the current Entra account list into every open Fabric Studio
    /// tab, so an account signed in after the tab opened can be used.
    pub(super) fn refresh_fabric_studio_accounts(&mut self, cx: &mut Context<Self>) {
        let accounts = self.fabric_studio_accounts();
        for tab in &self.tabs {
            if let Some(view) = tab.fabric_studio.clone() {
                let accounts = accounts.clone();
                view.update(cx, |v, cx| v.set_accounts(accounts, cx));
            }
        }
    }

    fn handle_fabric_studio_event(
        &mut self,
        _view: &Entity<FabricStudioView>,
        event: &FabricStudioEvent,
        #[allow(unused_variables)] window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            FabricStudioEvent::OpenSqlInNewTab(sql) => {
                self.new_tab(cx, Some(sql.clone()));
                cx.notify();
            }
            FabricStudioEvent::OpenEndpointSql { conn, sql } => {
                self.open_fabric_endpoint_sql(conn, sql.clone(), cx);
            }
            FabricStudioEvent::OpenEndpointKql { conn, kql } => {
                self.open_fabric_endpoint_kql(conn, kql.clone(), cx);
            }
            FabricStudioEvent::OpenDuckDbQuery { title, sql } => {
                self.new_tab(cx, Some(sql.clone()));
                if let Some(tab) = self.tabs.get_mut(self.active_tab) {
                    tab.name = title.clone();
                    tab.auto_named = false;
                }
                self.set_status(
                    StatusLevel::Info,
                    crate::localization::format(
                        "fabric_studio.table_health.duckdb_tab_opened",
                        &[("title", title.as_str())],
                    ),
                );
                cx.notify();
            }
            FabricStudioEvent::ReadEndpointColumns {
                lakehouse,
                generation,
                conn,
                tables,
            } => {
                self.read_fabric_endpoint_columns(
                    _view.clone(),
                    lakehouse.clone(),
                    *generation,
                    conn,
                    tables.clone(),
                    cx,
                );
            }
            FabricStudioEvent::RunPanelQuery {
                section,
                request,
                generation,
                conn,
                sql,
                row_cap,
            } => self.run_fabric_panel_query(
                _view.clone(),
                (*section, *request, *generation),
                conn,
                sql.clone(),
                *row_cap,
                cx,
            ),
            FabricStudioEvent::ReadEndpointSql {
                store,
                request,
                conn,
            } => {
                self.read_fabric_endpoint_sql(_view.clone(), store.clone(), *request, conn, cx);
            }
            FabricStudioEvent::ManageAccounts => {
                #[cfg(not(target_arch = "wasm32"))]
                self.handle_show_entra_account_dialog(&ShowEntraAccountDialog, window, cx);
            }
        }
    }

    /// Runs a section's read on an item's SQL endpoint and hands the first
    /// result set, or the error, back with the `(section, request,
    /// generation)` it was asked with. The connection is not saved.
    fn run_fabric_panel_query(
        &mut self,
        view: Entity<FabricStudioView>,
        (section, request, generation): (crate::fabric_studio::state::Section, u64, u64),
        conn: &crate::fabric_studio::endpoint::EndpointConnection,
        sql: String,
        row_cap: usize,
        cx: &mut Context<Self>,
    ) {
        let profile = crate::fabric_studio::endpoint::panel_query_profile(
            &ConnectionStore::global().list(),
            conn,
        );
        let services = self.services_for_profile(&profile);
        let read = async move {
            let outcome =
                crate::tool_dialog::execute_collect_with_cap(&services, &profile, &sql, row_cap)
                    .await;
            match outcome.error {
                Some(error) => Err(error),
                None => Ok(outcome.sets.into_iter().next().unwrap_or_default()),
            }
        };
        #[cfg(not(target_arch = "wasm32"))]
        let task = cx.background_spawn(async move { crate::tokio_handle().block_on(read) });
        #[cfg(target_arch = "wasm32")]
        let task = cx.background_spawn(async move {
            crate::tokio_handle()
                .spawn(read)
                .await
                .unwrap_or_else(|e| Err(e.to_string()))
        });
        cx.spawn(async move |_this, cx| {
            let result = task.await;
            view.update(cx, |v, cx| {
                v.apply_panel_query(section, request, generation, result, cx)
            });
        })
        .detach();
    }

    /// Live Schema drift: reads the columns of `tables` from the lakehouse's
    /// SQL endpoint with one `INFORMATION_SCHEMA` query per
    /// [`TABLES_PER_QUERY`](crate::fabric_studio::drift_endpoint::TABLES_PER_QUERY)
    /// tables (one query for most lakehouses) and hands the rows (or the
    /// first error) back to the Fabric Studio view with the `generation`
    /// the read was asked in. A saved connection to the endpoint is reused when there is one;
    /// otherwise the connection is used for this read only and not saved.
    fn read_fabric_endpoint_columns(
        &mut self,
        view: Entity<FabricStudioView>,
        lakehouse: sqlly_fabric::ResourceKey,
        generation: u64,
        conn: &crate::fabric_studio::endpoint::EndpointConnection,
        tables: Vec<crate::fabric_studio::drift_endpoint::EndpointTable>,
        cx: &mut Context<Self>,
    ) {
        use crate::fabric_studio::drift_endpoint::{
            COLUMN_ROWS_CAP, EndpointColumns, TABLES_PER_QUERY, column_rows, columns_by_table,
            lakehouse_columns_query, table_modified_at,
        };
        use crate::fabric_studio::endpoint::{matching_profile, new_endpoint_profile};
        let profile = matching_profile(
            &ConnectionStore::global().list(),
            &conn.spec,
            &conn.account.account_id,
        )
        .unwrap_or_else(|| new_endpoint_profile(&conn.spec, &conn.account));
        let services = self.services_for_profile(&profile);
        let identity = conn.account.username.clone();
        let read = async move {
            let mut out = Vec::with_capacity(tables.len());
            for chunk in tables.chunks(TABLES_PER_QUERY) {
                if let Some(sql) = lakehouse_columns_query(chunk) {
                    let outcome = crate::tool_dialog::execute_collect_with_cap(
                        &services,
                        &profile,
                        &sql,
                        COLUMN_ROWS_CAP,
                    )
                    .await;
                    if let Some(error) = outcome.error {
                        return Err(error);
                    }
                    let rows = outcome.sets.first().map(|set| set.rows.as_slice());
                    let rows = rows.unwrap_or_default();
                    if rows.len() < COLUMN_ROWS_CAP {
                        out.extend(columns_by_table(chunk.to_vec(), rows));
                        continue;
                    }
                }
                // The answer may have been cut short (or the one-table
                // query changed shape): read these tables one at a time.
                for table in chunk {
                    let sql = sqlly_fabric::drift::sql_columns_query(&table.schema, &table.name);
                    let outcome =
                        crate::tool_dialog::execute_collect(&services, &profile, &sql).await;
                    if let Some(error) = outcome.error {
                        return Err(error);
                    }
                    let set = outcome.sets.first();
                    out.push(EndpointColumns {
                        table: table.table.clone(),
                        schema: table.schema.clone(),
                        name: table.name.clone(),
                        rows: set.map(|set| column_rows(&set.rows)).unwrap_or_default(),
                        table_modified_at: set.and_then(|set| table_modified_at(&set.rows)),
                    });
                }
            }
            Ok(out)
        };
        // Run on a gpui background thread (blocking on the shared tokio
        // runtime natively), then hand the result back on the foreground, as
        // `tool_dialog::run_query` does.
        #[cfg(not(target_arch = "wasm32"))]
        let task = cx.background_spawn(async move { crate::tokio_handle().block_on(read) });
        #[cfg(target_arch = "wasm32")]
        let task = cx.background_spawn(async move {
            crate::tokio_handle()
                .spawn(read)
                .await
                .unwrap_or_else(|e| Err(e.to_string()))
        });
        cx.spawn(async move |_this, cx| {
            let result = task.await;
            view.update(cx, |v, cx| {
                v.apply_endpoint_columns(lakehouse, generation, result, identity, cx)
            });
        })
        .detach();
    }

    /// Lineage by column: reads the views, procedures, functions and table
    /// columns of `store` from its SQL catalog with three fixed queries, and
    /// hands them (or the first error) back with the `request` number. Closing
    /// the studio stops it. The connection is chosen as for Schema drift.
    fn read_fabric_endpoint_sql(
        &mut self,
        view: Entity<FabricStudioView>,
        store: sqlly_fabric::ResourceKey,
        request: u64,
        conn: &crate::fabric_studio::endpoint::EndpointConnection,
        cx: &mut Context<Self>,
    ) {
        use crate::fabric_studio::endpoint::{matching_profile, new_endpoint_profile};
        use sqlly_core::CellValue;
        use sqlly_fabric::column_lineage::load::{
            CATALOG_ROWS, CatalogRow, MODULES_SQL, SYNONYMS_SQL, TABLES_SQL, store_sql,
        };
        let profile = matching_profile(
            &ConnectionStore::global().list(),
            &conn.spec,
            &conn.account.account_id,
        )
        .unwrap_or_else(|| new_endpoint_profile(&conn.spec, &conn.account));
        let cancel = crate::tool_dialog::QueryCancel::new(self.services_for_profile(&profile));
        view.update(cx, |v, _| v.hold_endpoint_sql(request, cancel.clone()));
        let key = store.clone();
        let too_many = crate::localization::format(
            "fabric_studio.columns.read_sql_cut",
            &[("limit", &CATALOG_ROWS.to_string())],
        );
        let no_answer = crate::localization::text("fabric_studio.columns.read_sql_no_answer");
        let read = async move {
            let mut sets: Vec<Vec<CatalogRow>> = Vec::with_capacity(3);
            for sql in [MODULES_SQL, TABLES_SQL, SYNONYMS_SQL] {
                let (outcome, completed) = cancel.collect(&profile, sql, CATALOG_ROWS).await;
                if let Some(error) = outcome.error {
                    // A store without synonyms may refuse the question. The
                    // rest still counts, and the answer lists the refusal.
                    if sql == SYNONYMS_SQL {
                        break;
                    }
                    return Err(error);
                }
                // A connection that closed early must not pass for a catalog
                // with fewer views.
                if !completed {
                    return Err(no_answer);
                }
                let text = |row: &Vec<CellValue>, i: usize| match row.get(i) {
                    Some(CellValue::String(s)) => Some(s.clone()),
                    _ => None,
                };
                let rows = outcome.sets.first().map(|set| {
                    set.rows
                        .iter()
                        .map(|r| [text(r, 0), text(r, 1), text(r, 2)])
                        .collect()
                });
                sets.push(rows.ok_or_else(|| no_answer.clone())?);
            }
            let mut sets = sets.into_iter();
            let modules = sets.next().unwrap_or_default();
            let columns = sets.next().unwrap_or_default();
            store_sql(&key, modules, columns, sets.next()).ok_or(too_many)
        };
        #[cfg(not(target_arch = "wasm32"))]
        let task = cx.background_spawn(async move { crate::tokio_handle().block_on(read) });
        #[cfg(target_arch = "wasm32")]
        let task = cx.background_spawn(async move {
            crate::tokio_handle()
                .spawn(read)
                .await
                .unwrap_or_else(|e| Err(e.to_string()))
        });
        let view = view.downgrade();
        cx.spawn(async move |_this, cx| {
            let result = task.await;
            let _ = view.update(cx, |v, cx| {
                v.apply_endpoint_sql(store, request, result, cx);
            });
        })
        .detach();
    }

    /// The saved connection for a Fabric item's SQL endpoint: an existing
    /// one with the same host, database and Entra account, or a new one
    /// saved now (Entra sign-in, encrypted, writes allowed, Production when the workspace is Prod). `None`
    /// when a new one cannot be saved (connections provided by a relay
    /// proxy, or the saved-connection allowance is used up); the status
    /// line then says why. The profile's `id` is the connection id.
    pub(crate) fn fabric_endpoint_profile(
        &mut self,
        conn: &crate::fabric_studio::endpoint::EndpointConnection,
        cx: &mut Context<Self>,
    ) -> Option<(ConnectionProfile, bool)> {
        use crate::fabric_studio::endpoint::{matching_profile, new_endpoint_profile};
        let store = ConnectionStore::global();
        if let Some(p) = matching_profile(&store.list(), &conn.spec, &conn.account.account_id) {
            return Some((p, false));
        }
        if self.refuse_if_connections_proxied(cx) || !self.ensure_room_for_saved_connections(1, cx)
        {
            return None;
        }
        let p = new_endpoint_profile(&conn.spec, &conn.account);
        store.add(p.clone());
        self.sidebar.update(cx, |s, cx| s.refresh_connections(cx));
        Some((p, true))
    }

    /// Status line after a Fabric endpoint tab opens: names the connection,
    /// and says when it was saved just now.
    fn announce_fabric_tab(&mut self, created: bool, name: &str, cx: &mut Context<Self>) {
        let key = if created {
            "fabric_studio.endpoint.tab_opened_saved"
        } else {
            "fabric_studio.endpoint.tab_opened"
        };
        self.set_status(
            StatusLevel::Info,
            crate::localization::format(key, &[("name", name)]),
        );
        cx.notify();
    }

    /// The saved Kusto connection for a Fabric eventhouse or KQL database:
    /// a matching one when it exists, else a new one (added to the store).
    /// The bool is true when the connection was created here.
    fn fabric_kusto_profile(
        &mut self,
        conn: &crate::fabric_studio::endpoint::EndpointConnection,
        cx: &mut Context<Self>,
    ) -> Option<(ConnectionProfile, bool)> {
        use crate::fabric_studio::endpoint::{matching_kusto_profile, new_kusto_endpoint_profile};
        let store = ConnectionStore::global();
        if let Some(p) = matching_kusto_profile(&store.list(), &conn.spec, &conn.account.account_id)
        {
            return Some((p, false));
        }
        if self.refuse_if_connections_proxied(cx) || !self.ensure_room_for_saved_connections(1, cx)
        {
            return None;
        }
        let p = new_kusto_endpoint_profile(&conn.spec, &conn.account);
        store.add(p.clone());
        self.sidebar.update(cx, |s, cx| s.refresh_connections(cx));
        Some((p, true))
    }

    /// Opens a KQL tab connected to a Fabric eventhouse or KQL database,
    /// signed in with the Fabric Studio account. Nothing runs until Run.
    fn open_fabric_endpoint_kql(
        &mut self,
        conn: &crate::fabric_studio::endpoint::EndpointConnection,
        kql: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let Some((profile, created)) = self.fabric_kusto_profile(conn, cx) else {
            cx.notify();
            return;
        };
        let name = profile.name.clone();
        let profile = ConnectionStore::global().with_its_tunnel(profile);
        self.with_explorer_target_active(Some(profile), cx, move |app, cx| {
            app.new_tab(cx, kql);
            app.announce_fabric_tab(created, &name, cx);
        });
        cx.notify();
    }

    /// Opens a SQL tab connected to a Fabric item's SQL endpoint, signed in
    /// with the Fabric Studio account. The query only runs when the user
    /// presses Run.
    fn open_fabric_endpoint_sql(
        &mut self,
        conn: &crate::fabric_studio::endpoint::EndpointConnection,
        sql: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let Some((profile, created)) = self.fabric_endpoint_profile(conn, cx) else {
            cx.notify();
            return;
        };
        let name = profile.name.clone();
        let profile = ConnectionStore::global().with_its_tunnel(profile);
        self.with_explorer_target_active(Some(profile), cx, move |app, cx| {
            app.new_tab(cx, sql);
            app.announce_fabric_tab(created, &name, cx);
        });
        cx.notify();
    }
}
