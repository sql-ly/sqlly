//! Server capability probe for the ClickHouse driver: one round of cheap,
//! read-only queries that tells the app what this server can do, so
//! features can degrade instead of erroring on older servers, read-only
//! roles, or ClickHouse Cloud.
//!
//! Only `SELECT version()` is required; `system.tables` and `system.settings`
//! sub-probes degrade gracefully on `ACCESS_DENIED` or missing system tables
//! so locked-down roles still get a usable capability snapshot.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use sqlly_core::{CellValue, StudioError, StudioResult};

use super::ClickHouseClient;

/// Current serialized schema version of [`ClickHouseCapabilities`].
pub const CAPABILITIES_SCHEMA_VERSION: u32 = 1;

/// Lightweight `DELETE FROM` went GA (on by default) in 23.3.
const LIGHTWEIGHT_DELETE_VERSION: (u64, u64, u64) = (23, 3, 0);
/// Lightweight `UPDATE … SET … WHERE` (patch parts) shipped in 25.8.
const LIGHTWEIGHT_UPDATE_VERSION: (u64, u64, u64) = (25, 8, 0);

/// A parsed `SELECT version()` answer: `24.8.1.2654` → 24.8.1 (the build
/// segment is dropped; capabilities never branch on it).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerVersion {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
}

impl ServerVersion {
    pub const fn new(major: u64, minor: u64, patch: u64) -> Self {
        Self {
            major,
            minor,
            patch,
        }
    }

    pub const fn at_least(&self, other: (u64, u64, u64)) -> bool {
        self.major > other.0
            || (self.major == other.0 && self.minor > other.1)
            || (self.major == other.0 && self.minor == other.1 && self.patch >= other.2)
    }
}

impl std::fmt::Display for ServerVersion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

/// Parse a ClickHouse version string: `24.8.1.2654`, `23.3-lts`, `24.8`.
pub fn parse_server_version(text: &str) -> StudioResult<ServerVersion> {
    let head = text.trim().split(['-', '+', ' ']).next().unwrap_or(text);
    let mut parts = head.split('.');
    let invalid = || invalid_version(text);
    let major = parts
        .next()
        .and_then(|p| p.parse().ok())
        .ok_or_else(invalid)?;
    let minor = parts
        .next()
        .and_then(|p| p.parse().ok())
        .ok_or_else(invalid)?;
    let patch = parts
        .next()
        .map(|p| p.parse::<u64>().map_err(|_| invalid()))
        .transpose()?
        .unwrap_or(0);
    Ok(ServerVersion {
        major,
        minor,
        patch,
    })
}

fn invalid_version(text: &str) -> StudioError {
    StudioError::InvalidInput(format!(
        "cannot parse the ClickHouse version string '{text}'"
    ))
}

/// Where the server runs, determined from `system.settings` (`cloud_mode`),
/// the endpoint hostname (`.clickhouse.cloud`), and `Shared*MergeTree` tables.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum CloudDisposition {
    /// Positive Cloud evidence: `cloud_mode = 1`, `.clickhouse.cloud` host, or
    /// `Shared*MergeTree` engines in `system.tables`.
    Cloud,
    /// Neither `system.settings` nor positive Cloud markers were available
    /// (for example a locked-down role denied access to `system.settings`).
    #[default]
    Unknown,
    /// `system.settings` succeeded without `cloud_mode = 1` and no
    /// `Shared*MergeTree` tables exist on a non-Cloud hostname.
    SelfManaged,
}

