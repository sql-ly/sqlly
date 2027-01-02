//! Cloud warehouse SQL templates, live context pill model, and compute controls
//! for Snowflake, BigQuery, Databricks SQL, and Amazon Redshift.

use sqlly_core::ConnectionProfile;
use sqlly_core::warehouse::{BigQuerySettings, RedshiftDeployment, WarehouseSettings};
use sqlly_lang::sqlmodel::DatabaseType;

use super::*;

/// Default row cap for BigQuery zero-cost table previews.
pub(crate) const BIGQUERY_FREE_PREVIEW_LIMIT: u32 = 100;

/// Quote a 1-, 2-, or 3-part table reference using `engine`'s identifier quoting.
fn quote_fqn(
    engine: DatabaseType,
    database: Option<&str>,
    schema: Option<&str>,
    table: &str,
) -> String {
    let mut parts = Vec::with_capacity(3);
    if let Some(db) = database.map(str::trim).filter(|s| !s.is_empty()) {
        parts.push(engine.quote_identifier(db));
    }
    if let Some(sch) = schema.map(str::trim).filter(|s| !s.is_empty()) {
        parts.push(engine.quote_identifier(sch));
    }
    parts.push(engine.quote_identifier(table.trim()));
    parts.join(".")
}

/// Escape a SQL single-quoted string literal.
fn escape_sql_string(value: &str) -> String {
    value.replace('\'', "''")
}

/// Format a `key=value` token inside `/* sqlly:bigquery-preview ... */`.
///
/// Strips `*/` so a malicious or unusual name cannot prematurely terminate the
/// block comment, and wraps values containing whitespace in double quotes so
/// `PreviewRequest::parse` keeps them intact.
fn format_preview_token(key: &str, value: &str) -> String {
    let safe = value.trim().replace("*/", "");
    if safe.chars().any(char::is_whitespace) {
        let escaped = safe.replace('"', "");
        format!("{key}=\"{escaped}\"")
    } else {
        format!("{key}={safe}")
    }
}

/// Build a zero-cost BigQuery preview marker intercepted by `sqlly-engines`
/// and executed via `tabledata.list` with zero billed bytes.
pub(crate) fn bigquery_free_preview_sql(
    project: Option<&str>,
    dataset: &str,
    table: &str,
    limit: u32,
) -> String {
    let effective_limit = if limit == 0 {
        BIGQUERY_FREE_PREVIEW_LIMIT
    } else {
        limit
    };
    let mut tokens = Vec::with_capacity(4);
    if let Some(proj) = project.map(str::trim).filter(|s| !s.is_empty()) {
        tokens.push(format_preview_token("project", proj));
    }
    tokens.push(format_preview_token("dataset", dataset));
    tokens.push(format_preview_token("table", table));
    tokens.push(format!("limit={effective_limit}"));
    format!("/* sqlly:bigquery-preview {} */", tokens.join(" "))
}

/// Build a Time Travel query template for cloud warehouses that support it
/// (Snowflake, BigQuery, Databricks).
pub(crate) fn time_travel_sql(
    engine: DatabaseType,
    database: Option<&str>,
    schema: Option<&str>,
    table: &str,
) -> Option<String> {
    let fqn = quote_fqn(engine, database, schema, table);
    match engine {
        DatabaseType::Snowflake => Some(format!(
            "-- Snowflake Time Travel\n\
             -- Alternatives:\n\
             --   AT(TIMESTAMP => '2026-01-01 00:00:00'::timestamp_tz)\n\
             --   BEFORE(STATEMENT => '<query_id>')\n\
             SELECT * FROM {fqn} AT(OFFSET => -60 * 5) LIMIT 100;"
        )),
        DatabaseType::BigQuery => Some(format!(
            "-- BigQuery Time Travel\n\
             SELECT * FROM {fqn} FOR SYSTEM_TIME AS OF TIMESTAMP_SUB(CURRENT_TIMESTAMP(), INTERVAL 1 HOUR) LIMIT 100;"
        )),
        DatabaseType::Databricks => Some(format!(
            "-- Databricks Delta Lake Time Travel\n\
             -- Alternative: TIMESTAMP AS OF '2026-01-01T00:00:00Z'\n\
             SELECT * FROM {fqn} VERSION AS OF 0 LIMIT 100;"
        )),
        _ => None,
    }
}

/// Build a Zero-Copy Clone DDL template for Snowflake or BigQuery.
pub(crate) fn zero_copy_clone_sql(
    engine: DatabaseType,
    database: Option<&str>,
    schema: Option<&str>,
    table: &str,
) -> Option<String> {
    match engine {
        DatabaseType::Snowflake | DatabaseType::BigQuery => {
            let fqn = quote_fqn(engine, database, schema, table);
            let clone_name = format!("{}_clone", table.trim());
            let target = match schema.map(str::trim).filter(|s| !s.is_empty()) {
                Some(sch) => format!(
                    "{}.{}",
                    engine.quote_identifier(sch),
                    engine.quote_identifier(&clone_name)
                ),
                None => engine.quote_identifier(&clone_name),
            };
            Some(format!("CREATE TABLE {target} CLONE {fqn};"))
        }
        _ => None,
    }
}

/// Build a Databricks `DESCRIBE HISTORY` statement for a Delta Lake table.
pub(crate) fn delta_history_sql(
    catalog: Option<&str>,
    schema: Option<&str>,
    table: &str,
) -> String {
    let fqn = quote_fqn(DatabaseType::Databricks, catalog, schema, table);
    format!("DESCRIBE HISTORY {fqn};")
}

