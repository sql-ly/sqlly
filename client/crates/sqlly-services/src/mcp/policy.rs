use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum McpMode {
    #[default]
    ReadOnly,
    ReadWriteConfirm,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionMode {
    Locked,
    ReadOnly,
    ReadWriteConfirm,
}

impl ConnectionMode {
    fn rank(self) -> u8 {
        match self {
            Self::Locked => 0,
            Self::ReadOnly => 1,
            Self::ReadWriteConfirm => 2,
        }
    }

    fn min(self, other: Self) -> Self {
        if self.rank() <= other.rank() {
            self
        } else {
            other
        }
    }
}

impl From<McpMode> for ConnectionMode {
    fn from(mode: McpMode) -> Self {
        match mode {
            McpMode::ReadOnly => ConnectionMode::ReadOnly,
            McpMode::ReadWriteConfirm => ConnectionMode::ReadWriteConfirm,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionScope {
    All,
    Allow(Vec<Uuid>),
}

impl Serialize for ConnectionScope {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match self {
            Self::All => serializer.serialize_str("all"),
            Self::Allow(ids) => {
                #[derive(Serialize)]
                struct Allow<'a> {
                    allow: &'a [Uuid],
                }
                Allow { allow: ids }.serialize(serializer)
            }
        }
    }
}

impl<'de> Deserialize<'de> for ConnectionScope {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        use serde::de::{self, Visitor};
        use std::fmt;

        struct ScopeVisitor;

        impl<'de> Visitor<'de> for ScopeVisitor {
            type Value = ConnectionScope;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("\"all\" or {\"allow\": [uuid, ...]}")
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                if value.eq_ignore_ascii_case("all") {
                    Ok(ConnectionScope::All)
                } else {
                    Err(de::Error::invalid_value(
                        de::Unexpected::Str(value),
                        &"\"all\"",
                    ))
                }
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: de::MapAccess<'de>,
            {
                let mut allow: Option<Vec<Uuid>> = None;
                while let Some(key) = map.next_key::<String>()? {
                    if key == "allow" {
                        allow = Some(map.next_value()?);
                    } else {
                        let _ = map.next_value::<serde::de::IgnoredAny>()?;
                    }
                }
                allow
                    .map(ConnectionScope::Allow)
                    .ok_or_else(|| de::Error::missing_field("allow"))
            }
        }

        deserializer.deserialize_any(ScopeVisitor)
    }
}

fn one() -> u32 {
    1
}

fn all() -> ConnectionScope {
    ConnectionScope::All
}

fn d100() -> usize {
    100
}

fn d200() -> usize {
    200
}

fn d900() -> u64 {
    900
}

fn d60() -> u32 {
    60
}

fn d5() -> u32 {
    5
}

fn d2() -> u32 {
    2
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuditRetention {
    Days(u32),
    Forever,
}

impl Default for AuditRetention {
    fn default() -> Self {
        Self::Days(90)
    }
}

impl AuditRetention {
    pub fn max_age(self) -> Option<std::time::Duration> {
        match self {
            Self::Days(days) => Some(std::time::Duration::from_secs(
                u64::from(days.max(1)) * 86_400,
            )),
            Self::Forever => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpPolicy {
    #[serde(default = "one")]
    pub version: u32,
    #[serde(default)]
    pub mode: McpMode,
    #[serde(default = "all")]
    pub connections: ConnectionScope,
    #[serde(default = "d100")]
    pub max_rows: usize,
    #[serde(default = "d200")]
    pub cell_char_limit: usize,
    #[serde(default = "d900")]
    pub idle_timeout_secs: u64,
    #[serde(default = "d60")]
    pub max_queries_per_minute: u32,
    #[serde(default = "d5")]
    pub max_writes_per_minute: u32,
    #[serde(default = "d2")]
    pub max_ddl_per_minute: u32,
    #[serde(default)]
    pub connection_modes: BTreeMap<Uuid, ConnectionMode>,
    #[serde(default)]
    pub audit_retention: AuditRetention,
    #[serde(default)]
    pub pii_masking: crate::mcp::pii::PiiPolicy,
    #[serde(default)]
    pub global_table_policy: crate::mcp::table_policy::TablePolicy,
    #[serde(default)]
    pub table_policies: BTreeMap<Uuid, crate::mcp::table_policy::TablePolicy>,
    #[serde(default)]
    pub expose_saved_resources: bool,
    /// Refuse HTTP clients on other machines, even with `--allow-remote`.
    #[serde(default)]
    pub http_local_only: bool,
    #[serde(default = "default_true")]
    pub allow_break_glass: bool,
    /// Production connections the user has opened to agents without
    /// break-glass. They then follow the same rules as any other connection;
    /// every change is still confirmed in SQLLY, one at a time.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub production_full_access: BTreeSet<Uuid>,
}

impl Default for McpPolicy {
    fn default() -> Self {
        Self {
            version: 1,
            mode: McpMode::ReadOnly,
            connections: ConnectionScope::All,
            max_rows: 100,
            cell_char_limit: 200,
            idle_timeout_secs: 900,
            max_queries_per_minute: 60,
            max_writes_per_minute: 5,
            max_ddl_per_minute: 2,
            connection_modes: BTreeMap::new(),
            audit_retention: AuditRetention::default(),
            pii_masking: crate::mcp::pii::PiiPolicy::default(),
            global_table_policy: crate::mcp::table_policy::TablePolicy::default(),
            table_policies: BTreeMap::new(),
            expose_saved_resources: false,
            http_local_only: false,
            allow_break_glass: true,
            production_full_access: BTreeSet::new(),
        }
    }
}

pub const MAX_ROWS_HARD_CAP: usize = 100;
pub const MAX_CELL_CHARS_HARD_CAP: usize = 2_000;
pub const MAX_QUERIES_PER_MINUTE_HARD_CAP: u32 = 600;
pub const MAX_WRITES_PER_MINUTE_HARD_CAP: u32 = 60;
pub const MAX_DDL_PER_MINUTE_HARD_CAP: u32 = 20;
const MIN_IDLE_TIMEOUT_SECS: u64 = 30;
const MAX_IDLE_TIMEOUT_SECS: u64 = 86_400;

impl McpPolicy {
    pub fn clamped(self) -> Self {
        Self {
            version: self.version.max(1),
            mode: self.mode,
            connections: self.connections,
            max_rows: self.max_rows.clamp(1, MAX_ROWS_HARD_CAP),
            cell_char_limit: self.cell_char_limit.clamp(1, MAX_CELL_CHARS_HARD_CAP),
            idle_timeout_secs: self
                .idle_timeout_secs
                .clamp(MIN_IDLE_TIMEOUT_SECS, MAX_IDLE_TIMEOUT_SECS),
            max_queries_per_minute: self
                .max_queries_per_minute
                .min(MAX_QUERIES_PER_MINUTE_HARD_CAP),
            max_writes_per_minute: self
                .max_writes_per_minute
                .min(MAX_WRITES_PER_MINUTE_HARD_CAP),
            max_ddl_per_minute: self.max_ddl_per_minute.min(MAX_DDL_PER_MINUTE_HARD_CAP),
            connection_modes: self.connection_modes,
            audit_retention: self.audit_retention,
            pii_masking: self.pii_masking,
            global_table_policy: self.global_table_policy,
            table_policies: self.table_policies,
            expose_saved_resources: self.expose_saved_resources,
            http_local_only: self.http_local_only,
            allow_break_glass: self.allow_break_glass,
            production_full_access: self.production_full_access,
        }
    }

    /// What an agent or a model gets while the settings file cannot be read.
    pub fn readable(&self) -> Result<(), String> {
        self.global_table_policy.readable()
    }

    /// The settings file, if it is there and cannot be read.
    pub fn unreadable(&self) -> Option<&str> {
        self.global_table_policy.unreadable.as_deref()
    }

    pub fn narrowed_by_env<'a>(self, env: impl IntoIterator<Item = (&'a str, &'a str)>) -> Self {
        let mut policy = self.clamped();
        for (key, value) in env {
            match key {
                "SQLLY_MCP_MODE" => {
                    if value == "read_only" {
                        policy.mode = McpMode::ReadOnly
                    }
                }
                "SQLLY_MCP_CONNECTIONS" => {
                    if let Some(env_ids) = parse_uuid_list(value) {
                        policy.connections = match &policy.connections {
                            ConnectionScope::All => ConnectionScope::Allow(env_ids),
                            ConnectionScope::Allow(file_ids) => {
                                let env_set: std::collections::HashSet<_> =
                                    env_ids.iter().copied().collect();
                                ConnectionScope::Allow(
                                    file_ids
                                        .iter()
                                        .copied()
                                        .filter(|id| env_set.contains(id))
                                        .collect(),
                                )
                            }
                        };
                    }
                }
                "SQLLY_MCP_MAX_ROWS" => {
                    if let Ok(n) = value.parse::<usize>() {
                        policy.max_rows = policy.max_rows.min(n);
                    }
                }
                "SQLLY_MCP_CELL_CHAR_LIMIT" => {
                    if let Ok(n) = value.parse::<usize>() {
                        policy.cell_char_limit = policy.cell_char_limit.min(n);
                    }
                }
                "SQLLY_MCP_IDLE_TIMEOUT_SECS" => {
                    if let Ok(n) = value.parse::<u64>() {
                        policy.idle_timeout_secs = policy.idle_timeout_secs.min(n);
                    }
                }
                "SQLLY_MCP_MAX_QUERIES_PER_MINUTE" => {
                    if let Ok(n) = value.parse::<u32>() {
                        policy.max_queries_per_minute = policy.max_queries_per_minute.min(n);
                    }
                }
                "SQLLY_MCP_MAX_WRITES_PER_MINUTE" => {
                    if let Ok(n) = value.parse::<u32>() {
                        policy.max_writes_per_minute = policy.max_writes_per_minute.min(n);
                    }
                }
                "SQLLY_MCP_MAX_DDL_PER_MINUTE" => {
                    if let Ok(n) = value.parse::<u32>() {
                        policy.max_ddl_per_minute = policy.max_ddl_per_minute.min(n);
                    }
                }
                "SQLLY_MCP_LOCK_CONNECTIONS" => {
                    if let Some(ids) = parse_uuid_list(value) {
                        for id in ids {
                            policy.connection_modes.insert(id, ConnectionMode::Locked);
                        }
                    }
                }
                "SQLLY_MCP_NO_PRODUCTION" => {
                    policy.production_full_access.clear();
                    policy.allow_break_glass = false;
                }
                _ => {}
            }
        }
        policy.clamped()
    }

    pub fn effective_mode(&self, id: Uuid) -> ConnectionMode {
        let global = ConnectionMode::from(self.mode);
        self.connection_modes
            .get(&id)
            .map(|mode| global.min(*mode))
            .unwrap_or(global)
    }

    pub fn allows_connection(&self, id: Uuid) -> bool {
        if self.effective_mode(id) == ConnectionMode::Locked {
            return false;
        }
        match &self.connections {
            ConnectionScope::All => true,
            ConnectionScope::Allow(ids) => ids.contains(&id),
        }
    }

    pub fn allows_full_production_access(&self, id: Uuid) -> bool {
        self.allows_connection(id) && self.production_full_access.contains(&id)
    }

    pub fn allows_writes_on(&self, id: Uuid) -> bool {
        self.effective_mode(id) == ConnectionMode::ReadWriteConfirm
    }

    pub fn allows_writes(&self) -> bool {
        self.mode == McpMode::ReadWriteConfirm
    }

    /// Whether any connection has a list of allowed or denied tables.
    pub fn has_table_lists(&self) -> bool {
        let mut own = self.table_policies.values();
        !self.global_table_policy.is_empty() || own.any(|policy| !policy.is_empty())
    }

    pub fn effective_table_policy(&self, id: Uuid) -> crate::mcp::table_policy::TablePolicy {
        match self.table_policies.get(&id) {
            Some(conn_policy) => self.global_table_policy.merge(conn_policy),
            None => self.global_table_policy.clone(),
        }
    }

    pub fn allows_table(&self, id: Uuid, schema: Option<&str>, table: &str) -> bool {
        self.effective_table_policy(id).allows_table(schema, table)
    }
}

fn parse_uuid_list(value: &str) -> Option<Vec<Uuid>> {
    let ids: Vec<Uuid> = value
        .split(',')
        .filter_map(|part| Uuid::parse_str(part.trim()).ok())
        .collect();
    if ids.is_empty() { None } else { Some(ids) }
}

#[cfg(not(target_arch = "wasm32"))]
pub fn policy_path() -> std::path::PathBuf {
    if let Ok(path) = std::env::var("SQLLY_MCP_POLICY_PATH") {
        return std::path::PathBuf::from(path);
    }
    if let Some(dir) = dirs::data_dir() {
        let dir = dir.join("SQLLY");
        let _ = ensure_sqly_data_dir(&dir);
        return dir.join("mcp-policy.json");
    }
    std::path::PathBuf::from("mcp-policy.json")
}

#[cfg(not(target_arch = "wasm32"))]
pub fn load_policy() -> McpPolicy {
    load_policy_from(&policy_path())
}

/// Settings are an object. Without this check, serde would also take a list,
/// and an empty one as a file in which every setting has its default.
#[cfg(not(target_arch = "wasm32"))]
pub(in crate::mcp) fn read_object<T: serde::de::DeserializeOwned>(
    bytes: &[u8],
) -> Result<T, String> {
    let first = bytes.iter().find(|byte| !byte.is_ascii_whitespace());
    if first != Some(&b'{') {
        return Err("it does not start with {".into());
    }
    serde_json::from_slice(bytes).map_err(|error| error.to_string())
}

/// Without a file these are the defaults. A field that this version does not
/// know, as a newer one may write it, is passed over. A file that is there and cannot be
/// read may hold table lists, so the defaults then allow no table.
#[cfg(not(target_arch = "wasm32"))]
pub fn load_policy_from(path: &std::path::Path) -> McpPolicy {
    let why = match std::fs::read(path) {
        Ok(bytes) => match read_object::<McpPolicy>(&bytes) {
            Ok(policy) => return policy.clamped(),
            Err(why) => why,
        },
        // A link to a file that is gone was a file once.
        Err(error)
            if error.kind() == std::io::ErrorKind::NotFound
                && std::fs::symlink_metadata(path).is_err() =>
        {
            return McpPolicy::default().clamped();
        }
        Err(error) => error.to_string(),
    };
    tracing::warn!(file = %path.display(), %why, "cannot read the MCP settings");
    // The file may be stricter than the defaults, or keep the audit longer.
    McpPolicy {
        global_table_policy: crate::mcp::table_policy::TablePolicy::of_unreadable(path),
        http_local_only: true,
        allow_break_glass: false,
        audit_retention: AuditRetention::Forever,
        ..McpPolicy::default()
    }
    .clamped()
}

/// Put a settings file that cannot be read aside, so that a new one can be
/// written. Returns its new place.
#[cfg(not(target_arch = "wasm32"))]
pub fn set_aside_unreadable(path: &std::path::Path) -> Result<std::path::PathBuf, String> {
    if load_policy_from(path).unreadable().is_none() {
        return Err("the file can be read again".into());
    }
    let aside = path.with_extension(format!("unreadable-{}.json", Uuid::new_v4()));
    std::fs::rename(path, &aside).map_err(|error| error.to_string())?;
    Ok(aside)
}

#[cfg(not(target_arch = "wasm32"))]
pub fn save_policy(policy: &McpPolicy) -> Result<(), String> {
    save_policy_to(&policy_path(), policy)
}

#[cfg(not(target_arch = "wasm32"))]
pub fn save_policy_to(path: &std::path::Path, policy: &McpPolicy) -> Result<(), String> {
    // What is saved then did not come from the file, and would replace it.
    let before = load_policy_from(path);
    before.readable()?;
    let policy = policy.clone().clamped();
    let mut new = serde_json::to_value(&policy).map_err(|error| error.to_string())?;
    if let Ok(bytes) = std::fs::read(path) {
        let of_file: serde_json::Value =
            serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
        let known = serde_json::to_value(&before).map_err(|error| error.to_string())?;
        keep_unknown_fields(&of_file, &known, &mut new);
    }
    let bytes = serde_json::to_vec_pretty(&new).map_err(|error| error.to_string())?;
    write_owner_only_atomic(path, &bytes).map_err(|error| error.to_string())
}

/// Why the settings page could not save.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug, PartialEq, Eq)]
pub enum SaveError {
    /// The file is not what the page was made from.
    Changed,
    Failed(String),
}

/// Save what became of `read`, unless the file says something else by now: it
/// may have new table lists, which this would undo. Returns what the file says
/// then, for the next save: some values are limited on the way.
#[cfg(not(target_arch = "wasm32"))]
pub fn save_policy_changes(
    path: &std::path::Path,
    read: &McpPolicy,
    policy: &McpPolicy,
) -> Result<McpPolicy, SaveError> {
    // Nobody else saves between the look at the file and the new one.
    let _lock = lock_for_saving(path).map_err(SaveError::Failed)?;
    if load_policy_from(path) != *read {
        return Err(SaveError::Changed);
    }
    save_policy_to(path, policy).map_err(SaveError::Failed)?;
    Ok(load_policy_from(path))
}

/// Held until it is dropped. It is a file of its own, as saving replaces the
/// settings file. Where files cannot be locked, as on some network drives, this
/// is none, and saving works without it.
#[cfg(not(target_arch = "wasm32"))]
fn lock_for_saving(path: &std::path::Path) -> Result<Option<std::fs::File>, String> {
    use std::fs::TryLockError;
    if let Some(parent) = path.parent() {
        ensure_sqly_data_dir(parent).map_err(|error| error.to_string())?;
    }
    let mut name = path.as_os_str().to_owned();
    name.push(".lock");
    let mut options = std::fs::OpenOptions::new();
    options.create(true).write(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(name).map_err(|error| error.to_string())?;
    // Saving takes milliseconds, so a lock that stays is a program that hangs.
    let until = std::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(Some(file)),
            Err(TryLockError::Error(error)) => {
                tracing::warn!(%error, "cannot lock the MCP settings");
                return Ok(None);
            }
            Err(TryLockError::WouldBlock) if std::time::Instant::now() < until => {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            Err(TryLockError::WouldBlock) => {
                return Err(std::io::Error::from(std::io::ErrorKind::TimedOut).to_string());
            }
        }
    }
}

/// Carry over what a newer version wrote into the file: the fields of
/// `of_file` that are not in `known`, which is what this version read of it.
#[cfg(not(target_arch = "wasm32"))]
fn keep_unknown_fields(
    of_file: &serde_json::Value,
    known: &serde_json::Value,
    new: &mut serde_json::Value,
) {
    use serde_json::Value::Object;
    let (Object(of_file), Object(known), Object(new)) = (of_file, known, new) else {
        return;
    };
    for (name, value) in of_file {
        match (known.get(name), new.get_mut(name)) {
            (Some(known), Some(new)) => keep_unknown_fields(value, known, new),
            (None, None) => {
                new.insert(name.clone(), value.clone());
            }
            _ => {}
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn ensure_sqly_data_dir(dir: &std::path::Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    tighten_dir_permissions(dir, 0o700);
    Ok(())
}

#[cfg(unix)]
fn tighten_dir_permissions(path: &std::path::Path, target_mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(meta) = std::fs::metadata(path) {
        let mode = meta.permissions().mode();
        if mode & 0o777 != target_mode {
            let _ = std::fs::set_permissions(
                path,
                std::fs::Permissions::from_mode(mode & !0o777 | target_mode),
            );
        }
    }
}

#[cfg(unix)]
fn tighten_owner_only_file(path: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(meta) = std::fs::metadata(path) {
        let mode = meta.permissions().mode();
        if mode & 0o077 != 0 {
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode & !0o077));
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn write_owner_only_atomic(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        ensure_sqly_data_dir(parent)?;
    }
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("mcp-policy.json");
    let tmp = path.with_file_name(format!(".{file_name}.{}.tmp", Uuid::new_v4()));
    let result = (|| {
        let mut options = std::fs::OpenOptions::new();
        options.create(true).write(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp)?;
        std::io::Write::write_all(&mut file, bytes)?;
        file.sync_all()?;
        std::fs::rename(&tmp, path)?;
        #[cfg(unix)]
        tighten_owner_only_file(path);
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy_read_only() -> McpPolicy {
        McpPolicy {
            mode: McpMode::ReadOnly,
            ..Default::default()
        }
    }

    fn policy_read_write() -> McpPolicy {
        McpPolicy {
            mode: McpMode::ReadWriteConfirm,
            ..Default::default()
        }
    }

    #[test]
    fn mode_file_read_only_env_unset() {
        let p = policy_read_only().narrowed_by_env([]);
        assert_eq!(p.mode, McpMode::ReadOnly);
    }

    #[test]
    fn mode_file_read_only_env_read_write_ignored() {
        let p = policy_read_only().narrowed_by_env([("SQLLY_MCP_MODE", "read_write_confirm")]);
        assert_eq!(p.mode, McpMode::ReadOnly);
    }

    #[test]
    fn mode_file_read_write_env_unset() {
        let p = policy_read_write().narrowed_by_env([]);
        assert_eq!(p.mode, McpMode::ReadWriteConfirm);
    }

    #[test]
    fn mode_file_read_write_env_read_only() {
        let p = policy_read_write().narrowed_by_env([("SQLLY_MCP_MODE", "read_only")]);
        assert_eq!(p.mode, McpMode::ReadOnly);
    }

    #[test]
    fn mode_file_read_write_env_garbage() {
        let p = policy_read_write().narrowed_by_env([("SQLLY_MCP_MODE", "garbage")]);
        assert_eq!(p.mode, McpMode::ReadWriteConfirm);
    }

    #[test]
    fn connections_all_env_unset() {
        let p = McpPolicy::default().narrowed_by_env([]);
        assert_eq!(p.connections, ConnectionScope::All);
    }

    #[test]
    fn connections_all_env_list() {
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        let list = format!("{a},{b}");
        let p = McpPolicy::default().narrowed_by_env([("SQLLY_MCP_CONNECTIONS", list.as_str())]);
        assert_eq!(p.connections, ConnectionScope::Allow(vec![a, b]));
    }

    #[test]
    fn connections_allow_intersect() {
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        let c = Uuid::new_v4();
        let list = format!("{b},{c}");
        let p = McpPolicy {
            connections: ConnectionScope::Allow(vec![a, b]),
            ..Default::default()
        }
        .narrowed_by_env([("SQLLY_MCP_CONNECTIONS", list.as_str())]);
        assert_eq!(p.connections, ConnectionScope::Allow(vec![b]));
    }

    #[test]
    fn connections_allow_env_unparseable() {
        let a = Uuid::new_v4();
        let p = McpPolicy {
            connections: ConnectionScope::Allow(vec![a]),
            ..Default::default()
        }
        .narrowed_by_env([("SQLLY_MCP_CONNECTIONS", "zzz")]);
        assert_eq!(p.connections, ConnectionScope::Allow(vec![a]));
    }

    #[test]
    fn max_rows_clamped_to_hard_cap() {
        let p = McpPolicy {
            max_rows: 500,
            ..Default::default()
        }
        .clamped();
        assert_eq!(p.max_rows, MAX_ROWS_HARD_CAP);
    }

    #[test]
    fn max_rows_env_narrows() {
        let p = McpPolicy::default().narrowed_by_env([("SQLLY_MCP_MAX_ROWS", "50")]);
        assert_eq!(p.max_rows, 50);
    }

    #[test]
    fn max_rows_env_cannot_widen() {
        let p = McpPolicy {
            max_rows: 100,
            ..Default::default()
        }
        .narrowed_by_env([("SQLLY_MCP_MAX_ROWS", "1000")]);
        assert_eq!(p.max_rows, 100);
    }

    #[test]
    fn idle_timeout_minimum() {
        let p = McpPolicy {
            idle_timeout_secs: 5,
            ..Default::default()
        }
        .clamped();
        assert_eq!(p.idle_timeout_secs, MIN_IDLE_TIMEOUT_SECS);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn missing_file_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("missing.json");
        let p = load_policy_from(&path);
        assert_eq!(p.mode, McpMode::ReadOnly);
        assert_eq!(p.unreadable(), None);
        assert!(!p.has_table_lists(), "no file means no lists");
        assert!(p.allows_table(Uuid::new_v4(), None, "orders"));
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn allows_nothing(path: &std::path::Path) {
        let p = load_policy_from(path);
        assert_eq!(p.mode, McpMode::ReadOnly);
        assert_eq!(p.unreadable(), Some(path.display().to_string().as_str()));
        // Nor do the other defaults allow more than the file may say.
        assert!(p.http_local_only && !p.allow_break_glass && !p.expose_saved_resources);
        assert!(p.pii_masking.enabled && p.production_full_access.is_empty());
        assert_eq!(p.audit_retention, AuditRetention::Forever);
        // Nothing overwrites it, whoever saves.
        if path.is_file() {
            let before = std::fs::read(path).ok();
            let why = save_policy_to(path, &McpPolicy::default()).unwrap_err();
            assert!(why.contains(path.to_str().unwrap()), "{why}");
            assert_eq!(std::fs::read(path).ok(), before);
        }
        // Neither the limits of the environment nor a list of the connection
        // open it again.
        let mut p = p.narrowed_by_env([("SQLLY_MCP_MAX_ROWS", "5")]);
        let id = Uuid::new_v4();
        let list = crate::mcp::table_policy::TablePolicy {
            allow: vec!["*".into()],
            ..Default::default()
        };
        p.table_policies.insert(id, list);
        assert!(p.has_table_lists());
        assert!(!p.allows_table(id, Some("public"), "orders"));
        assert!(!p.effective_table_policy(id).allows_schema("public"));
        let why = p.readable().unwrap_err();
        assert!(why.starts_with("refused: "), "{why}");
        for part in [path.to_str().unwrap(), "Settings > AI > MCP"] {
            assert!(why.contains(part), "{why}");
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_damaged_file_allows_no_table() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bad.json");
        let of_other_kind = r#"{"global_table_policy": {"deny": "hr"}}"#;
        for text in ["{not json", "", "[]", "\0\0\0\0", of_other_kind] {
            std::fs::write(&path, text).unwrap();
            allows_nothing(&path);
        }
        std::fs::write(&path, [0xff, 0xfe, 0x00]).unwrap();
        allows_nothing(&path);
    }

    /// Two pages, or a page and an editor: the later one does not undo what the
    /// earlier one saved.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_page_that_is_out_of_date_does_not_save() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("policy.json");
        // Without a file, too: the first save makes one.
        let read = load_policy_from(&path);
        let mut lists = read.clone();
        lists.global_table_policy.deny = vec!["hr".into()];
        save_policy_changes(&path, &read, &lists).unwrap();

        let mut limit = read.clone();
        limit.max_rows = 5;
        let said = save_policy_changes(&path, &read, &limit);
        assert_eq!(said, Err(SaveError::Changed));
        assert_eq!(load_policy_from(&path), lists.clone().clamped());

        let read = load_policy_from(&path);
        let mut limit = read.clone();
        limit.max_rows = 5;
        save_policy_changes(&path, &read, &limit).unwrap();
        let now = load_policy_from(&path);
        assert_eq!(
            (now.max_rows, now.global_table_policy.deny),
            (5, vec!["hr".to_string()])
        );

        std::fs::write(&path, "{").unwrap();
        let said = save_policy_changes(&path, &limit, &limit);
        assert_eq!(said, Err(SaveError::Changed));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{");
    }

    /// The page goes on from what the file says after a save, also when a value
    /// was too large for it.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_second_save_after_a_limited_value_works() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("policy.json");
        let read = load_policy_from(&path);
        let mut page = read.clone();
        page.max_rows = usize::MAX;
        let read = save_policy_changes(&path, &read, &page).unwrap();
        assert_ne!(read, page);
        assert_eq!(read, load_policy_from(&path));
        page.global_table_policy.deny = vec!["hr".into()];
        save_policy_changes(&path, &read, &page).unwrap();
    }

    /// Somebody saves while the page is about to.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_save_waits_for_another_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("policy.json");
        let read = load_policy_from(&path);
        let mut lists = read.clone();
        lists.global_table_policy.deny = vec!["hr".into()];

        let lock = lock_for_saving(&path).unwrap();
        assert!(lock.is_some());
        let page = std::thread::spawn({
            let (path, read) = (path.clone(), read.clone());
            move || save_policy_changes(&path, &read, &read)
        });
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(!page.is_finished());
        save_policy_to(&path, &lists).unwrap();
        drop(lock);
        assert_eq!(page.join().unwrap(), Err(SaveError::Changed));
        assert_eq!(load_policy_from(&path), lists.clamped());
    }

    /// Valid JSON with one value that this version does not know.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_file_with_an_unknown_value_allows_no_table() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("policy.json");
        for (field, value) in [
            ("mode", serde_json::json!("read_write")),
            ("audit_retention", serde_json::json!("weekly")),
            ("max_rows", serde_json::json!("50")),
            ("pii_masking", serde_json::json!({ "mode": "newer" })),
        ] {
            let mut file = serde_json::json!({
                "max_rows": 7,
                "http_local_only": true,
                "global_table_policy": { "deny": ["hr.salaries"] },
            });
            file[field] = value;
            std::fs::write(&path, file.to_string()).unwrap();
            allows_nothing(&path);
        }
    }

    /// A newer version may write fields that this one does not know. The rest
    /// of the file counts, and saving keeps them.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn unknown_fields_are_passed_over_and_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("policy.json");
        let (stays, goes) = (Uuid::new_v4(), Uuid::new_v4());
        let file = serde_json::json!({
            "version": 2,
            "from_later": { "a": [1, 2.5] },
            "max_rows": 7,
            "max_queries_per_minute": 3,
            "http_local_only": true,
            "audit_retention": "forever",
            "pii_masking": { "mode": "redact", "sensitive_columns": ["pay"], "later": 1 },
            "global_table_policy": { "deny": ["hr.salaries"], "later": "x" },
            "table_policies": {
                stays.to_string(): { "deny": ["a"], "later": true },
                goes.to_string(): { "deny": ["b"], "later": true },
            },
        });
        std::fs::write(&path, file.to_string()).unwrap();
        let mut p = load_policy_from(&path);
        assert_eq!(p.unreadable(), None);
        assert_eq!((p.max_rows, p.max_queries_per_minute), (7, 3));
        assert!(p.http_local_only);
        assert_eq!(p.audit_retention, AuditRetention::Forever);
        assert_eq!(p.pii_masking.sensitive_columns, ["pay"]);
        assert_eq!(p.global_table_policy.deny, ["hr.salaries"]);

        p.max_rows = 8;
        p.table_policies.remove(&goes);
        save_policy_to(&path, &p).unwrap();
        assert_eq!(load_policy_from(&path), p);
        let saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved["max_rows"], 8);
        assert_eq!(saved["from_later"], file["from_later"]);
        assert_eq!(saved["pii_masking"]["later"], 1);
        assert_eq!(saved["global_table_policy"]["later"], "x");
        assert_eq!(saved["table_policies"][stays.to_string()]["later"], true);
        assert!(saved["table_policies"].get(goes.to_string()).is_none());
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_half_written_file_allows_no_table() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("policy.json");
        let mut policy = McpPolicy::default();
        policy.global_table_policy.deny = vec!["hr".into()];
        save_policy_to(&path, &policy).unwrap();
        let whole = std::fs::read_to_string(&path).unwrap();
        assert_eq!(load_policy_from(&path), policy.clamped());
        for end in 0..whole.trim_end().len() {
            std::fs::write(&path, &whole.as_bytes()[..end]).unwrap();
            allows_nothing(&path);
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_file_without_read_permission_allows_no_table() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("policy.json");
        save_policy_to(&path, &McpPolicy::default()).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        // Root reads it all the same.
        if std::fs::read(&path).is_err() {
            allows_nothing(&path);
        }
        // Neither is a folder in its place, or a link to nowhere, no file.
        let folder = dir.path().join("folder.json");
        std::fs::create_dir(&folder).unwrap();
        allows_nothing(&folder);
        let link = dir.path().join("link.json");
        std::os::unix::fs::symlink(dir.path().join("gone.json"), &link).unwrap();
        allows_nothing(&link);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn only_an_unreadable_file_is_set_aside() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("policy.json");
        save_policy_to(&path, &McpPolicy::default()).unwrap();
        assert!(set_aside_unreadable(&path).is_err());
        assert!(path.exists());
        std::fs::write(&path, "{\"global").unwrap();
        let aside = set_aside_unreadable(&path).unwrap();
        assert_eq!(std::fs::read_to_string(aside).unwrap(), "{\"global");
        assert_eq!(load_policy_from(&path).unreadable(), None);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn save_load_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("policy.json");
        let policy = McpPolicy {
            mode: McpMode::ReadWriteConfirm,
            connections: ConnectionScope::Allow(vec![Uuid::new_v4()]),
            max_rows: 42,
            ..Default::default()
        };
        save_policy_to(&path, &policy).unwrap();
        let loaded = load_policy_from(&path);
        assert_eq!(loaded.mode, McpMode::ReadWriteConfirm);
        assert_eq!(loaded.max_rows, 42);
    }

    #[test]
    fn allows_connection() {
        let id = Uuid::new_v4();
        let p = McpPolicy {
            connections: ConnectionScope::Allow(vec![id]),
            ..Default::default()
        };
        assert!(p.allows_connection(id));
        assert!(!p.allows_connection(Uuid::new_v4()));
    }

    #[test]
    fn defaults_have_rate_limits() {
        let p = McpPolicy::default();
        assert_eq!(p.max_queries_per_minute, 60);
        assert_eq!(p.max_writes_per_minute, 5);
        assert_eq!(p.max_ddl_per_minute, 2);
    }

    #[test]
    fn env_narrows_rate_limits_only_down() {
        let p = McpPolicy::default().narrowed_by_env([
            ("SQLLY_MCP_MAX_QUERIES_PER_MINUTE", "10"),
            ("SQLLY_MCP_MAX_WRITES_PER_MINUTE", "1"),
            ("SQLLY_MCP_MAX_DDL_PER_MINUTE", "0"),
        ]);
        assert_eq!(p.max_queries_per_minute, 10);
        assert_eq!(p.max_writes_per_minute, 1);
        assert_eq!(p.max_ddl_per_minute, 0);

        let wide = McpPolicy {
            max_queries_per_minute: 30,
            max_writes_per_minute: 3,
            max_ddl_per_minute: 1,
            ..Default::default()
        }
        .narrowed_by_env([
            ("SQLLY_MCP_MAX_QUERIES_PER_MINUTE", "100"),
            ("SQLLY_MCP_MAX_WRITES_PER_MINUTE", "10"),
            ("SQLLY_MCP_MAX_DDL_PER_MINUTE", "5"),
        ]);
        assert_eq!(wide.max_queries_per_minute, 30);
        assert_eq!(wide.max_writes_per_minute, 3);
        assert_eq!(wide.max_ddl_per_minute, 1);
    }

    #[test]
    fn effective_mode_is_min_of_global_and_connection() {
        let id = Uuid::new_v4();
        let p = McpPolicy {
            mode: McpMode::ReadWriteConfirm,
            connection_modes: BTreeMap::from([(id, ConnectionMode::ReadOnly)]),
            ..Default::default()
        };
        assert_eq!(p.effective_mode(id), ConnectionMode::ReadOnly);
        assert_eq!(
            p.effective_mode(Uuid::new_v4()),
            ConnectionMode::ReadWriteConfirm
        );
    }

    #[test]
    fn locked_connection_is_not_allowed() {
        let id = Uuid::new_v4();
        let p = McpPolicy {
            connection_modes: BTreeMap::from([(id, ConnectionMode::Locked)]),
            ..Default::default()
        };
        assert!(!p.allows_connection(id));
        assert_eq!(p.effective_mode(id), ConnectionMode::Locked);
    }

    #[test]
    fn env_lock_list_locks() {
        let id = Uuid::new_v4();
        let list = id.to_string();
        let p =
            McpPolicy::default().narrowed_by_env([("SQLLY_MCP_LOCK_CONNECTIONS", list.as_str())]);
        assert_eq!(p.effective_mode(id), ConnectionMode::Locked);
        assert!(!p.allows_connection(id));
    }

    #[test]
    fn old_policy_file_without_new_fields_loads() {
        let json = r#"{
            "version": 1,
            "mode": "read_only",
            "connections": "all",
            "max_rows": 100,
            "cell_char_limit": 200,
            "idle_timeout_secs": 900
        }"#;
        let p: McpPolicy = serde_json::from_str::<McpPolicy>(json).unwrap().clamped();
        assert_eq!(p.max_queries_per_minute, 60);
        assert_eq!(p.max_writes_per_minute, 5);
        assert_eq!(p.max_ddl_per_minute, 2);
        assert!(p.connection_modes.is_empty());
        assert!(p.pii_masking.enabled);
        assert!(p.global_table_policy.is_empty());
        assert!(p.table_policies.is_empty());
        assert!(!p.expose_saved_resources);
        assert!(p.allow_break_glass);
    }

    #[test]
    fn effective_table_policy_merges_global_and_connection() {
        let id = Uuid::new_v4();
        let other = Uuid::new_v4();
        let p = McpPolicy {
            global_table_policy: crate::mcp::table_policy::TablePolicy {
                allow: vec!["public.*".into()],
                deny: vec!["public.secrets".into()],
                ..Default::default()
            },
            table_policies: BTreeMap::from([(
                id,
                crate::mcp::table_policy::TablePolicy {
                    allow: vec!["public.orders".into()],
                    deny: vec!["public.internal_*".into()],
                    ..Default::default()
                },
            )]),
            ..Default::default()
        };
        assert!(p.allows_table(id, Some("public"), "orders"));
        assert!(!p.allows_table(id, Some("public"), "users"));
        assert!(!p.allows_table(id, Some("public"), "secrets"));
        assert!(p.allows_table(other, Some("public"), "users"));
        assert!(!p.allows_table(other, Some("public"), "secrets"));
    }
}