/// What the server supports, decided once per connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ClickHouseCapabilities {
    /// Schema version for persisted/cached capability payloads (`1`).
    pub schema_version: u32,
    /// The parsed `SELECT version()` answer.
    pub version: ServerVersion,
    /// Cloud or self-managed disposition.
    pub is_cloud: CloudDisposition,
    /// `system.query_log` exists (the query history views need it).
    pub has_query_log: bool,
    /// `system.user_query_log` exists (per-user query history).
    pub has_user_query_log: bool,
    /// `system.asynchronous_insert_log` exists (async INSERT diagnostics).
    pub has_asynchronous_insert_log: bool,
    /// Lightweight `DELETE FROM … WHERE` (MergeTree family) is available.
    pub supports_lightweight_delete: bool,
    /// Lightweight `UPDATE … SET … WHERE` (patch parts) is available.
    pub supports_lightweight_update: bool,
}

impl Default for ClickHouseCapabilities {
    fn default() -> Self {
        Self {
            schema_version: CAPABILITIES_SCHEMA_VERSION,
            version: ServerVersion::default(),
            is_cloud: CloudDisposition::Unknown,
            has_query_log: false,
            has_user_query_log: false,
            has_asynchronous_insert_log: false,
            supports_lightweight_delete: false,
            supports_lightweight_update: false,
        }
    }
}

/// Relevant session/server settings read from `system.settings` when accessible.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ProbeSettings {
    pub cloud_mode: Option<bool>,
    pub readonly: Option<u64>,
    pub enable_lightweight_update: Option<bool>,
}

impl ProbeSettings {
    pub fn from_rows(rows: &[(String, String)]) -> Self {
        let mut out = Self::default();
        for (name, value) in rows {
            match name.as_str() {
                "cloud_mode" => out.cloud_mode = parse_setting_bool(value),
                "readonly" => out.readonly = value.trim().parse::<u64>().ok(),
                "enable_lightweight_update" => {
                    out.enable_lightweight_update = parse_setting_bool(value);
                }
                _ => {}
            }
        }
        out
    }
}

fn parse_setting_bool(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" => Some(true),
        "0" | "false" => Some(false),
        _ => None,
    }
}

fn is_clickhouse_cloud_host(host: &str) -> bool {
    let lower = host
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    lower.ends_with(".clickhouse.cloud") || lower == "clickhouse.cloud"
}

/// The version gates behind the feature booleans: 23.3 for lightweight delete,
/// 25.8 for lightweight update.
pub fn feature_support(version: ServerVersion) -> (bool, bool) {
    (
        version.at_least(LIGHTWEIGHT_DELETE_VERSION),
        version.at_least(LIGHTWEIGHT_UPDATE_VERSION),
    )
}

/// Assemble capabilities from the full set of optional sub-probe inputs.
pub fn capabilities_from_probe(
    version_text: &str,
    host: Option<&str>,
    system_table_names: Option<&[String]>,
    shared_merge_tree_tables: Option<u64>,
    settings: Option<&ProbeSettings>,
) -> StudioResult<ClickHouseCapabilities> {
    let version = parse_server_version(version_text)?;
    let (base_delete, base_update) = feature_support(version);

    let is_cloud = if settings.and_then(|s| s.cloud_mode) == Some(true)
        || host.is_some_and(is_clickhouse_cloud_host)
        || shared_merge_tree_tables.is_some_and(|n| n > 0)
    {
        CloudDisposition::Cloud
    } else if settings.is_some() {
        CloudDisposition::SelfManaged
    } else {
        CloudDisposition::Unknown
    };

    let is_read_only = settings.and_then(|s| s.readonly).is_some_and(|r| r >= 1);
    let lightweight_delete = !is_read_only && base_delete;
    let lightweight_update = !is_read_only
        && base_update
        && settings.and_then(|s| s.enable_lightweight_update) != Some(false);

    let present = |name: &str| {
        system_table_names
            .map(|names| names.iter().any(|t| t == name))
            .unwrap_or(false)
    };

    Ok(ClickHouseCapabilities {
        schema_version: CAPABILITIES_SCHEMA_VERSION,
        version,
        is_cloud,
        has_query_log: present("query_log"),
        has_user_query_log: present("user_query_log"),
        has_asynchronous_insert_log: present("asynchronous_insert_log"),
        supports_lightweight_delete: lightweight_delete,
        supports_lightweight_update: lightweight_update,
    })
}