/// Build a Databricks `DESCRIBE DETAIL` statement for a Delta Lake table.
pub(crate) fn delta_detail_sql(catalog: Option<&str>, schema: Option<&str>, table: &str) -> String {
    let fqn = quote_fqn(DatabaseType::Databricks, catalog, schema, table);
    format!("DESCRIBE DETAIL {fqn};")
}

/// Build an Amazon Redshift `svv_table_info` storage & vacuum health query.
pub(crate) fn redshift_table_health_sql(schema: Option<&str>, table: &str) -> String {
    let table_lit = escape_sql_string(table.trim());
    let schema_clause = match schema.map(str::trim).filter(|s| !s.is_empty()) {
        Some(sch) => format!(" AND schema = '{}'", escape_sql_string(sch)),
        None => String::new(),
    };
    format!(
        "SELECT schema, \"table\", diststyle, sortkey1, skew_rows, unsorted, stats_off, size, tbl_rows, encoded\n\
         FROM svv_table_info\n\
         WHERE \"table\" = '{table_lit}'{schema_clause};"
    )
}

/// Build an Amazon Redshift `VACUUM` + `ANALYZE` maintenance script.
pub(crate) fn redshift_vacuum_analyze_sql(schema: Option<&str>, table: &str) -> String {
    let fqn = quote_fqn(DatabaseType::Redshift, None, schema, table);
    format!("VACUUM {fqn};\nANALYZE {fqn};")
}

/// Build a Snowflake `UNDROP TABLE` recovery script.
pub(crate) fn snowflake_undrop_table_sql(
    database: Option<&str>,
    schema: Option<&str>,
    table: &str,
) -> String {
    let fqn = quote_fqn(DatabaseType::Snowflake, database, schema, table);
    format!("UNDROP TABLE {fqn};")
}

/// Build a Databricks Delta Lake `OPTIMIZE` compaction script.
pub(crate) fn databricks_optimize_table_sql(
    catalog: Option<&str>,
    schema: Option<&str>,
    table: &str,
) -> String {
    let fqn = quote_fqn(DatabaseType::Databricks, catalog, schema, table);
    format!(
        "-- Compact small Delta files (optionally append: ZORDER BY (<col>))\n\
         OPTIMIZE {fqn};"
    )
}

/// Build a Databricks Delta Lake `RESTORE TABLE ... TO VERSION AS OF` script.
pub(crate) fn databricks_restore_table_sql(
    catalog: Option<&str>,
    schema: Option<&str>,
    table: &str,
) -> String {
    let fqn = quote_fqn(DatabaseType::Databricks, catalog, schema, table);
    format!(
        "-- Check available versions first with: DESCRIBE HISTORY {fqn};\n\
         RESTORE TABLE {fqn} TO VERSION AS OF 0;"
    )
}

/// Build an Amazon Redshift `COPY` from Amazon S3 template script.
pub(crate) fn redshift_copy_from_s3_sql(schema: Option<&str>, table: &str) -> String {
    let fqn = quote_fqn(DatabaseType::Redshift, None, schema, table);
    format!(
        "-- Review S3 URI, IAM role ARN, and file format before running\n\
         COPY {fqn}\n\
         FROM 's3://<bucket>/<prefix>/'\n\
         IAM_ROLE 'arn:aws:iam::<account-id>:role/<redshift-s3-role>'\n\
         FORMAT AS PARQUET;"
    )
}

/// Build an Amazon Redshift `UNLOAD` to Amazon S3 template script.
pub(crate) fn redshift_unload_to_s3_sql(schema: Option<&str>, table: &str) -> String {
    let fqn = quote_fqn(DatabaseType::Redshift, None, schema, table);
    let select_sql = escape_sql_string(&format!("SELECT * FROM {fqn}"));
    format!(
        "-- Review S3 URI, IAM role ARN, and output options before running\n\
         UNLOAD ('{select_sql}')\n\
         TO 's3://<bucket>/<prefix>/'\n\
         IAM_ROLE 'arn:aws:iam::<account-id>:role/<redshift-s3-role>'\n\
         FORMAT AS PARQUET\n\
         PARALLEL ON;"
    )
}

/// Resolved Redshift deployment shape for toolbar/status display.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RedshiftDeploymentKind {
    Provisioned,
    Serverless,
}

/// Live cloud warehouse context extracted from a [`ConnectionProfile`] for the
/// query toolbar's context strip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WarehouseContextSummary {
    Snowflake {
        role: Option<String>,
        warehouse: Option<String>,
    },
    BigQuery {
        billing_project: Option<String>,
        use_query_cache: bool,
    },
    Databricks {
        warehouse_id: Option<String>,
        schema: Option<String>,
    },
    Redshift {
        deployment: Option<RedshiftDeploymentKind>,
    },
}

