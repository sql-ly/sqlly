//! Server facts gathered right after a successful connection test:
//! product, version, charset/collation, identifier case sensitivity,
//! current user/database, TLS, and client-measured latency. One read-only
//! probe per engine family, run through the `QueryExecutor` port so every
//! route (direct, relay, browser) reuses it.

use sqlly_core::{CellValue, ConnectionProfile, StudioError, StudioResult};
use sqlly_lang::sqlmodel::{ConnectionKind, DatabaseType};

use crate::query::{QueryEvent, QueryExecutor};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum IdentifierCase {
    Sensitive,
    Insensitive,
    #[default]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub struct ServerInfo {
    pub product: String,
    pub version: String,
    pub server_charset: Option<String>,
    pub server_collation: Option<String>,
    pub identifier_case: IdentifierCase,
    pub current_user: Option<String>,
    pub database: Option<String>,
    /// `None` when the engine cannot report it (SQLite; engines without the view).
    pub tls_in_use: Option<bool>,
    pub latency_ms: Option<u64>,
    /// Engines that grant capabilities separately (Azure Data Explorer:
    /// queries, schema discovery, management reads, statistics) report each
    /// one here; empty for every other engine.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capabilities: Vec<CapabilityCheck>,
}

/// One line of a connection test's capability checklist.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CapabilityCheck {
    /// Stable code: `query`, `schema_discovery`, `management_read`,
    /// `statistics`.
    pub capability: String,
    pub state: CapabilityCheckState,
    /// The service's own text for a denied / unsupported / unknown state.
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum CapabilityCheckState {
    Ok,
    Denied,
    Unsupported,
    Unknown,
}

impl CapabilityCheckState {
    fn from_code(code: &str) -> Self {
        match code {
            "ok" => CapabilityCheckState::Ok,
            "denied" => CapabilityCheckState::Denied,
            "unsupported" => CapabilityCheckState::Unsupported,
            _ => CapabilityCheckState::Unknown,
        }
    }
}

/// The text the Kusto driver answers with its capability checklist (one
/// row per capability: code, state, detail). Spelled out here because the
/// browser build has no driver crate; a native test keeps it equal to
/// `sqlly_engines::kusto::CAPABILITY_PROBE`.
pub const KUSTO_CAPABILITY_PROBE: &str = ".show sqlly-capabilities";

/// The cluster's build version (first column, `BuildVersion`). A management
/// read: when it is denied the version stays empty and the UI says "Not
/// reported" instead of guessing.
pub const KUSTO_VERSION_PROBE: &str = ".show version";

