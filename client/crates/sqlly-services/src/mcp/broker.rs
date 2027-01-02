//! Reads that only the running app can make.
//!
//! A relay session and a browser sign-in belong to the app, not to the
//! `sqlly-cli mcp` process. For those connections the server leaves a request
//! in an owner-only folder; the app runs it with the same read-only limits and
//! writes the answer beside it.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use sqlly_core::connection::{
    AuthenticationType, ConnectionProfile, ConnectionProvenance, ConnectionRoute,
};
use sqlly_core::{CellValue, ResultColumn, StudioError, StudioResult};
use uuid::Uuid;

use crate::mcp::policy::McpPolicy;
use crate::mcp::proposals::{proposals_dir, write_owner_only_atomic};
use crate::mcp::store_view::StoreView;
use crate::metadata::DefaultMetadataService;
use crate::query::{QueryEvent, QueryExecutor, QueryHandle};
use crate::services::Services;

/// How long the app has to pick a request up.
const CLAIM_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a picked-up request may take.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(120);
/// Requests and answers older than this are swept.
const STALE: Duration = Duration::from_secs(600);
const MAX_ROWS: usize = 200_000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadRequest {
    pub id: Uuid,
    pub connection: Uuid,
    pub database: String,
    pub sql: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResultSet {
    pub columns: Vec<ResultColumn>,
    pub rows: Vec<Vec<CellValue>>,
}

pub type ReadAnswer = Result<Vec<ResultSet>, String>;

/// Whether this process cannot open `profile` itself.
pub fn needs_app(profile: &ConnectionProfile) -> bool {
    if profile.provenance == ConnectionProvenance::Proxied
        || matches!(profile.route, ConnectionRoute::ViaRelay { .. })
    {
        return true;
    }
    if matches!(
        profile.authentication,
        AuthenticationType::EntraBrowser | AuthenticationType::EntraDeviceCode
    ) {
        return profile.runtime_entra_access_token.is_none()
            && std::env::var("SQLLY_ENTRA_ACCESS_TOKEN").is_err();
    }
    profile.authentication.is_pg_oauth_device_flow()
        && profile.runtime_cloud_iam_token.is_none()
        && std::env::var("SQLLY_PG_OAUTH_TOKEN").is_err()
}

pub fn reads_dir() -> PathBuf {
    proposals_dir().join("reads")
}

fn request_path(dir: &Path, id: Uuid) -> PathBuf {
    dir.join(format!("{id}.request.json"))
}

fn answer_path(dir: &Path, id: Uuid) -> PathBuf {
    dir.join(format!("{id}.answer.json"))
}

/// Take the waiting requests. Each is removed as it is taken, so it runs once
/// and the server can see it was picked up.
pub fn take_requests(dir: &Path) -> Vec<ReadRequest> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut requests = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let stale = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|at| at.elapsed().ok())
            .is_some_and(|age| age > STALE);
        if stale {
            let _ = std::fs::remove_file(&path);
            continue;
        }
        let is_request = path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.ends_with(".request.json") && !name.starts_with('.'));
        if !is_request {
            continue;
        }
        let text = std::fs::read_to_string(&path);
        if std::fs::remove_file(&path).is_err() {
            continue;
        }
        if let Some(request) = text.ok().and_then(|text| serde_json::from_str(&text).ok()) {
            requests.push(request);
        }
    }
    requests
}

pub fn write_answer(dir: &Path, id: Uuid, answer: &ReadAnswer) {
    let written = serde_json::to_vec(answer)
        .map_err(|error| error.to_string())
        .and_then(|bytes| {
            write_owner_only_atomic(&answer_path(dir, id), &bytes).map_err(|e| e.to_string())
        });
    if let Err(error) = written {
        tracing::warn!("mcp read answer failed: {error}");
    }
}

/// Whether agents may read a production connection now: it has full access, or
/// a break-glass grant that has not run out.
pub fn production_open(policy: &McpPolicy, connection: Uuid) -> bool {
    policy.allows_full_production_access(connection)
        || policy.allow_break_glass
            && crate::mcp::break_glass::active_break_glass(connection, chrono::Utc::now()).is_some()
}

