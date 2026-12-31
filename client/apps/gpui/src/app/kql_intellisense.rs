//! KQL IntelliSense on Kusto connections: the schema pushed to editor tabs
//! (built from the explorer's data model) and the bounded value-sampling
//! queries KQL completion asks for.

use super::*;

use sqlly_core::kusto_monitor::dialect_for_server;
use sqlly_intel::kql::{KqlSchema, KqlValueCatalog, KqlValueRequest, SampledValues};
use sqlly_lang::kql::dialect::KqlDialect;
use sqlly_lang::sqlmodel::ModelSnapshot;

/// The last schema built for the editors, and what it was built from. A
/// cluster can hold tens of thousands of tables, so it is built once per
/// data model, off the UI thread, and shared by every tab.
struct BuiltSchema {
    snapshot: std::sync::Weak<ModelSnapshot>,
    database: Option<String>,
    dialect: KqlDialect,
    schema: Arc<KqlSchema>,
}

thread_local! {
    static BUILT: std::cell::RefCell<Option<BuiltSchema>> = const { std::cell::RefCell::new(None) };
}

/// The schema a Kusto tab completes against: the tables, views and
/// functions of `database` in the explorer's data model (every database it
/// holds when none matches, so a naming difference never empties the
/// popup).
pub(super) fn kql_schema_for(
    snapshot: &ModelSnapshot,
    database: Option<&str>,
    dialect: KqlDialect,
) -> Arc<KqlSchema> {
    let mut schema = sqlly_intel::kql::schema_from_model(snapshot, database);
    if schema.is_empty() && database.is_some() {
        schema = sqlly_intel::kql::schema_from_model(snapshot, None);
        schema.database = database.unwrap_or_default().to_string();
    }
    let schema = schema.with_dialect(dialect);
    // The first lookup indexes the names; make it here, not on a keystroke.
    let _ = schema.table("");
    Arc::new(schema)
}

/// `(value, count)` text pairs from the first two columns of a sampling
/// query's rows.
fn sample_pairs(rows: Vec<Vec<sqlly_core::CellValue>>, out: &mut Vec<(String, String)>) {
    use sqlly_core::CellValue;
    let text = |cell: &CellValue| match cell {
        CellValue::Null => None,
        CellValue::Bool(b) => Some(b.to_string()),
        CellValue::I64(n) => Some(n.to_string()),
        CellValue::F64(n) => Some(n.to_string()),
        CellValue::String(s) => Some(s.clone()),
        CellValue::Bytes(_) => None,
    };
    for row in rows {
        let (Some(value), Some(count)) = (row.first().and_then(text), row.get(1).and_then(text))
        else {
            continue;
        };
        if !out.iter().any(|(v, _)| *v == value) {
            out.push((value, count));
        }
    }
}

/// How long past the server's own timeout the app waits before it gives up
/// on a sampling request and cancels it.
#[cfg(not(target_arch = "wasm32"))]
const SAMPLE_CLIENT_GRACE_SECS: u64 = 5;

/// Runs one sampling query to its end. `None` when it failed, ran past
/// [`sqlly_intel::kql::SAMPLE_TIMEOUT_SECS`] (plus a short grace), or its
/// flight was cancelled because the tab moved on; in the last two cases the
/// query is cancelled on the cluster too, so nothing keeps running for an
/// answer nobody will read. The deadline also covers connecting, which can
/// block before any query handle exists.
#[cfg(not(target_arch = "wasm32"))]
async fn run_sample(
    queries: Arc<dyn sqlly_services::QueryExecutor>,
    profile: ConnectionProfile,
    query: String,
    flight: Option<Arc<sqlly_intel::kql::SampleFlight>>,
) -> Option<SampledValues> {
    let deadline = tokio::time::Instant::now()
        + std::time::Duration::from_secs(
            sqlly_intel::kql::SAMPLE_TIMEOUT_SECS + SAMPLE_CLIENT_GRACE_SECS,
        );
    let superseded = async {
        match &flight {
            Some(flight) => flight.cancelled().await,
            None => std::future::pending().await,
        }
    };
    tokio::pin!(superseded);
    let mut handle = tokio::select! {
        result = queries.execute(&profile, &query, 64) => result.ok()?,
        _ = &mut superseded => return None,
        _ = tokio::time::sleep_until(deadline) => return None,
    };
    let task_id = handle.task_id.clone();
    let mut pairs = Vec::new();
    let finished = tokio::select! {
        finished = collect_samples(&mut handle, &mut pairs) => finished,
        _ = &mut superseded => None,
        _ = tokio::time::sleep_until(deadline) => None,
    };
    match finished {
        Some(true) => Some(sqlly_intel::kql::sampled_values_from_rows(
            pairs.iter().map(|(v, n)| (v.as_str(), n.as_str())),
        )),
        // The query reported an error: it is over, nothing to cancel.
        Some(false) => None,
        None => {
            let _ = queries.cancel(&task_id).await;
            None
        }
    }
}