/// The probe for an engine family, or `None` for kinds without a driver.
/// Every statement selects ONE row whose columns are, in order:
/// product, version, charset, collation, case_flag, user, database, tls.
pub fn probe_sql(db: DatabaseType) -> Option<&'static str> {
    match db.connection_kind() {
        ConnectionKind::Tds => Some(
            "SELECT 'Microsoft SQL Server' AS product, CAST(SERVERPROPERTY('ProductVersion') AS nvarchar(128)) AS version, NULL AS charset, CAST(SERVERPROPERTY('Collation') AS nvarchar(128)) AS collation, CASE WHEN CAST(SERVERPROPERTY('Collation') AS nvarchar(128)) LIKE '%_CS_%' THEN 1 ELSE 0 END AS case_flag, SUSER_SNAME() AS current_user_name, DB_NAME() AS database_name, (SELECT TOP 1 CASE encrypt_option WHEN 'TRUE' THEN 1 ELSE 0 END FROM sys.dm_exec_connections WHERE session_id = @@SPID) AS tls",
        ),
        ConnectionKind::PostgresWire => Some(
            "SELECT 'PostgreSQL' AS product, current_setting('server_version') AS version, current_setting('server_encoding') AS charset, current_setting('lc_collate') AS collation, 1 AS case_flag, current_user::text AS current_user_name, current_database()::text AS database_name, (SELECT CASE WHEN ssl THEN 1 ELSE 0 END FROM pg_stat_ssl WHERE pid = pg_backend_pid()) AS tls",
        ),
        ConnectionKind::MySqlWire => Some(
            "SELECT IF(VERSION() LIKE '%MariaDB%', 'MariaDB', 'MySQL') AS product, VERSION() AS version, @@character_set_server AS charset, @@collation_server AS collation, IF(@@lower_case_table_names = 0, 1, 0) AS case_flag, CURRENT_USER() AS current_user_name, DATABASE() AS database_name, (SELECT IF(VARIABLE_VALUE = '', 0, 1) FROM performance_schema.session_status WHERE VARIABLE_NAME = 'Ssl_cipher') AS tls",
        ),
        ConnectionKind::SqliteFile => Some(
            "SELECT 'SQLite' AS product, sqlite_version() AS version, 'UTF-8' AS charset, 'BINARY' AS collation, 0 AS case_flag, NULL AS current_user_name, 'main' AS database_name, NULL AS tls",
        ),
        // libSQL embeds SQLite; the server (sqld / Turso) reports no user
        // and TLS is decided by the URL the driver dialed.
        ConnectionKind::HranaHttp => Some(
            "SELECT 'libSQL' AS product, sqlite_version() AS version, 'UTF-8' AS charset, 'BINARY' AS collation, 0 AS case_flag, NULL AS current_user_name, 'main' AS database_name, NULL AS tls",
        ),
        ConnectionKind::DuckDbFile => Some(
            "SELECT 'DuckDB' AS product, version() AS version, 'UTF-8' AS charset, NULL AS collation, 0 AS case_flag, NULL AS current_user_name, current_database() AS database_name, NULL AS tls",
        ),
        // ClickHouse identifiers are case-sensitive; TLS is decided by the
        // URL scheme the driver dialed, which the server does not report.
        ConnectionKind::ClickHouseHttp => Some(
            "SELECT 'ClickHouse' AS product, version() AS version, 'UTF-8' AS charset, NULL AS collation, 1 AS case_flag, currentUser() AS current_user_name, currentDatabase() AS database_name, NULL AS tls",
        ),
        // Public dictionary views only (no v$ grants needed); the container
        // name is the PDB the session landed in.
        ConnectionKind::OracleNet => Some(
            "SELECT 'Oracle Database' AS product, (SELECT v.version FROM product_component_version v WHERE v.product LIKE 'Oracle%' FETCH FIRST 1 ROWS ONLY) AS version, (SELECT p.value FROM nls_database_parameters p WHERE p.parameter = 'NLS_CHARACTERSET') AS charset, (SELECT p.value FROM nls_session_parameters p WHERE p.parameter = 'NLS_SORT') AS collation, 1 AS case_flag, USER AS current_user_name, SYS_CONTEXT('USERENV', 'CON_NAME') AS database_name, CASE SYS_CONTEXT('USERENV', 'NETWORK_PROTOCOL') WHEN 'tcps' THEN 1 ELSE 0 END AS tls FROM DUAL",
        ),
        // Redis: the driver composes the row from INFO server + ACL WHOAMI.
        ConnectionKind::Resp => Some("SQLLY.SERVERINFO"),
        // Document stores: the adapter lists what the sign-in may see.
        ConnectionKind::DocStore => Some("SQLLY.SERVERINFO"),
        // Azure Data Explorer: the signed-in identity from the token, the
        // request's database; KQL names are case-sensitive and the REST
        // endpoint is always HTTPS (the local emulator excepted). The cluster
        // reports no charset, so none is claimed; the version comes from
        // `.show version` (see `KUSTO_VERSION_PROBE`).
        ConnectionKind::KustoHttp => Some(
            "print d = current_principal_details() | project product = 'Azure Data Explorer', version = '', charset = '', collation = '', case_flag = 1, current_user_name = coalesce(tostring(d.UserPrincipalName), tostring(d.DisplayName), current_principal()), database_name = current_database(), tls = iff(current_cluster_endpoint() startswith 'http:', 0, 1)",
        ),
        ConnectionKind::RedshiftWire => Some(
            "SELECT 'Amazon Redshift' AS product, SUBSTRING(version(), GREATEST(POSITION('Redshift ' IN version()), 1)) AS version, 'UTF-8' AS charset, CAST(NULL AS varchar) AS collation, CAST(NULL AS integer) AS case_flag, current_user AS current_user_name, current_database() AS database_name, CAST(NULL AS integer) AS tls",
        ),
        // Answered by the drivers without any compute, in the shape of
        // `MetadataQuery::ServerCapability` (see `warehouse_info`).
        ConnectionKind::SnowflakeHttp => Some("SHOW SQLLY CATALOG capability"),
        ConnectionKind::BigQueryHttp => {
            Some("/* sqlly:bigquery-catalog */ SELECT '{\"kind\":\"server_capability\"}'")
        }
        ConnectionKind::DatabricksHttp => {
            Some("/* sqlly:databricks-catalog */ SELECT '{\"kind\":\"server_capability\"}'")
        }
        ConnectionKind::AnalysisServicesHttp => {
            Some("/* sqlly:semantic-model */ SELECT '{\"kind\":\"server_capability\"}'")
        }
        _ => None,
    }
}

/// A semantic model's details, from the driver's `ServerCapability` answer:
/// version, then product. The model names no user, and names in it are not
/// case-sensitive.
fn semantic_model_info(profile: &ConnectionProfile, row: &[CellValue]) -> ServerInfo {
    let endpoint = sqlly_core::SemanticModelEndpoint::parse(&profile.server).ok();
    ServerInfo {
        product: row
            .get(1)
            .and_then(cell_as_string)
            .unwrap_or_else(|| profile.database_type.display_name().to_string()),
        version: row.first().and_then(cell_as_string).unwrap_or_default(),
        server_charset: None,
        server_collation: None,
        identifier_case: IdentifierCase::Insensitive,
        current_user: None,
        database: profile.database.clone().filter(|name| !name.is_empty()),
        tls_in_use: endpoint.map(|e| {
            !matches!(
                e,
                sqlly_core::SemanticModelEndpoint::Xmla {
                    plaintext: true,
                    ..
                }
            )
        }),
        latency_ms: None,
        capabilities: Vec::new(),
    }
}