fn non_empty(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

impl WarehouseContextSummary {
    /// Extract the active cloud warehouse context from `profile`, or `None` if
    /// `profile` is not one of the four cloud warehouses.
    pub(crate) fn from_profile(profile: &ConnectionProfile) -> Option<Self> {
        match profile.database_type {
            DatabaseType::Snowflake => {
                let (role, warehouse) = match profile.warehouse.as_ref() {
                    Some(WarehouseSettings::Snowflake(s)) => (
                        non_empty(s.role.as_deref()),
                        non_empty(s.warehouse.as_deref()),
                    ),
                    _ => (None, None),
                };
                Some(Self::Snowflake { role, warehouse })
            }
            DatabaseType::BigQuery => {
                let (billing_project, use_query_cache) = match profile.warehouse.as_ref() {
                    Some(WarehouseSettings::BigQuery(s)) => (
                        non_empty(Some(s.billing_project.as_str())),
                        s.use_query_cache.unwrap_or(true),
                    ),
                    _ => (None, true),
                };
                Some(Self::BigQuery {
                    billing_project,
                    use_query_cache,
                })
            }
            DatabaseType::Databricks => {
                let (warehouse_id, schema) = match profile.warehouse.as_ref() {
                    Some(WarehouseSettings::Databricks(s)) => (
                        non_empty(Some(s.warehouse_id.as_str())),
                        non_empty(s.schema.as_deref()),
                    ),
                    _ => (None, None),
                };
                Some(Self::Databricks {
                    warehouse_id,
                    schema,
                })
            }
            DatabaseType::Redshift => {
                let deployment = match profile.warehouse.as_ref() {
                    Some(WarehouseSettings::Redshift(s)) => match &s.deployment {
                        RedshiftDeployment::Provisioned { .. } => {
                            Some(RedshiftDeploymentKind::Provisioned)
                        }
                        RedshiftDeployment::Serverless { .. } => {
                            Some(RedshiftDeploymentKind::Serverless)
                        }
                        RedshiftDeployment::Detect => detect_redshift_deployment(&profile.server),
                    },
                    _ => detect_redshift_deployment(&profile.server),
                };
                Some(Self::Redshift { deployment })
            }
            _ => None,
        }
    }
}

fn detect_redshift_deployment(server: &str) -> Option<RedshiftDeploymentKind> {
    let trimmed = server.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.to_ascii_lowercase().contains("redshift-serverless") {
        Some(RedshiftDeploymentKind::Serverless)
    } else {
        Some(RedshiftDeploymentKind::Provisioned)
    }
}

/// Standard Snowflake virtual warehouse sizes offered in the Resize submenu.
pub(crate) const SNOWFLAKE_WAREHOUSE_SIZES: [&str; 8] = [
    "XSMALL", "SMALL", "MEDIUM", "LARGE", "XLARGE", "2XLARGE", "3XLARGE", "4XLARGE",
];

/// Cached Snowflake virtual warehouse entry for the toolbar switcher.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SnowflakeWarehouseCacheEntry {
    pub(crate) name: String,
    pub(crate) state: String,
    pub(crate) size: String,
}

/// Cached Databricks SQL warehouse entry for the toolbar switcher.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DatabricksWarehouseCacheEntry {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) state: String,
}

/// Per-connection cache of live roles and warehouses for the query toolbar.
#[derive(Default)]
pub(crate) struct WarehouseToolbarCache {
    pub(crate) snowflake_roles: std::collections::HashMap<uuid::Uuid, Vec<String>>,
    pub(crate) snowflake_warehouses:
        std::collections::HashMap<uuid::Uuid, Vec<SnowflakeWarehouseCacheEntry>>,
    pub(crate) databricks_warehouses:
        std::collections::HashMap<uuid::Uuid, Vec<DatabricksWarehouseCacheEntry>>,
    pub(crate) loading_roles: std::collections::HashSet<uuid::Uuid>,
    pub(crate) loading_warehouses: std::collections::HashSet<uuid::Uuid>,
}

/// Snowflake virtual warehouse compute action triggered from the toolbar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SnowflakeWarehouseControl {
    Resume,
    Suspend,
    Resize(&'static str),
}

/// Databricks SQL warehouse compute action triggered from the toolbar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DatabricksWarehouseControl {
    Start,
    Stop,
}

/// Flip BigQuery's `use_query_cache` flag on `profile`, returning the new state
/// (`Some(true)` / `Some(false)`), or `None` if `profile` is not a BigQuery
/// connection.
pub(crate) fn toggle_bigquery_cache_on_profile(profile: &mut ConnectionProfile) -> Option<bool> {
    if profile.database_type != DatabaseType::BigQuery {
        return None;
    }
    let settings = match profile.warehouse.as_mut() {
        Some(WarehouseSettings::BigQuery(s)) => s,
        _ => {
            profile.warehouse = Some(WarehouseSettings::BigQuery(BigQuerySettings::default()));
            match profile.warehouse.as_mut() {
                Some(WarehouseSettings::BigQuery(s)) => s,
                _ => return None,
            }
        }
    };
    let next = !settings.use_query_cache.unwrap_or(true);
    settings.use_query_cache = Some(next);
    Some(next)
}