/// The browser build has no Kusto driver and no timers to race against: the
/// request runs to its own end.
#[cfg(target_arch = "wasm32")]
async fn run_sample(
    queries: Arc<dyn sqlly_services::QueryExecutor>,
    profile: ConnectionProfile,
    query: String,
    _flight: Option<Arc<sqlly_intel::kql::SampleFlight>>,
) -> Option<SampledValues> {
    let mut handle = queries.execute(&profile, &query, 64).await.ok()?;
    let mut pairs = Vec::new();
    collect_samples(&mut handle, &mut pairs)
        .await
        .filter(|ok| *ok)
        .map(|_| {
            sqlly_intel::kql::sampled_values_from_rows(
                pairs.iter().map(|(v, n)| (v.as_str(), n.as_str())),
            )
        })
}

/// Drains a sampling query's events into `pairs`. `Some(true)` when it
/// completed, `Some(false)` when it failed.
async fn collect_samples(
    handle: &mut sqlly_services::QueryHandle,
    pairs: &mut Vec<(String, String)>,
) -> Option<bool> {
    while let Some(event) = handle.events.recv().await {
        match event {
            sqlly_services::QueryEvent::Rows { rows, .. } => sample_pairs(rows, pairs),
            sqlly_services::QueryEvent::SpillManifest { manifest } => {
                for set in &manifest.result_sets {
                    if let Some(rows) = sqlly_services::take_spilled_rows(set) {
                        sample_pairs(rows, pairs);
                    }
                }
            }
            sqlly_services::QueryEvent::Error { .. } => return Some(false),
            sqlly_services::QueryEvent::Cancelled => return Some(false),
            sqlly_services::QueryEvent::Completed { .. } => break,
            _ => {}
        }
    }
    Some(true)
}

impl AppView {
    /// Go to Definition on a Kusto tab, for a name the document does not
    /// define itself: selects the table or function in the explorer. `true`
    /// when the tab speaks KQL, whether or not the name was found.
    pub(super) fn try_kql_navigation(
        &mut self,
        tab_idx: usize,
        text: &str,
        offset: usize,
        cx: &mut Context<Self>,
    ) -> bool {
        use sqlly_intel::kql::KqlDefinition;
        let Some(editor) = self.tabs.get(tab_idx).map(|tab| tab.editor.read(cx)) else {
            return false;
        };
        if !editor.database_type().is_kql() {
            return false;
        }
        let schema = editor.kql_schema();
        let stored = match sqlly_intel::kql::definition_at(text, offset, &schema) {
            Some(KqlDefinition::Stored { name, .. }) => name,
            _ => {
                self.set_status(
                    StatusLevel::Info,
                    crate::localization::text("kql_editor.definition.nothing_here"),
                );
                cx.notify();
                return true;
            }
        };
        let server_id = self.active_profile.as_ref().map(|p| p.id.0);
        let shown = self.sidebar.update(cx, |sidebar, cx| {
            sidebar.reveal_object(server_id, None, &stored, cx)
        });
        if !shown {
            self.set_status(
                StatusLevel::Info,
                crate::localization::format(
                    "kql_editor.definition.not_in_explorer",
                    &[("name", &stored)],
                ),
            );
        }
        cx.notify();
        true
    }