/// A stateless warehouse's details: it has no session to ask for a user or a
/// character set, so those stay unknown.
fn warehouse_info(profile: &ConnectionProfile, row: &[CellValue]) -> ServerInfo {
    let db = profile.database_type;
    let version = row.first().and_then(cell_as_string).unwrap_or_default();
    ServerInfo {
        product: db.display_name().to_string(),
        version: if version == db.display_name() {
            String::new()
        } else {
            version
        },
        server_charset: None,
        server_collation: None,
        identifier_case: IdentifierCase::Unknown,
        current_user: None,
        database: profile.database.clone().filter(|name| !name.is_empty()),
        // The drivers refuse anything but verified HTTPS.
        tls_in_use: Some(true),
        latency_ms: None,
        capabilities: Vec::new(),
    }
}

fn probe_sql_minimal(db: DatabaseType) -> Option<&'static str> {
    match db.connection_kind() {
        ConnectionKind::Tds => Some(
            "SELECT 'Microsoft SQL Server' AS product, CAST(SERVERPROPERTY('ProductVersion') AS nvarchar(128)) AS version, NULL AS charset, CAST(SERVERPROPERTY('Collation') AS nvarchar(128)) AS collation, CASE WHEN CAST(SERVERPROPERTY('Collation') AS nvarchar(128)) LIKE '%_CS_%' THEN 1 ELSE 0 END AS case_flag, SUSER_SNAME() AS current_user_name, DB_NAME() AS database_name, NULL AS tls",
        ),
        ConnectionKind::PostgresWire => Some(
            "SELECT 'PostgreSQL' AS product, current_setting('server_version') AS version, current_setting('server_encoding') AS charset, current_setting('lc_collate') AS collation, 1 AS case_flag, current_user::text AS current_user_name, current_database()::text AS database_name, NULL AS tls",
        ),
        ConnectionKind::MySqlWire => Some(
            "SELECT IF(VERSION() LIKE '%MariaDB%', 'MariaDB', 'MySQL') AS product, VERSION() AS version, @@character_set_server AS charset, @@collation_server AS collation, IF(@@lower_case_table_names = 0, 1, 0) AS case_flag, CURRENT_USER() AS current_user_name, DATABASE() AS database_name, NULL AS tls",
        ),
        ConnectionKind::SqliteFile
        | ConnectionKind::HranaHttp
        | ConnectionKind::DuckDbFile
        | ConnectionKind::ClickHouseHttp
        | ConnectionKind::OracleNet
        | ConnectionKind::Resp
        | ConnectionKind::DocStore
        | ConnectionKind::KustoHttp
        | ConnectionKind::AnalysisServicesHttp
        | ConnectionKind::SnowflakeHttp
        | ConnectionKind::BigQueryHttp
        | ConnectionKind::DatabricksHttp
        | ConnectionKind::RedshiftWire => probe_sql(db),
        _ => None,
    }
}

fn cell_as_string(value: &CellValue) -> Option<String> {
    match value {
        CellValue::Null => None,
        CellValue::Bool(b) => Some(b.to_string()),
        CellValue::I64(n) => Some(n.to_string()),
        CellValue::F64(f) => Some(f.to_string()),
        CellValue::String(s) if s.is_empty() => None,
        CellValue::String(s) => Some(s.clone()),
        CellValue::Bytes(_) => None,
    }
}