/// The app's own check before it runs a request. The server made the same one;
/// the app does not take its word for it.
pub fn authorize(
    store: &StoreView,
    policy: &McpPolicy,
    request: &ReadRequest,
) -> Result<(), String> {
    let profile = store
        .profile(request.connection)
        .ok_or("unknown connection; call list_connections")?;
    policy.readable()?;
    if !policy.allows_connection(request.connection) {
        return Err("refused: this connection is not open to MCP in Settings ▸ AI ▸ MCP".into());
    }
    if !request.database.trim().is_empty() {
        super::agent_database::chosen(profile, &request.database)?;
    }
    let rules = store.effective_rules(profile);
    if rules.production && !production_open(policy, request.connection) {
        if let Some(reason) = store.unknown_group_refusal(profile) {
            return Err(reason);
        }
        return Err("refused: this connection is marked Production".into());
    }
    if rules.touch_id_to_connect {
        return Err("refused: this connection asks for Touch ID before connecting".into());
    }
    super::host::check_read_only(profile, &request.sql)?;
    sqlly_intel::query::safety::check_ai_stays_inside(profile, &request.sql)
}

/// Run one request read-only on an already opened connection.
pub async fn serve(
    services: &Services,
    mut profile: ConnectionProfile,
    request: &ReadRequest,
) -> ReadAnswer {
    if !request.database.trim().is_empty() {
        profile.database = Some(super::agent_database::chosen(&profile, &request.database)?);
    }
    profile.block_all_but_select = true;
    profile.enforce_read_only = true;
    sqlly_intel::query::safety::check_connection_policy_for(&profile, &request.sql)
        .map_err(|error| error.to_string())?;
    sqlly_intel::query::safety::check_ai_stays_inside(&profile, &request.sql)?;
    let work = async {
        let mut handle = services
            .queries
            .execute_full_values(&profile, None, &request.sql, 256)
            .await
            .map_err(|error| error.to_string())?;
        let mut sets: Vec<ResultSet> = Vec::new();
        let mut rows_seen = 0;
        loop {
            match handle.events.recv().await.unwrap_or(QueryEvent::Cancelled) {
                QueryEvent::ResultSet { columns, .. } => sets.push(ResultSet {
                    columns,
                    rows: Vec::new(),
                }),
                QueryEvent::Rows { index, rows } => {
                    rows_seen += rows.len();
                    if let Some(set) = sets.get_mut(index) {
                        set.rows.extend(rows);
                    }
                    if rows_seen >= MAX_ROWS {
                        let _ = services.queries.cancel(&handle.task_id).await;
                        break;
                    }
                }
                QueryEvent::Error { message } => return Err(message),
                QueryEvent::Completed { .. } => break,
                QueryEvent::Cancelled => return Err(crate::query::STOPPED_EARLY.to_string()),
                _ => {}
            }
        }
        Ok(sets)
    };
    tokio::time::timeout(ANSWER_TIMEOUT, work)
        .await
        .map_err(|_| "the query took too long".to_string())?
}

/// Sends what this process cannot open to the app, and runs the rest itself.
struct AppFallbackExecutor {
    direct: Arc<dyn QueryExecutor>,
    dir: PathBuf,
}