impl AppView {
    /// Resume or suspend the active Snowflake connection's virtual warehouse.
    pub(super) fn trigger_snowflake_warehouse_action(
        &mut self,
        action: SnowflakeWarehouseControl,
        cx: &mut Context<Self>,
    ) {
        let Some(profile) = self.active_profile.clone() else {
            return;
        };
        if profile.database_type != DatabaseType::Snowflake {
            return;
        }
        let Some(warehouse_name) = (match profile.warehouse.as_ref() {
            Some(WarehouseSettings::Snowflake(s)) => non_empty(s.warehouse.as_deref()),
            _ => None,
        }) else {
            return;
        };

        #[cfg(not(target_arch = "wasm32"))]
        {
            let verb_label = match action {
                SnowflakeWarehouseControl::Resume => {
                    crate::localization::text("warehouse.toolbar.resume_warehouse")
                }
                SnowflakeWarehouseControl::Suspend => {
                    crate::localization::text("warehouse.toolbar.suspend_warehouse")
                }
                SnowflakeWarehouseControl::Resize(size) => crate::localization::format(
                    "warehouse.toolbar.resize_warehouse_to",
                    &[("size", size)],
                ),
            };
            self.set_status(StatusLevel::Busy, format!("{verb_label}: {warehouse_name}"));
            cx.notify();
            self.with_warehouse_sign_in(profile, cx, move |app, ready_profile, cx| {
                let engine_action = match action {
                    SnowflakeWarehouseControl::Resume => {
                        sqlly_engines::snowflake::SnowflakeWarehouseAction::Resume
                    }
                    SnowflakeWarehouseControl::Suspend => {
                        sqlly_engines::snowflake::SnowflakeWarehouseAction::Suspend
                    }
                    SnowflakeWarehouseControl::Resize(size) => {
                        sqlly_engines::snowflake::SnowflakeWarehouseAction::Resize(size.to_string())
                    }
                };
                let wh = warehouse_name.clone();
                let handle = crate::tokio_handle().spawn(async move {
                    let what = format!("warehouse {wh}: {engine_action:?}");
                    super::production_rules::admit_change(&ready_profile, None, &what)
                        .await
                        .map_err(sqlly_core::StudioError::Message)?;
                    let done = sqlly_engines::snowflake::alter_warehouse_state(
                        &ready_profile,
                        &wh,
                        engine_action,
                    )
                    .await;
                    if done.is_err() {
                        super::production_rules::change_failed(&ready_profile, None, &what).await;
                    }
                    done
                });
                cx.spawn(async move |this, cx| {
                    let result = handle.await;
                    let _ = this.update(cx, |app, cx| {
                        match result {
                            Ok(Ok(())) => {
                                app.set_status(
                                    StatusLevel::Info,
                                    format!("{verb_label}: {warehouse_name}"),
                                );
                                app.refresh_snowflake_warehouses(cx);
                            }
                            Ok(Err(err)) => app.set_status(
                                StatusLevel::Error,
                                crate::localization::message(err.message()),
                            ),
                            Err(err) => app.set_status(StatusLevel::Error, err.to_string()),
                        }
                        cx.notify();
                    });
                })
                .detach();
                let _ = app;
            });
        }

        #[cfg(target_arch = "wasm32")]
        {
            let _ = (action, warehouse_name, cx);
        }
    }

    /// Start or stop the active Databricks connection's SQL warehouse.
    pub(super) fn trigger_databricks_warehouse_action(
        &mut self,
        action: DatabricksWarehouseControl,
        cx: &mut Context<Self>,
    ) {
        let Some(profile) = self.active_profile.clone() else {
            return;
        };
        if profile.database_type != DatabaseType::Databricks {
            return;
        }
        let Some(warehouse_id) = (match profile.warehouse.as_ref() {
            Some(WarehouseSettings::Databricks(s)) => non_empty(Some(s.warehouse_id.as_str())),
            _ => None,
        }) else {
            return;
        };

        #[cfg(not(target_arch = "wasm32"))]
        {
            let verb_label = match action {
                DatabricksWarehouseControl::Start => {
                    crate::localization::text("warehouse.toolbar.start_warehouse")
                }
                DatabricksWarehouseControl::Stop => {
                    crate::localization::text("warehouse.toolbar.stop_warehouse")
                }
            };
            self.set_status(StatusLevel::Busy, format!("{verb_label}: {warehouse_id}"));
            cx.notify();
            self.with_warehouse_sign_in(profile, cx, move |app, ready_profile, cx| {
                let handle = crate::tokio_handle().spawn(async move {
                    let what = match action {
                        DatabricksWarehouseControl::Start => "warehouse: start",
                        DatabricksWarehouseControl::Stop => "warehouse: stop",
                    };
                    super::production_rules::admit_change(&ready_profile, None, what)
                        .await
                        .map_err(sqlly_core::StudioError::Message)?;
                    let done = async {
                        let client = sqlly_engines::databricks::open_client(&ready_profile).await?;
                        match action {
                            DatabricksWarehouseControl::Start => {
                                sqlly_engines::databricks::start_warehouse(&client).await
                            }
                            DatabricksWarehouseControl::Stop => {
                                sqlly_engines::databricks::stop_warehouse(&client).await
                            }
                        }
                    }
                    .await;
                    if done.is_err() {
                        super::production_rules::change_failed(&ready_profile, None, what).await;
                    }
                    done
                });
                cx.spawn(async move |this, cx| {
                    let result = handle.await;
                    let _ = this.update(cx, |app, cx| {
                        match result {
                            Ok(Ok(())) => {
                                app.set_status(
                                    StatusLevel::Info,
                                    format!("{verb_label}: {warehouse_id}"),
                                );
                                app.refresh_databricks_warehouses(cx);
                            }
                            Ok(Err(err)) => app.set_status(
                                StatusLevel::Error,
                                crate::localization::message(err.message()),
                            ),
                            Err(err) => app.set_status(StatusLevel::Error, err.to_string()),
                        }
                        cx.notify();
                    });
                })
                .detach();
                let _ = app;
            });
        }

        #[cfg(target_arch = "wasm32")]
        {
            let _ = (action, warehouse_id, cx);
        }
    }

    /// Toggle BigQuery query caching on the active connection profile (and
    /// persist the change if the connection is saved in `ConnectionStore`).
    pub(super) fn toggle_bigquery_query_cache(&mut self, cx: &mut Context<Self>) {
        let Some(profile) = self.active_profile.as_mut() else {
            return;
        };
        let Some(enabled) = toggle_bigquery_cache_on_profile(profile) else {
            return;
        };
        let id = profile.id.0;
        let store = crate::connection::ConnectionStore::global();
        if let Some(mut saved) = store.get(id) {
            toggle_bigquery_cache_on_profile(&mut saved);
            store.update(id, saved);
        }
        let label = if enabled {
            crate::localization::text("warehouse.toolbar.cache_on")
        } else {
            crate::localization::text("warehouse.toolbar.cache_off")
        };
        self.set_status(StatusLevel::Info, label);
        cx.notify();
    }

