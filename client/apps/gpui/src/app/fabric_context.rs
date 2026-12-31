//! What kind of Microsoft Fabric item each connection talks to, for the
//! editor's completion and checks and for refusing writes to read-only items.
//!
//! The host gives a first answer at once. One small query per (connection,
//! database) then settles it and reads the collation; the result is kept for
//! the session. Connections that cannot be Fabric are never asked.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use gpui::Context;
use sqlly_core::{CellValue, ConnectionProfile};
use sqlly_intel::fabric_tsql::{
    FabricContext, FabricSurface, SURFACE_PROBE_SQL, SurfaceProbe,
    extend_catalog_with_fabric_query_insights, external_ai_calls, first_refused_write,
    may_be_fabric_database, resolve_surface, surface_for_host,
};

use super::{AppView, StatusLevel};

/// Connection, server, port and database: an edited connection keeps its id
/// but may now point at another server.
type Key = (uuid::Uuid, String, u16, String);

fn key_of(profile: &ConnectionProfile) -> Key {
    let server = profile.server.trim().to_ascii_lowercase();
    let server = server.strip_prefix("tcp:").unwrap_or(&server).to_string();
    let database = profile.database.clone().filter(|d| !d.is_empty());
    (
        profile.id.0,
        server,
        profile.port,
        database.unwrap_or_else(|| "master".to_string()),
    )
}

/// A Fabric connection as the editor needs it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FabricConnection {
    pub context: FabricContext,
    pub database: Option<String>,
}

#[derive(Default)]
pub(crate) struct FabricContextState {
    /// `None` is a settled "not Fabric".
    settled: HashMap<Key, Option<Arc<FabricConnection>>>,
    in_flight: HashSet<Key>,
}

/// How long an idle manual transaction may stay open on a warehouse surface.
/// Fabric closes the connection after 15 minutes and rolls back silently.
/// <https://learn.microsoft.com/en-us/fabric/data-warehouse/connectivity>
#[cfg(not(target_arch = "wasm32"))]
const WAREHOUSE_IDLE_ROLLBACK_SECS: u64 = 14 * 60;

fn is_sql_server(profile: &ConnectionProfile) -> bool {
    // Not the family: Kusto and Access share it, but do not run T-SQL.
    profile.database_type.connection_kind() == sqlly_lang::sqlmodel::ConnectionKind::Tds
}

/// The answer the host and the connection's own settings give.
fn guess(profile: &ConnectionProfile) -> Option<FabricContext> {
    if !is_sql_server(profile) {
        return None;
    }
    let mut context = surface_for_host(&profile.server)?;
    let name = profile.name.to_ascii_lowercase();
    if context.surface == FabricSurface::Warehouse
        && (profile.block_all_but_select
            || name.contains("lakehouse")
            || name.contains("sql analytics endpoint")
            || name.contains("sql endpoint"))
    {
        context.surface = FabricSurface::SqlAnalyticsEndpoint;
    }
    Some(context)
}

fn connection(profile: &ConnectionProfile, context: FabricContext) -> Arc<FabricConnection> {
    Arc::new(FabricConnection {
        context,
        database: profile.database.clone().filter(|d| !d.is_empty()),
    })
}

fn read_probe(row: &[CellValue]) -> SurfaceProbe {
    let number = |at: usize| match row.get(at) {
        Some(CellValue::I64(n)) => Some(*n),
        Some(CellValue::String(s)) => s.trim().parse().ok(),
        _ => None,
    };
    let text = |at: usize| match row.get(at) {
        Some(CellValue::String(s)) => Some(s.clone()),
        _ => None,
    };
    SurfaceProbe {
        engine_edition: number(0),
        database_edition: text(1),
        collation: text(2),
        is_snapshot: number(3) == Some(1),
    }
}

impl AppView {
    pub(super) fn fabric_connection_for(
        &self,
        profile: &ConnectionProfile,
    ) -> Option<Arc<FabricConnection>> {
        if !is_sql_server(profile) {
            return None;
        }
        match self.fabric_contexts.settled.get(&key_of(profile)) {
            Some(settled) => settled.clone(),
            None => guess(profile).map(|context| connection(profile, context)),
        }
    }

