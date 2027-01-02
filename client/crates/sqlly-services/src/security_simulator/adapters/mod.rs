pub mod clickhouse;
pub mod embedded;
pub mod fallback;
pub mod mysql;
pub mod oracle;
pub mod postgres;
pub mod redis;
pub mod sqlserver;

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use sqlly_core::{CellValue, ConnectionProfile, DatabaseType, ResultColumn};

use crate::query::{QueryEvent, QueryExecutor};

use super::core::SimText;
use super::core::{
    AccessRequest, CapabilitySet, Decision, EngineVersion, EvidenceCategory, Membership, NativeId,
    ScopeId, SecuritySnapshot, SessionContext, VerificationLevel,
};
use super::scenarios::HypotheticalChange;

#[derive(Clone, Default)]
pub struct CancelToken(Arc<AtomicBool>);

impl CancelToken {
    pub fn new() -> Self {
        Self(Arc::new(AtomicBool::new(false)))
    }

    pub fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveryScope {
    pub scope: ScopeId,
    pub include_system_objects: bool,
    pub max_objects: usize,
}

impl DiscoveryScope {
    pub fn for_profile(profile: &ConnectionProfile) -> Self {
        let db = profile.database.as_deref().unwrap_or("").trim();
        let scope = if db.is_empty() {
            ScopeId::server(profile.id.0.to_string(), profile.server.clone())
        } else {
            ScopeId::database(profile.id.0.to_string(), db.to_string())
        };
        Self {
            scope,
            include_system_objects: false,
            max_objects: 10_000,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbeKind {
    NativePermissionCheck,
    BoundedRead,
    SandboxWrite,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbePlan {
    pub kind: ProbeKind,
    pub verification_level: VerificationLevel,
    pub target_principal: NativeId,
    pub target_resource: NativeId,
    pub requires_ephemeral_connection: bool,
    pub requires_impersonation: bool,
    pub statements: Vec<String>,
    pub cleanup_statements: Vec<String>,
    pub row_limit: usize,
    pub timeout_ms: u64,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "code", rename_all = "snake_case")]
pub enum ProbeError {
    Unsupported { reason: String },
    InvalidIdentifier { reason: String },
    UnsafeRoutineOrSideEffect { detail: String },
    ProductionWriteBlocked { reason: String },
    ApprovalRequired { reason: String },
    BridgePolicyDenied { reason: String },
    ExecutionFailed { detail: String },
    Cancelled,
    TimedOut { timeout_ms: u64 },
}

impl std::fmt::Display for ProbeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported { reason } => write!(f, "Probe unsupported: {reason}"),
            Self::InvalidIdentifier { reason } => write!(f, "Invalid identifier: {reason}"),
            Self::UnsafeRoutineOrSideEffect { detail } => {
                write!(
                    f,
                    "Probe rejected due to unsafe routine or side effect: {detail}"
                )
            }
            Self::ProductionWriteBlocked { reason } => {
                write!(f, "Production write probe blocked: {reason}")
            }
            Self::ApprovalRequired { reason } => write!(f, "Explicit approval required: {reason}"),
            Self::BridgePolicyDenied { reason } => {
                write!(
                    f,
                    "Bridge policy denied probe without elevation fallback: {reason}"
                )
            }
            Self::ExecutionFailed { detail } => write!(f, "Probe execution failed: {detail}"),
            Self::Cancelled => write!(f, "Probe cancelled and session disposed"),
            Self::TimedOut { timeout_ms } => {
                write!(
                    f,
                    "Probe timed out after {timeout_ms} ms and session disposed"
                )
            }
        }
    }
}

impl std::error::Error for ProbeError {}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangeScript {
    pub dialect: String,
    pub forward_sql: Vec<String>,
    pub rollback_guidance: Vec<String>,
    pub prerequisites: Vec<SimText>,
    pub warnings: Vec<SimText>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnsupportedChange {
    pub reason: SimText,
}

#[derive(Debug, Clone)]
pub struct DiscoveryQuery {
    pub category: EvidenceCategory,
    pub label: &'static str,
    pub sql: String,
}

#[derive(Debug, Clone, Default)]
pub struct CollectedResultSet {
    pub columns: Vec<ResultColumn>,
    pub rows: Vec<Vec<CellValue>>,
}

#[async_trait]
pub trait SecurityAdapter: Send + Sync {
    fn database_type(&self) -> DatabaseType;