impl AppFallbackExecutor {
    async fn ask_app(&self, profile: &ConnectionProfile, sql: &str) -> ReadAnswer {
        let request = ReadRequest {
            id: Uuid::new_v4(),
            connection: profile.id.0,
            database: profile.database.clone().unwrap_or_default(),
            sql: sql.to_string(),
        };
        let path = request_path(&self.dir, request.id);
        let bytes = serde_json::to_vec(&request).map_err(|error| error.to_string())?;
        write_owner_only_atomic(&path, &bytes).map_err(|error| error.to_string())?;
        let answer = answer_path(&self.dir, request.id);
        let started = Instant::now();
        loop {
            if let Ok(text) = std::fs::read_to_string(&answer) {
                let _ = std::fs::remove_file(&answer);
                return serde_json::from_str(&text).map_err(|error| error.to_string())?;
            }
            if path.exists() && started.elapsed() > CLAIM_TIMEOUT {
                let _ = std::fs::remove_file(&path);
                return Err(
                    "this connection is opened through SQLLY itself (relay or browser sign-in); start SQLLY, connect to it once, and try again"
                        .into(),
                );
            }
            if started.elapsed() > ANSWER_TIMEOUT + CLAIM_TIMEOUT {
                return Err("SQLLY did not answer in time".into());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

#[async_trait]
impl QueryExecutor for AppFallbackExecutor {
    async fn execute(
        &self,
        profile: &ConnectionProfile,
        sql: &str,
        row_buffer: usize,
    ) -> StudioResult<QueryHandle> {
        if !needs_app(profile) {
            return self.direct.execute(profile, sql, row_buffer).await;
        }
        let sets = self
            .ask_app(profile, sql)
            .await
            .map_err(StudioError::Connection)?;
        let (tx, events) = tokio::sync::mpsc::channel(row_buffer.max(1));
        tokio::spawn(async move {
            for (index, set) in sets.into_iter().enumerate() {
                let columns = set.columns;
                if tx
                    .send(QueryEvent::ResultSet { index, columns })
                    .await
                    .is_err()
                {
                    return;
                }
                let rows = set.rows;
                if tx.send(QueryEvent::Rows { index, rows }).await.is_err() {
                    return;
                }
            }
            let _ = tx.send(QueryEvent::Completed { elapsed_ms: 0 }).await;
        });
        Ok(QueryHandle {
            task_id: format!("app-{}", Uuid::new_v4()),
            events,
        })
    }

    async fn execute_in_session(
        &self,
        profile: &ConnectionProfile,
        session: Option<&str>,
        sql: &str,
        row_buffer: usize,
    ) -> StudioResult<QueryHandle> {
        if needs_app(profile) {
            return self.execute(profile, sql, row_buffer).await;
        }
        self.direct
            .execute_in_session(profile, session, sql, row_buffer)
            .await
    }

    async fn execute_full_values(
        &self,
        profile: &ConnectionProfile,
        session: Option<&str>,
        sql: &str,
        row_buffer: usize,
    ) -> StudioResult<QueryHandle> {
        if needs_app(profile) {
            return self.execute(profile, sql, row_buffer).await;
        }
        self.direct
            .execute_full_values(profile, session, sql, row_buffer)
            .await
    }

    async fn execute_exact_values(
        &self,
        profile: &ConnectionProfile,
        session: Option<&str>,
        sql: &str,
        row_buffer: usize,
    ) -> StudioResult<QueryHandle> {
        if needs_app(profile) {
            // The app hands over what a grid shows, errors included.
            return Err(StudioError::CapabilityNotSupported(
                "values read through the app cannot be compared exactly".into(),
            ));
        }
        self.direct
            .execute_exact_values(profile, session, sql, row_buffer)
            .await
    }

    fn close_sessions(&self, prefix: &str) {
        self.direct.close_sessions(prefix);
    }

    fn closable_session(&self, name: &str) -> String {
        self.direct.closable_session(name)
    }

    async fn cancel(&self, task_id: &str) -> StudioResult<()> {
        if task_id.starts_with("app-") {
            return Ok(());
        }
        self.direct.cancel(task_id).await
    }
}

/// `services` with every read this process cannot make sent to the app.
pub fn with_app_fallback(services: Services) -> Services {
    with_app_fallback_in(services, reads_dir())
}

fn with_app_fallback_in(mut services: Services, dir: PathBuf) -> Services {
    let queries: Arc<dyn QueryExecutor> = Arc::new(AppFallbackExecutor {
        direct: services.queries.clone(),
        dir,
    });
    services.metadata = Arc::new(DefaultMetadataService::new(queries.clone()));
    services.queries = queries;
    services
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_core::{SecretProvider, SecretRef};

    fn relayed() -> ConnectionProfile {
        let mut profile = ConnectionProfile::sql_login(
            "relayed",
            "db",
            "sa",
            SecretRef {
                provider: SecretProvider::InMemory,
                key: "k".into(),
            },
        );
        profile.database = Some("app".into());
        profile.route = ConnectionRoute::ViaRelay {
            relay_device_id: "d".into(),
            pair_id: "p".into(),
            relay_hint: None,
        };
        profile
    }

    fn request(profile: &ConnectionProfile, sql: &str) -> ReadRequest {
        ReadRequest {
            id: Uuid::new_v4(),
            connection: profile.id.0,
            database: "app".into(),
            sql: sql.into(),
        }
    }

    fn store(profile: ConnectionProfile) -> StoreView {
        StoreView {
            profiles: vec![profile],
            ..Default::default()
        }
    }

    #[test]
    fn a_relay_connection_needs_the_app_and_a_direct_one_does_not() {
        let mut profile = relayed();
        assert!(needs_app(&profile));
        profile.route = ConnectionRoute::Direct;
        assert!(!needs_app(&profile));
    }

    #[test]
    fn the_app_refuses_writes_locked_and_production_connections() {
        let profile = relayed();
        let policy = McpPolicy::default();
        let read = request(&profile, "SELECT 1");
        assert!(authorize(&store(profile.clone()), &policy, &read).is_ok());
        let write = request(&profile, "DELETE FROM t");
        assert!(authorize(&store(profile.clone()), &policy, &write).is_err());

        let mut production = profile.clone();
        production.production_override = Some(true);
        assert!(authorize(&store(production.clone()), &policy, &read).is_err());
        let mut allowed = McpPolicy::default();
        allowed.production_full_access.insert(production.id.0);
        assert!(authorize(&store(production), &allowed, &read).is_ok());

        let mut lake = profile.clone();
        lake.database_type = sqlly_core::DatabaseType::DuckDb;
        lake.database = Some("app".into());
        let scan = request(&lake, "SELECT * FROM read_csv('a.csv')");
        assert!(authorize(&store(lake.clone()), &policy, &scan).is_err());
        lake.ai_may_read_files = true;
        assert!(authorize(&store(lake), &policy, &scan).is_ok());

        let mut file = profile.clone();
        file.database_type = sqlly_core::DatabaseType::Sqlite;
        file.database = Some("/data/shop.db".into());
        let mut other = request(&file, "SELECT 1");
        for (database, allowed) in [("/data/shop.db", true), ("/data/other.db", false)] {
            other.database = database.into();
            let said = authorize(&store(file.clone()), &policy, &other);
            assert_eq!(said.is_ok(), allowed, "{database}");
        }

        let mut locked = McpPolicy::default();
        locked
            .connection_modes
            .insert(profile.id.0, crate::mcp::policy::ConnectionMode::Locked);
        assert!(authorize(&store(profile.clone()), &locked, &read).is_err());
        let mut unreadable = policy.clone();
        unreadable.global_table_policy =
            crate::mcp::table_policy::TablePolicy::of_unreadable(std::path::Path::new("p.json"));
        let why = authorize(&store(profile), &unreadable, &read).unwrap_err();
        assert!(why.contains("p.json"), "{why}");
    }

    #[tokio::test]
    async fn an_answer_from_the_app_arrives_as_a_normal_result() {
        let dir = tempfile::tempdir().unwrap();
        let services = with_app_fallback_in(Services::new(), dir.path().to_path_buf());
        let app_dir = dir.path().to_path_buf();
        let app = tokio::spawn(async move {
            loop {
                if let Some(request) = take_requests(&app_dir).pop() {
                    let set = ResultSet {
                        columns: vec![ResultColumn {
                            name: "n".into(),
                            data_type: "int".into(),
                            nullable: false,
                        }],
                        rows: vec![vec![CellValue::I64(7)]],
                    };
                    write_answer(&app_dir, request.id, &Ok(vec![set]));
                    return request.sql;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        });
        let mut handle = services
            .queries
            .execute(&relayed(), "SELECT 7 AS n", 8)
            .await
            .unwrap();
        let mut rows = Vec::new();
        while let Some(event) = handle.events.recv().await {
            if let QueryEvent::Rows { rows: batch, .. } = event {
                rows.extend(batch);
            }
        }
        assert_eq!(rows, vec![vec![CellValue::I64(7)]]);
        assert_eq!(app.await.unwrap(), "SELECT 7 AS n");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }
}