    /// The active connection's Fabric item, or `None` when it is not Fabric.
    pub(crate) fn active_fabric_connection(&self) -> Option<Arc<FabricConnection>> {
        self.fabric_connection_for(self.active_profile.as_ref()?)
    }

    /// Push the active connection's Fabric item to every editor tab, and ask
    /// the server when that has not happened yet.
    pub(super) fn sync_fabric_context(&mut self, cx: &mut Context<Self>) {
        let fabric = self.active_fabric_connection();
        for tab in &self.tabs {
            let fabric = fabric.clone();
            tab.editor.update(cx, |e, cx| e.set_fabric(fabric, cx));
        }
        self.probe_fabric_surface(cx);
    }

    /// `catalog` with the `queryinsights` views when the active connection is
    /// a warehouse surface.
    pub(super) fn with_fabric_views(
        &self,
        catalog: Arc<sqlly_intel::intellisense::CompletionCatalog>,
    ) -> Arc<sqlly_intel::intellisense::CompletionCatalog> {
        let warehouse = self
            .active_fabric_connection()
            .is_some_and(|f| f.context.surface.has_warehouse_limits());
        let listed = || {
            !catalog
                .index()
                .by_schema_name("queryinsights", "exec_requests_history")
                .is_empty()
        };
        // Nothing loaded yet: the loaded catalog comes through here later.
        if !warehouse || catalog.objects.is_empty() || listed() {
            return catalog;
        }
        let mut extended = (*catalog).clone();
        extend_catalog_with_fabric_query_insights(&mut extended);
        Arc::new(extended)
    }