    /// Fetch available Snowflake roles for the active connection and cache them
    /// for the toolbar Role switcher.
    pub(super) fn refresh_snowflake_roles(&mut self, cx: &mut Context<Self>) {
        let Some(profile) = self.active_profile.clone() else {
            return;
        };
        if profile.database_type != DatabaseType::Snowflake {
            return;
        }
        let conn_id = profile.id.0;
        if !self
            .warehouse_runs
            .toolbar_cache
            .loading_roles
            .insert(conn_id)
        {
            return;
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.with_warehouse_sign_in(profile, cx, move |_app, ready_profile, cx| {
                let handle = crate::tokio_handle().spawn(async move {
                    sqlly_engines::snowflake::list_roles(&ready_profile).await
                });
                cx.spawn(async move |this, cx| {
                    let result = handle.await;
                    let _ = this.update(cx, |app, cx| {
                        app.warehouse_runs
                            .toolbar_cache
                            .loading_roles
                            .remove(&conn_id);
                        match result {
                            Ok(Ok(roles)) => {
                                app.warehouse_runs
                                    .toolbar_cache
                                    .snowflake_roles
                                    .insert(conn_id, roles);
                            }
                            Ok(Err(err)) => app.set_status(
                                StatusLevel::Error,
                                crate::localization::message(err.message()),
                            ),
                            Err(err) => app.set_status(StatusLevel::Error, err.to_string()),
                        }
                        cx.notify();
                    });
                })
                .detach();
            });
        }
        #[cfg(target_arch = "wasm32")]
        {
            self.warehouse_runs
                .toolbar_cache
                .loading_roles
                .remove(&conn_id);
            let _ = cx;
        }
    }

    /// Switch the active Snowflake connection's role.
    pub(super) fn switch_snowflake_role(&mut self, role: String, cx: &mut Context<Self>) {
        let before = self.active_profile.clone();
        let Some(profile) = self.active_profile.as_mut() else {
            return;
        };
        if profile.database_type != DatabaseType::Snowflake {
            return;
        }
        let settings = match profile.warehouse.as_mut() {
            Some(WarehouseSettings::Snowflake(s)) => s,
            _ => {
                profile.warehouse = Some(WarehouseSettings::Snowflake(
                    sqlly_core::warehouse::SnowflakeSettings::default(),
                ));
                match profile.warehouse.as_mut() {
                    Some(WarehouseSettings::Snowflake(s)) => s,
                    _ => return,
                }
            }
        };
        settings.role = Some(role.clone());
        let id = profile.id.0;
        self.ai_panel_follows(before.as_ref(), cx);
        let store = crate::connection::ConnectionStore::global();
        if let Some(mut saved) = store.get(id)
            && let Some(WarehouseSettings::Snowflake(s)) = saved.warehouse.as_mut()
        {
            s.role = Some(role.clone());
            store.update(id, saved);
        }
        self.set_status(
            StatusLevel::Info,
            crate::localization::format("warehouse.toolbar.role_switched", &[("role", &role)]),
        );
        cx.notify();
    }

    /// Fetch available Snowflake virtual warehouses and live states.
    pub(super) fn refresh_snowflake_warehouses(&mut self, cx: &mut Context<Self>) {
        let Some(profile) = self.active_profile.clone() else {
            return;
        };
        if profile.database_type != DatabaseType::Snowflake {
            return;
        }
        let conn_id = profile.id.0;
        if !self
            .warehouse_runs
            .toolbar_cache
            .loading_warehouses
            .insert(conn_id)
        {
            return;
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.with_warehouse_sign_in(profile, cx, move |_app, ready_profile, cx| {
                let handle = crate::tokio_handle().spawn(async move {
                    sqlly_engines::snowflake::list_warehouses(&ready_profile).await
                });
                cx.spawn(async move |this, cx| {
                    let result = handle.await;
                    let _ = this.update(cx, |app, cx| {
                        app.warehouse_runs
                            .toolbar_cache
                            .loading_warehouses
                            .remove(&conn_id);
                        match result {
                            Ok(Ok(warehouses)) => {
                                let entries = warehouses
                                    .into_iter()
                                    .map(|w| SnowflakeWarehouseCacheEntry {
                                        name: w.name,
                                        state: w.state,
                                        size: w.size,
                                    })
                                    .collect();
                                app.warehouse_runs
                                    .toolbar_cache
                                    .snowflake_warehouses
                                    .insert(conn_id, entries);
                            }
                            Ok(Err(err)) => app.set_status(
                                StatusLevel::Error,
                                crate::localization::message(err.message()),
                            ),
                            Err(err) => app.set_status(StatusLevel::Error, err.to_string()),
                        }
                        cx.notify();
                    });
                })
                .detach();
            });
        }
        #[cfg(target_arch = "wasm32")]
        {
            self.warehouse_runs
                .toolbar_cache
                .loading_warehouses
                .remove(&conn_id);
            let _ = cx;
        }
    }