/// Assemble capabilities when only version and `system.tables` answers were
/// supplied (`settings` and `host` unknown).
pub fn capabilities_from(
    version_text: &str,
    system_table_names: &[String],
    shared_merge_tree_tables: u64,
) -> StudioResult<ClickHouseCapabilities> {
    capabilities_from_probe(
        version_text,
        None,
        Some(system_table_names),
        Some(shared_merge_tree_tables),
        None,
    )
}

/// `SELECT version()`.
pub fn version_probe_sql() -> &'static str {
    "SELECT version()"
}

/// Which of the log tables exist, from `system.tables`.
pub fn system_tables_probe_sql() -> &'static str {
    "SELECT name FROM system.tables WHERE database = 'system' \
     AND name IN ('query_log', 'user_query_log', 'asynchronous_insert_log')"
}

/// Positive cloud evidence: ClickHouse Cloud keeps user tables on the
/// SharedMergeTree engine family.
pub fn shared_engines_probe_sql() -> &'static str {
    "SELECT count() FROM system.tables WHERE engine LIKE 'Shared%MergeTree'"
}

/// Relevant server/session settings (`cloud_mode`, `readonly`,
/// `enable_lightweight_update`) from `system.settings`.
pub fn settings_probe_sql() -> &'static str {
    "SELECT name, value FROM system.settings \
     WHERE name IN ('cloud_mode', 'readonly', 'enable_lightweight_update')"
}

/// Run the capability probe on an open client. Only `SELECT version()` is
/// mandatory; `system.tables` and `system.settings` sub-probes degrade
/// cleanly when a locked-down role receives `ACCESS_DENIED` or a table is
/// unavailable.
pub async fn probe_capabilities(
    client: &ClickHouseClient,
    per_query_timeout: Duration,
) -> StudioResult<ClickHouseCapabilities> {
    let version_text = {
        let set = probe_required_rows(client, version_probe_sql(), per_query_timeout).await?;
        set.rows
            .first()
            .and_then(|row| row.first())
            .map(cell_to_text)
            .unwrap_or_default()
    };

    let system_table_names =
        probe_optional_rows(client, system_tables_probe_sql(), per_query_timeout)
            .await?
            .map(|set| {
                set.rows
                    .into_iter()
                    .filter_map(|row| match row.first() {
                        Some(CellValue::String(name)) => Some(name.clone()),
                        _ => None,
                    })
                    .collect::<Vec<String>>()
            });

    let shared_merge_tree_tables =
        probe_optional_rows(client, shared_engines_probe_sql(), per_query_timeout)
            .await?
            .map(|set| match set.rows.first().and_then(|row| row.first()) {
                Some(CellValue::I64(n)) => (*n).max(0) as u64,
                Some(CellValue::String(text)) => text.trim().parse().unwrap_or(0),
                _ => 0,
            });

    let settings = probe_optional_rows(client, settings_probe_sql(), per_query_timeout)
        .await?
        .map(|set| {
            let pairs: Vec<(String, String)> = set
                .rows
                .into_iter()
                .filter_map(|row| {
                    if row.len() < 2 {
                        return None;
                    }
                    Some((cell_to_text(&row[0]), cell_to_text(&row[1])))
                })
                .collect();
            ProbeSettings::from_rows(&pairs)
        });

    capabilities_from_probe(
        &version_text,
        Some(client.server_host()),
        system_table_names.as_deref(),
        shared_merge_tree_tables,
        settings.as_ref(),
    )
}

fn cell_to_text(cell: &CellValue) -> String {
    match cell {
        CellValue::String(text) => text.clone(),
        CellValue::I64(n) => n.to_string(),
        CellValue::F64(f) => f.to_string(),
        CellValue::Bool(b) => b.to_string(),
        _ => String::new(),
    }
}