    fn adapter_name(&self) -> &'static str;

    fn capabilities(&self, version: &EngineVersion) -> CapabilitySet;

    fn default_matrix_actions(&self) -> Vec<super::core::NativeAction>;

    async fn discover(
        &self,
        executor: &dyn QueryExecutor,
        profile: &ConnectionProfile,
        scope: &DiscoveryScope,
        cancel: &CancelToken,
    ) -> SecuritySnapshot;

    fn evaluate(&self, snapshot: &SecuritySnapshot, request: &AccessRequest) -> Decision;

    fn plan_probe(
        &self,
        snapshot: &SecuritySnapshot,
        request: &AccessRequest,
        kind: ProbeKind,
    ) -> Result<ProbePlan, ProbeError>;

    fn render_change(&self, change: &HypotheticalChange)
    -> Result<ChangeScript, UnsupportedChange>;
}

pub fn adapter_for(database_type: DatabaseType) -> Box<dyn SecurityAdapter> {
    use DatabaseType::*;
    match database_type {
        SqlServer | AzureSqlDatabase => {
            Box::new(sqlserver::SqlServerSecurityAdapter::new(database_type))
        }
        Postgres
        | AmazonAuroraPostgres
        | AmazonRdsPostgres
        | AzurePostgresFlexible
        | CloudSqlPostgres
        | Neon
        | Supabase
        | WarehousePg => Box::new(postgres::PostgresSecurityAdapter::new(database_type)),
        MySql | AmazonAurora | AmazonRds | AzureMySqlFlexible | CloudSqlMySql => {
            Box::new(mysql::MySqlFamilySecurityAdapter::mysql(database_type))
        }
        MariaDb => Box::new(mysql::MySqlFamilySecurityAdapter::mariadb()),
        Oracle => Box::new(oracle::OracleSecurityAdapter),
        ClickHouse => Box::new(clickhouse::ClickHouseSecurityAdapter),
        Redis | Valkey | KeyDb | DragonflyDb | AmazonElastiCache | AmazonMemoryDb => {
            Box::new(redis::RedisSecurityAdapter::new(database_type))
        }
        Sqlite | DuckDb | LibSql => Box::new(embedded::EmbeddedSecurityAdapter::new(database_type)),
        CockroachDb | YugabyteDb | TiDb | PlanetScale | Snowflake | BigQuery | Redshift
        | Databricks | Db2 | Teradata | Informix | SapHana | Spanner | Access | Kusto | Lance
        | LanceDb | AnalysisServices | MongoDb | DynamoDb | Firestore | CosmosDb | Cassandra
        | Qdrant | Pinecone => Box::new(fallback::FallbackSecurityAdapter::new(database_type)),
    }
}

/// The errors [`run_discovery_query`] words itself; every other one comes from the server or driver.
/// Where MariaDB keeps the flag that locks an account.
pub const MARIADB_LOCKS: &str = "mysql.global_priv";
pub const DISCOVERY_CANCELLED: &str = "Discovery cancelled";
pub const RESULT_TOO_LARGE: &str = "the result was too large to read in full";
pub const CONNECTION_ENDED: &str = "the connection ended before the result was complete";

/// Runs a single allowlisted discovery query and collects its first result set, honoring
/// cancellation. Reads every row whole; the grid path would withhold rows past its spill threshold.
pub async fn run_discovery_query(
    executor: &dyn QueryExecutor,
    profile: &ConnectionProfile,
    sql: &str,
    cancel: &CancelToken,
) -> Result<CollectedResultSet, String> {
    if cancel.is_cancelled() {
        return Err(DISCOVERY_CANCELLED.to_string());
    }
    let mut handle = executor
        .execute_full_values(profile, Some("security-discovery"), sql, 512)
        .await
        .map_err(|e| e.to_string())?;

    let mut columns = Vec::new();
    let mut rows = Vec::new();
    while let Some(ev) = handle.events.recv().await {
        if cancel.is_cancelled() {
            let _ = executor.cancel(&handle.task_id).await;
            return Err(DISCOVERY_CANCELLED.to_string());
        }
        match ev {
            QueryEvent::ResultSet {
                index: 0,
                columns: cols,
            } => {
                columns = cols;
            }
            QueryEvent::Rows {
                index: 0,
                rows: batch,
            } => {
                rows.extend(batch);
            }
            QueryEvent::Error { message } => {
                return Err(message);
            }
            QueryEvent::Cancelled => {
                return Err(DISCOVERY_CANCELLED.to_string());
            }
            QueryEvent::Completed { .. } => return Ok(CollectedResultSet { columns, rows }),
            // Ports without full-value delivery withhold rows past a threshold. A shortened
            // catalog read must fail: missing grants would look like access nobody has.
            QueryEvent::SpillWindow { .. }
            | QueryEvent::RowsProgress { .. }
            | QueryEvent::SpillManifest { .. } => {
                return Err(RESULT_TOO_LARGE.to_string());
            }
            _ => {}
        }
    }
    Err(CONNECTION_ENDED.to_string())
}

/// Records a failed discovery query on the snapshot: the error goes to `partial_errors` and the
/// category drops to `Partial` (an `Unavailable` category stays unavailable). Adapters call this
/// for any query whose failure leaves related evidence incomplete.
pub fn note_discovery_failure(
    snapshot: &mut SecuritySnapshot,
    category: EvidenceCategory,
    label: &str,
    error: &str,
) {
    snapshot
        .partial_errors
        .push(format!("{label} failed: {error}"));
    mark_category_partial(snapshot, category, format!("{label} failed: {error}"));
}

/// Downgrades `category` to `Partial { reason }` unless it is already `Unavailable`; an existing
/// partial reason is extended rather than replaced.
pub fn mark_category_partial(
    snapshot: &mut SecuritySnapshot,
    category: EvidenceCategory,
    reason: String,
) {
    use super::core::EvidenceCompleteness;
    let next = match snapshot.completeness.remove(&category) {
        Some(EvidenceCompleteness::Unavailable { reason: prior }) => {
            EvidenceCompleteness::Unavailable { reason: prior }
        }
        Some(EvidenceCompleteness::Partial { reason: prior }) if prior != reason => {
            EvidenceCompleteness::Partial {
                reason: format!("{prior}; {reason}"),
            }
        }
        Some(EvidenceCompleteness::Partial { reason: prior }) => {
            EvidenceCompleteness::Partial { reason: prior }
        }
        Some(EvidenceCompleteness::Complete) | None => EvidenceCompleteness::Partial { reason },
    };
    snapshot.completeness.insert(category, next);
}

/// Marks `category` complete unless an earlier failure already downgraded it.
pub fn mark_category_complete(snapshot: &mut SecuritySnapshot, category: EvidenceCategory) {
    snapshot
        .completeness
        .entry(category)
        .or_insert(super::core::EvidenceCompleteness::Complete);
}

/// Runs a [`DiscoveryQuery`]; on failure the error is recorded against the query's category via
/// [`note_discovery_failure`] and `None` comes back, so one failed query never aborts discovery.
pub async fn run_discovery_query_for(
    executor: &dyn QueryExecutor,
    profile: &ConnectionProfile,
    query: &DiscoveryQuery,
    cancel: &CancelToken,
    snapshot: &mut SecuritySnapshot,
) -> Option<CollectedResultSet> {
    match run_discovery_query(executor, profile, &query.sql, cancel).await {
        Ok(rs) => Some(rs),
        Err(e) => {
            note_discovery_failure(snapshot, query.category, query.label, &e);
            None
        }
    }
}

pub fn cell_str(row: &[CellValue], idx: usize) -> Option<String> {
    match row.get(idx)? {
        CellValue::Null => None,
        CellValue::String(s) => Some(s.clone()),
        CellValue::I64(n) => Some(n.to_string()),
        CellValue::Bool(b) => Some(b.to_string()),
        CellValue::F64(f) => Some(f.to_string()),
        CellValue::Bytes(bytes) => Some(String::from_utf8_lossy(bytes).into_owned()),
    }
}

pub fn cell_bool_flag(row: &[CellValue], idx: usize) -> bool {
    match row.get(idx) {
        Some(CellValue::Bool(b)) => *b,
        Some(CellValue::I64(n)) => *n != 0,
        Some(CellValue::String(s)) => {
            matches!(
                s.trim().to_ascii_lowercase().as_str(),
                "1" | "t" | "true" | "yes" | "y" | "enabled"
            )
        }
        _ => false,
    }
}

pub fn validate_no_nul(ident: &str) -> Result<(), ProbeError> {
    if ident.contains('\0') {
        return Err(ProbeError::InvalidIdentifier {
            reason: "Identifier contains NUL byte".to_string(),
        });
    }
    if ident.trim().is_empty() {
        return Err(ProbeError::InvalidIdentifier {
            reason: "Identifier cannot be empty".to_string(),
        });
    }
    Ok(())
}

pub fn quote_tsql_ident(ident: &str) -> Result<String, ProbeError> {
    validate_no_nul(ident)?;
    Ok(format!("[{}]", ident.replace(']', "]]")))
}

/// Quotes each structured part (`[server].[db].[schema].[name]`) without re-splitting on dots.
/// Build the parts with [`resource_name_parts`]: a joined `schema.name` string cannot tell a dot
/// inside a name from a separator.
pub fn quote_tsql_parts<S: AsRef<str>>(parts: &[S]) -> Result<String, ProbeError> {
    quote_parts(parts, quote_tsql_ident)
}

pub fn quote_tsql_nvarchar(val: &str) -> Result<String, ProbeError> {
    validate_no_nul(val)?;
    Ok(format!("N'{}'", val.replace('\'', "''")))
}

pub fn quote_ansi_ident(ident: &str) -> Result<String, ProbeError> {
    validate_no_nul(ident)?;
    Ok(format!("\"{}\"", ident.replace('"', "\"\"")))
}

/// Quotes each structured part as `"schema"."name"` without re-splitting on dots.
pub fn quote_ansi_parts<S: AsRef<str>>(parts: &[S]) -> Result<String, ProbeError> {
    quote_parts(parts, quote_ansi_ident)
}

pub fn quote_sql_string(val: &str) -> Result<String, ProbeError> {
    validate_no_nul(val)?;
    Ok(format!("'{}'", val.replace('\'', "''")))
}

pub fn quote_backtick_ident(ident: &str) -> Result<String, ProbeError> {
    validate_no_nul(ident)?;
    Ok(format!("`{}`", ident.replace('`', "``")))
}

/// Quotes each structured part as `` `db`.`name` `` without re-splitting on dots.
pub fn quote_backtick_parts<S: AsRef<str>>(parts: &[S]) -> Result<String, ProbeError> {
    quote_parts(parts, quote_backtick_ident)
}

fn quote_parts<S: AsRef<str>>(
    parts: &[S],
    quote: fn(&str) -> Result<String, ProbeError>,
) -> Result<String, ProbeError> {
    if parts.is_empty() {
        return Err(ProbeError::InvalidIdentifier {
            reason: "Identifier cannot be empty".to_string(),
        });
    }
    parts
        .iter()
        .map(|p| quote(p.as_ref()))
        .collect::<Result<Vec<_>, _>>()
        .map(|v| v.join("."))
}

/// One part of a dotted SQL name, with its quoting removed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamePart {
    pub text: String,
    /// True when the part was written as `[x]`, `"x"` or `` `x` `` (so engines that fold
    /// unquoted identifiers must leave it as written).
    pub quoted: bool,
}

/// Splits `a.[b.c]."d""e".`f``g`` ` into parts, honouring `[...]` (with `]]` escapes),
/// `"..."` (with `""`) and `` `...` `` (with ``` `` ```), so dots inside quotes never split.
pub fn split_qualified_parts(raw: &str) -> Vec<NamePart> {
    let mut parts = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    let mut chars = raw.trim().chars().peekable();
    while let Some(ch) = chars.next() {
        let close = match ch {
            '[' => Some(']'),
            '"' => Some('"'),
            '`' => Some('`'),
            _ => None,
        };
        if let Some(close) = close
            && cur.trim().is_empty()
        {
            cur.clear();
            quoted = true;
            while let Some(c) = chars.next() {
                if c == close {
                    if chars.peek() == Some(&close) {
                        chars.next();
                        cur.push(close);
                    } else {
                        break;
                    }
                } else {
                    cur.push(c);
                }
            }
            continue;
        }
        if ch == '.' {
            parts.push(NamePart {
                text: if quoted {
                    std::mem::take(&mut cur)
                } else {
                    std::mem::take(&mut cur).trim().to_string()
                },
                quoted,
            });
            quoted = false;
            continue;
        }
        if quoted {
            // Text after a closing quote but before the next dot (`"a"b`) is not valid SQL;
            // keep it rather than silently dropping characters.
            if !ch.is_whitespace() {
                cur.push(ch);
            }
            continue;
        }
        cur.push(ch);
    }
    parts.push(NamePart {
        text: if quoted { cur } else { cur.trim().to_string() },
        quoted,
    });
    parts
}

/// Structured name parts of a resource id, for the `quote_*_parts` helpers. When the snapshot
/// records the resource under a container (a `schema:<name>` parent, or a `<db>.*` parent), the
/// container and the rest of the id are the two parts, so a dot inside the object name never
/// splits it. Otherwise the id is split with [`split_qualified_name`], which honours quoted parts.
pub fn resource_name_parts(snapshot: Option<&SecuritySnapshot>, id: &str) -> Vec<String> {
    let container = snapshot
        .and_then(|s| s.resource(&NativeId::new(id)))
        .and_then(|r| r.parent.as_ref())
        .and_then(|p| {
            let p = p.as_str();
            p.strip_prefix("schema:").or_else(|| p.strip_suffix(".*"))
        })
        .filter(|c| !c.is_empty() && *c != "*");
    if let Some(container) = container
        && let Some(name) = id
            .strip_prefix(container)
            .and_then(|rest| rest.strip_prefix('.'))
        && !name.is_empty()
    {
        return vec![container.to_string(), name.to_string()];
    }
    split_qualified_name(id)
}

/// [`split_qualified_parts`] without the quoting flags.
pub fn split_qualified_name(raw: &str) -> Vec<String> {
    split_qualified_parts(raw)
        .into_iter()
        .map(|p| p.text)
        .collect()
}

// ---------------------------------------------------------------------------
// Session role closure (Oracle, ClickHouse)
// ---------------------------------------------------------------------------

/// Roles enabled in a fresh session, and roles the principal could still enable.
#[derive(Debug, Clone, Default)]
pub struct SessionRoles {
    /// Enabled role (or the principal itself) -> grant chain from the principal.
    pub active: BTreeMap<NativeId, Vec<NativeId>>,
    /// Granted but not enabled role -> grant chain; needs SET ROLE (or its package).
    pub activatable: BTreeMap<NativeId, Vec<NativeId>>,
}

impl SessionRoles {
    pub fn active_ids(&self) -> Vec<NativeId> {
        self.active.keys().cloned().collect()
    }