    /// Switch the active Snowflake connection's virtual warehouse.
    pub(super) fn switch_snowflake_warehouse(&mut self, warehouse: String, cx: &mut Context<Self>) {
        let Some(profile) = self.active_profile.as_mut() else {
            return;
        };
        if profile.database_type != DatabaseType::Snowflake {
            return;
        }
        let settings = match profile.warehouse.as_mut() {
            Some(WarehouseSettings::Snowflake(s)) => s,
            _ => {
                profile.warehouse = Some(WarehouseSettings::Snowflake(
                    sqlly_core::warehouse::SnowflakeSettings::default(),
                ));
                match profile.warehouse.as_mut() {
                    Some(WarehouseSettings::Snowflake(s)) => s,
                    _ => return,
                }
            }
        };
        settings.warehouse = Some(warehouse.clone());
        let id = profile.id.0;
        let store = crate::connection::ConnectionStore::global();
        if let Some(mut saved) = store.get(id)
            && let Some(WarehouseSettings::Snowflake(s)) = saved.warehouse.as_mut()
        {
            s.warehouse = Some(warehouse.clone());
            store.update(id, saved);
        }
        self.set_status(
            StatusLevel::Info,
            crate::localization::format(
                "warehouse.toolbar.warehouse_switched",
                &[("warehouse", &warehouse)],
            ),
        );
        cx.notify();
    }

    /// Fetch available Databricks SQL warehouses and live states.
    pub(super) fn refresh_databricks_warehouses(&mut self, cx: &mut Context<Self>) {
        let Some(profile) = self.active_profile.clone() else {
            return;
        };
        if profile.database_type != DatabaseType::Databricks {
            return;
        }
        let conn_id = profile.id.0;
        if !self
            .warehouse_runs
            .toolbar_cache
            .loading_warehouses
            .insert(conn_id)
        {
            return;
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.with_warehouse_sign_in(profile, cx, move |_app, ready_profile, cx| {
                let handle = crate::tokio_handle().spawn(async move {
                    let client = sqlly_engines::databricks::open_client(&ready_profile).await?;
                    sqlly_engines::databricks::list_warehouses(&client).await
                });
                cx.spawn(async move |this, cx| {
                    let result = handle.await;
                    let _ = this.update(cx, |app, cx| {
                        app.warehouse_runs
                            .toolbar_cache
                            .loading_warehouses
                            .remove(&conn_id);
                        match result {
                            Ok(Ok(warehouses)) => {
                                let entries = warehouses
                                    .into_iter()
                                    .map(|w| DatabricksWarehouseCacheEntry {
                                        id: w.id,
                                        name: w.name,
                                        state: w.state.code().to_string(),
                                    })
                                    .collect();
                                app.warehouse_runs
                                    .toolbar_cache
                                    .databricks_warehouses
                                    .insert(conn_id, entries);
                            }
                            Ok(Err(err)) => app.set_status(
                                StatusLevel::Error,
                                crate::localization::message(err.message()),
                            ),
                            Err(err) => app.set_status(StatusLevel::Error, err.to_string()),
                        }
                        cx.notify();
                    });
                })
                .detach();
            });
        }
        #[cfg(target_arch = "wasm32")]
        {
            self.warehouse_runs
                .toolbar_cache
                .loading_warehouses
                .remove(&conn_id);
            let _ = cx;
        }
    }