async fn probe_required_rows(
    client: &ClickHouseClient,
    sql: &str,
    per_query_timeout: Duration,
) -> StudioResult<sqlly_core::MaterializedResultSet> {
    match tokio::time::timeout(per_query_timeout, client.query_probe_rows(sql)).await {
        Ok(result) => result,
        Err(_) => Err(StudioError::Connection(format!(
            "timed out probing ClickHouse capabilities after {per_query_timeout:?}"
        ))),
    }
}

/// Run an optional sub-probe: `ACCESS_DENIED`, missing table/column, or HTTP
/// 403 on a restricted system view degrades to `Ok(None)` instead of failing
/// the entire capability check.
async fn probe_optional_rows(
    client: &ClickHouseClient,
    sql: &str,
    per_query_timeout: Duration,
) -> StudioResult<Option<sqlly_core::MaterializedResultSet>> {
    let outcome = match tokio::time::timeout(per_query_timeout, client.query_probe_rows(sql)).await
    {
        Ok(result) => result,
        Err(_) => return Ok(None),
    };
    match outcome {
        Ok(set) => Ok(Some(set)),
        Err(
            StudioError::QueryExecution(_)
            | StudioError::PermissionDenied(_)
            | StudioError::Authentication(_),
        ) => Ok(None),
        Err(other) => Err(other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_strings_parse_into_major_minor_patch() {
        let full = parse_server_version("24.8.1.2654").unwrap();
        assert_eq!(full, ServerVersion::new(24, 8, 1));
        let lts = parse_server_version("23.3-lts").unwrap();
        assert_eq!(lts, ServerVersion::new(23, 3, 0));
        let two_part = parse_server_version("24.8").unwrap();
        assert_eq!(two_part, ServerVersion::new(24, 8, 0));
        let padded = parse_server_version(" 25.3.1.2-test ").unwrap();
        assert_eq!(padded, ServerVersion::new(25, 3, 1));
        assert_eq!(full.to_string(), "24.8.1");
    }

    #[test]
    fn version_ordering_matches_release_order() {
        assert!(
            parse_server_version("24.8.1.2654").unwrap() < parse_server_version("24.10.1").unwrap()
        );
        assert!(ServerVersion::new(23, 3, 0) >= ServerVersion::new(23, 3, 0));
        for junk in ["", "not-a-version", "twenty.two", "x.1.2"] {
            assert!(parse_server_version(junk).is_err(), "{junk:?}");
        }
    }

    #[test]
    fn lightweight_delete_gates_at_23_3() {
        let (delete, _) = feature_support(ServerVersion::new(23, 2, 8));
        assert!(!delete, "23.2 predates GA lightweight delete");
        let (delete, _) = feature_support(ServerVersion::new(23, 3, 0));
        assert!(delete);
        let (delete, _) = feature_support(ServerVersion::new(22, 12, 1));
        assert!(!delete);
    }

    #[test]
    fn lightweight_update_gates_in_25_x() {
        let (_, update) = feature_support(ServerVersion::new(24, 12, 1));
        assert!(!update);
        let (_, update) = feature_support(ServerVersion::new(25, 7, 9));
        assert!(!update, "lightweight updates landed mid-25.x, not at 25.0");
        let (_, update) = feature_support(ServerVersion::new(25, 8, 0));
        assert!(update);
        let (_, update) = feature_support(ServerVersion::new(26, 1, 0));
        assert!(update);
    }

    #[test]
    fn capabilities_assemble_and_detect_cloud_self_managed_and_readonly() {
        // Without settings/host, 0 shared tables stays Unknown.
        let caps = capabilities_from(
            "25.8.1.134",
            &[
                "query_log".to_string(),
                "asynchronous_insert_log".to_string(),
                "trace_log".to_string(),
            ],
            0,
        )
        .unwrap();
        assert_eq!(caps.schema_version, 1);
        assert_eq!(caps.version, ServerVersion::new(25, 8, 1));
        assert_eq!(caps.is_cloud, CloudDisposition::Unknown);
        assert!(caps.has_query_log);
        assert!(!caps.has_user_query_log);
        assert!(caps.has_asynchronous_insert_log);
        assert!(caps.supports_lightweight_delete);
        assert!(caps.supports_lightweight_update);

        // Self-hosted server where `system.settings` succeeded (`cloud_mode = 0`, 0 Shared tables).
        let self_managed = capabilities_from_probe(
            "26.9.3.38",
            Some("127.0.0.1"),
            Some(&["query_log".to_string()]),
            Some(0),
            Some(&ProbeSettings {
                cloud_mode: Some(false),
                readonly: Some(0),
                enable_lightweight_update: Some(true),
            }),
        )
        .unwrap();
        assert_eq!(self_managed.is_cloud, CloudDisposition::SelfManaged);
        assert!(self_managed.supports_lightweight_update);

        // Brand-new ClickHouse Cloud instance with 0 tables: `cloud_mode = 1` or `.clickhouse.cloud` host.
        let empty_cloud = capabilities_from_probe(
            "26.9.3.38",
            Some("127.0.0.1"),
            Some(&[]),
            Some(0),
            Some(&ProbeSettings {
                cloud_mode: Some(true),
                readonly: Some(0),
                enable_lightweight_update: Some(true),
            }),
        )
        .unwrap();
        assert_eq!(empty_cloud.is_cloud, CloudDisposition::Cloud);

        let host_cloud = capabilities_from_probe(
            "26.9.3.38",
            Some("abc.us-east-1.aws.ClickHouse.Cloud"),
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(host_cloud.is_cloud, CloudDisposition::Cloud);

        // `enable_lightweight_update = 0` or `readonly = 1` / `2` disables lightweight update.
        let update_disabled = capabilities_from_probe(
            "25.8.1.1",
            Some("ch.internal"),
            None,
            Some(0),
            Some(&ProbeSettings {
                cloud_mode: Some(false),
                readonly: Some(0),
                enable_lightweight_update: Some(false),
            }),
        )
        .unwrap();
        assert!(update_disabled.supports_lightweight_delete);
        assert!(!update_disabled.supports_lightweight_update);

        for ro in [1u64, 2u64] {
            let readonly_caps = capabilities_from_probe(
                "26.9.3.38",
                Some("ch.internal"),
                None,
                Some(0),
                Some(&ProbeSettings {
                    cloud_mode: Some(false),
                    readonly: Some(ro),
                    enable_lightweight_update: Some(true),
                }),
            )
            .unwrap();
            assert!(!readonly_caps.supports_lightweight_delete, "readonly={ro}");
            assert!(!readonly_caps.supports_lightweight_update, "readonly={ro}");
        }
    }

    #[test]
    fn capabilities_serde_round_trips_and_defaults_schema_version() {
        let caps = capabilities_from("26.1.2.3", &["query_log".to_string()], 5).unwrap();
        let json = serde_json::to_string(&caps).unwrap();
        let decoded: ClickHouseCapabilities = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, caps);
        assert_eq!(decoded.schema_version, 1);

        let from_empty: ClickHouseCapabilities = serde_json::from_str("{}").unwrap();
        assert_eq!(from_empty.schema_version, 1);
        assert_eq!(from_empty.is_cloud, CloudDisposition::Unknown);
    }

    #[test]
    fn probe_sql_is_cheap_and_read_only() {
        assert_eq!(version_probe_sql(), "SELECT version()");
        assert!(system_tables_probe_sql().starts_with("SELECT name FROM system.tables"));
        assert!(system_tables_probe_sql().contains("'asynchronous_insert_log'"));
        assert!(shared_engines_probe_sql().contains("engine LIKE 'Shared%MergeTree'"));
        assert!(settings_probe_sql().contains("cloud_mode"));
    }
}