    pub fn activatable_ids(&self) -> Vec<NativeId> {
        self.activatable.keys().cloned().collect()
    }
}

/// Role closure for engines where a session starts with the principal's default
/// roles (or an explicit `SET ROLE` list) and every role granted to an enabled
/// role is enabled with it (Oracle, ClickHouse). `set_role_all_allowed` decides
/// which directly granted roles `SET ROLE ALL` may enable. Cycle-safe.
pub fn session_roles(
    snapshot: &SecuritySnapshot,
    principal: &NativeId,
    session: &SessionContext,
    set_role_all_allowed: impl Fn(&Membership) -> bool,
) -> SessionRoles {
    let mut outgoing: BTreeMap<&NativeId, Vec<&Membership>> = BTreeMap::new();
    for edge in &snapshot.memberships {
        outgoing.entry(&edge.member).or_default().push(edge);
    }
    let mut out = SessionRoles::default();
    out.active
        .insert(principal.clone(), vec![principal.clone()]);

    let mut enabled_queue = VecDeque::new();
    let mut disabled_queue = VecDeque::new();
    for edge in outgoing.get(principal).into_iter().flatten() {
        let explicitly_set = session.activated_roles.as_ref().map(|list| {
            list.iter()
                .any(|r| r.as_str().eq_ignore_ascii_case(edge.role.as_str()))
        });
        let enabled = match explicitly_set {
            Some(set) => set,
            None if session.secondary_roles_all => {
                edge.options.default_active || set_role_all_allowed(edge)
            }
            None => edge.options.default_active,
        };
        let path = vec![principal.clone(), edge.role.clone()];
        if enabled {
            enabled_queue.push_back((edge.role.clone(), path));
        } else {
            disabled_queue.push_back((edge.role.clone(), path));
        }
    }

    while let Some((role, path)) = enabled_queue.pop_front() {
        if out.active.contains_key(&role) {
            continue;
        }
        out.active.insert(role.clone(), path.clone());
        for edge in outgoing.get(&role).into_iter().flatten() {
            if !path.contains(&edge.role) {
                let mut next = path.clone();
                next.push(edge.role.clone());
                enabled_queue.push_back((edge.role.clone(), next));
            }
        }
    }
    while let Some((role, path)) = disabled_queue.pop_front() {
        if out.active.contains_key(&role) || out.activatable.contains_key(&role) {
            continue;
        }
        out.activatable.insert(role.clone(), path.clone());
        for edge in outgoing.get(&role).into_iter().flatten() {
            if !path.contains(&edge.role) {
                let mut next = path.clone();
                next.push(edge.role.clone());
                disabled_queue.push_back((edge.role.clone(), next));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::security_simulator::core::EvidenceCompleteness;

    /// Sends a fixed event list; the grid path must not be used at all.
    struct Scripted(Vec<crate::query::QueryEvent>);

    #[async_trait::async_trait]
    impl QueryExecutor for Scripted {
        async fn execute(
            &self,
            _: &ConnectionProfile,
            _: &str,
            _: usize,
        ) -> sqlly_core::StudioResult<crate::query::QueryHandle> {
            panic!("discovery must ask for full values")
        }

        async fn execute_full_values(
            &self,
            _: &ConnectionProfile,
            _: Option<&str>,
            _: &str,
            _: usize,
        ) -> sqlly_core::StudioResult<crate::query::QueryHandle> {
            let (tx, events) = tokio::sync::mpsc::channel(8);
            for event in &self.0 {
                tx.try_send(event.clone()).unwrap();
            }
            Ok(crate::query::QueryHandle {
                task_id: "t".to_string(),
                events,
            })
        }

        async fn cancel(&self, _: &str) -> sqlly_core::StudioResult<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn a_shortened_catalog_read_is_an_error() {
        let profile = ConnectionProfile::azure_sql_entra_browser("p", "s", "d");
        let rows = QueryEvent::Rows {
            index: 0,
            rows: vec![vec![sqlly_core::CellValue::I64(1)]],
        };
        let withheld = QueryEvent::RowsProgress {
            index: 0,
            rows_seen: 300_000,
        };
        let done = QueryEvent::Completed { elapsed_ms: 1 };
        let read = async |events: Vec<QueryEvent>| {
            run_discovery_query(&Scripted(events), &profile, "SELECT 1", &CancelToken::new())
                .await
                .map(|r| r.rows.len())
        };
        assert_eq!(read(vec![rows.clone(), done.clone()]).await, Ok(1));
        assert!(read(vec![rows.clone(), withheld, done]).await.is_err());
        assert!(read(vec![rows]).await.is_err(), "the stream just stopped");
    }

    #[test]
    fn split_keeps_quoted_dots_and_unescapes() {
        assert_eq!(split_qualified_name("dbo.Orders"), vec!["dbo", "Orders"]);
        assert_eq!(
            split_qualified_name("[dbo].[My.Table]"),
            vec!["dbo", "My.Table"]
        );
        assert_eq!(split_qualified_name("[a]]b].c"), vec!["a]b", "c"]);
        assert_eq!(
            split_qualified_name("\"x\"\"y\".\"p.q\""),
            vec!["x\"y", "p.q"]
        );
        assert_eq!(split_qualified_name("`a``b`.`c.d`"), vec!["a`b", "c.d"]);
        assert_eq!(split_qualified_name(" s . t "), vec!["s", "t"]);
        let parts = split_qualified_parts("\"Mixed\".plain");
        assert!(parts[0].quoted && !parts[1].quoted);
    }

    #[test]
    fn qualified_quoting_round_trips_quoted_parts() {
        let tsql = |id: &str| quote_tsql_parts(&resource_name_parts(None, id));
        assert_eq!(tsql("[dbo].[My.Table]").unwrap(), "[dbo].[My.Table]");
        assert_eq!(tsql("dbo.T]x").unwrap(), "[dbo].[T]]x]");
        assert_eq!(
            quote_ansi_parts(&resource_name_parts(None, "public.\"a.b\"")).unwrap(),
            "\"public\".\"a.b\""
        );
        assert_eq!(
            quote_backtick_parts(&resource_name_parts(None, "db.`t.x`")).unwrap(),
            "`db`.`t.x`"
        );
        assert_eq!(
            quote_tsql_parts(&["dbo", "My.Table"]).unwrap(),
            "[dbo].[My.Table]"
        );
        assert_eq!(
            quote_ansi_parts(&["s", "a\"b"]).unwrap(),
            "\"s\".\"a\"\"b\""
        );
        assert_eq!(quote_backtick_parts(&["d", "t"]).unwrap(), "`d`.`t`");
        assert!(quote_ansi_parts::<&str>(&[]).is_err());
        assert!(quote_ansi_parts(&["s", ""]).is_err());
        assert!(tsql("dbo.\0x").is_err());
    }

    #[test]
    fn resource_name_parts_use_the_recorded_container() {
        use crate::security_simulator::core::{Resource, ResourceAttributes, ResourceKind};
        let mut snap = SecuritySnapshot::empty(
            "s",
            "c",
            "n",
            DatabaseType::Postgres,
            ScopeId::database("c", "d"),
        );
        for (id, parent) in [("app.my.table", "schema:app"), ("db1.t.x", "db1.*")] {
            snap.resources.push(Resource {
                id: NativeId::new(id),
                display_name: id.to_string(),
                kind: ResourceKind::Table,
                scope: snap.scope.clone(),
                parent: Some(NativeId::new(parent)),
                attributes: ResourceAttributes::default(),
                provenance: None,
            });
        }
        assert_eq!(
            resource_name_parts(Some(&snap), "app.my.table"),
            vec!["app", "my.table"]
        );
        assert_eq!(
            resource_name_parts(Some(&snap), "db1.t.x"),
            vec!["db1", "t.x"]
        );
        // Unknown ids fall back to splitting on unquoted dots.
        assert_eq!(
            resource_name_parts(Some(&snap), "a.b.c"),
            vec!["a", "b", "c"]
        );
    }

    #[test]
    fn discovery_failures_downgrade_without_upgrading() {
        let mut s = SecuritySnapshot::empty(
            "s",
            "c",
            "c",
            DatabaseType::Postgres,
            ScopeId::server("c", "h"),
        );
        mark_category_complete(&mut s, EvidenceCategory::Principals);
        note_discovery_failure(&mut s, EvidenceCategory::Principals, "roles", "boom");
        assert!(matches!(
            s.completeness[&EvidenceCategory::Principals],
            EvidenceCompleteness::Partial { .. }
        ));
        // A later success does not hide the earlier failure.
        mark_category_complete(&mut s, EvidenceCategory::Principals);
        assert!(!s.completeness[&EvidenceCategory::Principals].is_complete());
        note_discovery_failure(&mut s, EvidenceCategory::Principals, "members", "bang");
        match &s.completeness[&EvidenceCategory::Principals] {
            EvidenceCompleteness::Partial { reason } => {
                assert!(reason.contains("roles") && reason.contains("members"))
            }
            other => panic!("{other:?}"),
        }
        s.completeness.insert(
            EvidenceCategory::Ownership,
            EvidenceCompleteness::Unavailable {
                reason: "no".into(),
            },
        );
        mark_category_partial(&mut s, EvidenceCategory::Ownership, "x".into());
        assert!(matches!(
            s.completeness[&EvidenceCategory::Ownership],
            EvidenceCompleteness::Unavailable { .. }
        ));
        assert_eq!(s.partial_errors.len(), 2);
    }
}