    /// Switch the active Databricks connection's SQL warehouse.
    pub(super) fn switch_databricks_warehouse(
        &mut self,
        warehouse_id: String,
        display_name: String,
        cx: &mut Context<Self>,
    ) {
        let Some(profile) = self.active_profile.as_mut() else {
            return;
        };
        if profile.database_type != DatabaseType::Databricks {
            return;
        }
        let settings = match profile.warehouse.as_mut() {
            Some(WarehouseSettings::Databricks(s)) => s,
            _ => {
                profile.warehouse = Some(WarehouseSettings::Databricks(
                    sqlly_core::warehouse::DatabricksSettings::default(),
                ));
                match profile.warehouse.as_mut() {
                    Some(WarehouseSettings::Databricks(s)) => s,
                    _ => return,
                }
            }
        };
        settings.warehouse_id = warehouse_id.clone();
        let id = profile.id.0;
        let store = crate::connection::ConnectionStore::global();
        if let Some(mut saved) = store.get(id)
            && let Some(WarehouseSettings::Databricks(s)) = saved.warehouse.as_mut()
        {
            s.warehouse_id = warehouse_id;
            store.update(id, saved);
        }
        self.set_status(
            StatusLevel::Info,
            crate::localization::format(
                "warehouse.toolbar.warehouse_selected",
                &[("warehouse", &display_name)],
            ),
        );
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_core::connection::SecretRef;
    use sqlly_core::warehouse::{DatabricksSettings, RedshiftSettings, SnowflakeSettings};

    fn test_profile(name: &str, db: DatabaseType) -> ConnectionProfile {
        let mut p =
            ConnectionProfile::sql_login(name, "localhost", "user", SecretRef::empty_in_memory());
        p.database_type = db;
        p
    }

    #[test]
    fn bigquery_free_preview_emits_expected_marker() {
        let sql = bigquery_free_preview_sql(Some("my-proj"), "sales", "orders", 100);
        assert_eq!(
            sql,
            "/* sqlly:bigquery-preview project=my-proj dataset=sales table=orders limit=100 */"
        );
    }

    #[test]
    fn bigquery_free_preview_omits_blank_project_and_defaults_zero_limit() {
        let sql = bigquery_free_preview_sql(Some("  "), "sales", "orders", 0);
        assert_eq!(
            sql,
            "/* sqlly:bigquery-preview dataset=sales table=orders limit=100 */"
        );
        let sql_none = bigquery_free_preview_sql(None, "sales", "orders", 25);
        assert_eq!(
            sql_none,
            "/* sqlly:bigquery-preview dataset=sales table=orders limit=25 */"
        );
    }

    #[test]
    fn bigquery_free_preview_quotes_whitespace_and_strips_comment_close() {
        let sql = bigquery_free_preview_sql(Some("my proj"), "sales data", "ord*/ers", 50);
        assert_eq!(
            sql,
            "/* sqlly:bigquery-preview project=\"my proj\" dataset=\"sales data\" table=orders limit=50 */"
        );
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn bigquery_free_preview_round_trips_through_driver_parser() {
        let sql = bigquery_free_preview_sql(Some("analytics-prod"), "retail", "orders", 100);
        let parsed = sqlly_engines::bigquery::PreviewRequest::parse(&sql)
            .expect("driver must parse generated preview marker");
        assert_eq!(parsed.project.as_deref(), Some("analytics-prod"));
        assert_eq!(parsed.dataset, "retail");
        assert_eq!(parsed.table, "orders");
        assert_eq!(parsed.max_rows, 100);
    }

    #[test]
    fn time_travel_templates_match_each_warehouse_dialect() {
        let sf = time_travel_sql(
            DatabaseType::Snowflake,
            Some("ANALYTICS"),
            Some("PUBLIC"),
            "ORDERS",
        )
        .unwrap();
        assert!(sf.contains(
            "SELECT * FROM \"ANALYTICS\".\"PUBLIC\".\"ORDERS\" AT(OFFSET => -60 * 5) LIMIT 100;"
        ));
        assert!(sf.contains("AT(TIMESTAMP =>"));
        assert!(sf.contains("BEFORE(STATEMENT => '<query_id>')"));

        let bq = time_travel_sql(
            DatabaseType::BigQuery,
            Some("my-proj"),
            Some("sales"),
            "orders",
        )
        .unwrap();
        assert!(bq.contains(
            "SELECT * FROM `my-proj`.`sales`.`orders` FOR SYSTEM_TIME AS OF TIMESTAMP_SUB(CURRENT_TIMESTAMP(), INTERVAL 1 HOUR) LIMIT 100;"
        ));

        let dbx = time_travel_sql(
            DatabaseType::Databricks,
            Some("main"),
            Some("default"),
            "events",
        )
        .unwrap();
        assert!(dbx.contains("SELECT * FROM `main`.`default`.`events` VERSION AS OF 0 LIMIT 100;"));
        assert!(dbx.contains("TIMESTAMP AS OF"));

        assert_eq!(
            time_travel_sql(DatabaseType::Postgres, None, Some("public"), "orders"),
            None
        );
        assert_eq!(
            time_travel_sql(DatabaseType::Redshift, None, Some("public"), "orders"),
            None
        );
    }

    #[test]
    fn time_travel_escapes_identifier_quotes() {
        let sf = time_travel_sql(
            DatabaseType::Snowflake,
            None,
            Some("my\"schema"),
            "my\"table",
        )
        .unwrap();
        assert!(sf.contains("\"my\"\"schema\".\"my\"\"table\""));

        let bq = time_travel_sql(DatabaseType::BigQuery, None, Some("my`ds"), "my`tbl").unwrap();
        assert!(bq.contains("`my\\`ds`.`my\\`tbl`"));
    }

    #[test]
    fn zero_copy_clone_templates_for_snowflake_and_bigquery() {
        let sf = zero_copy_clone_sql(DatabaseType::Snowflake, Some("PROD"), Some("CORE"), "USERS")
            .unwrap();
        assert_eq!(
            sf,
            "CREATE TABLE \"CORE\".\"USERS_clone\" CLONE \"PROD\".\"CORE\".\"USERS\";"
        );

        let bq = zero_copy_clone_sql(
            DatabaseType::BigQuery,
            Some("proj"),
            Some("analytics"),
            "events",
        )
        .unwrap();
        assert_eq!(
            bq,
            "CREATE TABLE `analytics`.`events_clone` CLONE `proj`.`analytics`.`events`;"
        );

        let no_schema = zero_copy_clone_sql(DatabaseType::Snowflake, None, None, "USERS").unwrap();
        assert_eq!(no_schema, "CREATE TABLE \"USERS_clone\" CLONE \"USERS\";");

        assert_eq!(
            zero_copy_clone_sql(DatabaseType::Databricks, Some("main"), Some("s"), "t"),
            None
        );
        assert_eq!(
            zero_copy_clone_sql(DatabaseType::Redshift, None, Some("public"), "t"),
            None
        );
    }

    #[test]
    fn databricks_delta_history_and_detail_templates() {
        assert_eq!(
            delta_history_sql(Some("main"), Some("silver"), "orders"),
            "DESCRIBE HISTORY `main`.`silver`.`orders`;"
        );
        assert_eq!(
            delta_detail_sql(Some("main"), Some("silver"), "orders"),
            "DESCRIBE DETAIL `main`.`silver`.`orders`;"
        );
        assert_eq!(
            delta_history_sql(None, Some("silver"), "my`table"),
            "DESCRIBE HISTORY `silver`.`my``table`;"
        );
    }

    #[test]
    fn redshift_table_health_and_vacuum_analyze_templates() {
        let health = redshift_table_health_sql(Some("public"), "sales_fact");
        assert!(health.contains("FROM svv_table_info"));
        for col in [
            "diststyle",
            "sortkey1",
            "skew_rows",
            "unsorted",
            "stats_off",
            "size",
            "tbl_rows",
            "encoded",
        ] {
            assert!(health.contains(col), "missing column {col}");
        }
        assert!(health.contains("WHERE \"table\" = 'sales_fact' AND schema = 'public';"));

        let escaped = redshift_table_health_sql(Some("o'hare"), "a'b");
        assert!(escaped.contains("WHERE \"table\" = 'a''b' AND schema = 'o''hare';"));

        let no_schema = redshift_table_health_sql(None, "sales_fact");
        assert!(no_schema.contains("WHERE \"table\" = 'sales_fact';"));

        let maint = redshift_vacuum_analyze_sql(Some("public"), "sales\"fact");
        assert_eq!(
            maint,
            "VACUUM \"public\".\"sales\"\"fact\";\nANALYZE \"public\".\"sales\"\"fact\";"
        );
    }

    #[test]
    fn expanded_table_lifecycle_scripts_quote_identifiers() {
        assert_eq!(
            snowflake_undrop_table_sql(Some("ANALYTICS"), Some("PUBLIC"), "ORDERS"),
            "UNDROP TABLE \"ANALYTICS\".\"PUBLIC\".\"ORDERS\";"
        );
        let opt = databricks_optimize_table_sql(Some("main"), Some("silver"), "events");
        assert!(opt.contains("OPTIMIZE `main`.`silver`.`events`;"), "{opt}");
        let restore = databricks_restore_table_sql(Some("main"), Some("silver"), "events");
        assert!(
            restore.contains("RESTORE TABLE `main`.`silver`.`events` TO VERSION AS OF 0;"),
            "{restore}"
        );
        let copy = redshift_copy_from_s3_sql(Some("public"), "orders");
        assert!(copy.contains("COPY \"public\".\"orders\""), "{copy}");
        assert!(copy.contains("FROM 's3://"), "{copy}");
        let unload = redshift_unload_to_s3_sql(Some("public"), "orders");
        assert!(
            unload.contains("UNLOAD ('SELECT * FROM \"public\".\"orders\"')"),
            "{unload}"
        );
        assert!(unload.contains("TO 's3://"), "{unload}");
    }

    #[test]
    fn warehouse_context_summary_extracts_all_four_engines() {
        let mut sf = test_profile("sf", DatabaseType::Snowflake);
        sf.warehouse = Some(WarehouseSettings::Snowflake(SnowflakeSettings {
            role: Some("SYSADMIN".into()),
            warehouse: Some("COMPUTE_WH".into()),
            ..Default::default()
        }));
        assert_eq!(
            WarehouseContextSummary::from_profile(&sf),
            Some(WarehouseContextSummary::Snowflake {
                role: Some("SYSADMIN".into()),
                warehouse: Some("COMPUTE_WH".into()),
            })
        );

        let mut bq = test_profile("bq", DatabaseType::BigQuery);
        bq.warehouse = Some(WarehouseSettings::BigQuery(BigQuerySettings {
            billing_project: "billing-123".into(),
            use_query_cache: Some(false),
            ..Default::default()
        }));
        assert_eq!(
            WarehouseContextSummary::from_profile(&bq),
            Some(WarehouseContextSummary::BigQuery {
                billing_project: Some("billing-123".into()),
                use_query_cache: false,
            })
        );

        let mut dbx = test_profile("dbx", DatabaseType::Databricks);
        dbx.warehouse = Some(WarehouseSettings::Databricks(DatabricksSettings {
            warehouse_id: "wh-abc123".into(),
            schema: Some("analytics".into()),
            ..Default::default()
        }));
        assert_eq!(
            WarehouseContextSummary::from_profile(&dbx),
            Some(WarehouseContextSummary::Databricks {
                warehouse_id: Some("wh-abc123".into()),
                schema: Some("analytics".into()),
            })
        );

        let mut rs = test_profile("rs", DatabaseType::Redshift);
        rs.server = "workgroup.12345.us-east-1.redshift-serverless.amazonaws.com".into();
        rs.warehouse = Some(WarehouseSettings::Redshift(RedshiftSettings {
            deployment: RedshiftDeployment::Detect,
            region: Some("us-east-1".into()),
        }));
        assert_eq!(
            WarehouseContextSummary::from_profile(&rs),
            Some(WarehouseContextSummary::Redshift {
                deployment: Some(RedshiftDeploymentKind::Serverless),
            })
        );

        rs.warehouse = Some(WarehouseSettings::Redshift(RedshiftSettings {
            deployment: RedshiftDeployment::Provisioned {
                cluster_id: "prod-cluster".into(),
            },
            region: None,
        }));
        assert_eq!(
            WarehouseContextSummary::from_profile(&rs),
            Some(WarehouseContextSummary::Redshift {
                deployment: Some(RedshiftDeploymentKind::Provisioned),
            })
        );

        let pg = test_profile("pg", DatabaseType::Postgres);
        assert_eq!(WarehouseContextSummary::from_profile(&pg), None);
    }

    #[test]
    fn toggle_bigquery_cache_flips_state_from_default_true() {
        let mut bq = test_profile("bq", DatabaseType::BigQuery);
        assert_eq!(toggle_bigquery_cache_on_profile(&mut bq), Some(false));
        assert_eq!(
            WarehouseContextSummary::from_profile(&bq),
            Some(WarehouseContextSummary::BigQuery {
                billing_project: None,
                use_query_cache: false,
            })
        );
        assert_eq!(toggle_bigquery_cache_on_profile(&mut bq), Some(true));

        let mut pg = test_profile("pg", DatabaseType::Postgres);
        assert_eq!(toggle_bigquery_cache_on_profile(&mut pg), None);
    }
}