fn parse_flag(value: &CellValue) -> Option<bool> {
    match value {
        CellValue::Null => None,
        CellValue::Bool(b) => Some(*b),
        CellValue::I64(1) => Some(true),
        CellValue::I64(0) => Some(false),
        CellValue::String(s) => match s.trim() {
            "1" | "true" | "TRUE" => Some(true),
            "0" | "false" | "FALSE" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

fn parse_identifier_case(value: &CellValue) -> IdentifierCase {
    match parse_flag(value) {
        Some(true) => IdentifierCase::Sensitive,
        Some(false) => IdentifierCase::Insensitive,
        None => IdentifierCase::Unknown,
    }
}

/// Parse the probe's single row (missing/NULL cells become `None`).
pub fn parse_probe_row(db: DatabaseType, row: &[CellValue]) -> ServerInfo {
    let mut info = ServerInfo {
        product: row.first().and_then(cell_as_string).unwrap_or_default(),
        version: row.get(1).and_then(cell_as_string).unwrap_or_default(),
        server_charset: row.get(2).and_then(cell_as_string),
        server_collation: row.get(3).and_then(cell_as_string),
        identifier_case: row
            .get(4)
            .map(parse_identifier_case)
            .unwrap_or(IdentifierCase::Unknown),
        current_user: row.get(5).and_then(cell_as_string),
        database: row.get(6).and_then(cell_as_string),
        tls_in_use: row.get(7).and_then(parse_flag),
        latency_ms: None,
        capabilities: Vec::new(),
    };

    if db.connection_kind() == ConnectionKind::PostgresWire
        && info.version.starts_with("CockroachDB")
    {
        info.product = "CockroachDB".to_string();
    }

    info
}

async fn execute_probe_rows(
    queries: &dyn QueryExecutor,
    profile: &ConnectionProfile,
    sql: &str,
    first_only: bool,
) -> StudioResult<Vec<Vec<CellValue>>> {
    let sql = sqlly_intel::query::safety::apply_connection_policy_for(profile, sql)?;
    let handle = queries.execute(profile, &sql, 8).await?;
    let mut events = handle.events;
    let mut collected: Vec<Vec<CellValue>> = Vec::new();

    loop {
        match events.recv().await.unwrap_or(QueryEvent::Cancelled) {
            QueryEvent::Rows { index: 0, rows } if !rows.is_empty() => {
                collected.extend(rows);
                if first_only {
                    break;
                }
            }
            QueryEvent::Error { message } => {
                return Err(StudioError::QueryExecution(message));
            }
            QueryEvent::Completed { .. } => break,
            QueryEvent::Cancelled => {
                return Err(StudioError::Connection(crate::query::STOPPED_EARLY.into()));
            }
            _ => {}
        }
    }
    Ok(collected)
}

async fn execute_probe_row(
    queries: &dyn QueryExecutor,
    profile: &ConnectionProfile,
    sql: &str,
) -> StudioResult<Vec<CellValue>> {
    let row = execute_probe_rows(queries, profile, sql, true)
        .await?
        .into_iter()
        .next();
    row.ok_or_else(|| {
        StudioError::QueryExecutionMessage(sqlly_core::DisplayMessage::new(
            "services.server_info.no_rows",
            "Query execution error: server info probe returned no rows",
        ))
    })
}

/// Run the probe through the port. `latency_ms` is filled by the caller
/// (it wraps the handshake, not this query).
pub async fn collect_server_info(
    queries: &dyn QueryExecutor,
    profile: &ConnectionProfile,
) -> StudioResult<ServerInfo> {
    let db = profile.database_type;
    let Some(sql) = probe_sql(db) else {
        return Err(StudioError::CapabilityNotSupported(format!(
            "server info probe is not available for {}",
            db.display_name()
        )));
    };

    if db.is_http_warehouse() {
        return Ok(warehouse_info(
            profile,
            &execute_probe_row(queries, profile, sql).await?,
        ));
    }

    if db.is_dax() {
        return Ok(semantic_model_info(
            profile,
            &execute_probe_row(queries, profile, sql).await?,
        ));
    }

    if db.is_kql() {
        let mut info = parse_probe_row(db, &execute_probe_row(queries, profile, sql).await?);
        if info.version.is_empty()
            && let Ok(row) = execute_probe_row(queries, profile, KUSTO_VERSION_PROBE).await
        {
            info.version = row.first().and_then(cell_as_string).unwrap_or_default();
        }
        info.capabilities = collect_capabilities(queries, profile).await;
        return Ok(info);
    }

    if db.connection_kind() == ConnectionKind::ClickHouseHttp {
        let mut info = parse_probe_row(db, &execute_probe_row(queries, profile, sql).await?);
        info.tls_in_use = Some(
            profile.effective_tls_mode() != sqlly_core::TlsMode::Disable
                || profile
                    .server
                    .trim()
                    .to_ascii_lowercase()
                    .starts_with("https://"),
        );
        info.capabilities = collect_clickhouse_capabilities(queries, profile, &info.version).await;
        return Ok(info);
    }

    match execute_probe_row(queries, profile, sql).await {
        Ok(row) => Ok(parse_probe_row(db, &row)),
        Err(first) => {
            let Some(minimal) = probe_sql_minimal(db) else {
                return Err(first);
            };
            if minimal == sql {
                return Err(first);
            }
            execute_probe_row(queries, profile, minimal)
                .await
                .map(|row| parse_probe_row(db, &row))
        }
    }
}

/// The capability checklist rows (Azure Data Explorer). A probe that cannot
/// run at all yields an empty list rather than failing the server details.
async fn collect_capabilities(
    queries: &dyn QueryExecutor,
    profile: &ConnectionProfile,
) -> Vec<CapabilityCheck> {
    let Ok(rows) = execute_probe_rows(queries, profile, KUSTO_CAPABILITY_PROBE, false).await else {
        return Vec::new();
    };
    parse_capability_rows(&rows)
}

/// Parse the capability probe's rows (`capability`, `state`, `detail`).
pub fn parse_capability_rows(rows: &[Vec<CellValue>]) -> Vec<CapabilityCheck> {
    rows.iter()
        .filter_map(|row| {
            let capability = row.first().and_then(cell_as_string)?;
            let state = row
                .get(1)
                .and_then(cell_as_string)
                .map(|code| CapabilityCheckState::from_code(&code))
                .unwrap_or(CapabilityCheckState::Unknown);
            Some(CapabilityCheck {
                capability,
                state,
                detail: row.get(2).and_then(cell_as_string),
            })
        })
        .collect()
}

/// Parse leading `(major, minor)` from a ClickHouse version string
/// (e.g. `"26.9.3.38"`, `"23.3.1.2823-alpine"`).
pub fn parse_clickhouse_major_minor(version: &str) -> Option<(u32, u32)> {
    let mut parts = version
        .trim()
        .split(|c: char| !c.is_ascii_digit())
        .filter(|s| !s.is_empty());
    let major: u32 = parts.next()?.parse().ok()?;
    let minor: u32 = parts.next()?.parse().ok()?;
    Some((major, minor))
}

fn classify_clickhouse_probe_error(err: &StudioError) -> (CapabilityCheckState, String) {
    use crate::admin::clickhouse_health::{HealthQueryError, classify_health_error};
    let raw = match err {
        StudioError::QueryExecution(msg) | StudioError::Authentication(msg) => msg.clone(),
        other => other.to_string(),
    };
    match classify_health_error(&raw) {
        HealthQueryError::PermissionDenied { .. } => {
            (CapabilityCheckState::Denied, "Access denied".to_string())
        }
        HealthQueryError::Unsupported { .. } => (
            CapabilityCheckState::Unsupported,
            "Not available on this server".to_string(),
        ),
        HealthQueryError::Failed { .. } => {
            (CapabilityCheckState::Unknown, "Probe failed".to_string())
        }
    }
}

async fn collect_clickhouse_capabilities(
    queries: &dyn QueryExecutor,
    profile: &ConnectionProfile,
    version: &str,
) -> Vec<CapabilityCheck> {
    let mut checks = Vec::with_capacity(6);

    // 1. Query execution (already proven by the main server_info row).
    checks.push(CapabilityCheck {
        capability: "query".to_string(),
        state: CapabilityCheckState::Ok,
        detail: None,
    });

    // Read `cloud_mode` and `readonly` settings in one bounded probe.
    let mut cloud_mode_setting = false;
    let mut readonly_setting: Option<u64> = None;
    if let Ok(rows) = execute_probe_rows(
        queries,
        profile,
        "/* sqlly:health */ SELECT name, value FROM system.settings WHERE name IN ('cloud_mode', 'readonly') LIMIT 4",
        false,
    )
    .await
    {
        for row in &rows {
            let name = row.first().and_then(cell_as_string).unwrap_or_default();
            let val = row.get(1).and_then(cell_as_string).unwrap_or_default();
            match name.as_str() {
                "cloud_mode" => {
                    cloud_mode_setting = matches!(val.trim(), "1" | "2" | "true" | "TRUE");
                }
                "readonly" => {
                    readonly_setting = val.trim().parse::<u64>().ok();
                }
                _ => {}
            }
        }
    }

    let host_lower = profile.server.trim().to_ascii_lowercase();
    let mut is_cloud = cloud_mode_setting || host_lower.contains(".clickhouse.cloud");

    // 2 + 3. Schema discovery (`system.tables`), plus `Shared%MergeTree` cloud signal.
    let schema_check = match execute_probe_rows(
        queries,
        profile,
        "/* sqlly:health */ SELECT 1 FROM system.tables LIMIT 1",
        true,
    )
    .await
    {
        Ok(_) => {
            if !is_cloud
                && let Ok(shared_rows) = execute_probe_rows(
                    queries,
                    profile,
                    "/* sqlly:health */ SELECT 1 FROM system.tables WHERE engine LIKE 'Shared%MergeTree' LIMIT 1",
                    true,
                )
                .await
                && !shared_rows.is_empty()
            {
                is_cloud = true;
            }
            CapabilityCheck {
                capability: "schema_discovery".to_string(),
                state: CapabilityCheckState::Ok,
                detail: None,
            }
        }
        Err(err) => {
            let (state, detail) = classify_clickhouse_probe_error(&err);
            CapabilityCheck {
                capability: "schema_discovery".to_string(),
                state,
                detail: Some(format!("{detail} (system.tables)")),
            }
        }
    };

    // 2. Deployment mode (`ClickHouse Cloud` vs `Self-hosted`).
    checks.push(CapabilityCheck {
        capability: "deployment_mode".to_string(),
        state: CapabilityCheckState::Ok,
        detail: Some(
            if is_cloud {
                "ClickHouse Cloud"
            } else {
                "Self-hosted"
            }
            .to_string(),
        ),
    });

    // 3. Schema discovery.
    checks.push(schema_check);

    // 4. Query log (`system.query_log`, falling back to `system.user_query_log`).
    let query_log_check = match execute_probe_rows(
        queries,
        profile,
        "/* sqlly:health */ SELECT 1 FROM system.query_log LIMIT 1",
        true,
    )
    .await
    {
        Ok(_) => CapabilityCheck {
            capability: "query_log".to_string(),
            state: CapabilityCheckState::Ok,
            detail: Some("system.query_log".to_string()),
        },
        Err(primary_err) => {
            let (primary_state, _) = classify_clickhouse_probe_error(&primary_err);
            match execute_probe_rows(
                queries,
                profile,
                "/* sqlly:health */ SELECT 1 FROM system.user_query_log LIMIT 1",
                true,
            )
            .await
            {
                Ok(_) => CapabilityCheck {
                    capability: "query_log".to_string(),
                    state: CapabilityCheckState::Ok,
                    detail: Some("system.user_query_log".to_string()),
                },
                Err(fallback_err) => {
                    let (fallback_state, _) = classify_clickhouse_probe_error(&fallback_err);
                    let state = if primary_state == CapabilityCheckState::Denied
                        || fallback_state == CapabilityCheckState::Denied
                    {
                        CapabilityCheckState::Denied
                    } else if primary_state == CapabilityCheckState::Unsupported
                        && fallback_state == CapabilityCheckState::Unsupported
                    {
                        CapabilityCheckState::Unsupported
                    } else {
                        primary_state
                    };
                    let detail = match state {
                        CapabilityCheckState::Denied => "SELECT on system.query_log denied",
                        CapabilityCheckState::Unsupported => {
                            "Query log disabled or not yet flushed"
                        }
                        _ => "Unable to verify system.query_log",
                    };
                    CapabilityCheck {
                        capability: "query_log".to_string(),
                        state,
                        detail: Some(detail.to_string()),
                    }
                }
            }
        }
    };
    checks.push(query_log_check);

    // 5. Parts catalog (`system.parts`).
    let parts_check = match execute_probe_rows(
        queries,
        profile,
        "/* sqlly:health */ SELECT 1 FROM system.parts LIMIT 1",
        true,
    )
    .await
    {
        Ok(_) => CapabilityCheck {
            capability: "parts_catalog".to_string(),
            state: CapabilityCheckState::Ok,
            detail: None,
        },
        Err(err) => {
            let (state, detail) = classify_clickhouse_probe_error(&err);
            CapabilityCheck {
                capability: "parts_catalog".to_string(),
                state,
                detail: Some(format!("{detail} (system.parts)")),
            }
        }
    };
    checks.push(parts_check);

    // 6. Lightweight mutations (`DELETE FROM` requires ClickHouse >= 23.3 and `readonly = 0`).
    let lw_check = match parse_clickhouse_major_minor(version) {
        Some((major, minor)) if (major, minor) < (23, 3) => CapabilityCheck {
            capability: "lightweight_mutations".to_string(),
            state: CapabilityCheckState::Unsupported,
            detail: Some(format!(
                "Requires ClickHouse 23.3+ (server is {major}.{minor})"
            )),
        },
        Some(_) => {
            if profile.selects_only() || profile.enforce_read_only {
                CapabilityCheck {
                    capability: "lightweight_mutations".to_string(),
                    state: CapabilityCheckState::Denied,
                    detail: Some("Connection is in read-only mode".to_string()),
                }
            } else if let Some(ro) = readonly_setting
                && ro != 0
            {
                CapabilityCheck {
                    capability: "lightweight_mutations".to_string(),
                    state: CapabilityCheckState::Denied,
                    detail: Some(format!("Server profile has readonly = {ro}")),
                }
            } else {
                CapabilityCheck {
                    capability: "lightweight_mutations".to_string(),
                    state: CapabilityCheckState::Ok,
                    detail: None,
                }
            }
        }
        None => CapabilityCheck {
            capability: "lightweight_mutations".to_string(),
            state: CapabilityCheckState::Unknown,
            detail: Some("Could not parse ClickHouse version".to_string()),
        },
    };
    checks.push(lw_check);

    checks
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use sqlly_core::SecretProvider;
    use std::sync::{Arc, Mutex};
    use tokio::sync::mpsc;

    struct FakeQueries {
        executed: Arc<Mutex<Vec<String>>>,
        responses: Mutex<Vec<Result<Vec<CellValue>, String>>>,
    }

    impl FakeQueries {
        fn new(responses: Vec<Result<Vec<CellValue>, String>>) -> Self {
            Self {
                executed: Arc::new(Mutex::new(Vec::new())),
                responses: Mutex::new(responses),
            }
        }

        fn executed(&self) -> Vec<String> {
            self.executed.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl QueryExecutor for FakeQueries {
        async fn execute(
            &self,
            _profile: &ConnectionProfile,
            sql: &str,
            _row_buffer: usize,
        ) -> StudioResult<crate::query::QueryHandle> {
            self.executed.lock().unwrap().push(sql.to_string());
            let response = self.responses.lock().unwrap().remove(0);
            let (tx, rx) = mpsc::channel(8);
            tokio::spawn(async move {
                match response {
                    Ok(row) => {
                        let _ = tx
                            .send(QueryEvent::ResultSet {
                                index: 0,
                                columns: vec![],
                            })
                            .await;
                        let _ = tx
                            .send(QueryEvent::Rows {
                                index: 0,
                                rows: vec![row],
                            })
                            .await;
                        let _ = tx.send(QueryEvent::Completed { elapsed_ms: 1 }).await;
                    }
                    Err(message) => {
                        let _ = tx.send(QueryEvent::Error { message }).await;
                    }
                }
            });
            Ok(crate::query::QueryHandle {
                task_id: "server-info-test".into(),
                events: rx,
            })
        }

        async fn cancel(&self, _task_id: &str) -> StudioResult<()> {
            Ok(())
        }
    }

    fn profile(db_type: DatabaseType) -> ConnectionProfile {
        let mut profile = ConnectionProfile::sql_login(
            "server-info-test",
            "localhost",
            "sa",
            sqlly_core::SecretRef {
                provider: SecretProvider::InMemory,
                key: "k".into(),
            },
        );
        profile.database_type = db_type;
        profile
    }

    fn sample_row() -> Vec<CellValue> {
        vec![
            CellValue::String("MySQL".into()),
            CellValue::String("8.0.1".into()),
            CellValue::String("utf8mb4".into()),
            CellValue::String("utf8mb4_general_ci".into()),
            CellValue::I64(1),
            CellValue::String("root@localhost".into()),
            CellValue::String("app".into()),
            CellValue::I64(1),
        ]
    }

    #[test]
    fn probe_sql_exists_for_the_native_kinds_and_not_for_db2() {
        assert!(probe_sql(DatabaseType::SqlServer).is_some());
        assert!(probe_sql(DatabaseType::Postgres).is_some());
        assert!(probe_sql(DatabaseType::MySql).is_some());
        assert!(probe_sql(DatabaseType::Sqlite).is_some());
        let oracle = probe_sql(DatabaseType::Oracle).unwrap();
        assert!(oracle.contains("FROM DUAL"));
        assert!(oracle.contains("CON_NAME"));
        assert!(probe_sql(DatabaseType::Db2).is_none());
    }

    #[test]
    fn parse_probe_row_maps_case_and_tls_flags() {
        let row = sample_row();
        let info = parse_probe_row(DatabaseType::MySql, &row);
        assert_eq!(info.identifier_case, IdentifierCase::Sensitive);
        assert_eq!(info.tls_in_use, Some(true));

        let mut bool_row = row.clone();
        bool_row[4] = CellValue::Bool(false);
        bool_row[7] = CellValue::Bool(false);
        let info = parse_probe_row(DatabaseType::MySql, &bool_row);
        assert_eq!(info.identifier_case, IdentifierCase::Insensitive);
        assert_eq!(info.tls_in_use, Some(false));

        let mut str_row = row;
        str_row[4] = CellValue::String("0".into());
        str_row[7] = CellValue::String("0".into());
        let info = parse_probe_row(DatabaseType::MySql, &str_row);
        assert_eq!(info.identifier_case, IdentifierCase::Insensitive);
        assert_eq!(info.tls_in_use, Some(false));
    }

    #[tokio::test]
    async fn collect_server_info_returns_row_from_executor() {
        let queries = FakeQueries::new(vec![Ok(sample_row())]);
        let info = collect_server_info(&queries, &profile(DatabaseType::MySql))
            .await
            .unwrap();
        assert_eq!(info.product, "MySQL");
        assert_eq!(info.version, "8.0.1");
        assert_eq!(info.database.as_deref(), Some("app"));
        assert!(!queries.executed().is_empty());
    }

    #[tokio::test]
    async fn collect_server_info_retries_without_tls_on_error() {
        let mut minimal_row = sample_row();
        minimal_row[7] = CellValue::Null;
        let queries = FakeQueries::new(vec![
            Err("permission denied on sys.dm_exec_connections".into()),
            Ok(minimal_row),
        ]);
        let info = collect_server_info(&queries, &profile(DatabaseType::SqlServer))
            .await
            .unwrap();
        assert_eq!(info.tls_in_use, None);
        let executed = queries.executed();
        assert_eq!(executed.len(), 2);
        assert!(executed[0].contains("sys.dm_exec_connections"));
        assert!(executed[1].contains("NULL AS tls"));
    }

    fn kusto_probe_row() -> Vec<CellValue> {
        vec![
            CellValue::String("Azure Data Explorer".into()),
            CellValue::String(String::new()),
            CellValue::String(String::new()),
            CellValue::String(String::new()),
            CellValue::I64(1),
            CellValue::String("someone".into()),
            CellValue::String("Samples".into()),
            CellValue::I64(1),
        ]
    }

    /// Kusto claims no charset, reads the version from `.show version`, and
    /// leaves it empty (for "Not reported") when that read is refused.
    #[tokio::test]
    async fn kusto_server_info_reads_the_version_and_claims_no_charset() {
        let probe = probe_sql(DatabaseType::Kusto).unwrap();
        assert!(!probe.contains("UTF-8"), "{probe}");

        let queries = FakeQueries::new(vec![
            Ok(kusto_probe_row()),
            Ok(vec![CellValue::String("1.0.9180.12345".into())]),
            Err("no capability rows in this fake".into()),
        ]);
        let info = collect_server_info(&queries, &profile(DatabaseType::Kusto))
            .await
            .unwrap();
        assert_eq!(info.version, "1.0.9180.12345");
        assert_eq!(info.server_charset, None);
        assert_eq!(info.identifier_case, IdentifierCase::Sensitive);
        assert_eq!(queries.executed()[1], KUSTO_VERSION_PROBE);

        let denied = FakeQueries::new(vec![
            Ok(kusto_probe_row()),
            Err("Forbidden (403): principal is not authorized".into()),
            Err("no capability rows in this fake".into()),
        ]);
        let info = collect_server_info(&denied, &profile(DatabaseType::Kusto))
            .await
            .unwrap();
        assert_eq!(info.version, "");
        assert_eq!(info.current_user.as_deref(), Some("someone"));
    }

    #[tokio::test]
    async fn collect_server_info_rejects_unsupported_engine() {
        let queries = FakeQueries::new(vec![]);
        let err = collect_server_info(&queries, &profile(DatabaseType::Db2))
            .await
            .unwrap_err();
        assert!(matches!(err, StudioError::CapabilityNotSupported(_)));
    }

    #[tokio::test]
    async fn clickhouse_server_info_populates_tls_and_six_capability_checks() {
        let mut p = profile(DatabaseType::ClickHouse);
        p.encrypt = true;
        p.tls_mode = sqlly_core::TlsMode::VerifyFull;
        p.server = "abc.us-east-1.aws.clickhouse.cloud".into();

        let main_row = vec![
            CellValue::String("ClickHouse".into()),
            CellValue::String("24.8.1.1".into()),
            CellValue::String("UTF-8".into()),
            CellValue::Null,
            CellValue::I64(1),
            CellValue::String("default".into()),
            CellValue::String("analytics".into()),
            CellValue::Null,
        ];
        let queries = FakeQueries::new(vec![
            Ok(main_row), // main probe
            Ok(vec![
                CellValue::String("readonly".into()),
                CellValue::String("1".into()),
            ]), // settings
            Ok(vec![CellValue::I64(1)]), // system.tables
            Err("Code: 497. DB::Exception: Not enough privileges (ACCESS_DENIED)".into()), // query_log
            Ok(vec![CellValue::I64(1)]), // user_query_log fallback!
            Err("Code: 497. DB::Exception: Not enough privileges (ACCESS_DENIED)".into()), // system.parts
        ]);

        let info = collect_server_info(&queries, &p).await.unwrap();
        assert_eq!(info.tls_in_use, Some(true));
        let caps: Vec<(&str, CapabilityCheckState, Option<&str>)> = info
            .capabilities
            .iter()
            .map(|c| (c.capability.as_str(), c.state, c.detail.as_deref()))
            .collect();
        assert_eq!(
            caps,
            vec![
                ("query", CapabilityCheckState::Ok, None),
                (
                    "deployment_mode",
                    CapabilityCheckState::Ok,
                    Some("ClickHouse Cloud")
                ),
                ("schema_discovery", CapabilityCheckState::Ok, None),
                (
                    "query_log",
                    CapabilityCheckState::Ok,
                    Some("system.user_query_log")
                ),
                (
                    "parts_catalog",
                    CapabilityCheckState::Denied,
                    Some("Access denied (system.parts)")
                ),
                (
                    "lightweight_mutations",
                    CapabilityCheckState::Denied,
                    Some("Server profile has readonly = 1")
                ),
            ]
        );
    }

    #[test]
    fn parses_clickhouse_versions() {
        assert_eq!(parse_clickhouse_major_minor("26.9.3.38"), Some((26, 9)));
        assert_eq!(
            parse_clickhouse_major_minor("22.8.21.1-alpine"),
            Some((22, 8))
        );
        assert_eq!(parse_clickhouse_major_minor(""), None);
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod warehouse_probe_tests {
    use sqlly_core::DatabaseType;
    use sqlly_intel::metadata::MetadataQuery;
    use sqlly_intel::metadata::dialect::sql_for_engine;

    #[test]
    fn the_probe_is_the_catalog_request_the_driver_answers() {
        for db in [
            DatabaseType::Snowflake,
            DatabaseType::BigQuery,
            DatabaseType::Databricks,
            DatabaseType::AnalysisServices,
        ] {
            assert_eq!(
                super::probe_sql(db).unwrap(),
                sql_for_engine(&MetadataQuery::ServerCapability, db).unwrap(),
                "{db:?}"
            );
        }
    }
}

#[cfg(test)]
mod kusto_probe_tests {
    #[test]
    fn capability_probe_matches_the_driver() {
        assert_eq!(
            super::KUSTO_CAPABILITY_PROBE,
            sqlly_engines::kusto::CAPABILITY_PROBE
        );
    }
}