    fn probe_fabric_surface(&mut self, cx: &mut Context<Self>) {
        let Some(profile) = self.active_profile.clone() else {
            return;
        };
        let host = guess(&profile);
        if host.is_none() && !(is_sql_server(&profile) && may_be_fabric_database(&profile.server)) {
            return;
        }
        let key = key_of(&profile);
        if self.fabric_contexts.settled.contains_key(&key)
            || !self.fabric_contexts.in_flight.insert(key.clone())
        {
            return;
        }
        let services = self.services_for_profile(&profile);
        cx.spawn(async move |this, cx| {
            let outcome =
                crate::tool_dialog::execute_collect(&services, &profile, SURFACE_PROBE_SQL).await;
            let probe = outcome
                .sets
                .first()
                .and_then(|set| set.rows.first())
                .map(|row| read_probe(row));
            this.update(cx, |this, cx| {
                this.fabric_contexts.in_flight.remove(&key);
                // No answer keeps the guess, which warns but never blocks;
                // the next schema load asks again.
                let Some(probe) = probe else {
                    return;
                };
                let settled =
                    resolve_surface(host, &probe).map(|context| connection(&profile, context));
                let notice = settled
                    .as_ref()
                    .filter(|f| f.context.surface.has_warehouse_limits())
                    .filter(|f| f.context.is_case_sensitive())
                    .and_then(|f| f.context.collation.clone());
                this.fabric_contexts.settled.insert(key.clone(), settled);
                if this.active_profile.as_ref().map(key_of) != Some(key) {
                    return;
                }
                this.push_completion_state_to_editors(cx);
                if let Some(collation) = notice {
                    this.set_status(
                        StatusLevel::Info,
                        crate::localization::format(
                            "shell.fabric_sql.case_sensitive",
                            &[("collation", &collation)],
                        ),
                    );
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Stop a run that would write to a read-only Fabric item, naming the
    /// statement. `lines_before` is how many editor lines precede `sql`.
    pub(super) fn refuse_fabric_write(
        &mut self,
        profile: &ConnectionProfile,
        sql: &str,
        lines_before: usize,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(fabric) = self.fabric_connection_for(profile) else {
            return false;
        };
        let Some(write) = first_refused_write(sql, &fabric.context, fabric.database.as_deref())
        else {
            return false;
        };
        let key = if fabric.context.surface == FabricSurface::WarehouseSnapshot {
            "shell.fabric_sql.snapshot_write_refused"
        } else {
            "shell.fabric_sql.endpoint_write_refused"
        };
        self.set_status(
            StatusLevel::Error,
            crate::localization::format(
                key,
                &[
                    ("statement", &write.verb),
                    ("line", &(write.line + lines_before).to_string()),
                ],
            ),
        );
        cx.notify();
        true
    }

    /// Turn a tab's auto refresh off when its query calls a paid model
    /// outside the database, so a timer never repeats the call.
    pub(super) fn refuse_external_ai_refresh(
        &mut self,
        tab_idx: usize,
        profile: &ConnectionProfile,
        sql: &str,
        cx: &mut Context<Self>,
    ) -> bool {
        if !is_sql_server(profile) {
            return false;
        }
        let Some(call) = external_ai_calls(sql).into_iter().next() else {
            return false;
        };
        if let Some(tab) = self.tabs.get_mut(tab_idx) {
            tab.auto_refresh_secs = None;
            let results = tab.results.clone();
            results.update(cx, |view, cx| view.set_auto_refresh_secs(None, cx));
        }
        self.set_status(
            StatusLevel::Info,
            crate::localization::format(
                "shell.fabric_sql.auto_refresh_external_ai",
                &[("function_name", call.function)],
            ),
        );
        cx.notify();
        true
    }

    /// The idle limit for manual transactions, shortened where Fabric would
    /// otherwise drop the session first.
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn manual_idle_rollback_secs(&self) -> u64 {
        let chosen = self.transaction_prefs.idle_rollback_secs();
        match self.active_fabric_connection() {
            Some(f) if f.context.surface.has_warehouse_limits() => {
                chosen.min(WAREHOUSE_IDLE_ROLLBACK_SECS)
            }
            _ => chosen,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile(name: &str, server: &str) -> ConnectionProfile {
        let mut profile = ConnectionProfile::azure_sql_entra_browser(name, server, "Db");
        // That constructor makes a SELECT-only connection.
        profile.block_all_but_select = false;
        profile
    }

    #[test]
    fn the_guess_reads_host_name_and_read_only_flag() {
        let host = "abc.datawarehouse.fabric.microsoft.com";
        let surface = |p: &ConnectionProfile| guess(p).map(|c| (c.surface, c.confirmed));
        assert_eq!(
            surface(&profile("Sales", host)),
            Some((FabricSurface::Warehouse, false))
        );
        assert_eq!(
            surface(&profile("Bronze Lakehouse", host)),
            Some((FabricSurface::SqlAnalyticsEndpoint, false))
        );
        let mut read_only = profile("Sales", host);
        read_only.block_all_but_select = true;
        assert_eq!(
            surface(&read_only),
            Some((FabricSurface::SqlAnalyticsEndpoint, false))
        );
        for plain in ["prod.database.windows.net", "sql01.corp.local,1433"] {
            assert_eq!(surface(&profile("Lakehouse", plain)), None, "{plain}");
        }
    }

    #[test]
    fn a_connection_moved_to_another_server_is_asked_again() {
        let saved = profile("Sales", "abc.datawarehouse.fabric.microsoft.com");
        let mut edited = saved.clone();
        edited.server = " TCP:ABC.datawarehouse.fabric.microsoft.com".into();
        assert_eq!(key_of(&edited), key_of(&saved));
        edited.server = "prod.database.windows.net".into();
        assert_ne!(key_of(&edited), key_of(&saved));
        let mut edited = saved.clone();
        edited.port += 1;
        assert_ne!(key_of(&edited), key_of(&saved));
        let mut edited = saved.clone();
        edited.database = Some("Other".into());
        assert_ne!(key_of(&edited), key_of(&saved));
    }

    #[test]
    fn the_probe_row_reads_numbers_and_text() {
        let row = [
            CellValue::I64(11),
            CellValue::String("LakeWarehouse".into()),
            CellValue::Null,
            CellValue::I64(1),
        ];
        assert_eq!(
            read_probe(&row),
            SurfaceProbe {
                engine_edition: Some(11),
                database_edition: Some("LakeWarehouse".into()),
                collation: None,
                is_snapshot: true,
            }
        );
        assert_eq!(read_probe(&[]), SurfaceProbe::default());
    }
}