    /// Install the KQL schema on every Kusto tab, or the model on every
    /// semantic model tab (others ignore it).
    pub(super) fn push_kql_schema_to_editors(&mut self, cx: &mut Context<Self>) {
        if self
            .active_profile
            .as_ref()
            .is_some_and(|p| p.database_type.is_dax())
        {
            let schema = Arc::new(sqlly_intel::dax::schema_from_model(
                &self.completion_snapshot,
            ));
            // A tab pinned to another model keeps the names of its own.
            let active = self.active_profile.as_ref().map(|p| (p.id.0, &p.database));
            for tab in &self.tabs {
                let other = tab.connection_target.as_ref().is_some_and(|target| {
                    active.is_none_or(|(id, database)| {
                        target.profile_id != id
                            || target
                                .database
                                .as_ref()
                                .is_some_and(|d| Some(d) != database.as_ref())
                    })
                });
                if !other {
                    tab.editor
                        .update(cx, |e, cx| e.set_dax_schema(schema.clone(), cx));
                }
            }
            return;
        }
        let Some(profile) = self
            .active_profile
            .as_ref()
            .filter(|p| p.database_type.is_kql())
        else {
            return;
        };
        let database = profile.database.clone();
        let dialect = dialect_for_server(&profile.server);
        let snapshot = self.completion_snapshot.clone();
        let built = BUILT.with_borrow(|built| {
            built
                .as_ref()
                .filter(|b| {
                    b.snapshot.as_ptr() == Arc::as_ptr(&snapshot)
                        && b.database == database
                        && b.dialect == dialect
                })
                .map(|b| b.schema.clone())
        });
        if let Some(schema) = built {
            self.install_kql_schema(&schema, cx);
            return;
        }
        let build = {
            let (snapshot, database) = (snapshot.clone(), database.clone());
            cx.background_spawn(
                async move { kql_schema_for(&snapshot, database.as_deref(), dialect) },
            )
        };
        cx.spawn(async move |this, cx| {
            let schema = build.await;
            this.update(cx, |this, cx| {
                // The connection, its database or the data model moved on
                // while this was built: a newer build is on its way.
                let current = Arc::ptr_eq(&this.completion_snapshot, &snapshot)
                    && this.active_profile.as_ref().is_some_and(|p| {
                        p.database_type.is_kql()
                            && p.database == database
                            && dialect_for_server(&p.server) == dialect
                    });
                if !current {
                    return;
                }
                BUILT.set(Some(BuiltSchema {
                    snapshot: Arc::downgrade(&snapshot),
                    database,
                    dialect,
                    schema: schema.clone(),
                }));
                this.install_kql_schema(&schema, cx);
            })
            .ok();
        })
        .detach();
    }

    fn install_kql_schema(&self, schema: &Arc<KqlSchema>, cx: &mut Context<Self>) {
        let Some(cluster) = self.active_profile.as_ref().map(|p| p.server.clone()) else {
            return;
        };
        for tab in &self.tabs {
            tab.editor.update(cx, |e, cx| {
                e.set_kql_schema(schema.clone(), cluster.clone(), cx);
            });
        }
    }

    /// Run one KQL value-sampling query on the active Kusto connection and
    /// hand the values back to the tab that asked. The query is bounded
    /// (`take`, `summarize`, `top`) and goes through the driver like any
    /// query, so a read-only connection's policy applies to it too. It runs
    /// under the sampling server timeout, and stops (on the cluster as well)
    /// as soon as the tab asks for a different sample or goes away. Whatever
    /// the outcome, the tab is answered, so its pending key never lingers.
    pub(super) fn run_kql_value_request(
        &mut self,
        tab_idx: usize,
        request: KqlValueRequest,
        catalog: Arc<KqlValueCatalog>,
        cx: &mut Context<Self>,
    ) {
        let Some(editor) = self.tabs.get(tab_idx).map(|t| t.editor.clone()) else {
            return;
        };
        let Some(mut profile) = self
            .active_profile
            .clone()
            .filter(|p| p.database_type.is_kql())
        else {
            // Not connected: the popup keeps its templates.
            editor.update(cx, |e, cx| {
                e.apply_kql_values(&catalog, &request.key, None, cx)
            });
            return;
        };
        let table = Some(request.table.as_str());
        if self.values_are_masked(&profile, None, table, &request.column, cx) {
            editor.update(cx, |e, cx| {
                e.apply_kql_values(&catalog, &request.key, None, cx)
            });
            return;
        }
        // The engine sends the statement timeout as Kusto's `servertimeout`:
        // a sample never runs longer than the sampling bound, whatever the
        // connection allows a query the user runs.
        let bound = sqlly_intel::kql::SAMPLE_TIMEOUT_SECS;
        profile.statement_timeout_seconds = Some(
            profile
                .statement_timeout_seconds
                .map_or(bound, |seconds| seconds.clamp(1, bound)),
        );
        let flight = catalog.flight(&request.key);
        let label = format!("{}.{}", request.table, request.column);
        self.set_status(
            StatusLevel::Busy,
            super::validation::value_lookup_progress(&label),
        );
        cx.notify();

        let services = self.services_for_profile(&profile);
        let query = request.query.clone();
        let (tx, rx) = tokio::sync::oneshot::channel::<Option<SampledValues>>();
        let superseded = flight.clone();
        cx.background_spawn(async move {
            crate::tokio_handle()
                .spawn(async move {
                    let result = run_sample(services.queries, profile, query, superseded).await;
                    let _ = tx.send(result);
                })
                .await
                .ok();
        })
        .detach();

        let async_cx = cx.to_async();
        let weak_self = cx.weak_entity();
        let key = request.key;
        let column = request.column;
        cx.spawn(async move |_this, _cx| {
            let values = rx.await.ok().flatten();
            let mut cx = async_cx.clone();
            weak_self
                .update(&mut cx, |this, cx| {
                    let count = values.as_ref().map_or(0, |v| v.values.len());
                    let cancelled = flight.as_ref().is_some_and(|f| f.is_cancelled());
                    editor.update(cx, |e, cx| e.apply_kql_values(&catalog, &key, values, cx));
                    if cancelled {
                        // The tab already asked for something else: its
                        // status line belongs to that request.
                        return;
                    }
                    let (level, message) = if count > 0 {
                        (
                            StatusLevel::Success,
                            crate::localization::format(
                                "shell.validation.values_found",
                                &[("count", &count.to_string()), ("label", &label)],
                            ),
                        )
                    } else {
                        (
                            StatusLevel::Info,
                            crate::localization::format(
                                "shell.validation.no_values_found",
                                &[("column", &column)],
                            ),
                        )
                    };
                    this.set_status(level, message);
                    cx.notify();
                })
                .ok();
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_server_field_names_the_service() {
        for (server, dialect) in [
            ("https://help.kusto.windows.net", KqlDialect::DataExplorer),
            (
                "https://trd-abc.z1.kusto.fabric.microsoft.com/",
                KqlDialect::FabricEventhouse,
            ),
            (
                "https://ade.loganalytics.io/subscriptions/11111111-2222-3333-4444-555555555555/resourcegroups/rg/providers/microsoft.operationalinsights/workspaces/contoso",
                KqlDialect::LogAnalytics,
            ),
            (
                "api.applicationinsights.io:443",
                KqlDialect::ApplicationInsights,
            ),
            ("", KqlDialect::DataExplorer),
        ] {
            assert_eq!(dialect_for_server(server), dialect, "{server}");
        }
    }

    #[test]
    fn sample_rows_become_value_count_pairs() {
        use sqlly_core::CellValue;
        let mut out = Vec::new();
        sample_pairs(
            vec![
                vec![CellValue::String("TEXAS".into()), CellValue::I64(120)],
                vec![CellValue::Null, CellValue::I64(9)],
                vec![CellValue::String("TEXAS".into()), CellValue::I64(1)],
                vec![CellValue::I64(5), CellValue::I64(2)],
            ],
            &mut out,
        );
        assert_eq!(
            out,
            [
                ("TEXAS".to_string(), "120".to_string()),
                ("5".to_string(), "2".to_string())
            ]
        );
    }
}
