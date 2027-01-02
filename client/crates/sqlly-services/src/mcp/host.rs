#[cfg(not(target_arch = "wasm32"))]
mod imp {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};
    use std::time::Instant;

    use crate::agent_hub::AgentGate;
    use crate::agent_tools::ServicesToolHost;
    use crate::catalog::TenantScopePolicy;
    use crate::masking::MaskingRules;
    use chrono::Utc;
    use serde::{Deserialize, Serialize};
    use serde_json::json;
    use sqlly_ai::catalog::AgentToolHost;
    use sqlly_ai::catalog::card::estimate_tokens;
    use sqlly_core::connection::{AuthenticationType, ConnectionProfile};
    use sqlly_core::{CellValue, ServerStatistics, WarehouseSettings};
    use sqlly_intel::query::safety::{
        StatementKindHint, classify_select_only_for, statement_kind_hint,
    };
    use sqlly_lang::sqlmodel::DatabaseType;
    use uuid::Uuid;

    use crate::mcp::audit::{AuditAgent, AuditApproval, AuditOutcome, AuditRecord};
    use crate::mcp::break_glass::BreakGlassGrant;
    use crate::mcp::pii::{MaskSummary, PiiPolicy};
    use crate::mcp::policy::{MAX_CELL_CHARS_HARD_CAP, McpPolicy};
    use crate::mcp::proposals::{Proposal, ProposalKind, read_proposal, write_proposal};
    use crate::mcp::rate_limit::{RateClass, RateLimiter};
    use crate::mcp::rules::{FileRules, MASKED, RulesSource};
    use crate::mcp::store_view::{StoreView, hydrate_profile};
    use crate::mcp::table_catalog::{TableLists, rows_of};
    use crate::mcp::table_policy::{Place, TablePolicy, TableRules};
    use crate::mcp::windowing::{
        McpWarehouseStats, WindowSpec, Windowed, clamp_limit, render_table,
    };
    use crate::mcp::workspace::ResolvedWorkspace;
    use crate::metadata::MetadataNode;
    use crate::query::QueryEvent;
    use crate::services::Services;

    /// Combined human-readable text and machine-readable JSON output for an MCP
    /// tool call.
    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct ToolOutput {
        pub text: String,
        pub structured: serde_json::Value,
    }

    /// Progress callback invoked by long-running MCP tools with `(done, total, message)`.
    pub type ProgressCallback = Arc<dyn Fn(u64, Option<u64>, String) + Send + Sync>;

    /// Cooperative cancellation and progress-reporting handle for long-running
    /// MCP tool executions.
    #[derive(Clone, Default)]
    pub struct McpExecControl {
        pub cancel: tokio_util::sync::CancellationToken,
        pub progress: Option<ProgressCallback>,
    }

    impl McpExecControl {
        pub fn report(&self, done: u64, total: Option<u64>, message: impl Into<String>) {
            if let Some(cb) = &self.progress {
                cb(done, total, message.into());
            }
        }

        pub fn is_cancelled(&self) -> bool {
            self.cancel.is_cancelled()
        }
    }

    pub trait AuditSink: Send + Sync {
        fn record(&self, record: AuditRecord);

        /// Record what an agent did with its own key. The answer is withheld
        /// when this fails, so nothing leaves without a trace.
        fn record_agent(
            &self,
            record: AuditRecord,
            sql: Option<(&str, DatabaseType)>,
        ) -> Result<(), String> {
            let _ = sql;
            self.record(record);
            Ok(())
        }
    }

    pub struct FileAuditSink;

    impl AuditSink for FileAuditSink {
        fn record(&self, record: AuditRecord) {
            if let Err(error) = crate::mcp::audit::append(&record) {
                tracing::warn!("mcp audit append failed: {error}");
            }
        }

        fn record_agent(
            &self,
            record: AuditRecord,
            sql: Option<(&str, DatabaseType)>,
        ) -> Result<(), String> {
            crate::mcp::audit::append(&record)?;
            crate::agent_hub::trail::record(&record, sql)
        }
    }

    /// The connection rules, narrowed to one agent key.
    struct KeyPolicy {
        gate: Arc<AgentGate>,
        base: Arc<dyn PolicySource>,
    }

    impl PolicySource for KeyPolicy {
        fn load(&self) -> McpPolicy {
            self.gate.narrow(self.base.load())
        }
    }

    /// The key of a session, and the services as they were before it narrowed
    /// them. Those are only for reads the gate has already judged.
    struct Agent {
        gate: Arc<AgentGate>,
        unscoped: Services,
    }

    #[cfg(test)]
    struct VecAudit(Arc<Mutex<Vec<AuditRecord>>>);

    #[cfg(test)]
    impl AuditSink for VecAudit {
        fn record(&self, record: AuditRecord) {
            self.0.lock().unwrap().push(record);
        }
    }

    struct RateLimitState {
        limits: (u32, u32, u32),
        limiter: RateLimiter,
    }

    pub trait StoreSource: Send + Sync {
        fn load(&self) -> Result<StoreView, String>;
    }

    pub trait PolicySource: Send + Sync {
        fn load(&self) -> McpPolicy;
    }

    pub struct FileStore;

    impl StoreSource for FileStore {
        fn load(&self) -> Result<StoreView, String> {
            StoreView::load()
        }
    }

    pub struct FilePolicy;

    impl PolicySource for FilePolicy {
        fn load(&self) -> McpPolicy {
            let env: Vec<(String, String)> = std::env::vars().collect();
            crate::mcp::policy::load_policy()
                .narrowed_by_env(env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        }
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct ConnectionSummary {
        pub id: Uuid,
        pub name: String,
        pub engine: String,
        pub server: String,
        pub database: Option<String>,
        pub environment: String,
        pub production: bool,
        pub read_only: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub client: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub project: Option<String>,
        pub access: Access,
    }

    /// What an agent can do with a connection right now.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "snake_case")]
    pub enum Access {
        Open,
        /// Production, and no break-glass access is active.
        NeedsBreakGlass,
        /// Production, readable while break-glass access lasts.
        BreakGlass,
        /// Connecting asks for Touch ID, so only the app can open it.
        AppOnly,
        /// The app has to be running to answer.
        ThroughRunningApp,
    }

    impl Access {
        pub fn as_str(self) -> &'static str {
            match self {
                Self::Open => "open",
                Self::NeedsBreakGlass => "needs_break_glass",
                Self::BreakGlass => "break_glass",
                Self::AppOnly => "app_only",
                Self::ThroughRunningApp => "through_running_app",
            }
        }
    }

    /// Only the built-in masking defaults; used when no settings files apply.
    struct DefaultRules;

    impl RulesSource for DefaultRules {
        fn masking(&self) -> MaskingRules {
            MaskingRules::default()
        }

        fn tenant_scope(&self, _server: &str, _database: &str) -> TenantScopePolicy {
            TenantScopePolicy::default()
        }
    }

    /// What a tool wants a connection for.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(in crate::mcp) enum Purpose {
        /// Read it from this process.
        Read,
        /// Ask the app to show something on it.
        Open,
        /// Ask the user to confirm a change to it.
        Write,
        /// Run a change from this process and roll it back.
        Simulate,
    }

    /// A connection an agent may read, with every rule that applies to it.
    pub(in crate::mcp) struct Session {
        pub profile: ConnectionProfile,
        pub database: String,
        pub masking: MaskingRules,
        pub tenant: TenantScopePolicy,
        pub tables: TableRules,
        pub pii: PiiPolicy,
    }

    /// Rows read for an agent, masked, plus anything it should know about them.
    #[derive(Debug, Clone, Default)]
    pub(in crate::mcp) struct Table {
        pub columns: Vec<String>,
        pub rows: Vec<Vec<String>>,
        pub more: bool,
        pub notes: Vec<String>,
    }

    /// Masked rows, and what the server said about the run.
    #[derive(Debug, Clone, Default)]
    pub(in crate::mcp) struct CollectedRows {
        pub columns: Vec<String>,
        pub rows: Vec<Vec<String>>,
        pub more: bool,
        /// Missing when reading stopped at the row limit.
        pub statistics: Option<ServerStatistics>,
        pub messages: Vec<String>,
    }

    impl Table {
        pub fn number(&self, row: usize, column: usize) -> Option<f64> {
            self.rows.get(row)?.get(column)?.parse().ok()
        }
    }

    pub struct McpHost {
        services: Services,
        store: Arc<dyn StoreSource>,
        policy: Arc<dyn PolicySource>,
        audit: Arc<dyn AuditSink>,
        rate_limits: Mutex<RateLimitState>,
        workspace: Mutex<ResolvedWorkspace>,
        break_glass_dir: Option<PathBuf>,
        rules: Arc<dyn RulesSource>,
        /// Everything this agent session did, for `session_receipt`.
        log: Mutex<Vec<AuditRecord>>,
        /// Writes proposed in this session, so the receipt can say what became
        /// of them.
        proposed: Mutex<Vec<Uuid>>,
        pub(in crate::mcp) schemas: crate::mcp::explore::SchemaCache,
        agent: Option<Agent>,
        pub(in crate::mcp) lists: TableLists,
    }

    impl McpHost {
        pub fn new(
            services: Services,
            store: Arc<dyn StoreSource>,
            policy: Arc<dyn PolicySource>,
        ) -> Self {
            let mut host = Self::with_audit(services, store, policy, Arc::new(FileAuditSink));
            host.rules = Arc::new(FileRules);
            host
        }

        pub fn with_rules(mut self, rules: Arc<dyn RulesSource>) -> Self {
            self.rules = rules;
            self
        }

        pub fn with_audit(
            services: Services,
            store: Arc<dyn StoreSource>,
            policy: Arc<dyn PolicySource>,
            audit: Arc<dyn AuditSink>,
        ) -> Self {
            let policy_loaded = policy.load();
            Self {
                lists: TableLists::new(&services),
                services,
                store,
                policy,
                audit,
                rate_limits: Mutex::new(RateLimitState {
                    limits: (
                        policy_loaded.max_queries_per_minute,
                        policy_loaded.max_writes_per_minute,
                        policy_loaded.max_ddl_per_minute,
                    ),
                    limiter: RateLimiter::from_policy(&policy_loaded),
                }),
                workspace: Mutex::new(ResolvedWorkspace::default()),
                break_glass_dir: None,
                rules: Arc::new(DefaultRules),
                log: Mutex::new(Vec::new()),
                proposed: Mutex::new(Vec::new()),
                schemas: Default::default(),
                agent: None,
            }
        }

        /// Serve one agent key: everything this host does from here on stays
        /// within its scope. Call it last, once the services are complete.
        pub fn with_agent(mut self, gate: Arc<AgentGate>) -> Self {
            let unscoped = self.services.clone();
            self.services = gate.wrap(unscoped.clone());
            self.policy = Arc::new(KeyPolicy {
                gate: gate.clone(),
                base: self.policy,
            });
            self.agent = Some(Agent { gate, unscoped });
            self
        }

        pub fn agent(&self) -> Option<&Arc<AgentGate>> {
            self.agent.as_ref().map(|agent| &agent.gate)
        }

        pub(in crate::mcp) fn agent_key(&self) -> Option<Uuid> {
            self.agent().map(|gate| gate.key_id())
        }

        /// Whether to offer a tool to this session at all.
        pub fn offers_tool(&self, tool: &str) -> bool {
            self.agent().is_none_or(|gate| gate.offers_tool(tool))
        }

        fn admit(&self, tool: &str) -> Result<(), String> {
            let Some(gate) = self.agent() else {
                return Ok(());
            };
            gate.admit_tool(tool)?;
            if gate.scope_changed() {
                self.schemas.clear();
            }
            Ok(())
        }

        /// Withhold a finished answer when the key ended meanwhile.
        fn still_open(&self) -> Result<(), String> {
            self.agent().map_or(Ok(()), |gate| gate.current().map(drop))
        }

        /// For tools that do their work outside this host: checks and logs
        /// the call of a keyed session.
        pub fn admit_outside(&self, tool: &str) -> Result<(), String> {
            if self.agent.is_none() {
                return Ok(());
            }
            self.audited_sync(tool, None, None, None, || {
                self.check_rate_limit(RateClass::Query)?;
                Ok(((), None))
            })
        }

        pub(in crate::mcp) fn note_author(&self) -> crate::mcp::memory::Author {
            use crate::mcp::memory::Author;
            match self.agent().map(|gate| (gate.key_id(), gate.current())) {
                None => Author::Any(None),
                Some((id, Ok(key))) if !key.scope.restricts_objects() => Author::Any(Some(id)),
                Some((id, _)) => Author::Only(id),
            }
        }

        /// The text of a query the wrapped services will not see.
        pub(in crate::mcp) async fn agent_sql(
            &self,
            profile: &ConnectionProfile,
            sql: &str,
        ) -> Result<String, String> {
            match &self.agent {
                Some(agent) => {
                    agent
                        .gate
                        .admit_query(agent.unscoped.metadata.as_ref(), profile, sql)
                        .await
                }
                None => Ok(sql.to_string()),
            }
        }

        /// For tools that open a table without SQL.
        pub(in crate::mcp) async fn agent_whole_table(
            &self,
            profile: &ConnectionProfile,
            table: &str,
        ) -> Result<(), String> {
            let Some(agent) = &self.agent else {
                return Ok(());
            };
            let (schema, name) = split_schema_object(table);
            agent
                .gate
                .check_whole_table(
                    agent.unscoped.metadata.as_ref(),
                    profile,
                    schema.unwrap_or_default(),
                    name,
                )
                .await
        }

        pub(in crate::mcp) fn count_agent_rows(&self, rows: usize) -> Result<(), String> {
            self.agent().map_or(Ok(()), |gate| gate.count_rows(rows))
        }

        pub(in crate::mcp) fn session_log(&self) -> Vec<AuditRecord> {
            self.log.lock().unwrap().clone()
        }

        pub(in crate::mcp) fn proposed_writes(&self) -> Vec<Uuid> {
            self.proposed.lock().unwrap().clone()
        }

        pub(in crate::mcp) fn services(&self) -> &Services {
            &self.services
        }

        pub(in crate::mcp) fn load_store(&self) -> Result<StoreView, String> {
            self.store.load()
        }

        pub(in crate::mcp) fn load_policy(&self) -> McpPolicy {
            self.policy.load()
        }

        pub(in crate::mcp) fn load_rules(&self) -> &dyn RulesSource {
            self.rules.as_ref()
        }

        #[cfg(test)]
        pub(crate) fn with_break_glass_dir(mut self, dir: PathBuf) -> Self {
            self.break_glass_dir = Some(dir);
            self
        }

        pub fn set_workspace_roots(&self, roots: &[PathBuf]) -> ResolvedWorkspace {
            let resolved = crate::mcp::workspace::load_workspace_from_roots(roots);
            *self.workspace.lock().unwrap() = resolved.clone();
            resolved
        }

        pub fn workspace(&self) -> ResolvedWorkspace {
            self.workspace.lock().unwrap().clone()
        }

        pub(in crate::mcp) fn effective_table_policy(
            &self,
            policy: &McpPolicy,
            connection_id: Uuid,
        ) -> TablePolicy {
            let base = policy.effective_table_policy(connection_id);
            let ws = self.workspace();
            match &ws.config.table_policy {
                Some(ws_tp) if !ws_tp.is_empty() => base.merge(ws_tp),
                _ => base,
            }
        }

        pub(in crate::mcp) fn effective_pii_policy(
            &self,
            policy: &McpPolicy,
            break_glass_active: bool,
        ) -> PiiPolicy {
            let mut pii = policy.pii_masking.clone();
            if break_glass_active {
                pii.enabled = true;
            }
            pii
        }

        pub(in crate::mcp) fn active_break_glass_for(
            &self,
            connection_id: Uuid,
        ) -> Option<BreakGlassGrant> {
            let now = Utc::now();
            match &self.break_glass_dir {
                Some(dir) => {
                    crate::mcp::break_glass::active_break_glass_in(dir, connection_id, now)
                }
                None => crate::mcp::break_glass::active_break_glass(connection_id, now),
            }
        }

        fn break_glass_audit_note(
            &self,
            tool: &str,
            connection_id: Option<Uuid>,
            outcome: &AuditOutcome,
        ) -> Option<String> {
            if matches!(outcome, AuditOutcome::Refused(_))
                || matches!(tool, "propose_write" | "open_in_app" | "simulate_write")
            {
                return None;
            }
            let cid = connection_id?;
            let store = self.store.load().ok()?;
            let profile = store.profile(cid)?;
            if !store.production_guard(profile).is_production {
                return None;
            }
            let policy = self.policy.load();
            if policy.allows_full_production_access(cid) {
                return Some("[production: full access]".into());
            }
            if !policy.allow_break_glass {
                return None;
            }
            let grant = self.active_break_glass_for(cid)?;
            Some(format!("[break-glass: {}]", grant.reason))
        }

        pub(in crate::mcp) fn table_rules(
            &self,
            policy: &McpPolicy,
            profile: &ConnectionProfile,
        ) -> TableRules {
            TableRules {
                policy: self.effective_table_policy(policy, profile.id.0),
                place: Place::of(profile.database_type, profile.database.as_deref()),
            }
        }

        /// Refuse a table that a tool was given by name, if the lists deny it.
        pub(in crate::mcp) async fn check_table_allowed(
            &self,
            tp: &TableRules,
            profile: &ConnectionProfile,
            table: &str,
        ) -> Result<(), String> {
            if profile.database_type.is_kql() {
                return Box::pin(self.check_kusto_table(tp, profile, table)).await;
            }
            self.lists.check_table(tp, profile, table).await
        }

        /// Refuse a statement that names a table the lists deny, or may do so.
        pub(in crate::mcp) async fn check_sql_tables_allowed(
            &self,
            tp: &TableRules,
            profile: &ConnectionProfile,
            sql: &str,
        ) -> Result<(), String> {
            if profile.database_type.is_kql() {
                // The tables of KQL are found with the server's own catalog.
                let session = Session {
                    tables: tp.clone(),
                    ..self.session_for(profile, false)
                };
                return Box::pin(self.check_kusto_rules(&session, sql)).await;
            }
            self.lists.check_sql(tp, profile, sql).await
        }

        fn sync_rate_limiter(&self, policy: &McpPolicy) {
            let new = (
                policy.max_queries_per_minute,
                policy.max_writes_per_minute,
                policy.max_ddl_per_minute,
            );
            let mut state = self.rate_limits.lock().unwrap();
            if state.limits != new {
                state.limits = new;
                state.limiter = RateLimiter::from_policy(policy);
            }
        }

        pub(in crate::mcp) fn check_rate_limit(&self, class: RateClass) -> Result<(), String> {
            self.check_rate_limit_n(class, 1)
        }

        fn check_rate_limit_n(&self, class: RateClass, n: u32) -> Result<(), String> {
            if let Some(gate) = self.agent() {
                gate.take(class, n)?;
            }
            let policy = self.policy.load();
            // Its limits are not known then, and waiting does not help.
            policy.readable()?;
            self.sync_rate_limiter(&policy);
            let now = Instant::now();
            let limiter = self.rate_limits.lock().unwrap();
            if let Err(wait) = limiter.limiter.check_n(class, n, now) {
                return Err(crate::mcp::rate_limit::format_rate_limited(wait, class));
            }
            Ok(())
        }

        fn audit_connection(&self, connection: Option<&str>) -> (Option<Uuid>, Option<String>) {
            let Some(name) = connection else {
                return (None, None);
            };
            let Ok(store) = self.store.load() else {
                return (None, None);
            };
            let Ok(profile) = resolve_connection(&store, name) else {
                return (None, None);
            };
            (Some(profile.id.0), Some(profile.name.clone()))
        }

        fn sql_hash(sql: &str) -> String {
            let mut hasher = DefaultHasher::new();
            sql.hash(&mut hasher);
            format!("{:016x}", hasher.finish())
        }

        /// The engine decides what in a text is a value.
        fn audit_engine(&self, connection: Option<Uuid>) -> Option<DatabaseType> {
            let store = self.store.load().ok()?;
            let id = connection?;
            let profile = store.profiles.iter().find(|p| p.id.0 == id)?;
            Some(profile.database_type)
        }

        /// `sql` without its values; nothing of a text that cannot be read
        /// with certainty.
        fn sql_redacted(sql: &str, engine: DatabaseType) -> Option<String> {
            let redacted = sqlly_core::strip_statement_values(sql, engine)?;
            Some(redacted.chars().take(2_000).collect())
        }

        #[allow(clippy::too_many_arguments)]
        fn emit_audit(
            &self,
            tool: &str,
            connection_id: Option<Uuid>,
            connection_name: Option<String>,
            database: Option<&str>,
            sql: Option<&str>,
            duration_ms: u64,
            rows: Option<usize>,
            outcome: AuditOutcome,
            proposal_id: Option<Uuid>,
            approval: Option<AuditApproval>,
        ) -> Result<(), String> {
            let note = self.break_glass_audit_note(tool, connection_id, &outcome);
            let with_engine = sql.and_then(|sql| Some((sql, self.audit_engine(connection_id)?)));
            let record = AuditRecord {
                ts: Utc::now(),
                tool: tool.into(),
                connection_id,
                connection_name,
                database: database.map(str::to_string),
                sql_hash: sql.map(Self::sql_hash),
                sql_redacted: with_engine.and_then(|(sql, engine)| Self::sql_redacted(sql, engine)),
                duration_ms: Some(duration_ms),
                rows,
                outcome,
                proposal_id,
                approval,
                note,
                agent: self.agent().map(|gate| AuditAgent {
                    key: gate.key_id(),
                    name: gate.label().to_string(),
                }),
            };
            let mut log = self.log.lock().unwrap();
            if log.len() < MAX_SESSION_LOG {
                log.push(record.clone());
            }
            drop(log);
            if self.agent.is_some() {
                return self.audit.record_agent(record, with_engine).map_err(|error| {
                    format!("refused: the activity log could not be written, so nothing was returned: {error}")
                });
            }
            self.audit.record(record);
            Ok(())
        }

        fn is_refusal_message(message: &str) -> bool {
            message.starts_with("refused:") || message.starts_with("rate_limited:")
        }

        pub(in crate::mcp) async fn audited<T>(
            &self,
            tool: &str,
            connection: Option<&str>,
            database: Option<&str>,
            sql: Option<&str>,
            work: impl std::future::Future<Output = Result<(T, Option<usize>), String>>,
        ) -> Result<T, String> {
            let start = Instant::now();
            let (connection_id, connection_name) = self.audit_connection(connection);
            let result = match self.admit(tool) {
                Ok(()) => work.await,
                Err(why) => Err(why),
            };
            let result = result.and_then(|value| self.still_open().map(|()| value));
            let duration_ms = start.elapsed().as_millis() as u64;
            match result {
                Ok((value, rows)) => {
                    self.emit_audit(
                        tool,
                        connection_id,
                        connection_name,
                        database,
                        sql,
                        duration_ms,
                        rows,
                        AuditOutcome::Ok,
                        None,
                        None,
                    )?;
                    Ok(value)
                }
                Err(message) => {
                    let outcome = if Self::is_refusal_message(&message) {
                        AuditOutcome::Refused(message.clone())
                    } else {
                        AuditOutcome::Error(message.clone())
                    };
                    self.emit_audit(
                        tool,
                        connection_id,
                        connection_name,
                        database,
                        sql,
                        duration_ms,
                        None,
                        outcome,
                        None,
                        None,
                    )?;
                    Err(message)
                }
            }
        }

        pub(in crate::mcp) fn audited_sync<T>(
            &self,
            tool: &str,
            connection: Option<&str>,
            database: Option<&str>,
            sql: Option<&str>,
            work: impl FnOnce() -> Result<(T, Option<usize>), String>,
        ) -> Result<T, String> {
            let start = Instant::now();
            let (connection_id, connection_name) = self.audit_connection(connection);
            let result = self
                .admit(tool)
                .and_then(|()| work())
                .and_then(|value| self.still_open().map(|()| value));
            let duration_ms = start.elapsed().as_millis() as u64;
            match result {
                Ok((value, rows)) => {
                    self.emit_audit(
                        tool,
                        connection_id,
                        connection_name,
                        database,
                        sql,
                        duration_ms,
                        rows,
                        AuditOutcome::Ok,
                        None,
                        None,
                    )?;
                    Ok(value)
                }
                Err(message) => {
                    let outcome = if Self::is_refusal_message(&message) {
                        AuditOutcome::Refused(message.clone())
                    } else {
                        AuditOutcome::Error(message.clone())
                    };
                    self.emit_audit(
                        tool,
                        connection_id,
                        connection_name,
                        database,
                        sql,
                        duration_ms,
                        None,
                        outcome,
                        None,
                        None,
                    )?;
                    Err(message)
                }
            }
        }

        pub(in crate::mcp) fn policy(&self) -> McpPolicy {
            self.policy.load()
        }

        fn visible(&self, policy: &McpPolicy, profile: &ConnectionProfile) -> bool {
            policy.allows_connection(profile.id.0)
                && self.workspace().allows_connection_name(&profile.name)
        }

        /// The connections an agent may know about.
        pub(in crate::mcp) fn visible_connections<'a>(
            &self,
            store: &'a StoreView,
        ) -> Vec<&'a ConnectionProfile> {
            let policy = self.policy.load();
            store
                .profiles
                .iter()
                .filter(|profile| self.visible(&policy, profile))
                .collect()
        }

        pub(in crate::mcp) fn access(
            &self,
            store: &StoreView,
            policy: &McpPolicy,
            profile: &ConnectionProfile,
        ) -> Access {
            let rules = store.effective_rules(profile);
            let id = profile.id.0;
            let closed = rules.production && !policy.allows_full_production_access(id);
            if closed && !(policy.allow_break_glass && self.active_break_glass_for(id).is_some()) {
                Access::NeedsBreakGlass
            } else if rules.touch_id_to_connect {
                Access::AppOnly
            } else if crate::mcp::broker::needs_app(profile) {
                Access::ThroughRunningApp
            } else if closed {
                Access::BreakGlass
            } else {
                Access::Open
            }
        }

        fn summarize(
            &self,
            store: &StoreView,
            policy: &McpPolicy,
            profile: &ConnectionProfile,
        ) -> ConnectionSummary {
            let rules = store.effective_rules(profile);
            let id = profile.id.0;
            let group = |name: &Option<String>| name.clone().filter(|name| !name.trim().is_empty());
            ConnectionSummary {
                id,
                name: profile.name.clone(),
                engine: format!("{:?}", profile.database_type),
                server: profile.server.clone(),
                database: profile.database.clone(),
                environment: format!("{:?}", profile.environment),
                production: rules.production,
                read_only: !policy.allows_writes_on(id)
                    || rules.reads_only()
                    || (rules.production && !policy.allows_full_production_access(id))
                    || self.workspace().config.read_only == Some(true),
                client: group(&profile.client),
                project: group(&profile.project),
                access: self.access(store, policy, profile),
            }
        }

        pub async fn list_connections(&self) -> Result<Vec<ConnectionSummary>, String> {
            self.find_connections(&Default::default()).await
        }

        pub async fn find_connections(
            &self,
            filter: &crate::mcp::ConnectionFilter,
        ) -> Result<Vec<ConnectionSummary>, String> {
            self.audited("list_connections", None, None, None, async {
                self.check_rate_limit(RateClass::Query)?;
                let store = self.store.load()?;
                let policy = self.policy.load();
                // It can lock connections, too.
                policy.readable()?;
                let out = self
                    .visible_connections(&store)
                    .into_iter()
                    .filter(|profile| filter.matches(profile))
                    .map(|profile| self.summarize(&store, &policy, profile))
                    .collect();
                Ok((out, None))
            })
            .await
        }

        pub async fn list_connections_structured(
            &self,
            filter: &crate::mcp::ConnectionFilter,
        ) -> Result<ToolOutput, String> {
            let list = self.find_connections(filter).await?;
            let text = if list.is_empty() {
                "(no connections)".into()
            } else {
                list.iter()
                    .map(|c| {
                        let mut line = format!(
                            "{} ({}, {}, env={}, read_only={}, access={}",
                            c.name,
                            c.engine,
                            c.server,
                            c.environment,
                            c.read_only,
                            c.access.as_str()
                        );
                        for (key, value) in [("client", &c.client), ("project", &c.project)] {
                            if let Some(value) = value {
                                line.push_str(&format!(", {key}={value}"));
                            }
                        }
                        line.push(')');
                        line
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            let structured = json!({
                "count": list.len(),
                "connections": list,
            });
            Ok(ToolOutput { text, structured })
        }

        pub async fn list_databases(&self, connection: &str) -> Result<String, String> {
            self.audited("list_databases", Some(connection), None, None, async {
                self.check_rate_limit(RateClass::Query)?;
                let profile = self.resolve_runtime_profile_without_database(connection)?;
                let mut names = self.lists.database_names(&profile).await?;
                // The lists see the whole server, a key only its own part.
                if let Some(gate) = self.agent() {
                    names.retain(|name| gate.open(&profile, Some(name)).is_ok());
                }
                if names.is_empty() {
                    Ok(("(no databases)".into(), Some(0)))
                } else {
                    let count = names.len();
                    Ok((names.join("\n"), Some(count)))
                }
            })
            .await
        }

        pub async fn list_schemas(
            &self,
            connection: &str,
            database: Option<&str>,
        ) -> Result<String, String> {
            self.audited("list_schemas", Some(connection), database, None, async {
                self.check_rate_limit(RateClass::Query)?;
                let policy = self.policy.load();
                let (profile, db, _) =
                    self.resolve_runtime_profile_ex(connection, database, Purpose::Read)?;
                let tp = self.table_rules(&policy, &profile);
                let schemas: Vec<String> = self
                    .services
                    .metadata
                    .list_schemas(&profile, &db)
                    .await
                    .map_err(|error| error.to_string())?
                    .into_iter()
                    .filter(|s| tp.allows_schema(s))
                    .collect();
                if schemas.is_empty() {
                    Ok(("(no schemas)".into(), Some(0)))
                } else {
                    let count = schemas.len();
                    Ok((schemas.join("\n"), Some(count)))
                }
            })
            .await
        }

        pub async fn list_relationships(
            &self,
            connection: &str,
            database: Option<&str>,
            table: Option<&str>,
        ) -> Result<String, String> {
            self.audited(
                "list_relationships",
                Some(connection),
                database,
                None,
                async {
                    self.check_rate_limit(RateClass::Query)?;
                    let policy = self.policy.load();
                    let (profile, db, _) =
                        self.resolve_runtime_profile_ex(connection, database, Purpose::Read)?;
                    let tp = self.table_rules(&policy, &profile);
                    if let Some(t) = table.map(str::trim).filter(|t| !t.is_empty()) {
                        self.check_table_allowed(&tp, &profile, t).await?;
                    }
                    let text = self.format_relationships(&profile, &db, table, &tp).await?;
                    Ok((text, None))
                },
            )
            .await
        }

        async fn format_relationships(
            &self,
            profile: &ConnectionProfile,
            db: &str,
            table: Option<&str>,
            tp: &TableRules,
        ) -> Result<String, String> {
            let fks = match self.services.metadata.list_foreign_keys(profile, db).await {
                Ok(fks) => fks,
                Err(sqlly_core::StudioError::NotImplemented(_)) => {
                    return Ok("relationships are not available on this engine".into());
                }
                Err(error) => return Err(error.to_string()),
            };
            let filter = table.map(str::trim).filter(|t| !t.is_empty());
            let mut lines: Vec<String> = fks
                .into_iter()
                .filter(|fk| {
                    tp.allows_table(
                        (!fk.from_schema.is_empty()).then_some(fk.from_schema.as_str()),
                        &fk.from_table,
                    ) && tp.allows_table(
                        (!fk.to_schema.is_empty()).then_some(fk.to_schema.as_str()),
                        &fk.to_table,
                    )
                })
                .filter(|fk| match filter {
                    None => true,
                    Some(target) => {
                        let target_lower = target.to_ascii_lowercase();
                        let matches_side = |schema: &str, name: &str| {
                            if target_lower.contains('.') {
                                format!("{schema}.{name}").to_ascii_lowercase() == target_lower
                            } else {
                                name.to_ascii_lowercase() == target_lower
                            }
                        };
                        matches_side(&fk.from_schema, &fk.from_table)
                            || matches_side(&fk.to_schema, &fk.to_table)
                    }
                })
                .map(|fk| {
                    format!(
                        "{}.{}({}) -> {}.{}({}) [{}]",
                        fk.from_schema,
                        fk.from_table,
                        fk.from_column,
                        fk.to_schema,
                        fk.to_table,
                        fk.to_column,
                        fk.constraint_name
                    )
                })
                .collect();
            if lines.is_empty() {
                return Ok("(no foreign key relationships)".into());
            }
            const MAX_LINES: usize = 500;
            if lines.len() > MAX_LINES {
                let remaining = lines.len() - MAX_LINES;
                lines.truncate(MAX_LINES);
                lines.push(format!("… {remaining} more"));
            }
            Ok(lines.join("\n"))
        }

        pub async fn get_sample_rows(
            &self,
            connection: &str,
            database: Option<&str>,
            table: &str,
            limit: Option<usize>,
        ) -> Result<Windowed, String> {
            let (windowed, _) = self
                .get_sample_rows_inner(connection, database, table, limit)
                .await?;
            Ok(windowed)
        }

        pub async fn get_sample_rows_structured(
            &self,
            connection: &str,
            database: Option<&str>,
            table: &str,
            limit: Option<usize>,
        ) -> Result<ToolOutput, String> {
            let (windowed, structured) = self
                .get_sample_rows_inner(connection, database, table, limit)
                .await?;
            Ok(ToolOutput {
                text: windowed.text,
                structured,
            })
        }

        async fn get_sample_rows_inner(
            &self,
            connection: &str,
            database: Option<&str>,
            table: &str,
            limit: Option<usize>,
        ) -> Result<(Windowed, serde_json::Value), String> {
            self.audited("get_sample_rows", Some(connection), database, None, async {
                self.check_rate_limit(RateClass::Query)?;
                let policy = self.policy.load();
                let row_limit = limit.unwrap_or(20).clamp(1, policy.max_rows.clamp(1, 20));
                let (profile, _, bg) =
                    self.resolve_runtime_profile_ex(connection, database, Purpose::Read)?;
                if profile.database_type.is_command_engine() {
                    return Err(
                        "refused: get_sample_rows is only supported on SQL connections".into(),
                    );
                }
                let tp = self.readable_tables(&profile).await?;
                self.check_table_allowed(&tp, &profile, table).await?;
                let sql = build_sample_rows_sql(profile.database_type, table, row_limit)?;
                if profile.database_type.is_kql() || profile.database_type.is_dax() {
                    self.check_sql_tables_allowed(&tp, &profile, &sql).await?;
                }
                let (columns, mut rows, more) = self
                    .collect_readonly_rows(&profile, &sql, row_limit)
                    .await?;
                let pii_policy = self.effective_pii_policy(&policy, bg.is_some());
                let mask_summary = crate::mcp::pii::mask_rows(&columns, &mut rows, &pii_policy);
                let mut windowed = render_table(
                    &columns,
                    &rows,
                    more,
                    WindowSpec {
                        max_rows: row_limit,
                        cell_char_limit: policy.cell_char_limit.min(MAX_CELL_CHARS_HARD_CAP),
                    },
                );
                if let Some(note) = format_pii_note(&mask_summary) {
                    windowed.text.push_str("\n\n");
                    windowed.text.push_str(&note);
                }
                let structured = json!({
                    "table": table,
                    "columns": columns,
                    "rows": rows,
                    "rows_shown": windowed.rows_shown,
                    "truncated_rows": windowed.truncated_rows,
                    "truncated_cells": windowed.truncated_cells,
                    "masked_columns": mask_summary.masked_columns,
                    "masked_cells": mask_summary.masked_cells,
                });
                let rows_shown = windowed.rows_shown;
                Ok(((windowed, structured), Some(rows_shown)))
            })
            .await
        }

        pub async fn explain_query(
            &self,
            connection: &str,
            database: Option<&str>,
            sql: &str,
            raw: bool,
        ) -> Result<String, String> {
            self.audited(
                "explain_query",
                Some(connection),
                database,
                Some(sql),
                async {
                    self.check_rate_limit(RateClass::Query)?;
                    let policy = self.policy.load();
                    let (profile, _, _) =
                        self.resolve_runtime_profile_ex(connection, database, Purpose::Read)?;
                    if profile.database_type.is_command_engine() {
                        return Err("refused: explain_query is not supported on this engine".into());
                    }
                    if profile.database_type.is_kql() {
                        return Err("refused: use kusto_explain on a Kusto connection".into());
                    }
                    let tp = self.table_rules(&policy, &profile);
                    self.check_sql_tables_allowed(&tp, &profile, sql).await?;
                    let classification = classify_select_only_for(profile.database_type, sql);
                    if !classification.select_only {
                        let reason = classification
                            .reason
                            .unwrap_or_else(|| "not a SELECT".into());
                        return Err(format!("refused: {reason}"));
                    }
                    check_one_statement_to_explain(profile.database_type, sql)?;
                    let Some(dialect) = plan_dialect_for(profile.database_type) else {
                        return Err(
                            "refused: execution plans are not supported on this engine".into()
                        );
                    };
                    let capture_sql = sqlly_intel::plans::estimated_capture_sql(dialect, sql);
                    let doc = self
                        .collect_explain_document(&profile, sql, &capture_sql, dialect)
                        .await?;
                    let session = self.session_for(&profile, false);
                    let shown = Box::pin(self.plan_for_agent(&session, sql, dialect, doc)).await;
                    let text = match shown {
                        PlanForAgent::Whole { doc, plans } if raw || plans.is_empty() => doc,
                        PlanForAgent::Whole { plans, .. } => format_parsed_plans(&plans),
                        PlanForAgent::Masked(plans) if raw => {
                            format!("{RAW_PLAN_LEFT_OUT}\n\n{}", format_parsed_plans(&plans))
                        }
                        PlanForAgent::Masked(plans) => format_parsed_plans(&plans),
                        PlanForAgent::LeftOut => PLAN_LEFT_OUT.to_string(),
                    };
                    Ok((cap_chars(&text, 32_000), None))
                },
            )
            .await
        }

        pub async fn search_across_tables(
            &self,
            connection: &str,
            database: Option<&str>,
            value: &str,
            mode: Option<&str>,
            max_tables: Option<usize>,
            max_hits: Option<usize>,
        ) -> Result<String, String> {
            let out = self
                .search_across_tables_with_control(
                    connection,
                    database,
                    value,
                    mode,
                    max_tables,
                    max_hits,
                    &McpExecControl::default(),
                )
                .await?;
            Ok(out.text)
        }

        pub async fn search_across_tables_structured(
            &self,
            connection: &str,
            database: Option<&str>,
            value: &str,
            mode: Option<&str>,
            max_tables: Option<usize>,
            max_hits: Option<usize>,
        ) -> Result<ToolOutput, String> {
            self.search_across_tables_with_control(
                connection,
                database,
                value,
                mode,
                max_tables,
                max_hits,
                &McpExecControl::default(),
            )
            .await
        }

        #[allow(clippy::too_many_arguments)]
        pub async fn search_across_tables_with_control(
            &self,
            connection: &str,
            database: Option<&str>,
            value: &str,
            mode: Option<&str>,
            max_tables: Option<usize>,
            max_hits: Option<usize>,
            control: &McpExecControl,
        ) -> Result<ToolOutput, String> {
            self.audited(
                "search_across_tables",
                Some(connection),
                database,
                None,
                async {
                    if control.is_cancelled() {
                        return Err("Request cancelled by client.".into());
                    }
                    self.check_rate_limit_n(RateClass::Query, 5)?;
                    let needle = value.trim();
                    if needle.is_empty() {
                        return Err("refused: value must not be empty".into());
                    }
                    let match_mode = match mode.map(|m| m.trim().to_ascii_lowercase()).as_deref() {
                        None | Some("contains") => crate::database_search::MatchMode::Contains,
                        Some("exact") => crate::database_search::MatchMode::Exact,
                        Some(other) => {
                            return Err(format!(
                                "refused: unknown match mode `{other}` (expected exact or contains)"
                            ));
                        }
                    };
                    let policy = self.policy.load();
                    let (mut profile, db, bg) =
                        self.resolve_runtime_profile_ex(connection, database, Purpose::Read)?;
                    if profile.database_type.is_command_engine() {
                        return Err(
                            "refused: search_across_tables is only supported on SQL connections"
                                .into(),
                        );
                    }
                    if profile.database_type == DatabaseType::Kusto {
                        return Err("refused: search_across_tables writes SQL; on Azure Data Explorer (Kusto) use kusto_query, with `where * has \"text\"` on one table at a time".into());
                    }
                    refuse_on_a_model("search_across_tables", &profile)?;
                    let tp = self.readable_tables(&profile).await?;
                    let pii_policy = self.effective_pii_policy(&policy, bg.is_some());
                    if self.rules.tenant_scope(&profile.server, &db).fail_closed {
                        return Err(
                            "refused: this database requires a tenant filter, which a search across tables cannot apply; use run_readonly_query"
                                .into(),
                        );
                    }
                    let masking = self.rules.masking();
                    profile.enforce_read_only = true;
                    let max_tables_cap = max_tables.unwrap_or(50).clamp(1, 50);
                    let max_hits_cap = max_hits.unwrap_or(100).clamp(1, 100);
                    let options = crate::database_search::SearchOptions {
                        value: needle.to_string(),
                        kind: crate::database_search::SearchKind::Text,
                        match_mode,
                        case_insensitive: true,
                        max_tables: max_tables_cap,
                        rows_per_table: max_hits_cap.min(25),
                        schema_filter: None,
                    };
                    let cancel = crate::script_runner::run::ScriptCancel::new();
                    let cancel_for_timeout = cancel.clone();
                    let cancel_for_ctrl = cancel.clone();
                    let (progress_tx, mut progress_rx) =
                        tokio::sync::mpsc::channel::<crate::database_search::SearchProgress>(32);

                    let ctrl_clone = control.clone();
                    let progress_task = tokio::spawn(async move {
                        while let Some(p) = progress_rx.recv().await {
                            let msg = match p.current_table {
                                Some(ref t) => format!(
                                    "Searching {t} ({}/{} tables, {} hits)",
                                    p.tables_done, p.tables_total, p.hits
                                ),
                                None => format!(
                                    "Searched {}/{} tables ({} hits)",
                                    p.tables_done, p.tables_total, p.hits
                                ),
                            };
                            ctrl_clone.report(
                                p.tables_done as u64,
                                Some(p.tables_total as u64),
                                msg,
                            );
                        }
                    });

                    let may_read = |schema: Option<&str>, table: &str| tp.allows_table(schema, table);
                    let may_search = |column: &crate::metadata::BulkColumnRow| {
                        !crate::mcp::rules::column_in_schema_is_masked(
                            &masking,
                            &profile,
                            &column.schema,
                            &column.object,
                            &column.column,
                        )
                    };
                    let scope = crate::database_search::SearchScope {
                        may_read: &may_read,
                        may_search: &may_search,
                    };
                    let search_future = crate::database_search::run_search_in(
                        &self.services,
                        &profile,
                        &db,
                        &options,
                        &scope,
                        progress_tx,
                        cancel,
                    );
                    let summary = tokio::select! {
                        biased;
                        _ = control.cancel.cancelled() => {
                            cancel_for_ctrl.cancel();
                            progress_task.abort();
                            return Err("Request cancelled by client.".into());
                        }
                        res = tokio::time::timeout(std::time::Duration::from_secs(30), search_future) => {
                            let _ = progress_task.await;
                            match res {
                                Ok(Ok(summary)) => summary,
                                // Which table it was about is not known.
                                Ok(Err(error)) => {
                                    let error = error.to_string();
                                    return Err(self.error_for_agent(&profile, "SELECT *", error));
                                }
                                Err(_) => {
                                    cancel_for_timeout.cancel();
                                    let text = "0 hits (search timed out after 30s)".to_string();
                                    let structured = json!({
                                        "value": needle,
                                        "timed_out": true,
                                        "tables_searched": 0,
                                        "total_hits": 0,
                                        "hits": [],
                                    });
                                    return Ok((ToolOutput { text, structured }, Some(0)));
                                }
                            }
                        }
                    };
                    let mut lines = Vec::new();
                    let mut hits_json = Vec::new();
                    let allowed_hits: Vec<_> = summary
                        .hits
                        .into_iter()
                        .filter(|hit| tp.allows_table(Some(&hit.schema), &hit.table))
                        .collect();
                    let total_hits = allowed_hits.len();
                    let mut masked_cells = 0usize;
                    let mut masked_cols: Vec<String> = Vec::new();
                    for hit in allowed_hits.into_iter().take(max_hits_cap) {
                        let col_idx = hit
                            .columns
                            .iter()
                            .position(|c| c.name.eq_ignore_ascii_case(&hit.column));
                        let raw_preview = col_idx
                            .and_then(|idx| hit.row.get(idx))
                            .map(cell_to_string)
                            .unwrap_or_default();
                        let (masked_preview, was_masked) = crate::mcp::pii::mask_value(
                            &raw_preview,
                            Some(&hit.column),
                            &pii_policy,
                        );
                        if was_masked {
                            masked_cells += 1;
                            if !masked_cols.iter().any(|c| c == &hit.column) {
                                masked_cols.push(hit.column.clone());
                            }
                        }
                        let preview = cap_chars(
                            &masked_preview.replace("\r\n", " ").replace(['\r', '\n'], " "),
                            120,
                        );
                        lines.push(format!(
                            "{}.{}.{}: {}",
                            hit.schema, hit.table, hit.column, preview
                        ));
                        hits_json.push(json!({
                            "schema": hit.schema,
                            "table": hit.table,
                            "column": hit.column,
                            "preview": preview,
                        }));
                    }
                    let count = lines.len();
                    let truncated = total_hits > max_hits_cap || summary.truncated_tables;
                    let errors: Vec<(String, String)> = summary
                        .errors
                        .into_iter()
                        .map(|failed| {
                            let told = self.error_for_agent(&profile, &failed.sql, failed.message);
                            (failed.table, told)
                        })
                        .collect();
                    let structured = json!({
                        "value": needle,
                        "tables_searched": summary.tables_searched,
                        "total_hits": total_hits,
                        "truncated": truncated,
                        "hits": hits_json,
                        "errors": errors.iter().map(|(t, e)| json!({"table": t, "error": e})).collect::<Vec<_>>(),
                        "masked_columns": masked_cols,
                        "masked_cells": masked_cells,
                    });
                    if lines.is_empty() {
                        let err_note = if errors.is_empty() {
                            String::new()
                        } else {
                            let first = &errors[0];
                            format!(
                                " ({} table errors; first: {}: {})",
                                errors.len(),
                                first.0,
                                first.1
                            )
                        };
                        let text =
                            format!("0 hits across {} tables{err_note}", summary.tables_searched);
                        return Ok((ToolOutput { text, structured }, Some(0)));
                    }
                    if truncated {
                        lines.push(format!(
                            "… truncated at {count} hits (scanned {} tables)",
                            summary.tables_searched
                        ));
                    }
                    let mut text = lines.join("\n");
                    let mask_summary = MaskSummary {
                        masked_columns: masked_cols,
                        masked_cells,
                    };
                    if let Some(note) = format_pii_note(&mask_summary) {
                        text.push_str("\n\n");
                        text.push_str(&note);
                    }
                    Ok((ToolOutput { text, structured }, Some(count)))
                },
            )
            .await
        }

        /// List the connections an agent can use without break-glass for
        /// `resources/list` without emitting a tool audit record.
        pub fn list_resource_connections(&self) -> Result<Vec<ConnectionSummary>, String> {
            let store = self.store.load()?;
            let policy = self.policy.load();
            let mut out = Vec::new();
            for profile in self.visible_connections(&store) {
                if store.production_guard(profile).is_production
                    && !policy.allows_full_production_access(profile.id.0)
                {
                    continue;
                }
                out.push(self.summarize(&store, &policy, profile));
            }
            Ok(out)
        }

        pub async fn read_resource_schema(&self, connection: &str) -> Result<String, String> {
            self.audited("resource:schema", Some(connection), None, None, async {
                self.check_rate_limit(RateClass::Query)?;
                let (profile, db, _) =
                    self.resolve_runtime_profile_ex(connection, None, Purpose::Read)?;
                let tp = self.readable_tables(&profile).await?;
                let text = self
                    .build_schema_context(&profile, &db, None, 2_000, &tp)
                    .await?;
                Ok((text, None))
            })
            .await
        }

        pub async fn read_resource_table(
            &self,
            connection: &str,
            table: &str,
        ) -> Result<String, String> {
            self.audited("resource:table", Some(connection), None, None, async {
                self.check_rate_limit(RateClass::Query)?;
                let (profile, db, _) =
                    self.resolve_runtime_profile_ex(connection, None, Purpose::Read)?;
                let tp = self.readable_tables(&profile).await?;
                self.check_table_allowed(&tp, &profile, table).await?;
                let host = self.tool_host(profile.clone());
                let columns = host.get_columns(table).await?;
                let relationships = self
                    .format_relationships(&profile, &db, Some(table), &tp)
                    .await
                    .unwrap_or_else(|_| "(relationships unavailable)".into());
                Ok((
                    format!("{columns}\n\nRelationships:\n{relationships}"),
                    None,
                ))
            })
            .await
        }

        pub async fn read_resource_profile(
            &self,
            connection: &str,
            table: &str,
        ) -> Result<String, String> {
            self.audited("resource:profile", Some(connection), None, None, async {
                self.check_rate_limit_n(RateClass::Query, 2)?;
                let policy = self.policy.load();
                let (profile, db, bg) =
                    self.resolve_runtime_profile_ex(connection, None, Purpose::Read)?;
                let tp = self.readable_tables(&profile).await?;
                self.check_table_allowed(&tp, &profile, table).await?;
                let pii_policy = self.effective_pii_policy(&policy, bg.is_some());
                let out = self
                    .build_table_profile_output(
                        connection,
                        &profile,
                        &db,
                        table,
                        500,
                        &pii_policy,
                        &McpExecControl::default(),
                    )
                    .await?;
                Ok((out.text, None))
            })
            .await
        }

        pub async fn read_resource_ddl(
            &self,
            connection: &str,
            object: &str,
        ) -> Result<String, String> {
            self.audited("resource:ddl", Some(connection), None, None, async {
                self.check_rate_limit(RateClass::Query)?;
                let (profile, db, _) =
                    self.resolve_runtime_profile_ex(connection, None, Purpose::Read)?;
                let tp = self.readable_tables(&profile).await?;
                self.check_table_allowed(&tp, &profile, object).await?;
                let text = self.fetch_object_ddl(&profile, &db, object, None).await?;
                Ok((text, None))
            })
            .await
        }

        pub async fn diff_schemas(
            &self,
            left_connection: &str,
            right_connection: &str,
            left_database: Option<&str>,
            right_database: Option<&str>,
            schema: Option<&str>,
        ) -> Result<String, String> {
            let out = self
                .diff_schemas_with_control(
                    left_connection,
                    right_connection,
                    left_database,
                    right_database,
                    schema,
                    &McpExecControl::default(),
                )
                .await?;
            Ok(out.text)
        }

        pub async fn diff_schemas_structured(
            &self,
            left_connection: &str,
            right_connection: &str,
            left_database: Option<&str>,
            right_database: Option<&str>,
            schema: Option<&str>,
        ) -> Result<ToolOutput, String> {
            self.diff_schemas_with_control(
                left_connection,
                right_connection,
                left_database,
                right_database,
                schema,
                &McpExecControl::default(),
            )
            .await
        }

        pub async fn diff_schemas_with_control(
            &self,
            left_connection: &str,
            right_connection: &str,
            left_database: Option<&str>,
            right_database: Option<&str>,
            schema: Option<&str>,
            control: &McpExecControl,
        ) -> Result<ToolOutput, String> {
            self.audited(
                "diff_schemas",
                Some(left_connection),
                left_database,
                None,
                async {
                    if control.is_cancelled() {
                        return Err("Request cancelled by client.".into());
                    }
                    self.check_rate_limit_n(RateClass::Query, 3)?;
                    let (left_profile, left_db, _) = self.resolve_runtime_profile_ex(
                        left_connection,
                        left_database,
                        Purpose::Read,
                    )?;
                    let (right_profile, right_db, _) = self.resolve_runtime_profile_ex(
                        right_connection,
                        right_database,
                        Purpose::Read,
                    )?;
                    let left_tp = self.readable_tables(&left_profile).await?;
                    let right_tp = self.readable_tables(&right_profile).await?;
                    let left_label = format!("{left_connection}/{left_db}");
                    let right_label = format!("{right_connection}/{right_db}");
                    control.report(0, Some(3), format!("Snapshotting {left_label}"));
                    let left_snap = self
                        .snapshot_schema_with_control(
                            &left_profile,
                            &left_db,
                            &left_label,
                            schema,
                            &left_tp,
                            control,
                        )
                        .await?;
                    if control.is_cancelled() {
                        return Err("Request cancelled by client.".into());
                    }
                    control.report(1, Some(3), format!("Snapshotting {right_label}"));
                    let right_snap = self
                        .snapshot_schema_with_control(
                            &right_profile,
                            &right_db,
                            &right_label,
                            schema,
                            &right_tp,
                            control,
                        )
                        .await?;
                    if control.is_cancelled() {
                        return Err("Request cancelled by client.".into());
                    }
                    control.report(2, Some(3), "Computing schema diff");
                    let report = crate::mcp::diff::compute_schema_diff(&left_snap, &right_snap);
                    control.report(3, Some(3), "Schema diff complete");
                    let structured = schema_diff_to_json(&report);
                    Ok((
                        ToolOutput {
                            text: report.format_markdown(),
                            structured,
                        },
                        None,
                    ))
                },
            )
            .await
        }

        #[allow(clippy::too_many_arguments)]
        pub async fn compare_table_data(
            &self,
            left_connection: &str,
            left_table: &str,
            right_connection: &str,
            right_table: &str,
            key_columns: &[String],
            left_database: Option<&str>,
            right_database: Option<&str>,
            max_rows: usize,
        ) -> Result<String, String> {
            let out = self
                .compare_table_data_with_control(
                    left_connection,
                    left_table,
                    right_connection,
                    right_table,
                    key_columns,
                    left_database,
                    right_database,
                    max_rows,
                    &McpExecControl::default(),
                )
                .await?;
            Ok(out.text)
        }

        #[allow(clippy::too_many_arguments)]
        pub async fn compare_table_data_structured(
            &self,
            left_connection: &str,
            left_table: &str,
            right_connection: &str,
            right_table: &str,
            key_columns: &[String],
            left_database: Option<&str>,
            right_database: Option<&str>,
            max_rows: usize,
        ) -> Result<ToolOutput, String> {
            self.compare_table_data_with_control(
                left_connection,
                left_table,
                right_connection,
                right_table,
                key_columns,
                left_database,
                right_database,
                max_rows,
                &McpExecControl::default(),
            )
            .await
        }

        #[allow(clippy::too_many_arguments)]
        pub async fn compare_table_data_with_control(
            &self,
            left_connection: &str,
            left_table: &str,
            right_connection: &str,
            right_table: &str,
            key_columns: &[String],
            left_database: Option<&str>,
            right_database: Option<&str>,
            max_rows: usize,
            control: &McpExecControl,
        ) -> Result<ToolOutput, String> {
            self.audited(
                "compare_table_data",
                Some(left_connection),
                left_database,
                None,
                async {
                    if control.is_cancelled() {
                        return Err("Request cancelled by client.".into());
                    }
                    if key_columns.is_empty() {
                        return Err("compare_table_data requires at least one key column".into());
                    }
                    self.check_rate_limit_n(RateClass::Query, 3)?;
                    let policy = self.policy.load();
                    let (left_profile, left_db, left_bg) = self.resolve_runtime_profile_ex(
                        left_connection,
                        left_database,
                        Purpose::Read,
                    )?;
                    let (right_profile, right_db, right_bg) = self.resolve_runtime_profile_ex(
                        right_connection,
                        right_database,
                        Purpose::Read,
                    )?;
                    refuse_on_a_model("compare_table_data", &left_profile)?;
                    refuse_on_a_model("compare_table_data", &right_profile)?;
                    let left_tp = self.readable_tables(&left_profile).await?;
                    let right_tp = self.readable_tables(&right_profile).await?;
                    self.check_table_allowed(&left_tp, &left_profile, left_table)
                        .await?;
                    self.check_table_allowed(&right_tp, &right_profile, right_table)
                        .await?;

                    let cap = max_rows.clamp(1, 1_000);
                    let left_sql = build_ordered_select_sql(
                        left_profile.database_type,
                        left_table,
                        key_columns,
                        cap,
                    );
                    let right_sql = build_ordered_select_sql(
                        right_profile.database_type,
                        right_table,
                        key_columns,
                        cap,
                    );
                    control.report(
                        0,
                        Some(3),
                        format!("Fetching rows from {left_connection}/{left_db}.{left_table}"),
                    );
                    let (lcols, mut lrows, _) = self
                        .collect_readonly_cells_with_control(&left_profile, &left_sql, cap, control)
                        .await?;
                    control.report(
                        1,
                        Some(3),
                        format!("Fetching rows from {right_connection}/{right_db}.{right_table}"),
                    );
                    let (rcols, mut rrows, _) = self
                        .collect_readonly_cells_with_control(
                            &right_profile,
                            &right_sql,
                            cap,
                            control,
                        )
                        .await?;

                    let left_pii = self.effective_pii_policy(&policy, left_bg.is_some());
                    let right_pii = self.effective_pii_policy(&policy, right_bg.is_some());
                    let left_mask = mask_cell_rows(&lcols, &mut lrows, &left_pii);
                    let right_mask = mask_cell_rows(&rcols, &mut rrows, &right_pii);
                    let mask_summary = merge_mask_summaries(left_mask, right_mask);

                    if control.is_cancelled() {
                        return Err("Request cancelled by client.".into());
                    }
                    control.report(2, Some(3), "Comparing rows");
                    let mut joiner = crate::datacompare::MergeJoiner::with_caps(
                        &lcols,
                        &rcols,
                        key_columns,
                        cap,
                        200,
                    )
                    .map_err(|e| e.message().fallback().to_string())?;
                    joiner
                        .push_left(lrows)
                        .map_err(|e| e.message().fallback().to_string())?;
                    joiner
                        .push_right(rrows)
                        .map_err(|e| e.message().fallback().to_string())?;
                    joiner.left_finished();
                    joiner.right_finished();
                    joiner.drain();
                    let diff = joiner.into_diff();
                    let scanned = diff.scanned_left + diff.scanned_right;
                    let max_cell = policy.cell_char_limit;
                    let left_label = format!("{left_connection}/{left_db}.{left_table}");
                    let right_label = format!("{right_connection}/{right_db}.{right_table}");
                    let mut text = crate::mcp::diff::format_data_diff(
                        &left_label,
                        &right_label,
                        &lcols,
                        key_columns,
                        &diff,
                        25,
                        max_cell,
                    );
                    if let Some(note) = format_pii_note(&mask_summary) {
                        text.push_str("\n\n");
                        text.push_str(&note);
                    }
                    control.report(3, Some(3), "Data comparison complete");
                    let structured = json!({
                        "left": left_label,
                        "right": right_label,
                        "key_columns": key_columns,
                        "scanned_left": diff.scanned_left,
                        "scanned_right": diff.scanned_right,
                        "only_in_left": diff.only_left.len(),
                        "only_in_right": diff.only_right.len(),
                        "different": diff.changed.len(),
                        "unchanged": diff.unchanged,
                        "truncated": diff.truncated.is_some(),
                        "masked_columns": mask_summary.masked_columns,
                        "masked_cells": mask_summary.masked_cells,
                    });
                    Ok((ToolOutput { text, structured }, Some(scanned)))
                },
            )
            .await
        }

        pub async fn profile_table(
            &self,
            connection: &str,
            database: Option<&str>,
            table: &str,
            sample_limit: usize,
        ) -> Result<String, String> {
            let out = self
                .profile_table_with_control(
                    connection,
                    database,
                    table,
                    sample_limit,
                    &McpExecControl::default(),
                )
                .await?;
            Ok(out.text)
        }

        pub async fn profile_table_structured(
            &self,
            connection: &str,
            database: Option<&str>,
            table: &str,
            sample_limit: usize,
        ) -> Result<ToolOutput, String> {
            self.profile_table_with_control(
                connection,
                database,
                table,
                sample_limit,
                &McpExecControl::default(),
            )
            .await
        }

        pub async fn profile_table_with_control(
            &self,
            connection: &str,
            database: Option<&str>,
            table: &str,
            sample_limit: usize,
            control: &McpExecControl,
        ) -> Result<ToolOutput, String> {
            self.audited("profile_table", Some(connection), database, None, async {
                if control.is_cancelled() {
                    return Err("Request cancelled by client.".into());
                }
                self.check_rate_limit_n(RateClass::Query, 2)?;
                let policy = self.policy.load();
                let (profile, db, bg) =
                    self.resolve_runtime_profile_ex(connection, database, Purpose::Read)?;
                let tp = self.readable_tables(&profile).await?;
                self.check_table_allowed(&tp, &profile, table).await?;
                let pii_policy = self.effective_pii_policy(&policy, bg.is_some());
                let limit = sample_limit.clamp(10, 2_000);
                let out = self
                    .build_table_profile_output(
                        connection,
                        &profile,
                        &db,
                        table,
                        limit,
                        &pii_policy,
                        control,
                    )
                    .await?;
                Ok((out, None))
            })
            .await
        }

        pub async fn compare_query_plans(
            &self,
            connection: &str,
            database: Option<&str>,
            baseline_sql: &str,
            candidate_sql: &str,
        ) -> Result<String, String> {
            let out = self
                .compare_query_plans_structured(connection, database, baseline_sql, candidate_sql)
                .await?;
            Ok(out.text)
        }

        pub async fn compare_query_plans_structured(
            &self,
            connection: &str,
            database: Option<&str>,
            baseline_sql: &str,
            candidate_sql: &str,
        ) -> Result<ToolOutput, String> {
            self.audited(
                "compare_query_plans",
                Some(connection),
                database,
                Some(baseline_sql),
                async {
                    self.check_rate_limit_n(RateClass::Query, 2)?;
                    let policy = self.policy.load();
                    let (profile, _, _) =
                        self.resolve_runtime_profile_ex(connection, database, Purpose::Read)?;
                    if profile.database_type.is_kql() {
                        return Err(
                            "refused: use kusto_explain for each query on a Kusto connection"
                                .into(),
                        );
                    }
                    let tp = self.table_rules(&policy, &profile);
                    self.check_sql_tables_allowed(&tp, &profile, baseline_sql).await?;
                    self.check_sql_tables_allowed(&tp, &profile, candidate_sql).await?;
                    sqlly_intel::query::safety::check_connection_policy_for(
                        &profile,
                        baseline_sql,
                    )
                    .map_err(|e| format!("baseline query refused: {e}"))?;
                    sqlly_intel::query::safety::check_connection_policy_for(
                        &profile,
                        candidate_sql,
                    )
                    .map_err(|e| format!("candidate query refused: {e}"))?;
                    for sql in [baseline_sql, candidate_sql] {
                        check_one_statement_to_explain(profile.database_type, sql)?;
                    }

                    let Some(dialect) = plan_dialect_for(profile.database_type) else {
                        return Err(format!(
                            "estimated query plans are not supported for {}",
                            profile.database_type.display_name()
                        ));
                    };
                    let base_cap =
                        sqlly_intel::plans::estimated_capture_sql(dialect, baseline_sql);
                    let cand_cap =
                        sqlly_intel::plans::estimated_capture_sql(dialect, candidate_sql);
                    let base_doc = self
                        .collect_explain_document(&profile, baseline_sql, &base_cap, dialect)
                        .await?;
                    let cand_doc = self
                        .collect_explain_document(&profile, candidate_sql, &cand_cap, dialect)
                        .await?;
                    let session = self.session_for(&profile, false);
                    let base =
                        Box::pin(self.plan_for_agent(&session, baseline_sql, dialect, base_doc))
                            .await;
                    let cand =
                        Box::pin(self.plan_for_agent(&session, candidate_sql, dialect, cand_doc))
                            .await;

                    match (base.plans(), cand.plans()) {
                        (Some(bp), Some(cp)) => {
                            let cmp =
                                crate::mcp::plan_advisor::compare_parsed_plans(bp, cp);
                            let mut out =
                                crate::mcp::plan_advisor::format_plan_comparison(&cmp);
                            out.push_str("\n## Baseline Plan\n");
                            out.push_str(&format_parsed_plans(bp));
                            out.push_str("\n## Candidate Plan\n");
                            out.push_str(&format_parsed_plans(cp));
                            let structured = json!({
                                "raw": false,
                                "verdict": cmp.verdict.as_str(),
                                "cost_delta_pct": cmp.cost_delta_pct,
                                "rows_delta_pct": cmp.rows_delta_pct,
                                "resolved_findings": cmp.resolved_findings,
                                "new_findings": cmp.new_findings,
                                "baseline": {
                                    "total_cost": cmp.baseline.total_cost,
                                    "estimated_rows": cmp.baseline.estimated_rows,
                                    "operator_count": cmp.baseline.operator_count,
                                    "full_scan_count": cmp.baseline.full_scan_count,
                                    "index_scan_count": cmp.baseline.index_scan_count,
                                    "findings": cmp.baseline.findings,
                                },
                                "candidate": {
                                    "total_cost": cmp.candidate.total_cost,
                                    "estimated_rows": cmp.candidate.estimated_rows,
                                    "operator_count": cmp.candidate.operator_count,
                                    "full_scan_count": cmp.candidate.full_scan_count,
                                    "index_scan_count": cmp.candidate.index_scan_count,
                                    "findings": cmp.candidate.findings,
                                },
                            });
                            Ok((
                                ToolOutput {
                                    text: out,
                                    structured,
                                },
                                None,
                            ))
                        }
                        _ => {
                            let (base_doc, cand_doc) = (base.raw(), cand.raw());
                            let text = format!(
                                "# Query Plan A/B Comparison (raw)\n\n## Baseline\n{base_doc}\n\n## Candidate\n{cand_doc}\n"
                            );
                            let structured = json!({
                                "raw": true,
                                "baseline_raw": base_doc,
                                "candidate_raw": cand_doc,
                            });
                            Ok((ToolOutput { text, structured }, None))
                        }
                    }
                },
            )
            .await
        }

        pub async fn inspect_indexes(
            &self,
            connection: &str,
            database: Option<&str>,
            table: Option<&str>,
        ) -> Result<String, String> {
            let out = self
                .inspect_indexes_structured(connection, database, table)
                .await?;
            Ok(out.text)
        }

        pub async fn inspect_indexes_structured(
            &self,
            connection: &str,
            database: Option<&str>,
            table: Option<&str>,
        ) -> Result<ToolOutput, String> {
            self.audited("inspect_indexes", Some(connection), database, None, async {
                self.check_rate_limit_n(RateClass::Query, 2)?;
                let policy = self.policy.load();
                let (profile, db, _) =
                    self.resolve_runtime_profile_ex(connection, database, Purpose::Read)?;
                let tp = self.table_rules(&policy, &profile);
                if let Some(t) = table.map(str::trim).filter(|t| !t.is_empty()) {
                    self.check_table_allowed(&tp, &profile, t).await?;
                }
                let tables_raw = self
                    .services
                    .metadata
                    .list_tables(&profile, &db, None)
                    .await
                    .map_err(|e| e.to_string())?;
                let filter_norm = table.map(|t| t.trim().to_ascii_lowercase());
                let tables: Vec<String> = tables_raw
                    .into_iter()
                    .filter(|t| tp.allows_table(t.schema.as_deref(), &t.name))
                    .map(|t| t.qualified_name())
                    .filter(|name| match &filter_norm {
                        None => true,
                        Some(f) => {
                            let nl = name.to_ascii_lowercase();
                            nl == *f || nl.ends_with(&format!(".{f}"))
                        }
                    })
                    .take(80)
                    .collect();

                let pk_rows = self
                    .services
                    .metadata
                    .list_primary_keys(&profile, &db)
                    .await
                    .unwrap_or_default();
                let pks = group_primary_keys(&pk_rows);
                let mut indexes = Vec::new();
                for tname in &tables {
                    let (sc, bare) = split_schema_object(tname);
                    let schema_arg = sc.unwrap_or("");
                    if let Ok(idx_objs) = self
                        .services
                        .metadata
                        .list_indexes(&profile, &db, schema_arg, bare)
                        .await
                    {
                        for obj in idx_objs {
                            let (cols, is_unique, is_primary) =
                                parse_index_detail(obj.detail.as_deref());
                            indexes.push(crate::mcp::plan_advisor::IndexSpec {
                                table: tname.clone(),
                                name: obj.name,
                                columns: cols,
                                is_unique,
                                is_primary,
                            });
                        }
                    }
                }

                let raw_fks = self
                    .services
                    .metadata
                    .list_foreign_keys(&profile, &db)
                    .await
                    .unwrap_or_default();
                let mut fks = Vec::new();
                for fk in raw_fks {
                    let shown = |schema: &str, table: &str| {
                        tp.allows_table((!schema.is_empty()).then_some(schema), table)
                    };
                    if !shown(&fk.from_schema, &fk.from_table)
                        || !shown(&fk.to_schema, &fk.to_table)
                    {
                        continue;
                    }
                    let from_table = if fk.from_schema.is_empty() {
                        fk.from_table.clone()
                    } else {
                        format!("{}.{}", fk.from_schema, fk.from_table)
                    };
                    if let Some(f) = &filter_norm {
                        let fl = from_table.to_ascii_lowercase();
                        if fl != *f && !fl.ends_with(&format!(".{f}")) {
                            continue;
                        }
                    }
                    let to_table = if fk.to_schema.is_empty() {
                        fk.to_table.clone()
                    } else {
                        format!("{}.{}", fk.to_schema, fk.to_table)
                    };
                    fks.push(crate::mcp::plan_advisor::FkSpec {
                        table: from_table,
                        name: fk.constraint_name,
                        columns: vec![fk.from_column],
                        ref_table: format!("{to_table}.{}", fk.to_column),
                    });
                }

                let report =
                    crate::mcp::plan_advisor::analyze_index_health(&tables, &pks, indexes, &fks);
                let total_indexes = report.total_indexes;
                let text = crate::mcp::plan_advisor::format_index_health(&report);
                let structured = json!({
                    "tables_inspected": report.tables_inspected,
                    "total_indexes": report.total_indexes,
                    "tables_without_primary_key": report.tables_without_primary_key,
                    "redundant_indexes": report.redundant_indexes.iter().map(|r| json!({
                        "table": r.table,
                        "redundant": r.redundant,
                        "covered_by": r.covered_by,
                        "reason": r.reason,
                    })).collect::<Vec<_>>(),
                    "unindexed_foreign_keys": report.unindexed_foreign_keys.iter().map(|fk| json!({
                        "table": fk.table,
                        "name": fk.name,
                        "columns": fk.columns,
                        "ref_table": fk.ref_table,
                    })).collect::<Vec<_>>(),
                    "indexes": report.indexes.iter().map(|i| json!({
                        "table": i.table,
                        "name": i.name,
                        "columns": i.columns,
                        "is_unique": i.is_unique,
                        "is_primary": i.is_primary,
                    })).collect::<Vec<_>>(),
                });
                Ok((ToolOutput { text, structured }, Some(total_indexes)))
            })
            .await
        }

        pub async fn list_code_objects(
            &self,
            connection: &str,
            database: Option<&str>,
            schema: Option<&str>,
            kind: Option<&str>,
        ) -> Result<String, String> {
            self.audited(
                "list_code_objects",
                Some(connection),
                database,
                None,
                async {
                    self.check_rate_limit(RateClass::Query)?;
                    let (profile, db, _) =
                        self.resolve_runtime_profile_ex(connection, database, Purpose::Read)?;
                    let tp = self.table_rules(&self.policy.load(), &profile);
                    let want = kind.map(|k| k.trim().to_ascii_lowercase());
                    let schema_filter = schema.map(|s| s.trim().to_ascii_lowercase());
                    let matches_schema = |sc: Option<&str>| {
                        sc.is_none_or(|own| tp.is_empty() || tp.allows_schema(own))
                            && match &schema_filter {
                                None => true,
                                Some(f) => sc.is_some_and(|s| s.eq_ignore_ascii_case(f)),
                            }
                    };

                    let mut lines = Vec::new();
                    if want.is_none() || matches!(want.as_deref(), Some("view" | "views")) {
                        if let Ok(views) =
                            self.services.metadata.list_views(&profile, &db, None).await
                        {
                            for v in views {
                                if matches_schema(v.schema.as_deref())
                                    && tp.allows_table(v.schema.as_deref(), &v.name)
                                {
                                    lines.push(format!("view | {}", v.qualified_name()));
                                }
                            }
                        }
                        if let Ok(mviews) = self
                            .services
                            .metadata
                            .list_materialized_views(&profile, &db, None)
                            .await
                        {
                            // A view shows what it is built on, so one that
                            // reads a denied table stays out.
                            let allowed = if profile.database_type.is_kql() {
                                Some(self.readable_tables(&profile).await?)
                            } else {
                                None
                            };
                            for v in mviews {
                                let readable = allowed.as_ref().unwrap_or(&tp);
                                if matches_schema(v.schema.as_deref())
                                    && readable.allows_table(v.schema.as_deref(), &v.name)
                                {
                                    lines.push(format!(
                                        "materialized_view | {}",
                                        v.qualified_name()
                                    ));
                                }
                            }
                        }
                    }
                    let want_routines = want.is_none()
                        || matches!(
                            want.as_deref(),
                            Some("routine" | "routines" | "function" | "procedure")
                        );
                    if want_routines
                        && let Ok(objs) = self
                            .services
                            .metadata
                            .list_programmable_objects(&profile, &db, None)
                            .await
                    {
                        for o in objs {
                            if !matches_schema(o.schema.as_deref()) {
                                continue;
                            }
                            let label = match o.kind {
                                sqlly_core::ObjectKind::StoredProcedure => "procedure",
                                _ => "function",
                            };
                            if want.as_deref() == Some("function") && label != "function" {
                                continue;
                            }
                            if want.as_deref() == Some("procedure") && label != "procedure" {
                                continue;
                            }
                            lines.push(format!("{label} | {}", o.qualified_name()));
                        }
                    }
                    let want_triggers =
                        want.is_none() || matches!(want.as_deref(), Some("trigger" | "triggers"));
                    if want_triggers
                        && let Ok(trigs) = self
                            .services
                            .metadata
                            .list_database_triggers(&profile, &db, None)
                            .await
                    {
                        for t in trigs {
                            if matches_schema(t.schema.as_deref()) {
                                lines.push(format!("trigger | {}", t.qualified_name()));
                            }
                        }
                    }

                    if lines.is_empty() {
                        Ok(("No views, routines, or triggers found.".into(), Some(0)))
                    } else {
                        let count = lines.len();
                        Ok((format!("kind | object\n{}", lines.join("\n")), Some(count)))
                    }
                },
            )
            .await
        }

        pub async fn get_object_ddl(
            &self,
            connection: &str,
            database: Option<&str>,
            object: &str,
            kind: Option<&str>,
        ) -> Result<String, String> {
            self.audited("get_object_ddl", Some(connection), database, None, async {
                self.check_rate_limit(RateClass::Query)?;
                let (profile, db, _) =
                    self.resolve_runtime_profile_ex(connection, database, Purpose::Read)?;
                let tp = self.readable_tables(&profile).await?;
                self.check_table_allowed(&tp, &profile, object).await?;
                let text = self.fetch_object_ddl(&profile, &db, object, kind).await?;
                Ok((text, None))
            })
            .await
        }

        pub async fn impact_analysis(
            &self,
            connection: &str,
            database: Option<&str>,
            table: &str,
            column: Option<&str>,
        ) -> Result<String, String> {
            let out = self
                .impact_analysis_structured(connection, database, table, column)
                .await?;
            Ok(out.text)
        }

        pub async fn impact_analysis_structured(
            &self,
            connection: &str,
            database: Option<&str>,
            table: &str,
            column: Option<&str>,
        ) -> Result<ToolOutput, String> {
            self.audited("impact_analysis", Some(connection), database, None, async {
                self.check_rate_limit_n(RateClass::Query, 3)?;
                let (profile, db, _) =
                    self.resolve_runtime_profile_ex(connection, database, Purpose::Read)?;
                let tp = self.readable_tables(&profile).await?;
                self.check_table_allowed(&tp, &profile, table).await?;
                let (schema_opt, bare_table) = split_schema_object(table);
                let table_norm = bare_table.to_ascii_lowercase();
                let col_norm = column.map(|c| c.trim().to_ascii_lowercase());

                let mut inbound_fks = Vec::new();
                let mut outbound_fks = Vec::new();
                if let Ok(fks) = self
                    .services
                    .metadata
                    .list_foreign_keys(&profile, &db)
                    .await
                {
                    let shown = |schema: &str, table: &str| {
                        tp.allows_table(Some(schema).filter(|own| !own.is_empty()), table)
                    };
                    for fk in fks {
                        if !shown(&fk.from_schema, &fk.from_table)
                            || !shown(&fk.to_schema, &fk.to_table)
                        {
                            continue;
                        }
                        let to_match = fk.to_table.eq_ignore_ascii_case(bare_table)
                            && col_norm
                                .as_deref()
                                .is_none_or(|c| fk.to_column.eq_ignore_ascii_case(c));
                        let from_match = fk.from_table.eq_ignore_ascii_case(bare_table)
                            && col_norm
                                .as_deref()
                                .is_none_or(|c| fk.from_column.eq_ignore_ascii_case(c));
                        let desc = format!(
                            "{}: {}.{} -> {}.{}",
                            fk.constraint_name,
                            fk.from_table,
                            fk.from_column,
                            fk.to_table,
                            fk.to_column
                        );
                        if to_match {
                            inbound_fks.push(desc.clone());
                        }
                        if from_match {
                            outbound_fks.push(desc);
                        }
                    }
                }

                let mut affected_indexes = Vec::new();
                if let Ok(idxs) = self
                    .services
                    .metadata
                    .list_indexes(&profile, &db, schema_opt.unwrap_or(""), bare_table)
                    .await
                {
                    for idx in idxs {
                        let (cols, is_unique, is_primary) =
                            parse_index_detail(idx.detail.as_deref());
                        let col_matches = col_norm
                            .as_deref()
                            .is_none_or(|c| cols.iter().any(|ic| ic.eq_ignore_ascii_case(c)));
                        if col_matches {
                            let tag = if is_primary {
                                " [PK]"
                            } else if is_unique {
                                " [UNIQUE]"
                            } else {
                                ""
                            };
                            affected_indexes.push(format!(
                                "{} ({}){tag}",
                                idx.name,
                                cols.join(", ")
                            ));
                        }
                    }
                }

                let mut code_refs = Vec::new();
                let mut candidates: Vec<(&'static str, String, String, Option<&'static str>)> =
                    Vec::new();
                if let Ok(views) = self.services.metadata.list_views(&profile, &db, None).await {
                    let shown = views
                        .into_iter()
                        .filter(|v| tp.allows_table(v.schema.as_deref(), &v.name));
                    for v in shown.take(25) {
                        candidates.push((
                            "view",
                            v.schema.clone().unwrap_or_default(),
                            v.name,
                            Some("view"),
                        ));
                    }
                }
                if let Ok(progs) = self
                    .services
                    .metadata
                    .list_programmable_objects(&profile, &db, None)
                    .await
                {
                    let shown = progs.into_iter().filter(|p| {
                        let schema = p.schema.as_deref();
                        schema.is_none_or(|own| tp.is_empty() || tp.allows_schema(own))
                    });
                    for p in shown.take(15) {
                        let k = match p.kind {
                            sqlly_core::ObjectKind::StoredProcedure => "procedure",
                            _ => "function",
                        };
                        candidates.push((k, p.schema.clone().unwrap_or_default(), p.name, Some(k)));
                    }
                }
                for (kind_label, sc, name, ddl_kind) in candidates {
                    let qname = if sc.is_empty() {
                        name.clone()
                    } else {
                        format!("{sc}.{name}")
                    };
                    if let Ok(ddl) = self.fetch_object_ddl(&profile, &db, &qname, ddl_kind).await
                        && crate::mcp::ddl_impact::identifier_mentioned(&ddl, &table_norm)
                    {
                        let matched_on = match &col_norm {
                            Some(c) => {
                                if crate::mcp::ddl_impact::identifier_mentioned(&ddl, c) {
                                    format!("{bare_table} + {c}")
                                } else {
                                    continue;
                                }
                            }
                            None => bare_table.to_string(),
                        };
                        code_refs.push(crate::mcp::ddl_impact::CodeObjectRef {
                            kind: kind_label.into(),
                            name: qname,
                            matched_on,
                        });
                    }
                }

                let report = crate::mcp::ddl_impact::build_impact_report(
                    table.to_string(),
                    column.map(str::to_string),
                    inbound_fks,
                    outbound_fks,
                    affected_indexes,
                    code_refs,
                );
                let text = crate::mcp::ddl_impact::format_impact_report(&report);
                let structured = json!({
                    "table": report.table,
                    "column": report.column,
                    "risk": report.risk.as_str(),
                    "risk_reasons": report.risk_reasons,
                    "inbound_foreign_keys": report.inbound_foreign_keys,
                    "outbound_foreign_keys": report.outbound_foreign_keys,
                    "affected_indexes": report.affected_indexes,
                    "referencing_code_objects": report.referencing_code_objects.iter().map(|c| json!({
                        "kind": c.kind,
                        "name": c.name,
                        "matched_on": c.matched_on,
                    })).collect::<Vec<_>>(),
                });
                Ok((ToolOutput { text, structured }, None))
            })
            .await
        }

        pub async fn list_tables(
            &self,
            connection: &str,
            database: Option<&str>,
            schema: Option<&str>,
        ) -> Result<String, String> {
            let out = self
                .list_tables_structured(connection, database, schema)
                .await?;
            Ok(out.text)
        }

        pub async fn list_tables_structured(
            &self,
            connection: &str,
            database: Option<&str>,
            schema: Option<&str>,
        ) -> Result<ToolOutput, String> {
            self.audited("list_tables", Some(connection), database, None, async {
                self.check_rate_limit(RateClass::Query)?;
                let (profile, db, _) =
                    self.resolve_runtime_profile_ex(connection, database, Purpose::Read)?;
                let tp = self.readable_tables(&profile).await?;
                let nodes: Vec<MetadataNode> = self
                    .services
                    .metadata
                    .list_tables(&profile, &db, schema)
                    .await
                    .map_err(|error| error.to_string())?
                    .into_iter()
                    .filter(|node| tp.allows_table(node.schema.as_deref(), &node.name))
                    .collect();
                const MAX_LIST_TABLE_LINES: usize = 200;
                let total = nodes.len();
                let truncated = total > MAX_LIST_TABLE_LINES;
                let mut lines: Vec<String> = nodes
                    .iter()
                    .take(MAX_LIST_TABLE_LINES)
                    .map(|node| match &node.schema {
                        Some(s) => format!("{s}.{}", node.name),
                        None => node.name.clone(),
                    })
                    .collect();
                if truncated {
                    let extra = total - MAX_LIST_TABLE_LINES;
                    lines.push(format!("… {extra} more; pass a schema to narrow"));
                }
                let structured = json!({
                    "connection": connection,
                    "database": db,
                    "schema": schema,
                    "total": total,
                    "truncated": truncated,
                    "tables": nodes.iter().take(MAX_LIST_TABLE_LINES).map(|n| json!({
                        "schema": n.schema,
                        "name": n.name,
                        "qualified_name": n.qualified_name(),
                    })).collect::<Vec<_>>(),
                });
                Ok((
                    ToolOutput {
                        text: lines.join("\n"),
                        structured,
                    },
                    Some(total),
                ))
            })
            .await
        }

        pub async fn describe_table(
            &self,
            connection: &str,
            database: Option<&str>,
            table: &str,
        ) -> Result<String, String> {
            let out = self
                .describe_table_structured(connection, database, table)
                .await?;
            Ok(out.text)
        }

        pub async fn describe_table_structured(
            &self,
            connection: &str,
            database: Option<&str>,
            table: &str,
        ) -> Result<ToolOutput, String> {
            self.audited("describe_table", Some(connection), database, None, async {
                self.check_rate_limit(RateClass::Query)?;
                let (profile, db, _) =
                    self.resolve_runtime_profile_ex(connection, database, Purpose::Read)?;
                let tp = self.readable_tables(&profile).await?;
                self.check_table_allowed(&tp, &profile, table).await?;
                let (schema_opt, bare) = split_schema_object(table);
                let schema = schema_opt
                    .map(str::to_string)
                    .unwrap_or_else(|| default_schema(&profile));
                let nodes = self
                    .services
                    .metadata
                    .list_columns(&profile, &db, &schema, bare)
                    .await
                    .map_err(|error| error.to_string())?;
                let text = nodes
                    .iter()
                    .map(|node| format!("{}  {}", node.name, node.detail.as_deref().unwrap_or("")))
                    .collect::<Vec<_>>()
                    .join("\n");
                let structured = json!({
                    "connection": connection,
                    "database": db,
                    "schema": schema,
                    "table": bare,
                    "columns": nodes.iter().map(|c| {
                        let (data_type, nullable) = parse_column_detail(c.detail.as_deref());
                        json!({
                            "name": c.name,
                            "detail": c.detail,
                            "data_type": data_type,
                            "nullable": nullable,
                        })
                    }).collect::<Vec<_>>(),
                });
                Ok((ToolOutput { text, structured }, Some(nodes.len())))
            })
            .await
        }

        pub async fn get_schema_context(
            &self,
            connection: &str,
            database: Option<&str>,
            schema: Option<&str>,
            budget_tokens: usize,
        ) -> Result<String, String> {
            self.audited(
                "get_schema_context",
                Some(connection),
                database,
                None,
                async {
                    self.check_rate_limit(RateClass::Query)?;
                    let (profile, db, _) =
                        self.resolve_runtime_profile_ex(connection, database, Purpose::Read)?;
                    let tp = self.readable_tables(&profile).await?;
                    let text = self
                        .build_schema_context(&profile, &db, schema, budget_tokens, &tp)
                        .await?;
                    Ok((text, None))
                },
            )
            .await
        }

        async fn build_schema_context(
            &self,
            profile: &ConnectionProfile,
            db: &str,
            schema_filter: Option<&str>,
            budget_tokens: usize,
            tp: &TableRules,
        ) -> Result<String, String> {
            let budget = budget_tokens.clamp(256, 8_000);
            let tables = self
                .services
                .metadata
                .list_tables(profile, db, schema_filter)
                .await
                .map_err(|error| error.to_string())?;
            let mut names: Vec<(String, String)> = tables
                .iter()
                .filter(|node| tp.allows_table(node.schema.as_deref(), &node.name))
                .map(|node| {
                    let schema = node
                        .schema
                        .clone()
                        .unwrap_or_else(|| default_schema(profile));
                    (schema, node.name.clone())
                })
                .collect();
            names.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
            names.truncate(200);
            let mut lines = Vec::new();
            let mut tokens = 0usize;
            let mut shown = 0usize;
            for (schema, name) in &names {
                let columns = self
                    .services
                    .metadata
                    .list_columns(profile, db, schema, name)
                    .await
                    .map_err(|error| error.to_string())?;
                let line = format_schema_line(schema, name, &columns);
                let next = tokens + estimate_tokens(&line);
                if !lines.is_empty() && next > budget {
                    break;
                }
                tokens = next;
                lines.push(line);
                shown += 1;
            }
            if shown < names.len() {
                let remaining = names.len() - shown;
                lines.push(format!(
                    "… {remaining} more tables (raise budget or pass schema)"
                ));
            }
            Ok(lines.join("\n"))
        }

        pub async fn run_readonly_query(
            &self,
            connection: &str,
            database: Option<&str>,
            sql: &str,
            limit: Option<usize>,
            cell_char_limit: Option<usize>,
        ) -> Result<Windowed, String> {
            let (windowed, _) = self
                .run_readonly_query_inner(
                    connection,
                    database,
                    sql,
                    limit,
                    cell_char_limit,
                    &McpExecControl::default(),
                )
                .await?;
            Ok(windowed)
        }

        pub async fn run_readonly_query_structured(
            &self,
            connection: &str,
            database: Option<&str>,
            sql: &str,
            limit: Option<usize>,
            cell_char_limit: Option<usize>,
        ) -> Result<ToolOutput, String> {
            self.run_readonly_query_with_control(
                connection,
                database,
                sql,
                limit,
                cell_char_limit,
                &McpExecControl::default(),
            )
            .await
        }

        pub async fn run_readonly_query_with_control(
            &self,
            connection: &str,
            database: Option<&str>,
            sql: &str,
            limit: Option<usize>,
            cell_char_limit: Option<usize>,
            control: &McpExecControl,
        ) -> Result<ToolOutput, String> {
            let (windowed, structured) = self
                .run_readonly_query_inner(
                    connection,
                    database,
                    sql,
                    limit,
                    cell_char_limit,
                    control,
                )
                .await?;
            Ok(ToolOutput {
                text: windowed.text,
                structured,
            })
        }

        async fn run_readonly_query_inner(
            &self,
            connection: &str,
            database: Option<&str>,
            sql: &str,
            limit: Option<usize>,
            cell_char_limit: Option<usize>,
            control: &McpExecControl,
        ) -> Result<(Windowed, serde_json::Value), String> {
            self.audited(
                "run_readonly_query",
                Some(connection),
                database,
                Some(sql),
                async {
                    if control.is_cancelled() {
                        return Err("Request cancelled by client.".into());
                    }
                    self.check_rate_limit(RateClass::Query)?;
                    let policy = self.policy.load();
                    let row_limit = clamp_limit(limit, policy.max_rows);
                    let cell_limit = cell_char_limit
                        .unwrap_or(policy.cell_char_limit)
                        .min(policy.cell_char_limit)
                        .min(MAX_CELL_CHARS_HARD_CAP);
                    let (profile, _, bg) =
                        self.resolve_runtime_profile_ex(connection, database, Purpose::Read)?;
                    let tp = self.table_rules(&policy, &profile);
                    check_read_only(&profile, sql)?;
                    if !profile.database_type.is_command_engine() {
                        self.check_sql_tables_allowed(&tp, &profile, sql).await?;
                    }
                    let mut notes = self.tenant_notes(&profile, sql).await?;
                    let why = crate::masking::why_all_is_masked(
                        profile.database_type,
                        &self.rules.masking(),
                        &profile.masking,
                        sql,
                    );
                    notes.extend(why.map(str::to_string));
                    let (columns, mut rows, more, warehouse_stats) = self
                        .collect_readonly_rows_with_control(&profile, sql, row_limit, control)
                        .await?;
                    let pii_policy = self.effective_pii_policy(&policy, bg.is_some());
                    let mask_summary = crate::mcp::pii::mask_rows(&columns, &mut rows, &pii_policy);
                    let mut windowed = render_table(
                        &columns,
                        &rows,
                        more,
                        WindowSpec {
                            max_rows: row_limit,
                            cell_char_limit: cell_limit,
                        },
                    );
                    windowed.warehouse_stats = warehouse_stats;
                    if let Some(note) = format_pii_note(&mask_summary) {
                        windowed.text.push_str("\n\n");
                        windowed.text.push_str(&note);
                    }
                    for note in &notes {
                        windowed.text.push_str(&format!("\nnote: {note}"));
                    }
                    let structured = json!({
                        "columns": columns,
                        "rows": rows,
                        "rows_shown": windowed.rows_shown,
                        "truncated_rows": windowed.truncated_rows,
                        "truncated_cells": windowed.truncated_cells,
                        "masked_columns": mask_summary.masked_columns,
                        "masked_cells": mask_summary.masked_cells,
                        "warehouse_stats": windowed.warehouse_stats,
                        "notes": notes,
                    });
                    let rows_shown = windowed.rows_shown;
                    Ok(((windowed, structured), Some(rows_shown)))
                },
            )
            .await
        }

        /// Estimate query scan size and cost without executing it.
        ///
        /// On BigQuery this calls the free `dryRun` API; on Snowflake it runs
        /// zero-credit `EXPLAIN USING JSON <sql>`.
        pub async fn estimate_query(
            &self,
            connection: &str,
            database: Option<&str>,
            sql: &str,
        ) -> Result<QueryEstimate, String> {
            self.audited(
                "estimate_query",
                Some(connection),
                database,
                Some(sql),
                async {
                    self.check_rate_limit(RateClass::Query)?;
                    let (profile, _, _) =
                        self.resolve_runtime_profile_ex(connection, database, Purpose::Read)?;
                    let tp = self.table_rules(&self.policy.load(), &profile);
                    self.check_sql_tables_allowed(&tp, &profile, sql).await?;
                    match profile.database_type {
                        DatabaseType::BigQuery => {
                            let client = sqlly_engines::bigquery::open_client(&profile)
                                .await
                                .map_err(|error| error.to_string())?;
                            let sql = self.agent_sql(&profile, sql).await?;
                            let dry = sqlly_engines::bigquery::dry_run(&client, &sql)
                                .await
                                .map_err(|error| error.to_string())?;
                            Ok((estimate_from_bigquery_dry_run(&dry, &profile), None))
                        }
                        DatabaseType::Snowflake => {
                            check_one_statement_to_explain(profile.database_type, sql)?;
                            let explain_sql = snowflake_explain_json_sql(sql)?;
                            let classification =
                                classify_select_only_for(DatabaseType::Snowflake, &explain_sql);
                            if !classification.select_only {
                                let reason = classification
                                    .reason
                                    .unwrap_or_else(|| "statement is not read-only".into());
                                return Err(format!("refused: {reason}"));
                            }
                            let handle = self
                                .services
                                .queries
                                .execute(&profile, &explain_sql, 64)
                                .await
                                .map_err(|error| {
                                    self.error_for_agent(&profile, sql, error.to_string())
                                })?;
                            let mut events = handle.events;
                            let mut payload: Option<String> = None;
                            loop {
                                match events.recv().await.unwrap_or(QueryEvent::Cancelled) {
                                    QueryEvent::Rows { index: 0, rows } => {
                                        if payload.is_none()
                                            && let Some(first_row) = rows.first()
                                            && let Some(first_cell) = first_row.first()
                                        {
                                            payload = Some(cell_to_string(first_cell));
                                        }
                                    }
                                    QueryEvent::Error { message } => {
                                        return Err(self.error_for_agent(&profile, sql, message));
                                    }
                                    QueryEvent::Completed { .. } => break,
                                    QueryEvent::Cancelled => {
                                        return Err(crate::query::STOPPED_EARLY.into());
                                    }
                                    _ => {}
                                }
                            }
                            let raw = payload.ok_or_else(|| {
                                "Snowflake EXPLAIN USING JSON returned no output".to_string()
                            })?;
                            Ok((parse_snowflake_explain_json(&raw)?, None))
                        }
                        other => Err(format!(
                            "estimate_query is supported on BigQuery and Snowflake connections (this connection uses {})",
                            other.display_name()
                        )),
                    }
                },
            )
            .await
        }

        pub async fn propose(
            &self,
            kind: ProposalKind,
            connection: &str,
            database: Option<&str>,
            sql: Option<&str>,
        ) -> Result<Proposal, String> {
            self.propose_with_client(kind, connection, database, sql, None)
                .await
        }

        pub async fn propose_with_client(
            &self,
            kind: ProposalKind,
            connection: &str,
            database: Option<&str>,
            sql: Option<&str>,
            client: Option<String>,
        ) -> Result<Proposal, String> {
            let tool = match kind {
                ProposalKind::Write => "propose_write",
                ProposalKind::Open => "open_in_app",
                ProposalKind::Diagram => "open_diagram",
                ProposalKind::Results => "open_result_window",
                ProposalKind::Command => "run_app_command",
            };
            // A key names itself. Without one, the name a client gives may not
            // pass for a key, or it would inherit the approvals of that key.
            let client = match self.agent() {
                Some(gate) => Some(gate.label().to_string()),
                None => client.filter(|name| !name.contains("(key …")),
            };
            let start = Instant::now();
            let (connection_id, connection_name) = self.audit_connection(Some(connection));
            let result: Result<Proposal, String> = async {
                self.admit(tool)?;
                match kind {
                ProposalKind::Write => {
                    let ws = self.workspace();
                    if ws.config.read_only == Some(true) {
                        return Err(
                            "refused: workspace .sqlly-mcp.json enforces read-only mode".into()
                        );
                    }
                    let policy = self.policy.load();
                    policy.readable()?;
                    if !policy.allows_writes() {
                        return Err(
                            "refused: SQLLY MCP policy is read-only; change it under Settings ▸ AI ▸ MCP"
                                .into(),
                        );
                    }
                    let sql =
                        sql.ok_or_else(|| "sql is required for write proposals".to_string())?;
                    let class = match statement_kind_hint(sql) {
                        StatementKindHint::Ddl => RateClass::Ddl,
                        _ => RateClass::Write,
                    };
                    self.check_rate_limit(class)?;
                    let (profile, db, _) =
                        self.resolve_runtime_profile_ex(connection, database, Purpose::Write)?;
                    if !policy.allows_writes_on(profile.id.0) {
                        return Err(
                            "refused: this connection is read-only for MCP; change it under Settings ▸ AI ▸ MCP"
                                .into(),
                        );
                    }
                    let store = self.store.load()?;
                    if let Ok(stored) = resolve_connection(&store, connection)
                        && let Some(reason) = store.write_refusal(stored)
                    {
                        return Err(reason);
                    }
                    if profile.database_type.is_command_engine() {
                        if sqlly_intel::query::safety::redis::first_write_command(sql).is_none() {
                            return Err(
                                "refused: read-only Redis commands must use run_readonly_query"
                                    .into(),
                            );
                        }
                    } else {
                        let classification = classify_select_only_for(profile.database_type, sql);
                        if classification.select_only {
                            return Err(
                                "refused: SELECT statements must use run_readonly_query".into()
                            );
                        }
                        let tp = self.table_rules(&policy, &profile);
                        if profile.database_type.is_kql() {
                            crate::mcp::kusto::check_proposed_tables(&tp, &db, sql)?;
                        } else {
                            self.check_sql_tables_allowed(&tp, &profile, sql).await?;
                        }
                    }
                    self.check_agent_change(connection, database, sql)?;
                    let mut proposal = crate::mcp::proposals::new_proposal_with_client(
                        kind.clone(),
                        profile.id.0,
                        Some(db),
                        Some(sql.to_string()),
                        client,
                    );
                    proposal.agent_key = self.agent_key();
                    write_proposal(&proposal)?;
                    self.proposed.lock().unwrap().push(proposal.id);
                    Ok(proposal)
                }
                ProposalKind::Open => {
                    self.check_rate_limit(RateClass::Query)?;
                    let (profile, db, _) =
                        self.resolve_runtime_profile_ex(connection, database, Purpose::Open)?;
                    let mut proposal = crate::mcp::proposals::new_proposal_with_client(
                        kind.clone(),
                        profile.id.0,
                        Some(db).filter(|db| !db.is_empty()),
                        sql.map(str::to_string),
                        client,
                    );
                    proposal.agent_key = self.agent_key();
                    write_proposal(&proposal)?;
                    Ok(proposal)
                }
                ProposalKind::Diagram | ProposalKind::Results | ProposalKind::Command => {
                    Err("use the dedicated workspace tools for this".into())
                }
                }
            }
            .await;
            let duration_ms = start.elapsed().as_millis() as u64;
            match result {
                Ok(proposal) => {
                    let approval = match kind {
                        ProposalKind::Write => Some(AuditApproval::Pending),
                        _ => None,
                    };
                    self.emit_audit(
                        tool,
                        connection_id,
                        connection_name,
                        database,
                        sql,
                        duration_ms,
                        None,
                        AuditOutcome::Ok,
                        Some(proposal.id),
                        approval,
                    )
                    .inspect_err(|_| {
                        let _ = crate::mcp::proposals::update_status(
                            proposal.id,
                            crate::mcp::proposals::ProposalStatus::Rejected,
                            None,
                        );
                    })?;
                    Ok(proposal)
                }
                Err(message) => {
                    let outcome = if Self::is_refusal_message(&message) {
                        AuditOutcome::Refused(message.clone())
                    } else {
                        AuditOutcome::Error(message.clone())
                    };
                    self.emit_audit(
                        tool,
                        connection_id,
                        connection_name,
                        database,
                        sql,
                        duration_ms,
                        None,
                        outcome,
                        None,
                        None,
                    )?;
                    Err(message)
                }
            }
        }

        pub fn proposal_status(&self, id: Uuid) -> Result<Option<Proposal>, String> {
            self.audited_sync("get_proposal_status", None, None, None, || {
                let own = |proposal: &Proposal| {
                    self.agent.is_none() || proposal.agent_key == self.agent_key()
                };
                read_proposal(id).map(|proposal| (proposal.filter(own), None))
            })
        }

        /// Whether the key of this session may propose this change. Reads the
        /// tables of the database when the key is limited to some.
        fn check_agent_change(
            &self,
            connection: &str,
            database: Option<&str>,
            sql: &str,
        ) -> Result<(), String> {
            let Some(agent) = &self.agent else {
                return Ok(());
            };
            let key = agent.gate.current()?;
            if !key.scope.propose_changes {
                return Err("refused: this agent key may not propose changes".into());
            }
            if !key.scope.restricts_objects() {
                return Ok(());
            }
            let (profile, database, _) =
                self.resolve_runtime_profile_ex(connection, database, Purpose::Read)?;
            tokio::task::block_in_place(|| {
                tokio::runtime::Handle::current().block_on(agent.gate.check_change(
                    agent.unscoped.metadata.as_ref(),
                    &profile,
                    &database,
                    sql,
                ))
            })
        }

        // ── New Intelligence, Simulation, & Saved-Resource Tools ────────

        pub async fn simulate_write(
            &self,
            connection: &str,
            database: Option<&str>,
            sql: &str,
        ) -> Result<ToolOutput, String> {
            self.audited(
                "simulate_write",
                Some(connection),
                database,
                Some(sql),
                async {
                    let ws = self.workspace();
                    if ws.config.read_only == Some(true) {
                        return Err(
                            "refused: workspace .sqlly-mcp.json enforces read-only mode".into(),
                        );
                    }
                    let policy = self.policy.load();
                    policy.readable()?;
                    if !policy.allows_writes() {
                        return Err(
                            "refused: SQLLY MCP policy is read-only; change it under Settings ▸ AI ▸ MCP"
                                .into(),
                        );
                    }
                    self.check_rate_limit(RateClass::Write)?;
                    // Never on production, even with full access: the statement
                    // really runs before it is rolled back.
                    let (profile, _, _) =
                        self.resolve_runtime_profile_ex(connection, database, Purpose::Simulate)?;
                    if !policy.allows_writes_on(profile.id.0) {
                        return Err(
                            "refused: this connection is read-only for MCP; change it under Settings ▸ AI ▸ MCP"
                                .into(),
                        );
                    }
                    let store = self.store.load()?;
                    if let Ok(stored) = resolve_connection(&store, connection)
                        && let Some(reason) = store.write_refusal(stored)
                    {
                        return Err(reason);
                    }
                    let tp = self.table_rules(&policy, &profile);
                    if !profile.database_type.is_command_engine() {
                        self.check_sql_tables_allowed(&tp, &profile, sql).await?;
                    }
                    let max_sample = policy.max_rows.clamp(1, 20);
                    let mut sim = crate::mcp::simulate::simulate_write(
                        &self.services,
                        &profile,
                        sql,
                        max_sample,
                    )
                    .await;
                    sim.error = sim
                        .error
                        .map(|error| self.error_for_agent(&profile, sql, error));
                    if !sim.supported {
                        return Err(format!("refused: {}", sim.error.unwrap_or_default()));
                    }
                    let hidden = self
                        .hidden_columns(&profile, sql, &sim.sample_columns)
                        .await;
                    hide_columns(&mut sim.sample_rows, &hidden);
                    let pii_policy = self.effective_pii_policy(&policy, false);
                    let mask_summary = crate::mcp::pii::mask_rows(
                        &sim.sample_columns,
                        &mut sim.sample_rows,
                        &pii_policy,
                    );
                    let mut text = crate::mcp::simulate::format_simulation_markdown(&sim);
                    if let Some(note) = format_pii_note(&mask_summary) {
                        text.push_str("\n\n");
                        text.push_str(&note);
                    }
                    let mut structured =
                        serde_json::to_value(&sim).unwrap_or_else(|_| json!({}));
                    if let Some(obj) = structured.as_object_mut() {
                        obj.insert(
                            "masked_columns".into(),
                            json!(mask_summary.masked_columns),
                        );
                        obj.insert("masked_cells".into(), json!(mask_summary.masked_cells));
                    }
                    let affected = sim.affected_rows.map(|n| n as usize);
                    Ok((ToolOutput { text, structured }, affected))
                },
            )
            .await
        }

        #[allow(clippy::too_many_arguments)]
        pub async fn generate_migration_sql(
            &self,
            left_connection: &str,
            right_connection: &str,
            left_database: Option<&str>,
            right_database: Option<&str>,
            schema: Option<&str>,
            include_drops: bool,
            include_rollback: bool,
            wrap_in_transaction: bool,
        ) -> Result<ToolOutput, String> {
            self.audited(
                "generate_migration_sql",
                Some(left_connection),
                left_database,
                None,
                async {
                    self.check_rate_limit_n(RateClass::Query, 3)?;
                    let (left_profile, left_db, _) = self.resolve_runtime_profile_ex(
                        left_connection,
                        left_database,
                        Purpose::Read,
                    )?;
                    let (right_profile, right_db, _) = self.resolve_runtime_profile_ex(
                        right_connection,
                        right_database,
                        Purpose::Read,
                    )?;
                    let left_tp = self.readable_tables(&left_profile).await?;
                    let right_tp = self.readable_tables(&right_profile).await?;
                    let left_label = format!("{left_connection}/{left_db}");
                    let right_label = format!("{right_connection}/{right_db}");
                    let control = McpExecControl::default();
                    let left_snap = self
                        .snapshot_schema_with_control(
                            &left_profile,
                            &left_db,
                            &left_label,
                            schema,
                            &left_tp,
                            &control,
                        )
                        .await?;
                    let right_snap = self
                        .snapshot_schema_with_control(
                            &right_profile,
                            &right_db,
                            &right_label,
                            schema,
                            &right_tp,
                            &control,
                        )
                        .await?;
                    let diff = crate::mcp::diff::compute_schema_diff(&left_snap, &right_snap);
                    let opts = crate::mcp::migration::MigrationOptions {
                        include_drops,
                        include_rollback,
                        wrap_in_transaction,
                    };
                    let script = crate::mcp::migration::generate_migration_sql(
                        &diff,
                        &left_snap,
                        &right_snap,
                        right_profile.database_type,
                        &opts,
                    );
                    let text = crate::mcp::migration::format_migration_markdown(&script);
                    let structured = serde_json::to_value(&script).unwrap_or_else(|_| json!({}));
                    Ok((
                        ToolOutput { text, structured },
                        Some(script.statements_count),
                    ))
                },
            )
            .await
        }

        pub async fn find_join_path(
            &self,
            connection: &str,
            database: Option<&str>,
            from_table: &str,
            to_table: &str,
            max_hops: Option<usize>,
        ) -> Result<ToolOutput, String> {
            self.audited("find_join_path", Some(connection), database, None, async {
                self.check_rate_limit(RateClass::Query)?;
                let policy = self.policy.load();
                let (profile, db, _) =
                    self.resolve_runtime_profile_ex(connection, database, Purpose::Read)?;
                let tp = self.table_rules(&policy, &profile);
                self.check_table_allowed(&tp, &profile, from_table).await?;
                self.check_table_allowed(&tp, &profile, to_table).await?;
                let fks = self
                    .services
                    .metadata
                    .list_foreign_keys(&profile, &db)
                    .await
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|fk| {
                        tp.allows_table(
                            (!fk.from_schema.is_empty()).then_some(fk.from_schema.as_str()),
                            &fk.from_table,
                        ) && tp.allows_table(
                            (!fk.to_schema.is_empty()).then_some(fk.to_schema.as_str()),
                            &fk.to_table,
                        )
                    })
                    .collect::<Vec<_>>();
                let hops = max_hops
                    .unwrap_or(crate::mcp::lineage::DEFAULT_MAX_HOPS)
                    .clamp(1, 10);
                let result = crate::mcp::lineage::find_join_paths(&fks, from_table, to_table, hops);
                let text = crate::mcp::lineage::format_join_path_markdown(&result);
                let structured = serde_json::to_value(&result).unwrap_or_else(|_| json!({}));
                Ok((ToolOutput { text, structured }, Some(result.paths.len())))
            })
            .await
        }

        pub async fn check_referential_integrity(
            &self,
            connection: &str,
            database: Option<&str>,
            table: Option<&str>,
            include_soft_fks: bool,
            max_checks: Option<usize>,
        ) -> Result<ToolOutput, String> {
            self.audited(
                "check_referential_integrity",
                Some(connection),
                database,
                None,
                async {
                    self.check_rate_limit_n(RateClass::Query, 3)?;
                    let policy = self.policy.load();
                    let (profile, db, bg) =
                        self.resolve_runtime_profile_ex(connection, database, Purpose::Read)?;
                    if profile.database_type.is_command_engine() {
                        return Err(
                            "refused: check_referential_integrity is only supported on SQL connections"
                                .into(),
                        );
                    }
                    refuse_on_a_model("check_referential_integrity", &profile)?;
                    let tp = self.readable_tables(&profile).await?;
                    if let Some(t) = table.map(str::trim).filter(|t| !t.is_empty()) {
                        self.check_table_allowed(&tp, &profile, t).await?;
                    }
                    let pii_policy = self.effective_pii_policy(&policy, bg.is_some());
                    let fks: Vec<_> = self
                        .services
                        .metadata
                        .list_foreign_keys(&profile, &db)
                        .await
                        .unwrap_or_default()
                        .into_iter()
                        .filter(|fk| {
                            tp.allows_table(
                                (!fk.from_schema.is_empty()).then_some(fk.from_schema.as_str()),
                                &fk.from_table,
                            ) && tp.allows_table(
                                (!fk.to_schema.is_empty()).then_some(fk.to_schema.as_str()),
                                &fk.to_table,
                            )
                        })
                        .collect();
                    let soft_fks = if include_soft_fks {
                        let cols = self.load_bulk_columns(&profile, &db, &tp).await;
                        let pks = self
                            .services
                            .metadata
                            .list_primary_keys(&profile, &db)
                            .await
                            .unwrap_or_default();
                        crate::mcp::lineage::detect_soft_fks(&cols, &fks, &pks)
                    } else {
                        Vec::new()
                    };
                    let soft_fks_detected = soft_fks.len();
                    let cap = max_checks
                        .unwrap_or(crate::mcp::lineage::DEFAULT_MAX_ORPHAN_CHECKS)
                        .clamp(1, 100);
                    let specs = crate::mcp::lineage::build_orphan_check_specs(
                        &fks,
                        &soft_fks,
                        profile.database_type,
                        table,
                        cap,
                    );
                    let mut findings = Vec::new();
                    let mut total_orphans = 0u64;
                    let mut checks_run = 0usize;
                    for spec in specs {
                        checks_run += 1;
                        let orphan_count = match self
                            .collect_counts(&profile, &spec.count_sql, &McpExecControl::default())
                            .await
                        {
                            Ok((_, rows, _)) => rows
                                .first()
                                .and_then(|r| r.first())
                                .and_then(|cell| match cell {
                                    CellValue::I64(n) if *n >= 0 => Some(*n as u64),
                                    CellValue::F64(n) if *n >= 0.0 => Some(*n as u64),
                                    CellValue::String(s) => s.trim().parse::<u64>().ok(),
                                    _ => None,
                                })
                                .unwrap_or(0),
                            Err(_) => continue,
                        };
                        if orphan_count > 0 {
                            total_orphans = total_orphans.saturating_add(orphan_count);
                            let sample_keys = match self
                                .collect_readonly_rows(&profile, &spec.sample_sql, 5)
                                .await
                            {
                                Ok((cols, mut srows, _)) => {
                                    let _ = crate::mcp::pii::mask_rows(
                                        &cols,
                                        &mut srows,
                                        &pii_policy,
                                    );
                                    srows
                                        .into_iter()
                                        .filter_map(|r| r.into_iter().next())
                                        .collect()
                                }
                                Err(_) => Vec::new(),
                            };
                            let child_table = if spec.child_schema.is_empty() {
                                spec.child_table
                            } else {
                                format!("{}.{}", spec.child_schema, spec.child_table)
                            };
                            let parent_table = if spec.parent_schema.is_empty() {
                                spec.parent_table
                            } else {
                                format!("{}.{}", spec.parent_schema, spec.parent_table)
                            };
                            findings.push(crate::mcp::lineage::OrphanFinding {
                                constraint_name: spec.constraint_name,
                                child_table,
                                child_column: spec.child_column,
                                parent_table,
                                parent_column: spec.parent_column,
                                is_soft_fk: spec.is_soft_fk,
                                orphan_count,
                                sample_keys,
                            });
                        }
                    }
                    let report = crate::mcp::lineage::ReferentialIntegrityReport {
                        checks_run,
                        total_orphans,
                        findings,
                        soft_fks_detected,
                    };
                    let text =
                        crate::mcp::lineage::format_referential_integrity_markdown(&report);
                    let structured =
                        serde_json::to_value(&report).unwrap_or_else(|_| json!({}));
                    Ok((ToolOutput { text, structured }, Some(report.checks_run)))
                },
            )
            .await
        }

        /// Whether an agent may see the text of a query that somebody ran on
        /// this connection. `None` when no table list limits it. The closure
        /// gets the database the query ran in, if that is known, and the text.
        pub fn may_show_query_texts(
            &self,
            connection: &str,
            database: Option<&str>,
        ) -> Result<Option<impl Fn(Option<&str>, &str) -> bool + Send + use<>>, String> {
            let (profile, _, _) =
                self.resolve_runtime_profile_ex(connection, database, Purpose::Read)?;
            let rules = self.table_rules(&self.policy.load(), &profile);
            let engine = profile.database_type;
            let limited = !rules.is_empty();
            let may_show = move |database: Option<&str>, sql: &str| {
                TableLists::may_share(&rules.policy, engine, database, sql)
            };
            Ok(limited.then_some(may_show))
        }

        pub async fn inspect_server_activity(
            &self,
            connection: &str,
            database: Option<&str>,
        ) -> Result<ToolOutput, String> {
            self.audited(
                "inspect_server_activity",
                Some(connection),
                database,
                None,
                async {
                    self.check_rate_limit_n(RateClass::Query, 2)?;
                    let (profile, _, _) =
                        self.resolve_runtime_profile_ex(connection, database, Purpose::Read)?;
                    let queries =
                        crate::mcp::server_activity::activity_queries_for(profile.database_type);
                    let mut notes = Vec::new();
                    if let Some(note) = queries.engine_note {
                        notes.push(note.to_string());
                    }

                    let mut active_queries = Vec::new();
                    if let Some(sql) = queries.active_queries_sql {
                        match self.collect_readonly_rows(&profile, sql, 50).await {
                            Ok((cols, rows, _)) => {
                                active_queries = rows_to_json_objects(&cols, &rows);
                            }
                            Err(err) => {
                                notes.push(format!("Active queries unavailable: {err}"));
                            }
                        }
                    }
                    let mut lock_waits = Vec::new();
                    if let Some(sql) = queries.lock_waits_sql {
                        match self.collect_readonly_rows(&profile, sql, 50).await {
                            Ok((cols, rows, _)) => {
                                lock_waits = rows_to_json_objects(&cols, &rows);
                            }
                            Err(err) => {
                                notes.push(format!("Lock waits unavailable: {err}"));
                            }
                        }
                    }
                    let mut slow_queries = Vec::new();
                    if let Some(sql) = queries.slow_queries_sql {
                        match self.collect_readonly_rows(&profile, sql, 50).await {
                            Ok((cols, rows, _)) => {
                                slow_queries = rows_to_json_objects(&cols, &rows);
                            }
                            Err(err) => {
                                notes.push(format!(
                                    "Slow queries unavailable (extension or permissions may be missing): {err}"
                                ));
                            }
                        }
                    }
                    let mut pool_stats = Vec::new();
                    if let Some(sql) = queries.pool_stats_sql {
                        match self.collect_readonly_rows(&profile, sql, 50).await {
                            Ok((cols, rows, _)) => {
                                pool_stats = rows_to_json_objects(&cols, &rows);
                            }
                            Err(err) => {
                                notes.push(format!("Connection pool stats unavailable: {err}"));
                            }
                        }
                    }

                    let tp = self.table_rules(&self.policy.load(), &profile);
                    if !tp.is_empty() {
                        let engine = profile.database_type;
                        let may_show = |database: Option<&str>, sql: &str| {
                            TableLists::may_share(&tp.policy, engine, database, sql)
                        };
                        let held_back: usize =
                            [&mut active_queries, &mut lock_waits, &mut slow_queries]
                                .into_iter()
                                .map(|rows| {
                                    crate::mcp::server_activity::hold_back_queries(rows, may_show)
                                })
                                .sum();
                        if held_back > 0 {
                            notes.push(format!(
                                "{held_back} query texts are not shown: they read a table that the MCP table policy does not allow, or SQLLY cannot tell which tables they read."
                            ));
                        }
                    }

                    let report = crate::mcp::server_activity::ServerActivityReport {
                        connection: profile.name.clone(),
                        engine: format!("{:?}", profile.database_type),
                        captured_at: Utc::now().to_rfc3339(),
                        active_queries,
                        lock_waits,
                        slow_queries,
                        pool_stats,
                        notes,
                    };
                    let text =
                        crate::mcp::server_activity::format_server_activity_markdown(&report);
                    let structured =
                        serde_json::to_value(&report).unwrap_or_else(|_| json!({}));
                    Ok((
                        ToolOutput { text, structured },
                        Some(report.active_queries.len()),
                    ))
                },
            )
            .await
        }

        #[allow(clippy::too_many_arguments)]
        pub async fn get_er_diagram(
            &self,
            connection: &str,
            database: Option<&str>,
            schema: Option<&str>,
            focus_table: Option<&str>,
            hops: Option<usize>,
            format: Option<&str>,
            max_tables: Option<usize>,
        ) -> Result<ToolOutput, String> {
            self.audited("get_er_diagram", Some(connection), database, None, async {
                self.check_rate_limit_n(RateClass::Query, 2)?;
                let er_format = match format.map(|f| f.trim().to_ascii_lowercase()).as_deref() {
                    None | Some("mermaid") => crate::mcp::er_diagram::ErFormat::Mermaid,
                    Some("json" | "diagram_studio_json" | "diagram-studio-json") => {
                        crate::mcp::er_diagram::ErFormat::DiagramStudioJson
                    }
                    Some(other) => {
                        return Err(format!(
                            "refused: unknown ER diagram format `{other}` (expected mermaid or json)"
                        ));
                    }
                };
                let (profile, db, _) =
                    self.resolve_runtime_profile_ex(connection, database, Purpose::Read)?;
                let tp = self.readable_tables(&profile).await?;
                if let Some(ft) = focus_table.map(str::trim).filter(|t| !t.is_empty()) {
                    self.check_table_allowed(&tp, &profile, ft).await?;
                }
                let cols = self.load_bulk_columns(&profile, &db, &tp).await;
                let pks = self
                    .services
                    .metadata
                    .list_primary_keys(&profile, &db)
                    .await
                    .unwrap_or_default();
                let fks: Vec<_> = self
                    .services
                    .metadata
                    .list_foreign_keys(&profile, &db)
                    .await
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|fk| {
                        tp.allows_table(
                            (!fk.from_schema.is_empty()).then_some(fk.from_schema.as_str()),
                            &fk.from_table,
                        ) && tp.allows_table(
                            (!fk.to_schema.is_empty()).then_some(fk.to_schema.as_str()),
                            &fk.to_table,
                        )
                    })
                    .collect();
                let hop_count = hops.unwrap_or(1).clamp(0, 5);
                let table_cap = max_tables
                    .unwrap_or(crate::mcp::er_diagram::DEFAULT_MAX_TABLES)
                    .clamp(1, 100);
                let result = crate::mcp::er_diagram::build_er_diagram(
                    &cols,
                    &pks,
                    &fks,
                    schema,
                    focus_table,
                    hop_count,
                    table_cap,
                    er_format,
                );
                let text = result.content.clone();
                let structured = serde_json::to_value(&result).unwrap_or_else(|_| json!({}));
                Ok((ToolOutput { text, structured }, Some(result.table_count)))
            })
            .await
        }

        pub async fn lint_sql(
            &self,
            connection: Option<&str>,
            database: Option<&str>,
            dialect: Option<&str>,
            sql: &str,
        ) -> Result<ToolOutput, String> {
            self.audited("lint_sql", connection, database, Some(sql), async {
                self.check_rate_limit(RateClass::Query)?;
                let explicit_dialect = match dialect.map(str::trim).filter(|d| !d.is_empty()) {
                    Some(name) => Some(
                        crate::mcp::sql_intel::parse_dialect_name(name)
                            .ok_or_else(|| format!("refused: unknown SQL dialect `{name}`"))?,
                    ),
                    None => None,
                };
                let (resolved_dialect, catalog_tables) = if let Some(conn) = connection {
                    let (profile, db, _) =
                        self.resolve_runtime_profile_ex(conn, database, Purpose::Read)?;
                    let tp = self.readable_tables(&profile).await?;
                    let bulk = self.load_bulk_columns(&profile, &db, &tp).await;
                    let mut grouped: std::collections::BTreeMap<(String, String), Vec<String>> =
                        std::collections::BTreeMap::new();
                    for row in bulk {
                        grouped
                            .entry((row.schema, row.object))
                            .or_default()
                            .push(row.column);
                    }
                    let catalog: Vec<(String, String, Vec<String>)> = grouped
                        .into_iter()
                        .map(|((sc, tb), cols)| (sc, tb, cols))
                        .collect();
                    let d = explicit_dialect.unwrap_or_else(|| profile.database_type.family());
                    (d, catalog)
                } else {
                    let d = explicit_dialect.unwrap_or(sqlly_lang::sqlmodel::Dialect::Postgres);
                    (d, Vec::new())
                };
                let report =
                    crate::mcp::sql_intel::lint_sql_text(sql, resolved_dialect, &catalog_tables);
                let text = crate::mcp::sql_intel::format_lint_markdown(&report);
                let structured = serde_json::to_value(&report).unwrap_or_else(|_| json!({}));
                Ok((ToolOutput { text, structured }, Some(report.issues.len())))
            })
            .await
        }

        pub async fn translate_sql(
            &self,
            sql: &str,
            source_dialect: &str,
            target_dialect: &str,
        ) -> Result<ToolOutput, String> {
            self.audited("translate_sql", None, None, Some(sql), async {
                self.check_rate_limit(RateClass::Query)?;
                let report = crate::mcp::sql_intel::translate_sql_by_name(
                    sql,
                    source_dialect,
                    target_dialect,
                )?;
                let text = crate::mcp::sql_intel::format_translation_markdown(&report);
                let structured = serde_json::to_value(&report).unwrap_or_else(|_| json!({}));
                Ok((ToolOutput { text, structured }, None))
            })
            .await
        }

        pub fn saved_resources_enabled(&self) -> bool {
            self.policy.load().expose_saved_resources
        }

        /// What the table lists say to queries that the person ran or saved.
        pub(in crate::mcp) fn lists_for_shared_text(&self) -> Result<SharedText, String> {
            let policy = self.policy.load();
            policy.readable()?;
            let workspace = &self.workspace().config.table_policy;
            let any = !policy.global_table_policy.is_empty()
                || policy.table_policies.values().any(|own| !own.is_empty())
                || workspace.as_ref().is_some_and(|own| !own.is_empty());
            if !any {
                return Ok(SharedText::default());
            }
            let connections = self
                .store
                .load()?
                .profiles
                .iter()
                .map(|own| {
                    let rules = self.table_rules(&policy, own);
                    (
                        [own.server.clone(), own.name.clone()],
                        own.database_type,
                        rules,
                    )
                })
                .collect();
            Ok(SharedText { any, connections })
        }

        pub fn read_resource_saved_queries(&self) -> Result<String, String> {
            self.audited_sync("resource:saved_queries", None, None, None, || {
                if !self.policy.load().expose_saved_resources {
                    return Err(
                        "refused: saved resources are disabled in MCP policy; enable expose_saved_resources under Settings ▸ AI ▸ MCP"
                            .into(),
                    );
                }
                self.check_rate_limit(RateClass::Query)?;
                let mut items = crate::mcp::saved_resources::load_saved_queries();
                let lists = self.lists_for_shared_text()?;
                items.retain(|item| lists.show(&item.server, item.database.as_deref(), &item.sql));
                let count = items.len();
                Ok((
                    crate::mcp::saved_resources::format_saved_queries_markdown(&items),
                    Some(count),
                ))
            })
        }

        pub fn read_resource_snippets(&self) -> Result<String, String> {
            self.audited_sync("resource:snippets", None, None, None, || {
                if !self.policy.load().expose_saved_resources {
                    return Err(
                        "refused: saved resources are disabled in MCP policy; enable expose_saved_resources under Settings ▸ AI ▸ MCP"
                            .into(),
                    );
                }
                self.check_rate_limit(RateClass::Query)?;
                let items = crate::mcp::saved_resources::load_snippets();
                let count = items.len();
                Ok((
                    crate::mcp::saved_resources::format_snippets_markdown(&items),
                    Some(count),
                ))
            })
        }

        pub fn read_resource_history_recent(&self, limit: usize) -> Result<String, String> {
            self.audited_sync("resource:history_recent", None, None, None, || {
                if !self.policy.load().expose_saved_resources {
                    return Err(
                        "refused: saved resources are disabled in MCP policy; enable expose_saved_resources under Settings ▸ AI ▸ MCP"
                            .into(),
                    );
                }
                self.check_rate_limit(RateClass::Query)?;
                let cap = limit.clamp(1, 200);
                let mut items = crate::mcp::saved_resources::load_recent_history(cap);
                let lists = self.lists_for_shared_text()?;
                items.retain(|item| lists.show(&item.server, item.database.as_deref(), &item.sql));
                let count = items.len();
                Ok((
                    crate::mcp::saved_resources::format_history_markdown(&items),
                    Some(count),
                ))
            })
        }

        pub(in crate::mcp) async fn load_bulk_columns(
            &self,
            profile: &ConnectionProfile,
            database: &str,
            tp: &TableRules,
        ) -> Vec<crate::metadata::BulkColumnRow> {
            if let Ok(rows) = self
                .services
                .metadata
                .list_all_columns(profile, database)
                .await
            {
                return rows
                    .into_iter()
                    .filter(|r| {
                        tp.allows_table(
                            (!r.schema.is_empty()).then_some(r.schema.as_str()),
                            &r.object,
                        )
                    })
                    .collect();
            }
            let Ok(tables) = self
                .services
                .metadata
                .list_tables(profile, database, None)
                .await
            else {
                return Vec::new();
            };
            let mut out = Vec::new();
            for t in tables.into_iter().take(100) {
                if !tp.allows_table(t.schema.as_deref(), &t.name) {
                    continue;
                }
                let schema = t.schema.unwrap_or_else(|| default_schema(profile));
                if let Ok(cols) = self
                    .services
                    .metadata
                    .list_columns(profile, database, &schema, &t.name)
                    .await
                {
                    for c in cols {
                        let (data_type, nullable) = parse_column_detail(c.detail.as_deref());
                        out.push(crate::metadata::BulkColumnRow {
                            schema: schema.clone(),
                            object: t.name.clone(),
                            column: c.name,
                            type_name: Some(data_type),
                            nullable: Some(nullable),
                            is_identity: false,
                        });
                    }
                }
            }
            out
        }

        fn tool_host(&self, profile: ConnectionProfile) -> ServicesToolHost {
            ServicesToolHost::new(
                profile,
                self.rules.masking(),
                self.services.metadata.clone(),
                self.services.queries.clone(),
            )
        }

        fn resolve_runtime_profile_without_database(
            &self,
            connection: &str,
        ) -> Result<ConnectionProfile, String> {
            let (profile, _) =
                self.resolve_runtime_profile_without_database_ex(connection, Purpose::Read)?;
            Ok(profile)
        }

        /// The one place that decides whether an agent may use a connection.
        ///
        /// A production connection is closed. A break-glass grant opens it for
        /// reading for a few minutes; full access, set per connection in
        /// Settings, makes it follow the rules every other connection does.
        fn resolve_runtime_profile_without_database_ex(
            &self,
            connection: &str,
            purpose: Purpose,
        ) -> Result<(ConnectionProfile, Option<BreakGlassGrant>), String> {
            let store = self.store.load()?;
            let policy = self.policy.load();
            let ws = self.workspace();
            let profile = resolve_connection(&store, connection)?;
            let id = profile.id.0;
            if !ws.allows_connection_name(&profile.name) {
                return Err(
                    "refused: connection not allowed by the workspace .sqlly-mcp.json policy"
                        .into(),
                );
            }
            // The table policy and masking read SQL. They cannot follow a
            // document request, so an agent gets none.
            if profile.database_type.is_document_store() && purpose != Purpose::Open {
                return Err(format!(
                    "refused: agents cannot query {} through SQLly",
                    profile.database_type.display_name()
                ));
            }
            if !policy.allows_connection(id) {
                if policy.effective_mode(id) == crate::mcp::policy::ConnectionMode::Locked {
                    return Err(
                        "refused: this connection is locked for MCP in Settings ▸ AI ▸ MCP".into(),
                    );
                }
                return Err("refused: connection not allowed by the SQLLY MCP policy".into());
            }
            self.effective_table_policy(&policy, id).readable()?;
            let rules = store.effective_rules(profile);
            let mut break_glass = None;
            let unknown = store.unknown_group_refusal(profile);
            if let Some(reason) = &unknown
                && matches!(purpose, Purpose::Write | Purpose::Simulate)
            {
                return Err(reason.clone());
            }
            if rules.production && purpose == Purpose::Simulate {
                return Err(
                    "refused: this connection is marked Production; a write is never test-run there"
                        .into(),
                );
            }
            if rules.production && !policy.allows_full_production_access(id) {
                if purpose == Purpose::Write {
                    return Err(
                        "refused: this connection is marked Production; changing it needs full access for this connection, which the user gives under Settings ▸ AI ▸ MCP, and then their approval of each change. Unlocking production writes in the SQLly window does not count for MCP clients"
                            .into(),
                    );
                }
                let grant = policy
                    .allow_break_glass
                    .then(|| self.active_break_glass_for(id))
                    .flatten();
                let Some(grant) = grant else {
                    if let Some(reason) = unknown {
                        return Err(reason);
                    }
                    let how = if policy.allow_break_glass {
                        "the user can grant break-glass access for a few minutes, or full access for this connection,"
                    } else {
                        "the user can allow full access for this connection"
                    };
                    return Err(format!(
                        "refused: this connection is marked Production; {how} under Settings ▸ AI ▸ MCP"
                    ));
                };
                break_glass = Some(grant);
            }
            let connects = matches!(purpose, Purpose::Read | Purpose::Simulate);
            if connects && rules.touch_id_to_connect {
                return Err(
                    "refused: this connection asks for Touch ID before connecting, so only SQLLY can open it; use open_in_app"
                        .into(),
                );
            }
            let mut runtime = profile.clone();
            runtime.block_all_but_select = true;
            runtime.require_approved_changes = rules.approved_changes_only;
            if connects {
                store.resolve_tunnel(&mut runtime)?;
                // Relay sessions and browser sign-ins live in the app, which
                // runs the query for us; see `mcp::broker`.
                if !crate::mcp::broker::needs_app(&runtime) {
                    runtime = hydrate_runtime_auth(runtime)?;
                }
            }
            Ok((runtime, break_glass))
        }

        /// The database is empty only for [`Purpose::Open`], where the app
        /// falls back to the one it has open.
        fn resolve_runtime_profile_ex(
            &self,
            connection: &str,
            database: Option<&str>,
            purpose: Purpose,
        ) -> Result<(ConnectionProfile, String, Option<BreakGlassGrant>), String> {
            let (mut runtime, bg) =
                self.resolve_runtime_profile_without_database_ex(connection, purpose)?;
            let database = database.filter(|db| !db.trim().is_empty());
            let database = database
                .map(|db| crate::mcp::agent_database::chosen(&runtime, db))
                .transpose()?
                .or_else(|| runtime.database.clone())
                .filter(|db| !db.is_empty());
            let database = match database {
                Some(database) => database,
                None if purpose == Purpose::Open => String::new(),
                None => return Err("connect to a database first: pass database=…".to_string()),
            };
            runtime.database = Some(database.clone()).filter(|db| !db.is_empty());
            if let Some(gate) = self.agent() {
                gate.open(&runtime, Some(&database))?;
            }
            Ok((runtime, database, bg))
        }

        pub(in crate::mcp) fn resolve_runtime_profile(
            &self,
            connection: &str,
            database: Option<&str>,
            purpose: Purpose,
        ) -> Result<(ConnectionProfile, String), String> {
            self.resolve_runtime_profile_ex(connection, database, purpose)
                .map(|(profile, database, _)| (profile, database))
        }

        /// Open `connection` for reading, with its rules loaded.
        pub(in crate::mcp) fn session(
            &self,
            connection: &str,
            database: Option<&str>,
        ) -> Result<Session, String> {
            let (profile, _, grant) =
                self.resolve_runtime_profile_ex(connection, database, Purpose::Read)?;
            Ok(self.session_for(&profile, grant.is_some()))
        }

        pub(in crate::mcp) fn session_for(
            &self,
            profile: &ConnectionProfile,
            break_glass: bool,
        ) -> Session {
            let policy = self.policy.load();
            let database = profile.database.clone().unwrap_or_default();
            Session {
                masking: self.rules.masking(),
                tenant: self.rules.tenant_scope(&profile.server, &database),
                tables: self.table_rules(&policy, profile),
                pii: self.effective_pii_policy(&policy, break_glass),
                profile: profile.clone(),
                database,
            }
        }

        /// What an agent should hear about the tenant filter. A database that
        /// requires one refuses the query when it is run; see `run_guard`.
        pub(in crate::mcp) async fn tenant_notes(
            &self,
            profile: &ConnectionProfile,
            sql: &str,
        ) -> Result<Vec<String>, String> {
            let session = self.session_for(profile, false);
            if session.tenant.disabled || session.tenant.fail_closed {
                return Ok(Vec::new());
            }
            self.tenant_check(&session, sql).await
        }

        /// Applied to every query, whoever wrote it: refuses one that misses a
        /// required tenant filter.
        pub(in crate::mcp) async fn run_guard(
            &self,
            profile: &ConnectionProfile,
            sql: &str,
        ) -> Result<(), String> {
            let session = self.session_for(profile, false);
            if !session.tenant.disabled && session.tenant.fail_closed {
                Box::pin(self.tenant_check(&session, sql)).await?;
            }
            Ok(())
        }

        /// The result columns that this connection's masking rules hide.
        pub(in crate::mcp) async fn hidden_columns(
            &self,
            profile: &ConnectionProfile,
            sql: &str,
            columns: &[String],
        ) -> Vec<bool> {
            let session = self.session_for(profile, false);
            let traced = crate::masking::columns_for_ai_on(
                profile.database_type,
                &session.masking,
                &profile.masking,
                sql,
                columns,
            );
            Box::pin(self.hide_traced(&session, traced)).await
        }

        pub(in crate::mcp) async fn hide_traced(
            &self,
            session: &Session,
            traced: crate::masking::Traced,
        ) -> Vec<bool> {
            let may_be_masked = match &traced.tables {
                Some(tables) if traced.hidden != traced.named => {
                    self.any_table_has_masked_columns(session, tables).await
                }
                _ => true,
            };
            traced.hide(may_be_masked)
        }

        async fn check_session_sql(&self, session: &Session, sql: &str) -> Result<(), String> {
            check_read_only(&session.profile, sql)?;
            if session.profile.database_type.is_command_engine() {
                return Ok(());
            }
            self.check_sql_tables_allowed(&session.tables, &session.profile, sql)
                .await
        }

        /// Run one SELECT for an agent: refused unless every statement the
        /// engine would run is a read of allowed tables, checked against the
        /// database's tenant scope, run read-only, and masked.
        pub(in crate::mcp) async fn read(
            &self,
            session: &Session,
            sql: &str,
            limit: usize,
        ) -> Result<Table, String> {
            self.check_session_sql(session, sql).await?;
            let mut notes = Box::pin(self.tenant_notes(&session.profile, sql)).await?;
            // Boxed: a tool may run several of these, and together they would
            // not fit on a worker thread's stack.
            let (columns, mut rows, more) =
                Box::pin(self.collect_readonly_rows(&session.profile, sql, limit)).await?;
            let summary = crate::mcp::pii::mask_rows(&columns, &mut rows, &session.pii);
            notes.extend(format_pii_note(&summary));
            let own = &session.profile;
            let why = crate::masking::why_all_is_masked(
                own.database_type,
                &session.masking,
                &own.masking,
                sql,
            );
            notes.extend(why.map(str::to_string));
            Ok(Table {
                columns,
                rows,
                more,
                notes,
            })
        }

        /// Run a statement SQLLY composed that returns only counts, so there
        /// is nothing in the result to mask.
        pub(in crate::mcp) async fn count(
            &self,
            session: &Session,
            sql: &str,
        ) -> Result<Table, String> {
            self.check_session_sql(session, sql).await?;
            let notes = Box::pin(self.tenant_notes(&session.profile, sql)).await?;
            let (columns, rows, more) = self
                .collect_counts(&session.profile, sql, &McpExecControl::default())
                .await?;
            Ok(Table {
                columns: columns.into_iter().map(|column| column.name).collect(),
                rows: rows
                    .iter()
                    .map(|row| row.iter().map(cell_to_string).collect())
                    .collect(),
                more,
                notes,
            })
        }

        async fn collect_readonly_rows(
            &self,
            profile: &ConnectionProfile,
            sql: &str,
            limit: usize,
        ) -> Result<(Vec<String>, Vec<Vec<String>>, bool), String> {
            self.collect_readonly_rows_with_control(profile, sql, limit, &McpExecControl::default())
                .await
                .map(|(columns, rows, more, _)| (columns, rows, more))
        }

        async fn collect_readonly_rows_with_control(
            &self,
            profile: &ConnectionProfile,
            sql: &str,
            limit: usize,
            control: &McpExecControl,
        ) -> Result<
            (
                Vec<String>,
                Vec<Vec<String>>,
                bool,
                Option<McpWarehouseStats>,
            ),
            String,
        > {
            let read = self
                .collect_readonly_with_statistics(profile, sql, limit, control)
                .await?;
            let warehouse_stats = read
                .statistics
                .as_ref()
                .and_then(|stats| mcp_warehouse_stats(stats, profile));
            Ok((read.columns, read.rows, read.more, warehouse_stats))
        }

        /// Runs a read with every rule but the table policy applied, masked,
        /// with what the server reported about the run.
        pub(in crate::mcp) async fn collect_readonly_with_statistics(
            &self,
            profile: &ConnectionProfile,
            sql: &str,
            limit: usize,
            control: &McpExecControl,
        ) -> Result<CollectedRows, String> {
            if control.is_cancelled() {
                return Err("Request cancelled by client.".into());
            }
            // On top of the SELECT-only parser gate (`block_all_but_select`
            // is already set on the runtime profile), the database itself
            // enforces read-only: a read-only transaction always rolled back,
            // `query_only` on SQLite, rollback wrap plus statement screen on
            // SQL Server.
            let mut profile = profile.clone();
            profile.enforce_read_only = true;
            let explain = |message: String| self.error_for_agent(&profile, sql, message);
            // Gate here for a clear early refusal; the driver applies the
            // policy (and the read-only wrap) to the RAW SQL exactly once.
            sqlly_intel::query::safety::check_connection_policy_for(&profile, sql)
                .map_err(|error| error.to_string())?;
            self.run_guard(&profile, sql).await?;
            crate::cloud_auth::warehouse::refuse_to_wake(&profile)
                .await
                .map_err(|error| error.to_string())?;
            let handle = self
                .services
                .queries
                .execute(&profile, sql, 256)
                .await
                .map_err(|error| explain(error.to_string()))?;
            let task_id = handle.task_id.clone();
            let mut events = handle.events;
            let mut columns: Vec<String> = Vec::new();
            let mut rows: Vec<Vec<String>> = Vec::new();
            let mut more = false;
            let mut server_stats: Option<ServerStatistics> = None;
            let mut messages: Vec<String> = Vec::new();
            loop {
                let next_event = tokio::select! {
                    biased;
                    _ = control.cancel.cancelled() => {
                        let _ = self.services.queries.cancel(&task_id).await;
                        return Err("Request cancelled by client.".into());
                    }
                    ev = events.recv() => ev,
                };
                let Some(event) = next_event else {
                    break;
                };
                match event {
                    QueryEvent::ResultSet {
                        index,
                        columns: cols,
                    } => {
                        if index > 0 {
                            more = true;
                            break;
                        }
                        columns = cols.iter().map(|c| c.name.clone()).collect();
                    }
                    QueryEvent::Rows { index, rows: batch } => {
                        if index > 0 {
                            more = true;
                            break;
                        }
                        for row in batch {
                            if rows.len() >= limit {
                                more = true;
                                let _ = self.services.queries.cancel(&task_id).await;
                                break;
                            }
                            rows.push(row.iter().map(cell_to_string).collect());
                        }
                        control.report(
                            rows.len() as u64,
                            Some(limit as u64),
                            format!("Fetched {} row(s)", rows.len()),
                        );
                        if more {
                            break;
                        }
                    }
                    QueryEvent::ServerStatistics { statistics } => {
                        merge_server_statistics(&mut server_stats, *statistics);
                    }
                    QueryEvent::Message { text } => messages.push(explain(text)),
                    QueryEvent::Error { message } => return Err(explain(message)),
                    QueryEvent::Completed { .. } | QueryEvent::Cancelled => break,
                    _ => {}
                }
            }
            let hidden = self.hidden_columns(&profile, sql, &columns).await;
            hide_columns(&mut rows, &hidden);
            Ok(CollectedRows {
                columns,
                rows,
                more,
                statistics: server_stats,
                messages,
            })
        }

        /// What a database said about running `sql`, without the masked values
        /// it may quote.
        pub(in crate::mcp) fn error_for_agent(
            &self,
            profile: &ConnectionProfile,
            sql: &str,
            message: String,
        ) -> String {
            // Masked first: a stored value or the statement can hold the words
            // of a refusal.
            let message = crate::mcp::rules::error_without_masked_values(
                self.rules.masking_for_errors().as_ref(),
                profile,
                sql,
                &message,
            );
            sqlly_intel::query::safety::explain_read_only_refusal(profile.database_type, &message)
                .unwrap_or(message)
        }

        /// What an agent may see of `doc`, the plan of `sql`. A plan can quote
        /// stored values: constants the server filled in, a view's filter,
        /// the values of parameters.
        pub(in crate::mcp) async fn plan_for_agent(
            &self,
            session: &Session,
            sql: &str,
            dialect: sqlly_intel::plans::PlanDialect,
            doc: String,
        ) -> PlanForAgent {
            use crate::masking::{plan_names_masked_column, plan_without_values};
            let plans = sqlly_intel::plans::parse_captured_plan(dialect, &doc).unwrap_or_default();
            let (rules, own) = (&session.masking, &session.profile.masking);
            if !plan_names_masked_column(rules, own, &plans, &doc)
                && !self.may_read_masked_column(session, sql).await
            {
                return PlanForAgent::Whole { doc, plans };
            }
            let masked: Option<Vec<_>> = plans
                .iter()
                .map(|plan| plan_without_values(sql, plan))
                .collect();
            match masked {
                Some(plans) if !plans.is_empty() => PlanForAgent::Masked(plans),
                _ => PlanForAgent::LeftOut,
            }
        }

        /// Whether `sql` names a masked column, or reads all columns of a
        /// table that has one. Assumes so when what it reads is not certain.
        async fn may_read_masked_column(&self, session: &Session, sql: &str) -> bool {
            let (rules, own) = (&session.masking, &session.profile.masking);
            if !rules.enabled {
                return false;
            }
            if crate::masking::names_masked_column(rules, own, sql) {
                return true;
            }
            use crate::masking::{Reads, what_it_reads};
            match what_it_reads(session.profile.database_type, rules, own, sql) {
                Reads::Unknown => return true,
                Reads::Named if !sql.contains('*') => return false,
                Reads::Named | Reads::Rows => {}
            }
            let engine = Some(session.profile.database_type);
            // Any column will do: only the tables are asked for.
            let column = ["value".to_string()];
            let traced = crate::masking::columns_for_ai_from(engine, rules, own, sql, &column);
            match &traced.tables {
                Some(tables) => self.any_table_has_masked_columns(session, tables).await,
                None => true,
            }
        }

        /// The plan of `sql`, captured with `capture_sql`.
        async fn collect_explain_document(
            &self,
            profile: &ConnectionProfile,
            sql: &str,
            capture_sql: &str,
            dialect: sqlly_intel::plans::PlanDialect,
        ) -> Result<String, String> {
            let mut explain_profile = profile.clone();
            // Estimated capture SQL never executes the statement on any dialect.
            // SQL Server (SET SHOWPLAN_XML ON) and Oracle (EXPLAIN PLAN FOR)
            // cannot run inside a read-only rollback wrapper.
            explain_profile.block_all_but_select = false;
            explain_profile.require_approved_changes = false;
            explain_profile.enforce_read_only = !matches!(
                profile.database_type.connection_kind(),
                sqlly_core::ConnectionKind::Tds | sqlly_core::ConnectionKind::OracleNet
            );
            let handle = self
                .services
                .queries
                .execute(&explain_profile, capture_sql, 256)
                .await
                .map_err(|error| self.error_for_agent(profile, sql, error.to_string()))?;
            let mut unfinished = CancelOnDrop {
                queries: self.services.queries.clone(),
                task_id: Some(handle.task_id),
            };
            let mut events = handle.events;
            let mut lines: Vec<String> = Vec::new();
            loop {
                match events.recv().await.unwrap_or(QueryEvent::Cancelled) {
                    QueryEvent::Rows { rows: batch, .. } => {
                        for row in batch {
                            let cells: Vec<String> = row.iter().map(cell_to_string).collect();
                            if dialect == sqlly_intel::plans::PlanDialect::Sqlite {
                                lines.push(cells.join("|"));
                            } else if cells.len() == 1 {
                                lines.push(cells[0].clone());
                            } else {
                                lines.push(cells.join("\t"));
                            }
                        }
                    }
                    QueryEvent::Error { message } => {
                        unfinished.task_id = None;
                        return Err(self.error_for_agent(profile, sql, message));
                    }
                    QueryEvent::Completed { .. } => break,
                    QueryEvent::Cancelled => return Err(crate::query::STOPPED_EARLY.into()),
                    _ => {}
                }
            }
            unfinished.task_id = None;
            if lines.is_empty() {
                return Err("engine returned an empty execution plan".into());
            }
            Ok(lines.join("\n"))
        }

        async fn collect_readonly_cells_with_control(
            &self,
            profile: &ConnectionProfile,
            sql: &str,
            limit: usize,
            control: &McpExecControl,
        ) -> Result<
            (
                Vec<sqlly_core::ResultColumn>,
                Vec<Vec<sqlly_core::CellValue>>,
                bool,
            ),
            String,
        > {
            let (columns, mut rows, more) =
                self.collect_unmasked(profile, sql, limit, control).await?;
            let names: Vec<String> = columns.iter().map(|column| column.name.clone()).collect();
            let hidden = self.hidden_columns(profile, sql, &names).await;
            for row in &mut rows {
                for (cell, hidden) in row.iter_mut().zip(&hidden) {
                    if *hidden && !matches!(cell, CellValue::Null) {
                        *cell = CellValue::String(MASKED.into());
                    }
                }
            }
            Ok((columns, rows, more))
        }

        /// One row of counts. Never pass a statement that returns stored
        /// values: nothing is masked here.
        async fn collect_counts(
            &self,
            profile: &ConnectionProfile,
            sql: &str,
            control: &McpExecControl,
        ) -> Result<
            (
                Vec<sqlly_core::ResultColumn>,
                Vec<Vec<sqlly_core::CellValue>>,
                bool,
            ),
            String,
        > {
            Box::pin(self.collect_unmasked(profile, sql, 1, control)).await
        }

        pub(in crate::mcp) async fn collect_unmasked(
            &self,
            profile: &ConnectionProfile,
            sql: &str,
            limit: usize,
            control: &McpExecControl,
        ) -> Result<
            (
                Vec<sqlly_core::ResultColumn>,
                Vec<Vec<sqlly_core::CellValue>>,
                bool,
            ),
            String,
        > {
            if control.is_cancelled() {
                return Err("Request cancelled by client.".into());
            }
            let mut profile = profile.clone();
            profile.enforce_read_only = true;
            let explain = |message: String| self.error_for_agent(&profile, sql, message);
            sqlly_intel::query::safety::check_connection_policy_for(&profile, sql)
                .map_err(|error| error.to_string())?;
            self.run_guard(&profile, sql).await?;
            let queries = self.services.queries.as_ref();
            rows_of(queries, &profile, sql, limit, control, explain).await
        }

        /// What SQL Server says about each column beyond its type, by schema,
        /// table and column. A column that is missing here is one nothing is
        /// known about. `None` on other engines; an error is safe to show.
        async fn column_properties(
            &self,
            profile: &ConnectionProfile,
            database: &str,
        ) -> Option<
            Result<
                std::collections::HashMap<
                    (String, String, String),
                    sqlly_intel::metadata::column_properties::ColumnProperties,
                >,
                String,
            >,
        > {
            use sqlly_intel::metadata::column_properties::{
                ColumnProperties, column_properties_sql,
            };
            if profile.database_type.connection_kind() != sqlly_core::ConnectionKind::Tds {
                return None;
            }
            let sql = column_properties_sql(None);
            let rows = crate::ddl::collect_rows(
                self.services.queries.as_ref(),
                crate::metadata::profile_with_db(profile, database),
                &sql,
            )
            .await;
            let rows = match rows {
                Ok(rows) => rows,
                Err(error) => {
                    let reason = crate::masking::catalog_error(&sql, &error.to_string());
                    tracing::warn!(%reason, "cannot read masks and SPARSE");
                    return Some(Err(self.error_for_agent(profile, &sql, reason)));
                }
            };
            let found = rows
                .iter()
                .filter_map(|row| ColumnProperties::from_row(row));
            Some(Ok(found
                .map(|c| ((c.schema.clone(), c.table.clone(), c.column.clone()), c))
                .collect()))
        }

        async fn snapshot_schema_with_control(
            &self,
            profile: &ConnectionProfile,
            database: &str,
            label: &str,
            schema_filter: Option<&str>,
            tp: &TableRules,
            control: &McpExecControl,
        ) -> Result<crate::mcp::diff::SchemaSnapshot, String> {
            if control.is_cancelled() {
                return Err("Request cancelled by client.".into());
            }
            let mut snap = crate::mcp::diff::SchemaSnapshot {
                label: label.to_string(),
                tables: std::collections::BTreeMap::new(),
                unread: None,
            };
            let tables = self
                .services
                .metadata
                .list_tables(profile, database, None)
                .await
                .map_err(|e| e.to_string())?;
            let filter_norm = schema_filter.map(|s| s.trim().to_ascii_lowercase());
            let fks = self
                .services
                .metadata
                .list_foreign_keys(profile, database)
                .await
                .unwrap_or_default();
            let pk_rows = self
                .services
                .metadata
                .list_primary_keys(profile, database)
                .await
                .unwrap_or_default();
            let pk_map = group_primary_keys(&pk_rows);

            let filtered_tables: Vec<_> = tables
                .into_iter()
                .filter(|t| tp.allows_table(t.schema.as_deref(), &t.name))
                .filter(|t| match &filter_norm {
                    None => true,
                    Some(f) => t
                        .schema
                        .as_deref()
                        .is_some_and(|s| s.eq_ignore_ascii_case(f)),
                })
                .take(100)
                .collect();
            let total_tables = filtered_tables.len() as u64;
            let server = self.column_properties(profile, database).await;
            let server = server.map(|read| {
                read.unwrap_or_else(|reason| {
                    snap.unread = Some(reason);
                    std::collections::HashMap::new()
                })
            });

            for (idx, t) in filtered_tables.into_iter().enumerate() {
                if control.is_cancelled() {
                    return Err("Request cancelled by client.".into());
                }
                let schema_arg = t.schema.as_deref().unwrap_or("");
                let qname = t.qualified_name();
                control.report(
                    idx as u64,
                    Some(total_tables),
                    format!("Inspecting {label}: {qname}"),
                );
                let cols = self
                    .services
                    .metadata
                    .list_columns(profile, database, schema_arg, &t.name)
                    .await
                    .unwrap_or_default()
                    .into_iter()
                    .map(|c| {
                        let (data_type, nullable) = parse_column_detail(c.detail.as_deref());
                        let server = server.as_ref().map(|known| {
                            let key = (schema_arg.to_string(), t.name.clone(), c.name.clone());
                            known.get(&key).cloned().unwrap_or_default()
                        });
                        crate::mcp::diff::ColumnSnapshot {
                            name: c.name,
                            data_type,
                            nullable,
                            server,
                        }
                    })
                    .collect();
                let pk = pk_map
                    .get(&qname.to_ascii_lowercase())
                    .or_else(|| pk_map.get(&t.name.to_ascii_lowercase()))
                    .cloned()
                    .unwrap_or_default();
                let mut idx_map = std::collections::BTreeMap::new();
                if let Ok(idxs) = self
                    .services
                    .metadata
                    .list_indexes(profile, database, schema_arg, &t.name)
                    .await
                {
                    for idx in idxs {
                        let (icols, _, _) = parse_index_detail(idx.detail.as_deref());
                        idx_map.insert(idx.name, icols);
                    }
                }
                let mut fk_set = std::collections::BTreeSet::new();
                for fk in &fks {
                    if fk.from_table.eq_ignore_ascii_case(&t.name)
                        && (schema_arg.is_empty()
                            || fk.from_schema.is_empty()
                            || fk.from_schema.eq_ignore_ascii_case(schema_arg))
                    {
                        fk_set.insert(format!(
                            "{}({} -> {}.{})",
                            fk.constraint_name, fk.from_column, fk.to_table, fk.to_column
                        ));
                    }
                }
                snap.tables.insert(
                    qname,
                    crate::mcp::diff::TableSnapshotInfo {
                        columns: cols,
                        primary_key: pk,
                        indexes: idx_map,
                        foreign_keys: fk_set,
                    },
                );
            }
            Ok(snap)
        }

        #[allow(clippy::too_many_arguments)]
        async fn build_table_profile_output(
            &self,
            connection: &str,
            profile: &ConnectionProfile,
            database: &str,
            table: &str,
            sample_limit: usize,
            pii_policy: &PiiPolicy,
            control: &McpExecControl,
        ) -> Result<ToolOutput, String> {
            if control.is_cancelled() {
                return Err("Request cancelled by client.".into());
            }
            control.report(0, Some(3), format!("Sampling {table}"));
            let sample_sql = build_sample_rows_sql(profile.database_type, table, sample_limit)?;
            if profile.database_type.is_kql() {
                let session = self.session_for(profile, false);
                Box::pin(self.check_kusto_rules(&session, &sample_sql)).await?;
            } else if profile.database_type.is_dax() {
                let tp = self.table_rules(&self.policy.load(), profile);
                self.check_sql_tables_allowed(&tp, profile, &sample_sql)
                    .await?;
            }
            let (cols, mut rows, truncated) = self
                .collect_readonly_cells_with_control(profile, &sample_sql, sample_limit, control)
                .await?;
            // Mask PII values BEFORE profiling so sensitive values never leak
            // into top values or samples.
            let mask_summary = mask_cell_rows(&cols, &mut rows, pii_policy);
            let completeness = if truncated {
                crate::analytics::Completeness::Truncated {
                    cap: sample_limit as u64,
                }
            } else {
                crate::analytics::Completeness::Complete
            };
            control.report(1, Some(3), format!("Counting rows in {table}"));
            let total_rows = if truncated {
                let count_sql = build_count_query(profile.database_type, table).ok();
                if let Some(csql) = count_sql {
                    match self.collect_counts(profile, &csql, control).await {
                        Ok((_, crows, _)) => crows.first().and_then(|r| match r.first() {
                            Some(sqlly_core::CellValue::I64(n)) if *n >= 0 => Some(*n as u64),
                            Some(sqlly_core::CellValue::String(s)) => s.parse::<u64>().ok(),
                            _ => None,
                        }),
                        Err(_) => None,
                    }
                } else {
                    None
                }
            } else {
                Some(rows.len() as u64)
            };

            if control.is_cancelled() {
                return Err("Request cancelled by client.".into());
            }
            control.report(2, Some(3), format!("Computing profile for {table}"));
            let (profile_data, anomalies) =
                crate::mcp::profile::build_table_profile(&cols, &rows, completeness);
            let mut text = crate::mcp::profile::format_table_profile(
                connection,
                database,
                table,
                total_rows,
                &profile_data,
                &anomalies,
            );
            if let Some(note) = format_pii_note(&mask_summary) {
                text.push_str("\n\n");
                text.push_str(&note);
            }
            control.report(3, Some(3), format!("Profile complete for {table}"));
            let structured = json!({
                "connection": connection,
                "database": database,
                "table": table,
                "total_rows": total_rows,
                "sampled_rows": rows.len(),
                "truncated": truncated,
                "columns": profile_data.columns.iter().map(|c| json!({
                    "name": c.name,
                    "data_type": c.data_type,
                    "count": c.count,
                    "null_count": c.null_count,
                    "null_rate": c.null_rate,
                    "distinct": c.distinct,
                    "uniqueness": c.uniqueness,
                })).collect::<Vec<_>>(),
                "anomalies": anomalies.iter().map(|a| json!({
                    "column": a.column,
                    "kind": a.kind.label(),
                    "detail": a.detail,
                })).collect::<Vec<_>>(),
                "masked_columns": mask_summary.masked_columns,
                "masked_cells": mask_summary.masked_cells,
            });
            Ok(ToolOutput { text, structured })
        }

        async fn fetch_object_ddl(
            &self,
            profile: &ConnectionProfile,
            database: &str,
            object: &str,
            kind: Option<&str>,
        ) -> Result<String, String> {
            use sqlly_intel::intellisense::{ClickedRole, NavigationTarget, RoutineKind};
            // Its measures come with their formulas, which can name any table.
            if profile.database_type.is_dax()
                && !self.table_rules(&self.policy.load(), profile).is_empty()
            {
                return Err(
                    "refused: the MCP table policy limits this connection, and the definition of \
                     a table of a semantic model can name tables that it hides"
                        .into(),
                );
            }
            let (schema_opt, bare) = split_schema_object(object);
            let schema = schema_opt.unwrap_or("").to_string();
            let name = bare.to_string();
            let target = match kind.map(|k| k.trim().to_ascii_lowercase()).as_deref() {
                Some("view" | "materialized_view") => NavigationTarget::Table {
                    catalog: None,
                    schema,
                    name,
                    clicked: ClickedRole::View,
                },
                Some("procedure" | "proc") => NavigationTarget::Routine {
                    catalog: None,
                    schema,
                    name,
                    kind: RoutineKind::Procedure,
                    clicked: ClickedRole::Procedure,
                },
                Some("function" | "func") => NavigationTarget::Routine {
                    catalog: None,
                    schema,
                    name,
                    kind: RoutineKind::Function,
                    clicked: ClickedRole::Function,
                },
                Some("type") => NavigationTarget::Type {
                    catalog: None,
                    schema,
                    name,
                },
                _ => NavigationTarget::Table {
                    catalog: None,
                    schema,
                    name,
                    clicked: ClickedRole::Table,
                },
            };
            // Written from the system catalog, which a scoped query cannot
            // read, so the object is judged first.
            let mut queries = &self.services.queries;
            if let Some(agent) = &self.agent {
                if !matches!(target, NavigationTarget::Table { .. })
                    && agent.gate.restricts_objects()?
                {
                    return Err("refused: definitions of routines and types are not available to an agent key that is limited to some tables or columns".into());
                }
                agent
                    .gate
                    .sees_whole(
                        agent.unscoped.metadata.as_ref(),
                        profile,
                        database,
                        schema_opt.unwrap_or_default(),
                        bare,
                    )
                    .await?;
                queries = &agent.unscoped.queries;
            }
            let doc = crate::ddl::fetch_ddl_document(queries.as_ref(), profile, database, &target)
                .await
                .map_err(|e| e.to_string())?;
            if let Some(err) = doc.error {
                return Err(err);
            }
            if let Some(src) = doc.sources.first() {
                if let Some(agent) = &self.agent {
                    agent
                        .gate
                        .admit_definition(
                            agent.unscoped.metadata.as_ref(),
                            profile,
                            database,
                            &src.body,
                        )
                        .await?;
                }
                Ok(src.body.clone())
            } else {
                Err(format!("no DDL returned for `{object}`"))
            }
        }
    }

    /// Stops a statement whose reader went away, as when a request times out
    /// or its client leaves. Clear `task_id` once the statement has ended.
    struct CancelOnDrop {
        queries: Arc<dyn crate::query::QueryExecutor>,
        task_id: Option<String>,
    }

    impl Drop for CancelOnDrop {
        fn drop(&mut self) {
            if let Some(task_id) = self.task_id.take()
                && let Ok(runtime) = tokio::runtime::Handle::try_current()
            {
                let queries = self.queries.clone();
                runtime.spawn(async move {
                    let _ = queries.cancel(&task_id).await;
                });
            }
        }
    }

    fn hydrate_runtime_auth(mut runtime: ConnectionProfile) -> Result<ConnectionProfile, String> {
        if matches!(
            runtime.authentication,
            AuthenticationType::EntraBrowser | AuthenticationType::EntraDeviceCode
        ) {
            let token = runtime
                .runtime_entra_access_token
                .clone()
                .or_else(|| std::env::var("SQLLY_ENTRA_ACCESS_TOKEN").ok());
            if token.is_none() {
                return Err(
                    "this connection needs an interactive Entra sign-in; open it in SQLLY first"
                        .into(),
                );
            }
            runtime.runtime_entra_access_token = token;
            return Ok(runtime);
        }
        if runtime.authentication.is_pg_oauth_device_flow()
            && runtime.runtime_cloud_iam_token.is_none()
        {
            let token = std::env::var("SQLLY_PG_OAUTH_TOKEN").ok().ok_or_else(|| {
                "this connection needs an interactive OAuth sign-in; open it in SQLLY first, or set SQLLY_PG_OAUTH_TOKEN"
                    .to_string()
            })?;
            runtime.runtime_cloud_iam_token = Some(token);
        }
        if runtime.needs_cloud_iam_token() && runtime.runtime_cloud_iam_token.is_none() {
            if let Ok(token) = std::env::var("SQLLY_CLOUD_IAM_TOKEN") {
                runtime.runtime_cloud_iam_token = Some(token);
            } else {
                let runtime_ref = runtime.clone();
                let token = tokio::task::block_in_place(|| {
                    tokio::runtime::Handle::current().block_on(async {
                        crate::cloud_auth::token_for_profile(&runtime_ref).await
                    })
                })
                .map_err(|error| error.to_string())?
                .expect("iam profile");
                runtime.runtime_cloud_iam_token = Some(token.value);
            }
            return Ok(runtime);
        }
        hydrate_profile(runtime)
    }

    fn cap_chars(text: &str, max_chars: usize) -> String {
        if text.chars().count() <= max_chars {
            text.to_string()
        } else {
            let mut out: String = text.chars().take(max_chars).collect();
            out.push('…');
            out
        }
    }

    /// Refuse a tool that writes SQL of its own on a semantic model.
    fn refuse_on_a_model(tool: &str, profile: &ConnectionProfile) -> Result<(), String> {
        if profile.database_type.is_dax() {
            return Err(format!(
                "refused: {tool} writes SQL, and a semantic model takes DAX; use run_readonly_query"
            ));
        }
        Ok(())
    }

    fn build_sample_rows_sql(
        db: DatabaseType,
        table: &str,
        limit: usize,
    ) -> Result<String, String> {
        let trimmed = table.trim();
        if trimmed.is_empty() || trimmed.chars().any(|c| c.is_control()) {
            return Err("refused: invalid table name".into());
        }
        if db.is_kql() {
            // A Kusto name may hold dots, so it is taken whole.
            return Ok(crate::mcp::kusto::sample_kql(trimmed, limit));
        }
        if db.is_dax() {
            return Ok(crate::agent_tools::sample_dax(trimmed, limit));
        }
        let parts: Vec<&str> = trimmed.split('.').collect();
        if parts.len() > 3 || parts.iter().any(|p| p.trim().is_empty()) {
            return Err("refused: invalid table name".into());
        }
        let quoted = parts
            .into_iter()
            .map(|part| {
                let bare = part
                    .trim()
                    .trim_matches(|c| matches!(c, '"' | '`' | '[' | ']'));
                db.quote_identifier(bare)
            })
            .collect::<Vec<_>>()
            .join(".");
        let sql = match db.connection_kind() {
            sqlly_core::ConnectionKind::Tds => format!("SELECT TOP {limit} * FROM {quoted}"),
            sqlly_core::ConnectionKind::OracleNet => {
                format!("SELECT * FROM {quoted} FETCH FIRST {limit} ROWS ONLY")
            }
            _ => format!("SELECT * FROM {quoted} LIMIT {limit}"),
        };
        Ok(sql)
    }

    fn quote_table_path(db: DatabaseType, table: &str) -> Result<String, String> {
        let trimmed = table.trim();
        if trimmed.is_empty() || trimmed.chars().any(|c| c.is_control()) {
            return Err("refused: invalid table name".into());
        }
        if db.is_kql() {
            // A Kusto name may hold dots, so it is taken whole.
            return Ok(sqlly_intel::metadata::kusto_dialect::kql_name(trimmed));
        }
        let parts: Vec<&str> = trimmed.split('.').collect();
        if parts.len() > 3 || parts.iter().any(|p| p.trim().is_empty()) {
            return Err("refused: invalid table name".into());
        }
        Ok(parts
            .into_iter()
            .map(|part| {
                let bare = part
                    .trim()
                    .trim_matches(|c| matches!(c, '"' | '`' | '[' | ']'));
                db.quote_identifier(bare)
            })
            .collect::<Vec<_>>()
            .join("."))
    }

    fn build_count_query(db: DatabaseType, table: &str) -> Result<String, String> {
        if db.is_dax() {
            let name = crate::agent_tools::model_table(table);
            return Ok(sqlly_intel::semantic_model::answer::count_query(name));
        }
        let quoted = quote_table_path(db, table)?;
        Ok(format!("SELECT COUNT(*) FROM {quoted}"))
    }

    fn build_ordered_select_sql(
        db: DatabaseType,
        table: &str,
        key_columns: &[String],
        limit: usize,
    ) -> String {
        let quoted_table =
            quote_table_path(db, table).unwrap_or_else(|_| db.quote_identifier(table));
        let order_by: Vec<String> = key_columns
            .iter()
            .map(|k| {
                let bare = k
                    .trim()
                    .trim_matches(|c| matches!(c, '"' | '`' | '[' | ']'));
                format!("{} ASC", db.quote_identifier(bare))
            })
            .collect();
        let order_clause = order_by.join(", ");
        match db.connection_kind() {
            sqlly_core::ConnectionKind::Tds => {
                format!("SELECT TOP {limit} * FROM {quoted_table} ORDER BY {order_clause}")
            }
            sqlly_core::ConnectionKind::OracleNet => {
                format!(
                    "SELECT * FROM {quoted_table} ORDER BY {order_clause} FETCH FIRST {limit} ROWS ONLY"
                )
            }
            _ => format!("SELECT * FROM {quoted_table} ORDER BY {order_clause} LIMIT {limit}"),
        }
    }

    fn split_schema_object(raw: &str) -> (Option<&str>, &str) {
        let trimmed = raw.trim();
        if let Some((sc, name)) = trimmed.rsplit_once('.') {
            (
                Some(
                    sc.trim()
                        .trim_matches(|c| matches!(c, '"' | '`' | '[' | ']')),
                ),
                name.trim()
                    .trim_matches(|c| matches!(c, '"' | '`' | '[' | ']')),
            )
        } else {
            (
                None,
                trimmed.trim_matches(|c| matches!(c, '"' | '`' | '[' | ']')),
            )
        }
    }

    fn parse_index_detail(detail: Option<&str>) -> (Vec<String>, bool, bool) {
        let Some(raw) = detail else {
            return (Vec::new(), false, false);
        };
        let upper = raw.to_ascii_uppercase();
        let is_primary = upper.contains("PRIMARY") || upper.contains("PK");
        let is_unique = is_primary || upper.contains("UNIQUE");
        let cols_part = if let Some(start) = raw.find('(')
            && let Some(end) = raw[start + 1..].find(')')
        {
            &raw[start + 1..start + 1 + end]
        } else {
            raw
        };
        let cols: Vec<String> = cols_part
            .split(',')
            .map(|c| {
                c.split_whitespace()
                    .next()
                    .unwrap_or("")
                    .trim_matches(|ch| matches!(ch, '"' | '`' | '[' | ']'))
                    .to_string()
            })
            .filter(|c| {
                !c.is_empty()
                    && !matches!(
                        c.to_ascii_uppercase().as_str(),
                        "UNIQUE" | "PRIMARY" | "NONCLUSTERED" | "CLUSTERED" | "BTREE" | "HASH"
                    )
            })
            .collect();
        (cols, is_unique, is_primary)
    }

    fn group_primary_keys(
        rows: &[crate::metadata::PrimaryKeyRow],
    ) -> std::collections::BTreeMap<String, Vec<String>> {
        let mut grouped: std::collections::BTreeMap<String, Vec<(i64, String)>> =
            std::collections::BTreeMap::new();
        for row in rows {
            let key = if row.schema.is_empty() {
                row.table.to_ascii_lowercase()
            } else {
                format!("{}.{}", row.schema, row.table).to_ascii_lowercase()
            };
            grouped
                .entry(key)
                .or_default()
                .push((row.key_ordinal, row.column.clone()));
            if !row.schema.is_empty() {
                grouped
                    .entry(row.table.to_ascii_lowercase())
                    .or_default()
                    .push((row.key_ordinal, row.column.clone()));
            }
        }
        grouped
            .into_iter()
            .map(|(k, mut v)| {
                v.sort_by_key(|(ord, _)| *ord);
                v.dedup_by(|a, b| a.1.eq_ignore_ascii_case(&b.1));
                (k, v.into_iter().map(|(_, c)| c).collect())
            })
            .collect()
    }

    /// `text` up to the first comma that is not inside parentheses or quotes, as
    /// in `decimal(10,2), nullable` and `enum('a,b')`.
    fn first_part(text: &str) -> &str {
        let (mut depth, mut quoted) = (0usize, false);
        for (at, c) in text.char_indices() {
            match c {
                '\'' => quoted = !quoted,
                _ if quoted => {}
                '(' => depth += 1,
                ')' => depth = depth.saturating_sub(1),
                ',' if depth == 0 => return &text[..at],
                _ => {}
            }
        }
        text
    }

    fn parse_column_detail(detail: Option<&str>) -> (String, bool) {
        let Some(raw) = detail else {
            return ("unknown".into(), true);
        };
        let upper = raw.to_ascii_uppercase();
        let nullable = !upper.contains("NOT NULL");
        let ty = first_part(raw)
            .replace("NOT NULL", "")
            .replace("not null", "")
            .replace("NULL", "")
            .replace("null", "")
            .trim()
            .to_string();
        (if ty.is_empty() { "unknown".into() } else { ty }, nullable)
    }

    pub(crate) fn plan_dialect_for(db: DatabaseType) -> Option<sqlly_intel::plans::PlanDialect> {
        use sqlly_intel::plans::PlanDialect;
        use sqlly_lang::sqlmodel::Dialect;
        match db {
            DatabaseType::DuckDb => Some(PlanDialect::DuckDb),
            DatabaseType::ClickHouse => Some(PlanDialect::ClickHouse),
            DatabaseType::MariaDb => Some(PlanDialect::MariaDb),
            // Its family is only that of its metadata types.
            DatabaseType::AnalysisServices => None,
            _ => match db.family() {
                Dialect::SqlServer => Some(PlanDialect::SqlServer),
                Dialect::Postgres => Some(PlanDialect::Postgres),
                Dialect::MySql => Some(PlanDialect::MySql),
                Dialect::Sqlite => Some(PlanDialect::Sqlite),
                Dialect::Oracle => Some(PlanDialect::Oracle),
            },
        }
    }

    /// A plan as an agent may see it.
    pub(in crate::mcp) enum PlanForAgent {
        /// It cannot hold a masked value. `plans` is empty when SQLly could
        /// not read `doc`.
        Whole {
            doc: String,
            plans: Vec<sqlly_intel::plans::ExecutionPlan>,
        },
        /// Without the values that `sql` does not say itself.
        Masked(Vec<sqlly_intel::plans::ExecutionPlan>),
        /// It may hold masked values that cannot be told from the rest.
        LeftOut,
    }

    impl PlanForAgent {
        /// The plans to describe, if there are any.
        fn plans(&self) -> Option<&[sqlly_intel::plans::ExecutionPlan]> {
            match self {
                Self::Whole { plans, .. } | Self::Masked(plans) if !plans.is_empty() => Some(plans),
                _ => None,
            }
        }

        /// The document itself, or why it is not here.
        fn raw(&self) -> &str {
            match self {
                Self::Whole { doc, .. } => doc,
                Self::Masked(_) => RAW_PLAN_LEFT_OUT,
                Self::LeftOut => PLAN_LEFT_OUT,
            }
        }
    }

    const RAW_PLAN_LEFT_OUT: &str = "The raw plan is left out: the statement can read a masked column, and a raw plan can quote stored values.";
    pub(in crate::mcp) const PLAN_LEFT_OUT: &str = "The plan is left out: the statement can read a masked column, and SQLly could not tell the stored values in this plan from the rest.";

    fn format_parsed_plans(plans: &[sqlly_intel::plans::ExecutionPlan]) -> String {
        let mut sections = Vec::new();
        for (idx, plan) in plans.iter().enumerate() {
            let mut lines = Vec::new();
            if plans.len() > 1 {
                lines.push(format!("Statement {}:", idx + 1));
            }
            let findings = sqlly_intel::plans::findings_for_plan(plan);
            if !findings.is_empty() {
                lines.push("Findings:".into());
                for finding in findings {
                    lines.push(format!(
                        "- [{:?}] {} — {}",
                        finding.severity, finding.summary, finding.action
                    ));
                }
            }
            let rows = sqlly_intel::plans::operator_rows(plan);
            if !rows.is_empty() {
                lines.push("Operators:".into());
                for row in rows.into_iter().take(60) {
                    lines.push(format!("- {}: {}", row.title, row.summary));
                }
            }
            sections.push(lines.join("\n"));
        }
        sections.join("\n\n")
    }

    const BYTES_PER_TIB: f64 = 1_099_511_627_776.0;

    /// Structured scan/cost estimate returned by `estimate_query`.
    #[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
    pub struct QueryEstimate {
        pub engine: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub bytes_processed: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub estimated_cost_usd: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub accuracy: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub statement_type: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub referenced_tables: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub cache_enabled: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub maximum_bytes_billed: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub over_cap: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub location: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub partitions_assigned: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub partitions_total: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub bytes_assigned: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub error: Option<QueryEstimateError>,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct QueryEstimateError {
        pub message: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub line: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub column: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub reason: Option<String>,
    }

    fn bigquery_cents_per_tib(profile: &ConnectionProfile) -> Option<u32> {
        match &profile.warehouse {
            Some(WarehouseSettings::BigQuery(bq)) => bq.cents_per_tib,
            _ => None,
        }
    }

    fn estimate_cost_usd(bytes: Option<u64>, cents_per_tib: Option<u32>) -> Option<f64> {
        let bytes = bytes?;
        let cents = cents_per_tib?;
        Some((bytes as f64 / BYTES_PER_TIB) * (f64::from(cents) / 100.0))
    }

    fn merge_server_statistics(acc: &mut Option<ServerStatistics>, incoming: ServerStatistics) {
        match acc {
            None => *acc = Some(incoming),
            Some(target) => {
                if incoming.request_id.is_some() {
                    target.request_id = incoming.request_id;
                }
                if incoming.server_duration_ms.is_some() {
                    target.server_duration_ms = incoming.server_duration_ms;
                }
                if incoming.bytes_scanned.is_some() {
                    target.bytes_scanned = incoming.bytes_scanned;
                }
                if incoming.bytes_billed.is_some() {
                    target.bytes_billed = incoming.bytes_billed;
                }
                if incoming.slot_ms.is_some() {
                    target.slot_ms = incoming.slot_ms;
                }
                if incoming.cache_hit.is_some() {
                    target.cache_hit = incoming.cache_hit;
                }
                if incoming.compute_name.is_some() {
                    target.compute_name = incoming.compute_name;
                }
                if !incoming.raw_json.is_empty() {
                    target.raw_json = incoming.raw_json;
                }
            }
        }
    }

    fn mcp_warehouse_stats(
        stats: &ServerStatistics,
        profile: &ConnectionProfile,
    ) -> Option<McpWarehouseStats> {
        let estimated_cost_usd =
            estimate_cost_usd(stats.bytes_billed, bigquery_cents_per_tib(profile));
        let out = McpWarehouseStats {
            query_id: stats.request_id.clone(),
            bytes_billed: stats.bytes_billed,
            bytes_scanned: stats.bytes_scanned,
            slot_ms: stats.slot_ms,
            cache_hit: stats.cache_hit,
            estimated_cost_usd,
        };
        if out.query_id.is_none()
            && out.bytes_billed.is_none()
            && out.bytes_scanned.is_none()
            && out.slot_ms.is_none()
            && out.cache_hit.is_none()
            && out.estimated_cost_usd.is_none()
        {
            None
        } else {
            Some(out)
        }
    }

    pub fn estimate_from_bigquery_dry_run(
        dry: &sqlly_engines::bigquery::job::DryRun,
        profile: &ConnectionProfile,
    ) -> QueryEstimate {
        use sqlly_engines::bigquery::job::Accuracy;
        let bq = match &profile.warehouse {
            Some(WarehouseSettings::BigQuery(bq)) => Some(bq),
            _ => None,
        };
        let max_bytes = bq.and_then(|s| s.maximum_bytes_billed);
        let over_cap = match (dry.bytes_processed, max_bytes) {
            (Some(bytes), Some(cap)) => Some(bytes > cap),
            _ => None,
        };
        let accuracy = match dry.accuracy {
            Accuracy::Precise => "precise",
            Accuracy::LowerBound => "lower_bound",
            Accuracy::UpperBound => "upper_bound",
            Accuracy::Unknown => "unknown",
        };
        let referenced_tables = dry
            .referenced_tables
            .iter()
            .map(|t| format!("{}.{}.{}", t.project, t.dataset, t.name))
            .collect();
        let error = dry.error.as_ref().map(|err| QueryEstimateError {
            message: err.message.clone(),
            line: err.position.map(|p| p.line),
            column: err.position.map(|p| p.column),
            reason: (!err.reason.is_empty()).then(|| err.reason.clone()),
        });
        QueryEstimate {
            engine: "bigquery".into(),
            bytes_processed: dry.bytes_processed,
            estimated_cost_usd: estimate_cost_usd(
                dry.bytes_processed,
                bq.and_then(|s| s.cents_per_tib),
            ),
            accuracy: Some(accuracy.into()),
            statement_type: dry.statement_type.clone(),
            referenced_tables,
            cache_enabled: Some(bq.and_then(|s| s.use_query_cache).unwrap_or(true)),
            maximum_bytes_billed: max_bytes,
            over_cap,
            location: dry.location.clone(),
            partitions_assigned: None,
            partitions_total: None,
            bytes_assigned: None,
            error,
        }
    }

    /// `EXPLAIN` covers one statement. A second one would run, and its rows would
    /// come back in the plan without masking.
    fn check_one_statement_to_explain(db: DatabaseType, sql: &str) -> Result<(), String> {
        if sqlly_intel::query::safety::is_single_statement_for(db, sql) {
            Ok(())
        } else {
            Err("refused: only a single statement can be explained".into())
        }
    }

    pub fn snowflake_explain_json_sql(sql: &str) -> Result<String, String> {
        let trimmed = sql.trim().trim_end_matches(';').trim();
        if trimmed.is_empty() {
            return Err("SQL is empty".into());
        }
        let upper = trimmed.to_ascii_uppercase();
        if upper.starts_with("EXPLAIN USING JSON ") || upper.starts_with("EXPLAIN USING JSON\n") {
            Ok(trimmed.to_string())
        } else {
            Ok(format!("EXPLAIN USING JSON {trimmed}"))
        }
    }

    pub fn parse_snowflake_explain_json(raw: &str) -> Result<QueryEstimate, String> {
        let value: serde_json::Value = serde_json::from_str(raw)
            .map_err(|err| format!("failed to parse Snowflake EXPLAIN JSON: {err}"))?;
        let global = &value["GlobalStats"];
        let partitions_total = global["partitionsTotal"].as_u64();
        let partitions_assigned = global["partitionsAssigned"].as_u64();
        let bytes_assigned = global["bytesAssigned"].as_u64();
        let mut tables = std::collections::BTreeSet::new();
        if let Some(ops) = value["Operations"].as_array() {
            for group in ops {
                if let Some(items) = group.as_array() {
                    for op in items {
                        if let Some(objects) = op["objects"].as_array() {
                            for obj in objects {
                                if let Some(name) = obj.as_str()
                                    && !name.is_empty()
                                {
                                    tables.insert(name.to_string());
                                }
                            }
                        }
                    }
                }
            }
        }
        Ok(QueryEstimate {
            engine: "snowflake".into(),
            bytes_processed: bytes_assigned,
            estimated_cost_usd: None,
            accuracy: None,
            statement_type: None,
            referenced_tables: tables.into_iter().collect(),
            cache_enabled: None,
            maximum_bytes_billed: None,
            over_cap: None,
            location: None,
            partitions_assigned,
            partitions_total,
            bytes_assigned,
            error: None,
        })
    }

    const MAX_SESSION_LOG: usize = 5_000;

    fn hide_columns(rows: &mut [Vec<String>], hidden: &[bool]) {
        for row in rows {
            for (cell, hidden) in row.iter_mut().zip(hidden) {
                if *hidden && cell != "NULL" {
                    *cell = MASKED.to_string();
                }
            }
        }
    }

    /// Refuse `sql` unless everything in it is a read on this engine.
    pub(in crate::mcp) fn check_read_only(
        profile: &ConnectionProfile,
        sql: &str,
    ) -> Result<(), String> {
        if profile.database_type.is_command_engine() {
            // Redis: commands are judged by name, not by the SQL SELECT-only
            // parser.
            if let Some((line, name)) = sqlly_intel::query::safety::redis::first_write_command(sql)
            {
                return Err(format!(
                    "refused: line {line}: {name} is not a read-only Redis command"
                ));
            }
            return Ok(());
        }
        if profile.database_type.is_kql() {
            return crate::kusto_agent::check(
                sql,
                profile.database.as_deref(),
                crate::kusto_agent::Commands::Show,
            );
        }
        // Judged as the connection's engine reads the SQL: every statement it
        // would run, under every lexical reading (sql_mode, executable
        // comments, …).
        let classification = classify_select_only_for(profile.database_type, sql);
        if classification.select_only {
            return Ok(());
        }
        let reason = classification
            .reason
            .unwrap_or_else(|| "not a SELECT".into());
        Err(format!("refused: {reason}"))
    }

    pub(in crate::mcp) fn resolve_connection<'a>(
        store: &'a StoreView,
        connection: &str,
    ) -> Result<&'a ConnectionProfile, String> {
        if let Ok(id) = Uuid::parse_str(connection)
            && let Some(profile) = store.profile(id)
        {
            return Ok(profile);
        }
        store
            .profile_by_name(connection)
            .ok_or_else(|| "unknown connection; call list_connections".to_string())
    }

    pub(crate) fn default_schema(profile: &ConnectionProfile) -> String {
        use sqlly_lang::sqlmodel::DatabaseType;
        match profile.database_type {
            DatabaseType::SqlServer | DatabaseType::AzureSqlDatabase => "dbo".into(),
            DatabaseType::Postgres => "public".into(),
            DatabaseType::MySql | DatabaseType::MariaDb => {
                profile.database.clone().unwrap_or_else(|| "mysql".into())
            }
            DatabaseType::Sqlite => "main".into(),
            other => other.default_schema().unwrap_or("dbo").to_string(),
        }
    }

    fn format_schema_line(schema: &str, name: &str, columns: &[MetadataNode]) -> String {
        let cols = columns
            .iter()
            .map(|col| format!("{} {}", col.name, col.detail.as_deref().unwrap_or("")))
            .collect::<Vec<_>>()
            .join(", ");
        format!("{schema}.{name}({cols})")
    }

    pub(in crate::mcp) fn cell_to_string(cell: &CellValue) -> String {
        match cell {
            CellValue::Null => "NULL".into(),
            CellValue::Bool(b) => b.to_string(),
            CellValue::I64(n) => n.to_string(),
            CellValue::F64(n) => n.to_string(),
            CellValue::String(s) => s.clone(),
            CellValue::Bytes(b) => format!("<bytes {}>", b.len()),
        }
    }

    pub(in crate::mcp) fn format_pii_note(summary: &MaskSummary) -> Option<String> {
        if summary.masked_cells == 0 {
            return None;
        }
        Some(format!(
            "_PII masking active: redacted {} cell(s) across columns: {}_",
            summary.masked_cells,
            summary.masked_columns.join(", ")
        ))
    }

    fn mask_cell_rows(
        columns: &[sqlly_core::ResultColumn],
        rows: &mut [Vec<CellValue>],
        policy: &PiiPolicy,
    ) -> MaskSummary {
        if !policy.enabled {
            return MaskSummary {
                masked_columns: Vec::new(),
                masked_cells: 0,
            };
        }
        let mut masked_cells = 0usize;
        let mut col_flags = vec![false; columns.len()];
        for row in rows.iter_mut() {
            for (idx, cell) in row.iter_mut().enumerate() {
                if matches!(cell, CellValue::Null) {
                    continue;
                }
                let col_name = columns.get(idx).map(|c| c.name.as_str());
                let raw = cell_to_string(cell);
                let (masked, changed) = crate::mcp::pii::mask_value(&raw, col_name, policy);
                if changed {
                    *cell = CellValue::String(masked);
                    masked_cells += 1;
                    if let Some(flag) = col_flags.get_mut(idx) {
                        *flag = true;
                    }
                }
            }
        }
        let masked_columns = columns
            .iter()
            .enumerate()
            .filter(|(i, _)| col_flags.get(*i).copied().unwrap_or(false))
            .map(|(_, c)| c.name.clone())
            .collect();
        MaskSummary {
            masked_columns,
            masked_cells,
        }
    }

    fn merge_mask_summaries(mut left: MaskSummary, right: MaskSummary) -> MaskSummary {
        left.masked_cells += right.masked_cells;
        for col in right.masked_columns {
            if !left.masked_columns.iter().any(|c| c == &col) {
                left.masked_columns.push(col);
            }
        }
        left
    }

    /// The table lists for queries of which only the server's name is known.
    #[derive(Default)]
    pub(in crate::mcp) struct SharedText {
        /// Whether there is any list.
        any: bool,
        /// Server and name of each: the history has the one, a file in the
        /// library the other.
        connections: Vec<([String; 2], sqlly_core::DatabaseType, TableRules)>,
    }

    impl SharedText {
        /// Every connection to that server has to allow the query, or every
        /// connection if the query was saved without one. That of a server
        /// that no connection has any more is not shown.
        pub(in crate::mcp) fn show(&self, server: &str, database: Option<&str>, sql: &str) -> bool {
            if !self.any {
                return true;
            }
            let mut own = self
                .connections
                .iter()
                .filter(|(names, ..)| {
                    server.is_empty() || names.iter().any(|own| own.eq_ignore_ascii_case(server))
                })
                .peekable();
            own.peek().is_some()
                && own.all(|(_, engine, rules)| {
                    rules.is_empty() || TableLists::may_share(&rules.policy, *engine, database, sql)
                })
        }
    }

    fn rows_to_json_objects(columns: &[String], rows: &[Vec<String>]) -> Vec<serde_json::Value> {
        rows.iter()
            .map(|row| {
                let mut map = serde_json::Map::with_capacity(columns.len());
                for (idx, col) in columns.iter().enumerate() {
                    let val = row.get(idx).cloned().unwrap_or_default();
                    map.insert(col.clone(), serde_json::Value::String(val));
                }
                serde_json::Value::Object(map)
            })
            .collect()
    }

    fn schema_diff_to_json(report: &crate::mcp::diff::SchemaDiffReport) -> serde_json::Value {
        json!({
            "left_label": report.left_label,
            "right_label": report.right_label,
            "identical": report.is_identical(),
            "identical_tables": report.identical_tables,
            "unread_tables": report.unread_tables,
            "unread_reasons": report.unread_reasons,
            "ambiguous_tables": report.ambiguous_tables,
            "tables_only_left": report.tables_only_left,
            "tables_only_right": report.tables_only_right,
            "table_changes": report.table_changes.iter().map(|tc| json!({
                "table": tc.table,
                "columns_only_left": tc.columns_only_left,
                "columns_only_right": tc.columns_only_right,
                "column_changes": tc.column_changes.iter().map(|cc| json!({
                    "column": cc.column,
                    "left_type": cc.left_type,
                    "right_type": cc.right_type,
                    "left_nullable": cc.left_nullable,
                    "right_nullable": cc.right_nullable,
                })).collect::<Vec<_>>(),
                "primary_key_changed": tc.primary_key_changed.as_ref().map(|(l, r)| json!({"left": l, "right": r})),
                "indexes_only_left": tc.indexes_only_left,
                "indexes_only_right": tc.indexes_only_right,
                "fks_only_left": tc.fks_only_left,
                "fks_only_right": tc.fks_only_right,
                "column_notes": tc.column_notes,
                "ambiguous_columns": tc.ambiguous_columns,
            })).collect::<Vec<_>>(),
        })
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::metadata::MetadataService;
        use crate::query::QueryExecutor;
        use crate::{
            admin_tools::DefaultAdminToolsService, catalog::DefaultCatalogService,
            connection::DefaultConnectionManager, intellisense::DefaultIntellisense,
            row_editing::DefaultRowEditingService, tds_pool::TdsPool,
        };
        use async_trait::async_trait;
        use sqlly_core::ObjectKind;
        use sqlly_core::connection::ConnectionEnvironment;
        use sqlly_core::{ConnectionId, SecretProvider, SecretRef};
        use sqlly_lang::sqlmodel::DatabaseType;
        use std::sync::Mutex;
        use tokio::sync::mpsc;

        #[test]
        fn a_column_type_keeps_its_commas() {
            for (detail, data_type, nullable) in [
                ("decimal(10,2), not null", "decimal(10,2)", false),
                ("decimal(10,2), nullable", "decimal(10,2)", true),
                ("decimal(10, 2) NOT NULL", "decimal(10, 2)", false),
                ("int, not null, identity", "int", false),
                ("nvarchar(max), nullable", "nvarchar(max)", true),
                ("enum('a,b','c)'), nullable", "enum('a,b','c)')", true),
                ("Nullable(Decimal(10, 2))", "Nullable(Decimal(10, 2))", true),
            ] {
                let read = parse_column_detail(Some(detail));
                assert_eq!(read, (data_type.to_string(), nullable), "{detail}");
            }
            assert_eq!(parse_column_detail(None), ("unknown".to_string(), true));
        }

        struct MemStore(StoreView);
        impl StoreSource for MemStore {
            fn load(&self) -> Result<StoreView, String> {
                Ok(self.0.clone())
            }
        }

        struct MemPolicy(McpPolicy);
        impl PolicySource for MemPolicy {
            fn load(&self) -> McpPolicy {
                self.0.clone()
            }
        }

        // Test/diagnostic helper retained for future use.
        #[allow(dead_code)]
        struct CountingPolicy {
            loads: Mutex<Vec<McpPolicy>>,
            policies: Vec<McpPolicy>,
        }

        impl PolicySource for CountingPolicy {
            fn load(&self) -> McpPolicy {
                let index = self.loads.lock().unwrap().len();
                let policy = self
                    .policies
                    .get(index)
                    .or_else(|| self.policies.last())
                    .cloned()
                    .unwrap_or_default();
                self.loads.lock().unwrap().push(policy.clone());
                policy
            }
        }

        struct FakeMetadata {
            tables: Vec<MetadataNode>,
            columns: Vec<MetadataNode>,
        }

        #[async_trait]
        impl MetadataService for FakeMetadata {
            async fn list_schemas(
                &self,
                _profile: &ConnectionProfile,
                _database: &str,
            ) -> sqlly_core::StudioResult<Vec<String>> {
                Ok(vec![])
            }

            async fn list_tables(
                &self,
                _profile: &ConnectionProfile,
                _database: &str,
                _schema: Option<&str>,
            ) -> sqlly_core::StudioResult<Vec<MetadataNode>> {
                Ok(self.tables.clone())
            }

            // A column called `users.email` is in that table only.
            async fn list_columns(
                &self,
                _profile: &ConnectionProfile,
                _database: &str,
                _schema: &str,
                object: &str,
            ) -> sqlly_core::StudioResult<Vec<MetadataNode>> {
                Ok(self
                    .columns
                    .iter()
                    .filter_map(|node| match node.name.split_once('.') {
                        Some((table, name)) => (table == object).then(|| MetadataNode {
                            name: name.to_string(),
                            ..node.clone()
                        }),
                        None => Some(node.clone()),
                    })
                    .collect())
            }

            async fn list_views(
                &self,
                _profile: &ConnectionProfile,
                _database: &str,
                _schema: Option<&str>,
            ) -> sqlly_core::StudioResult<Vec<MetadataNode>> {
                Ok(vec![])
            }

            async fn list_programmable_objects(
                &self,
                _profile: &ConnectionProfile,
                _database: &str,
                _schema: Option<&str>,
            ) -> sqlly_core::StudioResult<Vec<MetadataNode>> {
                Ok(vec![])
            }

            async fn list_procedure_parameters(
                &self,
                _profile: &ConnectionProfile,
                _database: &str,
                _schema: &str,
                _object: &str,
            ) -> sqlly_core::StudioResult<Vec<crate::intellisense::procedures::ProcedureParameter>>
            {
                Ok(vec![])
            }

            async fn list_indexes(
                &self,
                _profile: &ConnectionProfile,
                _database: &str,
                _schema: &str,
                _table: &str,
            ) -> sqlly_core::StudioResult<Vec<MetadataNode>> {
                Ok(vec![])
            }

            async fn list_triggers(
                &self,
                _profile: &ConnectionProfile,
                _database: &str,
                _schema: &str,
                _table: &str,
            ) -> sqlly_core::StudioResult<Vec<MetadataNode>> {
                Ok(vec![])
            }

            async fn list_constraints(
                &self,
                _profile: &ConnectionProfile,
                _database: &str,
                _schema: &str,
                _table: &str,
            ) -> sqlly_core::StudioResult<Vec<MetadataNode>> {
                Ok(vec![])
            }

            async fn list_statistics(
                &self,
                _profile: &ConnectionProfile,
                _database: &str,
                _schema: &str,
                _table: &str,
            ) -> sqlly_core::StudioResult<Vec<MetadataNode>> {
                Ok(vec![])
            }
        }

        struct CapturingQueries {
            routes: Vec<(&'static str, usize)>,
            executed: Mutex<Vec<String>>,
            profiles: Mutex<Vec<ConnectionProfile>>,
            row_count: usize,
            long_cell: Option<String>,
        }

        #[async_trait]
        impl QueryExecutor for CapturingQueries {
            async fn execute(
                &self,
                profile: &ConnectionProfile,
                sql: &str,
                _row_buffer: usize,
            ) -> sqlly_core::StudioResult<crate::query::QueryHandle> {
                self.executed.lock().unwrap().push(sql.to_string());
                self.profiles.lock().unwrap().push(profile.clone());
                let (tx, rx) = mpsc::channel(16);
                let row_count = self
                    .routes
                    .iter()
                    .find(|(needle, _)| sql.contains(needle))
                    .map(|(_, count)| *count)
                    .unwrap_or(self.row_count);
                let long_cell = self.long_cell.clone();
                tokio::spawn(async move {
                    let _ = tx
                        .send(QueryEvent::ResultSet {
                            index: 0,
                            columns: vec![sqlly_core::ResultColumn {
                                name: "c".into(),
                                data_type: "text".into(),
                                nullable: true,
                            }],
                        })
                        .await;
                    for index in 0..row_count {
                        let value = long_cell.clone().unwrap_or_else(|| index.to_string());
                        let _ = tx
                            .send(QueryEvent::Rows {
                                index: 0,
                                rows: vec![vec![CellValue::String(value)]],
                            })
                            .await;
                    }
                    let _ = tx.send(QueryEvent::Completed { elapsed_ms: 1 }).await;
                });
                Ok(crate::query::QueryHandle {
                    task_id: "mcp-test".into(),
                    events: rx,
                })
            }

            async fn cancel(&self, _task_id: &str) -> sqlly_core::StudioResult<()> {
                Ok(())
            }
        }

        fn dev_profile() -> ConnectionProfile {
            let mut profile = ConnectionProfile::sql_login(
                "dev",
                "localhost",
                "sa",
                SecretRef {
                    provider: SecretProvider::InMemory,
                    key: "k".into(),
                },
            );
            profile.id =
                ConnectionId(Uuid::parse_str("aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa").unwrap());
            profile.database = Some("app".into());
            profile.database_type = DatabaseType::SqlServer;
            profile.environment = ConnectionEnvironment::Dev;
            profile
        }

        fn prod_profile() -> ConnectionProfile {
            let mut profile = dev_profile();
            profile.id =
                ConnectionId(Uuid::parse_str("bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb").unwrap());
            profile.name = "prod".into();
            profile.environment = ConnectionEnvironment::Production;
            profile
        }

        fn host_with_executor(
            store: StoreView,
            policy: McpPolicy,
            metadata: Arc<dyn MetadataService>,
            queries: Arc<dyn QueryExecutor>,
        ) -> (McpHost, Arc<Mutex<Vec<AuditRecord>>>) {
            let audit_records = Arc::new(Mutex::new(Vec::new()));
            let services = Services::from_parts(
                Arc::new(DefaultConnectionManager::new()),
                Arc::new(DefaultIntellisense),
                queries,
                Arc::new(DefaultCatalogService::new()),
                metadata,
                Arc::new(DefaultAdminToolsService),
                Arc::new(DefaultRowEditingService::new(TdsPool::new())),
            );
            let host = McpHost::with_audit(
                services,
                Arc::new(MemStore(store)),
                Arc::new(MemPolicy(policy)),
                Arc::new(VecAudit(audit_records.clone())),
            );
            (host, audit_records)
        }

        fn host_with(
            store: StoreView,
            policy: McpPolicy,
            metadata: Arc<dyn MetadataService>,
            queries: Arc<CapturingQueries>,
        ) -> (McpHost, Arc<Mutex<Vec<AuditRecord>>>) {
            host_with_executor(store, policy, metadata, queries)
        }

        #[tokio::test]
        async fn only_columns_traced_to_unmasked_ones_are_returned() {
            use crate::masking::trace_tests::cases::{
                ANY_CASE, ANY_CASE_COLUMNS, HARMLESS, LEAKS, reads_of_a_masked_column,
            };
            use crate::masking::trace_tests::{
                email_masked, leaks_of_a_table_rule, names, table_rule,
            };
            let mut profile = dev_profile();
            profile.masking = email_masked();
            let host = |columns: &[&str]| {
                let node = |name: &&str| MetadataNode::new(*name, ObjectKind::Column);
                let metadata = FakeMetadata {
                    tables: ["users", "t", "o", "orders", "shops", "pg_stats"]
                        .map(|name| MetadataNode::new(name, ObjectKind::Table))
                        .to_vec(),
                    columns: columns.iter().map(node).collect(),
                };
                let queries = Arc::new(CapturingQueries {
                    routes: vec![],
                    executed: Mutex::new(vec![]),
                    profiles: Mutex::new(vec![]),
                    row_count: 1,
                    long_cell: Some("ann@x.org".into()),
                });
                let store = StoreView {
                    profiles: vec![profile.clone()],
                    ..Default::default()
                };
                host_with(store, McpPolicy::default(), Arc::new(metadata), queries).0
            };
            // Only `users` has a masked column.
            let one = host(&["id", "city", "users.email"]);
            for (sql, columns) in LEAKS {
                let hidden = one.hidden_columns(&profile, sql, &names(columns)).await;
                assert_eq!(hidden.last(), Some(&true), "{sql}");
            }
            for sql in reads_of_a_masked_column() {
                let hidden = one.hidden_columns(&profile, &sql, &names(&["x"])).await;
                assert_eq!(hidden, [true], "{sql}");
            }
            for pattern in ["users.email", "users.*"] {
                let mut profile = profile.clone();
                profile.masking = table_rule(pattern);
                for sql in leaks_of_a_table_rule() {
                    let hidden = one.hidden_columns(&profile, &sql, &names(&["x"])).await;
                    assert_eq!(hidden, [true], "{sql}");
                }
            }
            for (sql, columns) in HARMLESS {
                let hidden = one.hidden_columns(&profile, sql, &names(columns)).await;
                assert!(!hidden.contains(&true), "{sql}");
            }
            let other = host(ANY_CASE_COLUMNS);
            for (pattern, sql, column) in ANY_CASE {
                let mut profile = profile.clone();
                profile.masking.include[0].pattern = pattern.to_string();
                let hidden = other.hidden_columns(&profile, sql, &names(&[column])).await;
                assert_eq!(hidden, [true], "{pattern}: {sql}");
            }
            // No table read has a masked column.
            let sql = "SELECT max(id::text) AS m, to_json(t) AS j FROM t";
            let two = host(&["id", "city"]);
            let hidden = two.hidden_columns(&profile, sql, &names(&["m", "j"])).await;
            assert_eq!(hidden, [false, false]);
            // The masked column may be the key, read by its second name.
            let mut sqlite = profile.clone();
            sqlite.database_type = DatabaseType::Sqlite;
            for (host, masked) in [(&one, true), (&two, false)] {
                let sql = "SELECT rowid AS x FROM users";
                let hidden = host.hidden_columns(&sqlite, sql, &names(&["x"])).await;
                assert_eq!(hidden, [masked]);
            }
        }

        /// The mask is saved under the name that the grid shows.
        #[tokio::test]
        async fn a_masked_column_of_a_semantic_model_is_not_returned() {
            let mut profile = dev_profile();
            profile.database_type = DatabaseType::AnalysisServices;
            profile.masking.include.push(sqlly_core::MaskRule {
                pattern: "Sales[Email]".into(),
                scope: sqlly_core::RuleScope::ColumnName,
            });
            let metadata = FakeMetadata {
                tables: vec![MetadataNode::new("Sales", ObjectKind::Table)],
                columns: vec![MetadataNode::new("Email", ObjectKind::Column)],
            };
            let queries = Arc::new(CapturingQueries {
                routes: vec![],
                executed: Mutex::new(vec![]),
                profiles: Mutex::new(vec![]),
                row_count: 1,
                long_cell: None,
            });
            let store = StoreView {
                profiles: vec![profile.clone()],
                ..Default::default()
            };
            let host = host_with(store, McpPolicy::default(), Arc::new(metadata), queries).0;
            for (sql, column, masked) in [
                ("EVALUATE Sales", "Sales[Email]", true),
                (
                    "EVALUATE SELECTCOLUMNS(Sales, \"x\", Sales[Email])",
                    "[x]",
                    true,
                ),
                ("EVALUATE ROW(\"x\", TOCSV(Sales))", "[x]", true),
                ("SELECT * FROM $SYSTEM.DISCOVER_SESSIONS", "x", true),
                ("EVALUATE Vendor", "Vendor[Email]", false),
                (
                    "EVALUATE SELECTCOLUMNS(Sales, \"x\", Sales[City])",
                    "[x]",
                    false,
                ),
            ] {
                let columns = [column.to_string()];
                let hidden = host.hidden_columns(&profile, sql, &columns).await;
                assert_eq!(hidden, [masked], "{sql}");
            }
        }

        /// Whether a client sees the one value of each query's column `c`,
        /// which comes from the masked `users.email`.
        async fn shown(queries: &[(DatabaseType, &'static str)]) -> Vec<(&'static str, bool)> {
            let mut all = Vec::new();
            for (engine, sql) in queries {
                let mut profile = dev_profile();
                profile.database_type = *engine;
                profile.masking = crate::masking::trace_tests::email_masked();
                let node = |name| MetadataNode::new(name, ObjectKind::Column);
                let metadata = FakeMetadata {
                    tables: vec![],
                    columns: ["id", "city", "users.email"].map(node).to_vec(),
                };
                let executor = Arc::new(CapturingQueries {
                    routes: vec![],
                    executed: Mutex::new(vec![]),
                    profiles: Mutex::new(vec![]),
                    row_count: 1,
                    long_cell: Some("Grimstad".into()),
                });
                let store = StoreView {
                    profiles: vec![profile],
                    ..Default::default()
                };
                let (host, _) =
                    host_with(store, McpPolicy::default(), Arc::new(metadata), executor);
                let out = host
                    .run_readonly_query_structured("dev", Some("app"), sql, None, None)
                    .await;
                // The policy may refuse it, which returns nothing either.
                let value = match out {
                    Ok(out) => format!("{} {}", out.text, out.structured),
                    Err(refused) => {
                        println!("refused: {sql}: {refused}");
                        String::new()
                    }
                };
                all.push((*sql, value.contains("Grimstad")));
            }
            all
        }

        fn all_are(shown: bool, queries: Vec<(&str, bool)>) {
            let other: Vec<_> = queries.iter().filter(|(_, own)| *own != shown).collect();
            assert!(other.is_empty(), "not shown = {shown}: {other:#?}");
        }

        #[tokio::test]
        async fn no_masked_column_is_returned_behind_a_hash_comment() {
            all_are(
                false,
                shown(crate::masking::trace_tests::HASH_COMMENTS).await,
            );
        }

        #[tokio::test]
        async fn no_masked_column_is_returned_from_a_comment_mysql_runs() {
            all_are(
                false,
                shown(crate::masking::trace_tests::RUN_COMMENTS).await,
            );
        }

        #[tokio::test]
        async fn no_masked_column_is_returned_behind_a_comment_of_another_engine() {
            all_are(
                false,
                shown(crate::masking::trace_tests::OTHER_COMMENTS).await,
            );
        }

        #[tokio::test]
        async fn no_masked_column_is_returned_from_a_comment_tidb_runs() {
            all_are(
                false,
                shown(crate::masking::trace_tests::TIDB_COMMENTS).await,
            );
        }

        #[tokio::test]
        async fn no_masked_column_is_returned_in_words_the_parser_does_not_know() {
            all_are(
                false,
                shown(crate::masking::trace_tests::UNKNOWN_WORDS).await,
            );
        }

        #[tokio::test]
        async fn no_masked_column_is_returned_through_tokens_the_parser_misreads() {
            all_are(
                false,
                shown(crate::masking::trace_tests::UNKNOWN_TOKENS).await,
            );
        }

        #[tokio::test]
        async fn the_result_of_a_query_with_an_ordinary_comment_is_returned() {
            all_are(
                true,
                shown(crate::masking::trace_tests::HARMLESS_COMMENTS).await,
            );
        }

        #[tokio::test]
        async fn unknown_connection_is_rejected_without_executing() {
            let queries = Arc::new(CapturingQueries {
                routes: vec![],
                executed: Mutex::new(vec![]),
                profiles: Mutex::new(vec![]),
                row_count: 0,
                long_cell: None,
            });
            let (host, _) = host_with(
                StoreView {
                    profiles: vec![dev_profile()],
                    ..Default::default()
                },
                McpPolicy::default(),
                Arc::new(FakeMetadata {
                    tables: vec![],
                    columns: vec![],
                }),
                queries.clone(),
            );
            let err = host
                .list_tables("missing", Some("app"), None)
                .await
                .unwrap_err();
            assert!(err.contains("unknown connection"));
            assert!(queries.executed.lock().unwrap().is_empty());
        }

        #[tokio::test]
        async fn listed_connections_never_report_read_only_false() {
            // https://github.com/dbeaver/cloudbeaver/issues/4250
            let mut locked = dev_profile();
            locked.id = ConnectionId(Uuid::new_v4());
            locked.name = "locked".into();
            locked.block_all_but_select = true;
            let (host, _) = host_with(
                StoreView {
                    profiles: vec![dev_profile(), locked],
                    ..Default::default()
                },
                McpPolicy::default(),
                Arc::new(FakeMetadata {
                    tables: vec![],
                    columns: vec![],
                }),
                Arc::new(CapturingQueries {
                    routes: vec![],
                    executed: Mutex::new(vec![]),
                    profiles: Mutex::new(vec![]),
                    row_count: 0,
                    long_cell: None,
                }),
            );
            let listed = host.list_connections().await.unwrap();
            assert_eq!(listed.len(), 2);
            assert!(listed.iter().all(|c| c.read_only), "{listed:?}");
        }

        #[tokio::test]
        async fn policy_allowlist_blocks_other_connections() {
            let mut other = dev_profile();
            other.id = ConnectionId(Uuid::new_v4());
            other.name = "other".into();
            let allowed = dev_profile().id.0;
            let (host, _) = host_with(
                StoreView {
                    profiles: vec![dev_profile(), other],
                    ..Default::default()
                },
                McpPolicy {
                    connections: crate::mcp::policy::ConnectionScope::Allow(vec![allowed]),
                    ..Default::default()
                },
                Arc::new(FakeMetadata {
                    tables: vec![],
                    columns: vec![],
                }),
                Arc::new(CapturingQueries {
                    routes: vec![],
                    executed: Mutex::new(vec![]),
                    profiles: Mutex::new(vec![]),
                    row_count: 0,
                    long_cell: None,
                }),
            );
            let err = host
                .list_tables("other", Some("app"), None)
                .await
                .unwrap_err();
            assert!(err.contains("not allowed"));
        }

        #[tokio::test]
        async fn production_profile_refused_for_every_tool() {
            let queries = Arc::new(CapturingQueries {
                routes: vec![],
                executed: Mutex::new(vec![]),
                profiles: Mutex::new(vec![]),
                row_count: 0,
                long_cell: None,
            });
            let (host, _) = host_with(
                StoreView {
                    profiles: vec![prod_profile()],
                    ..Default::default()
                },
                McpPolicy {
                    mode: crate::mcp::policy::McpMode::ReadWriteConfirm,
                    ..Default::default()
                },
                Arc::new(FakeMetadata {
                    tables: vec![MetadataNode {
                        name: "t".into(),
                        schema: Some("dbo".into()),
                        kind: ObjectKind::Table,
                        detail: None,
                        partition_of: None,
                    }],
                    columns: vec![],
                }),
                queries.clone(),
            );
            assert!(
                host.list_tables("prod", Some("app"), None)
                    .await
                    .unwrap_err()
                    .contains("Production")
            );
            assert!(
                host.describe_table("prod", Some("app"), "dbo.t")
                    .await
                    .unwrap_err()
                    .contains("Production")
            );
            assert!(
                host.get_schema_context("prod", Some("app"), None, 500)
                    .await
                    .unwrap_err()
                    .contains("Production")
            );
            assert!(
                host.run_readonly_query("prod", Some("app"), "SELECT 1", None, None)
                    .await
                    .unwrap_err()
                    .contains("Production")
            );
            let open_err = host
                .propose(ProposalKind::Open, "prod", Some("app"), None)
                .await
                .unwrap_err();
            assert!(open_err.contains("Production"));
            let write_err = host
                .propose(
                    ProposalKind::Write,
                    "prod",
                    Some("app"),
                    Some("DELETE FROM t"),
                )
                .await
                .unwrap_err();
            assert!(write_err.contains("Production"));
            assert!(queries.executed.lock().unwrap().is_empty());
        }

        #[tokio::test]
        async fn readonly_query_refuses_delete_and_never_executes() {
            let queries = Arc::new(CapturingQueries {
                routes: vec![],
                executed: Mutex::new(vec![]),
                profiles: Mutex::new(vec![]),
                row_count: 0,
                long_cell: None,
            });
            let (host, _) = host_with(
                StoreView {
                    profiles: vec![dev_profile()],
                    ..Default::default()
                },
                McpPolicy::default(),
                Arc::new(FakeMetadata {
                    tables: vec![],
                    columns: vec![],
                }),
                queries.clone(),
            );
            let err = host
                .run_readonly_query("dev", Some("app"), "DELETE FROM t", None, None)
                .await
                .unwrap_err();
            assert!(err.contains("refused"));
            assert!(queries.executed.lock().unwrap().is_empty());
        }

        #[tokio::test]
        async fn readonly_query_runs_raw_sql_under_database_enforced_read_only() {
            let queries = Arc::new(CapturingQueries {
                routes: vec![],
                executed: Mutex::new(vec![]),
                profiles: Mutex::new(vec![]),
                row_count: 1,
                long_cell: None,
            });
            let (host, _) = host_with(
                StoreView {
                    profiles: vec![dev_profile()],
                    ..Default::default()
                },
                McpPolicy::default(),
                Arc::new(FakeMetadata {
                    tables: vec![],
                    columns: vec![],
                }),
                queries.clone(),
            );
            host.run_readonly_query("dev", Some("app"), "SELECT 1", None, None)
                .await
                .unwrap();
            // Raw SQL to the driver (it wraps exactly once) under a profile
            // carrying both the parser gate and the database-enforced mode.
            assert_eq!(queries.executed.lock().unwrap()[0], "SELECT 1");
            let ran_under = &queries.profiles.lock().unwrap()[0];
            assert!(ran_under.enforce_read_only);
            assert!(ran_under.block_all_but_select);
        }

        #[tokio::test]
        async fn readonly_query_screens_sql_server_side_effects_without_executing() {
            let queries = Arc::new(CapturingQueries {
                routes: vec![],
                executed: Mutex::new(vec![]),
                profiles: Mutex::new(vec![]),
                row_count: 0,
                long_cell: None,
            });
            let (host, audit) = host_with(
                StoreView {
                    profiles: vec![dev_profile()],
                    ..Default::default()
                },
                McpPolicy::default(),
                Arc::new(FakeMetadata {
                    tables: vec![],
                    columns: vec![],
                }),
                queries.clone(),
            );
            // The SELECT-only check refuses the first, and the stricter
            // screen for AI queries what that lets through.
            for (sql, said) in [
                ("SELECT * FROM OPENQUERY(linked, 'SELECT 1')", "OPENQUERY"),
                (
                    "SELECT * FROM sp_unlisted",
                    "blocked: AI queries run read-only",
                ),
            ] {
                let err = host
                    .run_readonly_query("dev", Some("app"), sql, None, None)
                    .await
                    .unwrap_err();
                assert!(err.contains(said), "{err}");
            }
            assert!(queries.executed.lock().unwrap().is_empty());
            // Audited as an error outcome carrying the plain reason.
            let records = audit.lock().unwrap();
            assert!(records.iter().any(|record| {
                record.tool == "run_readonly_query"
                    && matches!(&record.outcome, AuditOutcome::Error(m) if m.contains("read-only"))
            }));
        }

        #[tokio::test]
        async fn readonly_query_caps_rows_at_policy() {
            let queries = Arc::new(CapturingQueries {
                routes: vec![("SELECT", 500)],
                executed: Mutex::new(vec![]),
                profiles: Mutex::new(vec![]),
                row_count: 500,
                long_cell: None,
            });
            let (host, _) = host_with(
                StoreView {
                    profiles: vec![dev_profile()],
                    ..Default::default()
                },
                McpPolicy::default(),
                Arc::new(FakeMetadata {
                    tables: vec![],
                    columns: vec![],
                }),
                queries,
            );
            let windowed = host
                .run_readonly_query("dev", Some("app"), "SELECT 1", Some(1000), None)
                .await
                .unwrap();
            assert_eq!(windowed.rows_shown, 100);
            assert!(windowed.truncated_rows);
        }

        #[tokio::test]
        async fn write_proposal_refused_in_read_only_mode() {
            let (host, _) = host_with(
                StoreView {
                    profiles: vec![dev_profile()],
                    ..Default::default()
                },
                McpPolicy::default(),
                Arc::new(FakeMetadata {
                    tables: vec![],
                    columns: vec![],
                }),
                Arc::new(CapturingQueries {
                    routes: vec![],
                    executed: Mutex::new(vec![]),
                    profiles: Mutex::new(vec![]),
                    row_count: 0,
                    long_cell: None,
                }),
            );
            let err = host
                .propose(
                    ProposalKind::Write,
                    "dev",
                    Some("app"),
                    Some("UPDATE t SET x = 1"),
                )
                .await
                .unwrap_err();
            assert!(err.contains("read-only"));
        }

        #[tokio::test]
        async fn write_proposal_rejects_select_sql() {
            let (host, _) = host_with(
                StoreView {
                    profiles: vec![dev_profile()],
                    ..Default::default()
                },
                McpPolicy {
                    mode: crate::mcp::policy::McpMode::ReadWriteConfirm,
                    ..Default::default()
                },
                Arc::new(FakeMetadata {
                    tables: vec![],
                    columns: vec![],
                }),
                Arc::new(CapturingQueries {
                    routes: vec![],
                    executed: Mutex::new(vec![]),
                    profiles: Mutex::new(vec![]),
                    row_count: 0,
                    long_cell: None,
                }),
            );
            let err = host
                .propose(ProposalKind::Write, "dev", Some("app"), Some("SELECT 1"))
                .await
                .unwrap_err();
            assert!(err.contains("run_readonly_query"));
        }

        #[tokio::test]
        async fn runtime_profile_carries_block_all_but_select() {
            let queries = Arc::new(CapturingQueries {
                routes: vec![("SELECT", 1)],
                executed: Mutex::new(vec![]),
                profiles: Mutex::new(vec![]),
                row_count: 1,
                long_cell: None,
            });
            let (host, _) = host_with(
                StoreView {
                    profiles: vec![dev_profile()],
                    ..Default::default()
                },
                McpPolicy::default(),
                Arc::new(FakeMetadata {
                    tables: vec![],
                    columns: vec![],
                }),
                queries.clone(),
            );
            host.run_readonly_query("dev", Some("app"), "SELECT 1", None, None)
                .await
                .unwrap();
            assert!(queries.profiles.lock().unwrap()[0].block_all_but_select);
        }

        #[tokio::test]
        async fn every_tool_call_writes_one_audit_record() {
            let queries = Arc::new(CapturingQueries {
                routes: vec![("SELECT", 1)],
                executed: Mutex::new(vec![]),
                profiles: Mutex::new(vec![]),
                row_count: 1,
                long_cell: None,
            });
            let (host, audit) = host_with(
                StoreView {
                    profiles: vec![dev_profile()],
                    ..Default::default()
                },
                McpPolicy::default(),
                Arc::new(FakeMetadata {
                    tables: vec![],
                    columns: vec![],
                }),
                queries,
            );
            host.list_connections().await.unwrap();
            host.run_readonly_query("dev", Some("app"), "SELECT 1", None, None)
                .await
                .unwrap();
            let records = audit.lock().unwrap();
            assert_eq!(records.len(), 2);
            assert_eq!(records[0].tool, "list_connections");
            assert_eq!(records[1].tool, "run_readonly_query");
        }

        #[tokio::test]
        async fn refusal_is_audited_with_reason() {
            let (host, audit) = host_with(
                StoreView {
                    profiles: vec![dev_profile()],
                    ..Default::default()
                },
                McpPolicy::default(),
                Arc::new(FakeMetadata {
                    tables: vec![],
                    columns: vec![],
                }),
                Arc::new(CapturingQueries {
                    routes: vec![],
                    executed: Mutex::new(vec![]),
                    profiles: Mutex::new(vec![]),
                    row_count: 0,
                    long_cell: None,
                }),
            );
            host.run_readonly_query("dev", Some("app"), "DELETE FROM t", None, None)
                .await
                .unwrap_err();
            let records = audit.lock().unwrap();
            assert_eq!(records.len(), 1);
            assert!(matches!(records[0].outcome, AuditOutcome::Refused(_)));
        }

        #[tokio::test]
        async fn sql_is_redacted_and_hashed_in_audit() {
            let queries = Arc::new(CapturingQueries {
                routes: vec![("SELECT", 1)],
                executed: Mutex::new(vec![]),
                profiles: Mutex::new(vec![]),
                row_count: 1,
                long_cell: None,
            });
            let (host, audit) = host_with(
                StoreView {
                    profiles: vec![dev_profile()],
                    ..Default::default()
                },
                McpPolicy::default(),
                Arc::new(FakeMetadata {
                    tables: vec![],
                    columns: vec![],
                }),
                queries,
            );
            host.run_readonly_query("dev", Some("app"), "SELECT 'hunter2'", None, None)
                .await
                .unwrap();
            let records = audit.lock().unwrap();
            assert!(
                records[0]
                    .sql_redacted
                    .as_ref()
                    .unwrap()
                    .contains("<redacted>")
            );
            assert!(
                !records[0]
                    .sql_redacted
                    .as_ref()
                    .unwrap()
                    .contains("hunter2")
            );
            assert!(records[0].sql_hash.is_some());
        }

        #[tokio::test]
        async fn query_rate_limit_refuses_and_audits() {
            let queries = Arc::new(CapturingQueries {
                routes: vec![("SELECT", 1)],
                executed: Mutex::new(vec![]),
                profiles: Mutex::new(vec![]),
                row_count: 1,
                long_cell: None,
            });
            let (host, audit) = host_with(
                StoreView {
                    profiles: vec![dev_profile()],
                    ..Default::default()
                },
                McpPolicy {
                    max_queries_per_minute: 1,
                    ..Default::default()
                },
                Arc::new(FakeMetadata {
                    tables: vec![],
                    columns: vec![],
                }),
                queries,
            );
            host.run_readonly_query("dev", Some("app"), "SELECT 1", None, None)
                .await
                .unwrap();
            host.run_readonly_query("dev", Some("app"), "SELECT 1", None, None)
                .await
                .unwrap_err();
            assert_eq!(audit.lock().unwrap().len(), 2);
        }

        #[tokio::test]
        async fn ddl_proposal_uses_ddl_bucket() {
            let (host, _) = host_with(
                StoreView {
                    profiles: vec![dev_profile()],
                    ..Default::default()
                },
                McpPolicy {
                    mode: crate::mcp::policy::McpMode::ReadWriteConfirm,
                    max_ddl_per_minute: 0,
                    ..Default::default()
                },
                Arc::new(FakeMetadata {
                    tables: vec![],
                    columns: vec![],
                }),
                Arc::new(CapturingQueries {
                    routes: vec![],
                    executed: Mutex::new(vec![]),
                    profiles: Mutex::new(vec![]),
                    row_count: 0,
                    long_cell: None,
                }),
            );
            let ddl_err = host
                .propose(
                    ProposalKind::Write,
                    "dev",
                    Some("app"),
                    Some("CREATE TABLE t (id int)"),
                )
                .await
                .unwrap_err();
            assert!(ddl_err.starts_with("rate_limited:"));
            assert!(crate::mcp::rate_limit::parse_retry_after_ms(&ddl_err).is_some());
            host.propose(
                ProposalKind::Write,
                "dev",
                Some("app"),
                Some("INSERT INTO t VALUES (1)"),
            )
            .await
            .unwrap();
        }

        #[tokio::test]
        async fn locked_connection_refused_for_reads() {
            let id = dev_profile().id.0;
            let (host, _) = host_with(
                StoreView {
                    profiles: vec![dev_profile()],
                    ..Default::default()
                },
                McpPolicy {
                    connection_modes: std::collections::BTreeMap::from([(
                        id,
                        crate::mcp::policy::ConnectionMode::Locked,
                    )]),
                    ..Default::default()
                },
                Arc::new(FakeMetadata {
                    tables: vec![],
                    columns: vec![],
                }),
                Arc::new(CapturingQueries {
                    routes: vec![],
                    executed: Mutex::new(vec![]),
                    profiles: Mutex::new(vec![]),
                    row_count: 0,
                    long_cell: None,
                }),
            );
            let err = host
                .list_tables("dev", Some("app"), None)
                .await
                .unwrap_err();
            assert!(err.contains("locked"));
        }

        #[tokio::test]
        async fn readonly_connection_refuses_write_proposal_under_global_rwc() {
            let id = dev_profile().id.0;
            let (host, _) = host_with(
                StoreView {
                    profiles: vec![dev_profile()],
                    ..Default::default()
                },
                McpPolicy {
                    mode: crate::mcp::policy::McpMode::ReadWriteConfirm,
                    connection_modes: std::collections::BTreeMap::from([(
                        id,
                        crate::mcp::policy::ConnectionMode::ReadOnly,
                    )]),
                    ..Default::default()
                },
                Arc::new(FakeMetadata {
                    tables: vec![],
                    columns: vec![],
                }),
                Arc::new(CapturingQueries {
                    routes: vec![],
                    executed: Mutex::new(vec![]),
                    profiles: Mutex::new(vec![]),
                    row_count: 0,
                    long_cell: None,
                }),
            );
            let err = host
                .propose(
                    ProposalKind::Write,
                    "dev",
                    Some("app"),
                    Some("UPDATE t SET x = 1"),
                )
                .await
                .unwrap_err();
            assert!(err.contains("read-only for MCP"));
        }

        // ── Extended Test Fixtures & Unit Tests ─────────────────────────

        struct RichMetadata {
            schemas: Vec<String>,
            tables: Vec<MetadataNode>,
            columns: Vec<MetadataNode>,
            bulk_columns: Vec<crate::metadata::BulkColumnRow>,
            pks: Vec<crate::metadata::PrimaryKeyRow>,
            fks: Vec<crate::metadata::ForeignKeyRow>,
        }

        #[async_trait]
        impl MetadataService for RichMetadata {
            async fn list_schemas(
                &self,
                _profile: &ConnectionProfile,
                _database: &str,
            ) -> sqlly_core::StudioResult<Vec<String>> {
                Ok(self.schemas.clone())
            }

            async fn list_tables(
                &self,
                _profile: &ConnectionProfile,
                _database: &str,
                _schema: Option<&str>,
            ) -> sqlly_core::StudioResult<Vec<MetadataNode>> {
                Ok(self.tables.clone())
            }

            async fn list_columns(
                &self,
                _profile: &ConnectionProfile,
                _database: &str,
                _schema: &str,
                _object: &str,
            ) -> sqlly_core::StudioResult<Vec<MetadataNode>> {
                Ok(self.columns.clone())
            }

            async fn list_all_columns(
                &self,
                _profile: &ConnectionProfile,
                _database: &str,
            ) -> sqlly_core::StudioResult<Vec<crate::metadata::BulkColumnRow>> {
                Ok(self.bulk_columns.clone())
            }

            async fn list_primary_keys(
                &self,
                _profile: &ConnectionProfile,
                _database: &str,
            ) -> sqlly_core::StudioResult<Vec<crate::metadata::PrimaryKeyRow>> {
                Ok(self.pks.clone())
            }

            async fn list_foreign_keys(
                &self,
                _profile: &ConnectionProfile,
                _database: &str,
            ) -> sqlly_core::StudioResult<Vec<crate::metadata::ForeignKeyRow>> {
                Ok(self.fks.clone())
            }

            async fn list_views(
                &self,
                _profile: &ConnectionProfile,
                _database: &str,
                _schema: Option<&str>,
            ) -> sqlly_core::StudioResult<Vec<MetadataNode>> {
                Ok(vec![])
            }

            async fn list_programmable_objects(
                &self,
                _profile: &ConnectionProfile,
                _database: &str,
                _schema: Option<&str>,
            ) -> sqlly_core::StudioResult<Vec<MetadataNode>> {
                Ok(vec![])
            }

            async fn list_procedure_parameters(
                &self,
                _profile: &ConnectionProfile,
                _database: &str,
                _schema: &str,
                _object: &str,
            ) -> sqlly_core::StudioResult<Vec<crate::intellisense::procedures::ProcedureParameter>>
            {
                Ok(vec![])
            }

            async fn list_indexes(
                &self,
                _profile: &ConnectionProfile,
                _database: &str,
                _schema: &str,
                _table: &str,
            ) -> sqlly_core::StudioResult<Vec<MetadataNode>> {
                Ok(vec![])
            }

            async fn list_triggers(
                &self,
                _profile: &ConnectionProfile,
                _database: &str,
                _schema: &str,
                _table: &str,
            ) -> sqlly_core::StudioResult<Vec<MetadataNode>> {
                Ok(vec![])
            }

            async fn list_constraints(
                &self,
                _profile: &ConnectionProfile,
                _database: &str,
                _schema: &str,
                _table: &str,
            ) -> sqlly_core::StudioResult<Vec<MetadataNode>> {
                Ok(vec![])
            }

            async fn list_statistics(
                &self,
                _profile: &ConnectionProfile,
                _database: &str,
                _schema: &str,
                _table: &str,
            ) -> sqlly_core::StudioResult<Vec<MetadataNode>> {
                Ok(vec![])
            }
        }

        /// The answer to the question that precedes a trial run.
        fn server_kind(kind: &str) -> crate::query::QueryHandle {
            let (tx, events) = mpsc::channel(4);
            let columns = vec![sqlly_core::ResultColumn {
                name: "server_kind".into(),
                data_type: "text".into(),
                nullable: false,
            }];
            let rows = vec![vec![CellValue::String(kind.into())]];
            for event in [
                QueryEvent::ResultSet { index: 0, columns },
                QueryEvent::Rows { index: 0, rows },
                QueryEvent::Completed { elapsed_ms: 1 },
            ] {
                tx.try_send(event).expect("room");
            }
            crate::query::QueryHandle {
                task_id: "server-kind".into(),
                events,
            }
        }

        struct CustomQueries {
            columns: Vec<sqlly_core::ResultColumn>,
            rows: Vec<Vec<CellValue>>,
            executed: Mutex<Vec<String>>,
            cancelled: Mutex<Vec<String>>,
            delay_ms: u64,
        }

        #[async_trait]
        impl QueryExecutor for CustomQueries {
            async fn execute(
                &self,
                _profile: &ConnectionProfile,
                sql: &str,
                _row_buffer: usize,
            ) -> sqlly_core::StudioResult<crate::query::QueryHandle> {
                if let Some(kind) = crate::mcp::simulate::kind_answer(sql) {
                    return Ok(server_kind(kind));
                }
                self.executed.lock().unwrap().push(sql.to_string());
                let (tx, rx) = mpsc::channel(16);
                let cols = self.columns.clone();
                let rows = self.rows.clone();
                let delay_ms = self.delay_ms;
                tokio::spawn(async move {
                    let _ = tx
                        .send(QueryEvent::ResultSet {
                            index: 0,
                            columns: cols,
                        })
                        .await;
                    for r in rows {
                        if delay_ms > 0 {
                            tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                        }
                        if tx
                            .send(QueryEvent::Rows {
                                index: 0,
                                rows: vec![r],
                            })
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    let _ = tx.send(QueryEvent::Completed { elapsed_ms: 1 }).await;
                });
                Ok(crate::query::QueryHandle {
                    task_id: "custom-task-1".into(),
                    events: rx,
                })
            }

            async fn cancel(&self, task_id: &str) -> sqlly_core::StudioResult<()> {
                self.cancelled.lock().unwrap().push(task_id.to_string());
                Ok(())
            }
        }

        fn host_with_custom(
            store: StoreView,
            policy: McpPolicy,
            metadata: Arc<dyn MetadataService>,
            queries: Arc<dyn QueryExecutor>,
        ) -> (McpHost, Arc<Mutex<Vec<AuditRecord>>>) {
            let audit_records = Arc::new(Mutex::new(Vec::new()));
            let services = Services::from_parts(
                Arc::new(DefaultConnectionManager::new()),
                Arc::new(DefaultIntellisense),
                queries,
                Arc::new(DefaultCatalogService::new()),
                metadata,
                Arc::new(DefaultAdminToolsService),
                Arc::new(DefaultRowEditingService::new(TdsPool::new())),
            );
            let host = McpHost::with_audit(
                services,
                Arc::new(MemStore(store)),
                Arc::new(MemPolicy(policy)),
                Arc::new(VecAudit(audit_records.clone())),
            );
            (host, audit_records)
        }

        #[tokio::test]
        async fn pii_masking_redacts_sensitive_columns_and_reports_structured_summary() {
            let queries = Arc::new(CustomQueries {
                columns: vec![
                    sqlly_core::ResultColumn {
                        name: "id".into(),
                        data_type: "int".into(),
                        nullable: false,
                    },
                    sqlly_core::ResultColumn {
                        name: "email".into(),
                        data_type: "text".into(),
                        nullable: true,
                    },
                ],
                rows: vec![vec![
                    CellValue::I64(1),
                    CellValue::String("alice@example.com".into()),
                ]],
                executed: Mutex::new(vec![]),
                cancelled: Mutex::new(vec![]),
                delay_ms: 0,
            });
            let (host, _) = host_with_custom(
                StoreView {
                    profiles: vec![dev_profile()],
                    ..Default::default()
                },
                McpPolicy::default(),
                Arc::new(FakeMetadata {
                    tables: vec![],
                    columns: vec![],
                }),
                queries,
            );

            let out = host
                .run_readonly_query_structured(
                    "dev",
                    Some("app"),
                    "SELECT id, email FROM users",
                    None,
                    None,
                )
                .await
                .unwrap();
            assert!(!out.text.contains("alice@example.com"), "{}", out.text);
            assert!(
                out.text
                    .contains("_PII masking active: redacted 1 cell(s) across columns: email_"),
                "{}",
                out.text
            );
            assert_eq!(out.structured["masked_cells"], 1);
            assert_eq!(out.structured["masked_columns"], json!(["email"]));
        }

        #[tokio::test]
        async fn pii_masking_protects_profile_table_samples() {
            let queries = Arc::new(CustomQueries {
                columns: vec![sqlly_core::ResultColumn {
                    name: "email".into(),
                    data_type: "text".into(),
                    nullable: true,
                }],
                rows: vec![
                    vec![CellValue::String("secret.user@corp.com".into())],
                    vec![CellValue::String("secret.user@corp.com".into())],
                ],
                executed: Mutex::new(vec![]),
                cancelled: Mutex::new(vec![]),
                delay_ms: 0,
            });
            let (host, _) = host_with_custom(
                StoreView {
                    profiles: vec![dev_profile()],
                    ..Default::default()
                },
                McpPolicy::default(),
                Arc::new(FakeMetadata {
                    tables: vec![],
                    columns: vec![],
                }),
                queries,
            );

            let out = host
                .profile_table_structured("dev", Some("app"), "dbo.users", 100)
                .await
                .unwrap();
            assert!(!out.text.contains("secret.user@corp.com"), "{}", out.text);
            assert!(out.text.contains("_PII masking active:"), "{}", out.text);
            assert_eq!(out.structured["masked_cells"], 2);
        }

        #[tokio::test]
        async fn table_policy_filters_schemas_tables_and_refuses_denied_sql() {
            let meta = Arc::new(RichMetadata {
                schemas: vec!["public".into(), "hr".into()],
                tables: vec![
                    MetadataNode {
                        name: "orders".into(),
                        schema: Some("public".into()),
                        kind: ObjectKind::Table,
                        detail: None,
                        partition_of: None,
                    },
                    MetadataNode {
                        name: "salaries".into(),
                        schema: Some("hr".into()),
                        kind: ObjectKind::Table,
                        detail: None,
                        partition_of: None,
                    },
                ],
                columns: vec![MetadataNode {
                    name: "id".into(),
                    schema: None,
                    kind: ObjectKind::Column,
                    detail: Some("int NOT NULL".into()),
                    partition_of: None,
                }],
                bulk_columns: vec![],
                pks: vec![],
                fks: vec![],
            });
            let queries = Arc::new(CustomQueries {
                columns: vec![sqlly_core::ResultColumn {
                    name: "id".into(),
                    data_type: "int".into(),
                    nullable: false,
                }],
                rows: vec![vec![CellValue::I64(1)]],
                executed: Mutex::new(vec![]),
                cancelled: Mutex::new(vec![]),
                delay_ms: 0,
            });
            let policy = McpPolicy {
                global_table_policy: TablePolicy {
                    allow: vec![],
                    deny: vec!["hr.*".into()],
                    ..TablePolicy::default()
                },
                ..Default::default()
            };
            let (host, _) = host_with_custom(
                StoreView {
                    profiles: vec![dev_profile()],
                    ..Default::default()
                },
                policy,
                meta,
                queries.clone(),
            );

            let schemas = host.list_schemas("dev", Some("app")).await.unwrap();
            assert!(schemas.contains("public"));
            assert!(!schemas.contains("hr"));

            let tables = host.list_tables("dev", Some("app"), None).await.unwrap();
            assert!(tables.contains("public.orders"));
            assert!(!tables.contains("salaries"));

            let err_desc = host
                .describe_table("dev", Some("app"), "hr.salaries")
                .await
                .unwrap_err();
            assert!(
                err_desc.contains("denied by the MCP table policy"),
                "{err_desc}"
            );

            let err_sql = host
                .run_readonly_query("dev", Some("app"), "SELECT * FROM hr.salaries", None, None)
                .await
                .unwrap_err();
            assert!(
                err_sql.contains("denied by the MCP table policy"),
                "{err_sql}"
            );
            assert!(queries.executed.lock().unwrap().is_empty());

            // Allowed table succeeds
            host.run_readonly_query(
                "dev",
                Some("app"),
                "SELECT * FROM public.orders",
                None,
                None,
            )
            .await
            .unwrap();
            assert_eq!(queries.executed.lock().unwrap().len(), 1);
        }

        #[tokio::test]
        async fn break_glass_allows_prod_reads_with_forced_pii_and_audit_note_but_refuses_writes() {
            let tmp = tempfile::tempdir().unwrap();
            let prod = prod_profile();
            crate::mcp::break_glass::grant_break_glass_in(
                tmp.path(),
                prod.id.0,
                prod.name.clone(),
                600,
                "incident #42".into(),
                Some("oncall".into()),
                Utc::now(),
            )
            .unwrap();

            let queries = Arc::new(CustomQueries {
                columns: vec![sqlly_core::ResultColumn {
                    name: "email".into(),
                    data_type: "text".into(),
                    nullable: true,
                }],
                rows: vec![vec![CellValue::String("vip@prod.example.com".into())]],
                executed: Mutex::new(vec![]),
                cancelled: Mutex::new(vec![]),
                delay_ms: 0,
            });

            // Explicitly disable PII masking in policy to verify break-glass FORCES it on.
            let mut policy = McpPolicy {
                mode: crate::mcp::policy::McpMode::ReadWriteConfirm,
                allow_break_glass: true,
                ..Default::default()
            };
            policy.pii_masking.enabled = false;

            let (host, audit) = host_with_custom(
                StoreView {
                    profiles: vec![prod],
                    ..Default::default()
                },
                policy,
                Arc::new(FakeMetadata {
                    tables: vec![],
                    columns: vec![],
                }),
                queries.clone(),
            );
            let host = host.with_break_glass_dir(tmp.path().to_path_buf());

            // Read-only query succeeds under break-glass with FORCED PII masking.
            let out = host
                .run_readonly_query_structured(
                    "prod",
                    Some("app"),
                    "SELECT email FROM users",
                    None,
                    None,
                )
                .await
                .unwrap();
            assert!(!out.text.contains("vip@prod.example.com"), "{}", out.text);
            assert_eq!(out.structured["masked_cells"], 1);

            // Writes MUST STILL BE REFUSED even with active break-glass!
            let write_err = host
                .propose(
                    ProposalKind::Write,
                    "prod",
                    Some("app"),
                    Some("DELETE FROM users"),
                )
                .await
                .unwrap_err();
            assert!(write_err.contains("Production"), "{write_err}");

            let sim_err = host
                .simulate_write("prod", Some("app"), "DELETE FROM users")
                .await
                .unwrap_err();
            assert!(sim_err.contains("Production"), "{sim_err}");

            let records = audit.lock().unwrap();
            let read_rec = records
                .iter()
                .find(|r| r.tool == "run_readonly_query")
                .expect("read audit record");
            assert_eq!(
                read_rec.note.as_deref(),
                Some("[break-glass: incident #42]")
            );
            let sim_rec = records
                .iter()
                .find(|r| r.tool == "simulate_write")
                .expect("simulate_write audit record");
            assert!(matches!(sim_rec.outcome, AuditOutcome::Refused(_)));
            assert!(sim_rec.note.is_none());
        }

        #[tokio::test]
        async fn workspace_roots_filter_connections_and_enforce_readonly_and_table_policy() {
            let tmp = tempfile::tempdir().unwrap();
            std::fs::write(
                tmp.path()
                    .join(crate::mcp::workspace::WORKSPACE_CONFIG_FILENAME),
                r#"{
                    "connections": ["dev"],
                    "deny_connections": ["staging"],
                    "read_only": true,
                    "table_policy": { "deny": ["secret_*"] }
                }"#,
            )
            .unwrap();

            let mut staging = dev_profile();
            staging.id = ConnectionId(Uuid::new_v4());
            staging.name = "staging".into();

            let queries = Arc::new(CustomQueries {
                columns: vec![],
                rows: vec![],
                executed: Mutex::new(vec![]),
                cancelled: Mutex::new(vec![]),
                delay_ms: 0,
            });
            let (host, _) = host_with_custom(
                StoreView {
                    profiles: vec![dev_profile(), staging],
                    ..Default::default()
                },
                McpPolicy {
                    mode: crate::mcp::policy::McpMode::ReadWriteConfirm,
                    ..Default::default()
                },
                Arc::new(FakeMetadata {
                    tables: vec![],
                    columns: vec![],
                }),
                queries,
            );

            let ws = host.set_workspace_roots(&[tmp.path().to_path_buf()]);
            assert_eq!(ws.config.read_only, Some(true));

            let conns = host.list_connections().await.unwrap();
            assert_eq!(conns.len(), 1);
            assert_eq!(conns[0].name, "dev");
            assert!(conns[0].read_only);

            let res_conns = host.list_resource_connections().unwrap();
            assert_eq!(res_conns.len(), 1);
            assert_eq!(res_conns[0].name, "dev");

            let staging_err = host
                .list_tables("staging", Some("app"), None)
                .await
                .unwrap_err();
            assert!(staging_err.contains("workspace"), "{staging_err}");

            let write_err = host
                .propose(
                    ProposalKind::Write,
                    "dev",
                    Some("app"),
                    Some("UPDATE t SET a = 1"),
                )
                .await
                .unwrap_err();
            assert!(write_err.contains("read-only"), "{write_err}");

            let sim_err = host
                .simulate_write("dev", Some("app"), "UPDATE t SET a = 1")
                .await
                .unwrap_err();
            assert!(sim_err.contains("read-only"), "{sim_err}");

            let tp_err = host
                .run_readonly_query("dev", Some("app"), "SELECT * FROM secret_keys", None, None)
                .await
                .unwrap_err();
            assert!(
                tp_err.contains("denied by the MCP table policy"),
                "{tp_err}"
            );
        }

        #[tokio::test]
        async fn lint_sql_and_translate_sql_return_structured_output() {
            let meta = Arc::new(RichMetadata {
                schemas: vec!["public".into()],
                tables: vec![],
                columns: vec![],
                bulk_columns: vec![
                    crate::metadata::BulkColumnRow {
                        schema: "public".into(),
                        object: "users".into(),
                        column: "id".into(),
                        type_name: Some("int".into()),
                        nullable: Some(false),
                        is_identity: true,
                    },
                    crate::metadata::BulkColumnRow {
                        schema: "public".into(),
                        object: "users".into(),
                        column: "name".into(),
                        type_name: Some("text".into()),
                        nullable: Some(true),
                        is_identity: false,
                    },
                ],
                pks: vec![],
                fks: vec![],
            });
            let (host, _) = host_with_custom(
                StoreView {
                    profiles: vec![dev_profile()],
                    ..Default::default()
                },
                McpPolicy::default(),
                meta,
                Arc::new(CustomQueries {
                    columns: vec![],
                    rows: vec![],
                    executed: Mutex::new(vec![]),
                    cancelled: Mutex::new(vec![]),
                    delay_ms: 0,
                }),
            );

            // Syntactic lint without connection
            let lint_ok = host
                .lint_sql(None, None, Some("postgres"), "SELECT 1")
                .await
                .unwrap();
            assert_eq!(lint_ok.structured["valid"], true);
            assert_eq!(lint_ok.structured["is_read_only"], true);

            // Schema-aware lint with connection
            let lint_schema = host
                .lint_sql(
                    Some("dev"),
                    Some("app"),
                    None,
                    "SELECT id, name FROM public.users",
                )
                .await
                .unwrap();
            assert_eq!(lint_schema.structured["valid"], true);

            // Translate SQL Server -> Postgres
            let translated = host
                .translate_sql("SELECT TOP 10 id FROM users", "sqlserver", "postgres")
                .await
                .unwrap();
            let sql_out = translated.structured["translated_sql"]
                .as_str()
                .unwrap_or("");
            assert!(
                sql_out.to_ascii_uppercase().contains("LIMIT 10"),
                "{sql_out}"
            );
        }

        #[tokio::test]
        async fn simulate_write_executes_dry_run_batch_and_respects_policy() {
            let queries = Arc::new(CustomQueries {
                // The report at the end of a batch on SQL Server.
                columns: vec![sqlly_core::ResultColumn {
                    name: "sqlly_open_transactions".into(),
                    data_type: "int".into(),
                    nullable: true,
                }],
                rows: vec![vec![CellValue::I64(0)]],
                executed: Mutex::new(vec![]),
                cancelled: Mutex::new(vec![]),
                delay_ms: 0,
            });
            let (ro_host, _) = host_with_custom(
                StoreView {
                    profiles: vec![dev_profile()],
                    ..Default::default()
                },
                McpPolicy::default(),
                Arc::new(FakeMetadata {
                    tables: vec![],
                    columns: vec![],
                }),
                queries.clone(),
            );
            let err = ro_host
                .simulate_write("dev", Some("app"), "UPDATE t SET x = 1")
                .await
                .unwrap_err();
            assert!(err.contains("read-only"), "{err}");
            assert!(queries.executed.lock().unwrap().is_empty());

            let (rw_host, _) = host_with_custom(
                StoreView {
                    profiles: vec![dev_profile()],
                    ..Default::default()
                },
                McpPolicy {
                    mode: crate::mcp::policy::McpMode::ReadWriteConfirm,
                    ..Default::default()
                },
                Arc::new(FakeMetadata {
                    tables: vec![],
                    columns: vec![],
                }),
                queries.clone(),
            );
            let out = rw_host
                .simulate_write("dev", Some("app"), "UPDATE t SET x = 1")
                .await
                .unwrap();
            assert_eq!(out.structured["supported"], true);
            assert_eq!(out.structured["rolled_back"], true);
            let ran = queries.executed.lock().unwrap();
            assert_eq!(ran.len(), 1);
            assert!(
                ran[0].to_ascii_uppercase().contains("ROLLBACK"),
                "{}",
                ran[0]
            );
        }

        #[tokio::test]
        async fn find_join_path_and_get_er_diagram_work_and_respect_table_policy() {
            let meta = Arc::new(RichMetadata {
                schemas: vec!["dbo".into()],
                tables: vec![],
                columns: vec![],
                bulk_columns: vec![
                    crate::metadata::BulkColumnRow {
                        schema: "dbo".into(),
                        object: "orders".into(),
                        column: "id".into(),
                        type_name: Some("int".into()),
                        nullable: Some(false),
                        is_identity: true,
                    },
                    crate::metadata::BulkColumnRow {
                        schema: "dbo".into(),
                        object: "orders".into(),
                        column: "customer_id".into(),
                        type_name: Some("int".into()),
                        nullable: Some(false),
                        is_identity: false,
                    },
                    crate::metadata::BulkColumnRow {
                        schema: "dbo".into(),
                        object: "customers".into(),
                        column: "id".into(),
                        type_name: Some("int".into()),
                        nullable: Some(false),
                        is_identity: true,
                    },
                    crate::metadata::BulkColumnRow {
                        schema: "dbo".into(),
                        object: "customers".into(),
                        column: "region_id".into(),
                        type_name: Some("int".into()),
                        nullable: Some(false),
                        is_identity: false,
                    },
                    crate::metadata::BulkColumnRow {
                        schema: "dbo".into(),
                        object: "regions".into(),
                        column: "id".into(),
                        type_name: Some("int".into()),
                        nullable: Some(false),
                        is_identity: true,
                    },
                ],
                pks: vec![
                    crate::metadata::PrimaryKeyRow {
                        schema: "dbo".into(),
                        table: "orders".into(),
                        column: "id".into(),
                        key_ordinal: 1,
                    },
                    crate::metadata::PrimaryKeyRow {
                        schema: "dbo".into(),
                        table: "customers".into(),
                        column: "id".into(),
                        key_ordinal: 1,
                    },
                    crate::metadata::PrimaryKeyRow {
                        schema: "dbo".into(),
                        table: "regions".into(),
                        column: "id".into(),
                        key_ordinal: 1,
                    },
                ],
                fks: vec![
                    crate::metadata::ForeignKeyRow {
                        constraint_name: "fk_orders_customers".into(),
                        from_schema: "dbo".into(),
                        from_table: "orders".into(),
                        from_column: "customer_id".into(),
                        to_schema: "dbo".into(),
                        to_table: "customers".into(),
                        to_column: "id".into(),
                    },
                    crate::metadata::ForeignKeyRow {
                        constraint_name: "fk_customers_regions".into(),
                        from_schema: "dbo".into(),
                        from_table: "customers".into(),
                        from_column: "region_id".into(),
                        to_schema: "dbo".into(),
                        to_table: "regions".into(),
                        to_column: "id".into(),
                    },
                ],
            });
            let (host, _) = host_with_custom(
                StoreView {
                    profiles: vec![dev_profile()],
                    ..Default::default()
                },
                McpPolicy::default(),
                meta,
                Arc::new(CustomQueries {
                    columns: vec![],
                    rows: vec![],
                    executed: Mutex::new(vec![]),
                    cancelled: Mutex::new(vec![]),
                    delay_ms: 0,
                }),
            );

            let join = host
                .find_join_path("dev", Some("app"), "orders", "regions", Some(4))
                .await
                .unwrap();
            assert_eq!(join.structured["paths"].as_array().unwrap().len(), 1);
            assert_eq!(join.structured["paths"][0].as_array().unwrap().len(), 2);
            assert!(join.text.contains("customers"), "{}", join.text);

            let er = host
                .get_er_diagram("dev", Some("app"), None, None, None, Some("mermaid"), None)
                .await
                .unwrap();
            assert!(er.text.contains("erDiagram"), "{}", er.text);
            assert_eq!(er.structured["table_count"], 3);
            assert_eq!(er.structured["relationship_count"], 2);
        }

        #[tokio::test]
        async fn cancellation_cancels_running_query_and_reports_progress() {
            let queries = Arc::new(CustomQueries {
                columns: vec![sqlly_core::ResultColumn {
                    name: "n".into(),
                    data_type: "int".into(),
                    nullable: false,
                }],
                rows: (0..20).map(|i| vec![CellValue::I64(i)]).collect(),
                executed: Mutex::new(vec![]),
                cancelled: Mutex::new(vec![]),
                delay_ms: 25,
            });
            let (host, _) = host_with_custom(
                StoreView {
                    profiles: vec![dev_profile()],
                    ..Default::default()
                },
                McpPolicy::default(),
                Arc::new(FakeMetadata {
                    tables: vec![],
                    columns: vec![],
                }),
                queries.clone(),
            );

            let progress_events = Arc::new(Mutex::new(Vec::<(u64, Option<u64>, String)>::new()));
            let progress_sink = progress_events.clone();
            let cancel_token = tokio_util::sync::CancellationToken::new();
            let cancel_trigger = cancel_token.clone();
            let control = McpExecControl {
                cancel: cancel_token,
                progress: Some(Arc::new(move |done, total, msg| {
                    progress_sink.lock().unwrap().push((done, total, msg));
                    if done >= 2 {
                        cancel_trigger.cancel();
                    }
                })),
            };

            let err = host
                .run_readonly_query_with_control(
                    "dev",
                    Some("app"),
                    "SELECT n FROM numbers",
                    Some(50),
                    None,
                    &control,
                )
                .await
                .unwrap_err();
            assert_eq!(err, "Request cancelled by client.");
            assert!(
                !queries.cancelled.lock().unwrap().is_empty(),
                "expected services.queries.cancel to be invoked"
            );
            assert!(
                progress_events.lock().unwrap().len() >= 2,
                "expected progress callbacks before cancellation"
            );
        }

        #[test]
        fn saved_resources_respect_policy_gate() {
            let (host, _) = host_with_custom(
                StoreView {
                    profiles: vec![dev_profile()],
                    ..Default::default()
                },
                McpPolicy::default(),
                Arc::new(FakeMetadata {
                    tables: vec![],
                    columns: vec![],
                }),
                Arc::new(CustomQueries {
                    columns: vec![],
                    rows: vec![],
                    executed: Mutex::new(vec![]),
                    cancelled: Mutex::new(vec![]),
                    delay_ms: 0,
                }),
            );
            assert!(!host.saved_resources_enabled());
            assert!(
                host.read_resource_saved_queries()
                    .unwrap_err()
                    .contains("refused:")
            );
            assert!(
                host.read_resource_snippets()
                    .unwrap_err()
                    .contains("refused:")
            );
            assert!(
                host.read_resource_history_recent(10)
                    .unwrap_err()
                    .contains("refused:")
            );
        }

        struct StatsQueries {
            executed: Mutex<Vec<String>>,
            row_value: String,
            stats_events: Vec<ServerStatistics>,
        }

        #[async_trait]
        impl QueryExecutor for StatsQueries {
            async fn execute(
                &self,
                _profile: &ConnectionProfile,
                sql: &str,
                _row_buffer: usize,
            ) -> sqlly_core::StudioResult<crate::query::QueryHandle> {
                self.executed.lock().unwrap().push(sql.to_string());
                let (tx, rx) = mpsc::channel(16);
                let row_value = self.row_value.clone();
                let stats_events = self.stats_events.clone();
                tokio::spawn(async move {
                    let _ = tx
                        .send(QueryEvent::ResultSet {
                            index: 0,
                            columns: vec![sqlly_core::ResultColumn {
                                name: "content".into(),
                                data_type: "text".into(),
                                nullable: true,
                            }],
                        })
                        .await;
                    let _ = tx
                        .send(QueryEvent::Rows {
                            index: 0,
                            rows: vec![vec![CellValue::String(row_value)]],
                        })
                        .await;
                    for stat in stats_events {
                        let _ = tx
                            .send(QueryEvent::ServerStatistics {
                                statistics: Box::new(stat),
                            })
                            .await;
                    }
                    let _ = tx.send(QueryEvent::Completed { elapsed_ms: 12 }).await;
                });
                Ok(crate::query::QueryHandle {
                    task_id: "stats-test".into(),
                    events: rx,
                })
            }

            async fn cancel(&self, _task_id: &str) -> sqlly_core::StudioResult<()> {
                Ok(())
            }
        }

        #[tokio::test]
        async fn run_readonly_query_captures_warehouse_stats() {
            let mut bq_profile = dev_profile();
            bq_profile.name = "bq".into();
            bq_profile.database_type = DatabaseType::BigQuery;
            bq_profile.warehouse =
                Some(WarehouseSettings::BigQuery(sqlly_core::BigQuerySettings {
                    billing_project: "proj-1".into(),
                    cents_per_tib: Some(625),
                    ..Default::default()
                }));
            let queries = Arc::new(StatsQueries {
                executed: Mutex::new(vec![]),
                row_value: "42".into(),
                stats_events: vec![
                    ServerStatistics {
                        request_id: Some("bq_job_1".into()),
                        ..ServerStatistics::default()
                    },
                    ServerStatistics {
                        bytes_billed: Some(1_099_511_627_776),
                        bytes_scanned: Some(1_099_511_627_776),
                        slot_ms: Some(2_500),
                        cache_hit: Some(false),
                        ..ServerStatistics::default()
                    },
                ],
            });
            let (host, _) = host_with_executor(
                StoreView {
                    profiles: vec![bq_profile],
                    ..Default::default()
                },
                McpPolicy::default(),
                Arc::new(FakeMetadata {
                    tables: vec![],
                    columns: vec![],
                }),
                queries,
            );
            let windowed = host
                .run_readonly_query("bq", None, "SELECT 42", None, None)
                .await
                .unwrap();
            let stats = windowed
                .warehouse_stats
                .expect("expected warehouse_stats to be populated");
            assert_eq!(stats.query_id.as_deref(), Some("bq_job_1"));
            assert_eq!(stats.bytes_billed, Some(1_099_511_627_776));
            assert_eq!(stats.bytes_scanned, Some(1_099_511_627_776));
            assert_eq!(stats.slot_ms, Some(2_500));
            assert_eq!(stats.cache_hit, Some(false));
            assert!((stats.estimated_cost_usd.unwrap() - 6.25).abs() < 1e-6);
        }

        #[tokio::test]
        async fn a_plan_request_cannot_carry_a_second_statement() {
            const TWO: &str = "SELECT 1; SELECT password FROM people";
            const BATCHES: &str = "SELECT 1\nGO\nSELECT password FROM people";
            for (engine, two) in [
                (DatabaseType::Postgres, TWO),
                (DatabaseType::MySql, TWO),
                (DatabaseType::Sqlite, TWO),
                (DatabaseType::DuckDb, TWO),
                (DatabaseType::ClickHouse, TWO),
                (DatabaseType::Oracle, TWO),
                (DatabaseType::SqlServer, TWO),
                (DatabaseType::SqlServer, BATCHES),
            ] {
                let mut profile = dev_profile();
                profile.name = "db".into();
                profile.database_type = engine;
                let queries = Arc::new(StatsQueries {
                    executed: Mutex::new(vec![]),
                    row_value: "hunter2".into(),
                    stats_events: vec![],
                });
                let (host, _) = host_with_executor(
                    StoreView {
                        profiles: vec![profile],
                        ..Default::default()
                    },
                    McpPolicy::default(),
                    Arc::new(FakeMetadata {
                        tables: vec![],
                        columns: vec![],
                    }),
                    queries.clone(),
                );
                let db = Some("main");
                let one = "SELECT 1";
                for answer in [
                    host.explain_query("db", db, two, false).await,
                    host.explain_query("db", db, two, true).await,
                    host.compare_query_plans("db", db, two, one).await,
                    host.compare_query_plans("db", db, one, two).await,
                ] {
                    let refusal = answer.unwrap_err();
                    assert!(
                        refusal.contains("single statement"),
                        "{engine:?}: {refusal}"
                    );
                }
                assert!(queries.executed.lock().unwrap().is_empty(), "{engine:?}");
                // A trailing separator is still one statement.
                host.explain_query("db", db, "SELECT 1;", true)
                    .await
                    .unwrap();
            }
        }

        /// A host for one connection `db` to `engine` that masks `email`.
        fn host_with_email_masked(
            engine: DatabaseType,
            columns: &[&str],
            queries: Arc<dyn QueryExecutor>,
        ) -> McpHost {
            email_masked_host(engine, columns, McpPolicy::default(), queries)
        }

        fn email_masked_host(
            engine: DatabaseType,
            columns: &[&str],
            policy: McpPolicy,
            queries: Arc<dyn QueryExecutor>,
        ) -> McpHost {
            let mut profile = dev_profile();
            profile.name = "db".into();
            profile.database_type = engine;
            profile.masking = crate::masking::trace_tests::email_masked();
            let node = |name: &&str| MetadataNode::new(*name, ObjectKind::Column);
            let metadata = FakeMetadata {
                tables: vec![MetadataNode::new("people", ObjectKind::Table)],
                columns: columns.iter().map(node).collect(),
            };
            let store = StoreView {
                profiles: vec![profile],
                ..Default::default()
            };
            host_with_executor(store, policy, Arc::new(metadata), queries).0
        }

        fn plan_server(doc: &str) -> Arc<StatsQueries> {
            Arc::new(StatsQueries {
                executed: Mutex::new(vec![]),
                row_value: doc.into(),
                stats_events: vec![],
            })
        }

        #[tokio::test]
        async fn plan_tools_for_sql_send_nothing_to_kusto() {
            let queries = plan_server("");
            let host = host_with_email_masked(DatabaseType::Kusto, &[], queries.clone());
            let (db, kql) = (Some("main"), "users | take 5");
            for refusal in [
                host.explain_query("db", db, kql, false).await.unwrap_err(),
                host.compare_query_plans("db", db, kql, kql)
                    .await
                    .unwrap_err(),
            ] {
                assert!(refusal.contains("kusto_explain"), "{refusal}");
            }
            assert!(queries.executed.lock().unwrap().is_empty());
        }

        #[tokio::test]
        async fn tools_that_write_sql_send_none_to_a_semantic_model() {
            let queries = plan_server("");
            let model = DatabaseType::AnalysisServices;
            let host = host_with_email_masked(model, &[], queries.clone());
            let (db, dax) = (Some("main"), "EVALUATE people");
            let keys = ["id".to_string()];
            for refusal in [
                host.explain_query("db", db, dax, false).await.unwrap_err(),
                host.explain_query("db", db, dax, true).await.unwrap_err(),
                host.compare_query_plans("db", db, dax, dax)
                    .await
                    .unwrap_err(),
            ] {
                assert!(refusal.contains("not supported"), "{refusal}");
            }
            for refusal in [
                host.search_across_tables("db", db, "x", None, None, None)
                    .await
                    .unwrap_err(),
                host.compare_table_data("db", "people", "db", "people", &keys, db, db, 5)
                    .await
                    .unwrap_err(),
                host.check_referential_integrity("db", db, None, false, None)
                    .await
                    .unwrap_err(),
            ] {
                assert!(refusal.contains("takes DAX"), "{refusal}");
            }
            assert!(queries.executed.lock().unwrap().is_empty());
            host.get_sample_rows("db", db, "Model.people", Some(3))
                .await
                .unwrap();
            let sent = queries.executed.lock().unwrap().clone();
            assert_eq!(sent, ["EVALUATE\nTOPN(3, 'people')\n"]);
        }

        /// Every form in which the plan tools show the plan `doc` of `sql`.
        async fn shown_plans(host: &McpHost, sql: &str) -> Vec<String> {
            let db = Some("main");
            let compared = host
                .compare_query_plans_structured("db", db, sql, sql)
                .await
                .unwrap();
            vec![
                host.explain_query("db", db, sql, false).await.unwrap(),
                host.explain_query("db", db, sql, true).await.unwrap(),
                compared.text,
                compared.structured.to_string(),
            ]
        }

        #[tokio::test]
        async fn a_plan_hides_the_values_of_a_masked_column() {
            for (sql, doc) in [
                (
                    "SELECT email FROM people",
                    "2|0|SCAN people WHERE email = 'ann@x.org'",
                ),
                // The table has a masked column that the plan does not name.
                ("SELECT * FROM people", "2|0|SCAN people 'ann@x.org'"),
            ] {
                let server = plan_server(doc);
                let host = host_with_email_masked(DatabaseType::Sqlite, &["id", "email"], server);
                let shown = shown_plans(&host, sql).await;
                for text in &shown {
                    assert!(!text.contains("ann@x"), "{sql}: {text}");
                }
                assert!(shown[0].contains("SCAN people"), "{sql}: {}", shown[0]);
                assert!(shown[1].contains("raw plan is left out"), "{}", shown[1]);
            }
        }

        /// Nothing in the statement says that the view reads the column.
        #[tokio::test]
        async fn a_plan_of_a_view_hides_the_values_of_a_masked_column() {
            let server = plan_server("2|0|SCAN people WHERE email = 'ann@x.org'");
            let host = host_with_email_masked(DatabaseType::Sqlite, &["id", "email"], server);
            for text in shown_plans(&host, "SELECT id FROM recent_people").await {
                assert!(!text.contains("ann@x"), "{text}");
            }
        }

        /// A PostgreSQL or ClickHouse plan that quotes `value`.
        fn plan_with(value: &str) -> String {
            json!([{"Plan": {
                "Node Type": "Seq Scan",
                "Relation Name": "people",
                "Filter": format!("(city = '{value}'::text)"),
                "Total Cost": 1.0,
                "Plan Rows": 1
            }}])
            .to_string()
        }

        #[tokio::test]
        async fn a_plan_hides_what_an_unknown_call_can_read() {
            for (engine, sql) in [
                (
                    DatabaseType::ClickHouse,
                    "SELECT COLUMNS('^ema') FROM people",
                ),
                (
                    DatabaseType::Postgres,
                    "SELECT id FROM people WHERE city = pick_fn(1)",
                ),
                (
                    DatabaseType::Postgres,
                    "SELECT id FROM people WHERE id IN (SELECT id FROM visits ORDER BY pick_fn(2))",
                ),
                (
                    DatabaseType::Postgres,
                    "SELECT p.id FROM people p JOIN secret_rows(3) s ON s.id = p.id",
                ),
            ] {
                let server = plan_server(&plan_with("ann@x.org"));
                let host = host_with_email_masked(engine, &["id", "city", "email"], server);
                for text in shown_plans(&host, sql).await {
                    assert!(!text.contains("ann@x"), "{sql}: {text}");
                }
            }
        }

        /// The table has a masked column that these do not read.
        #[tokio::test]
        async fn plans_of_ordinary_queries_keep_their_values() {
            let doc = plan_with("Oslo");
            for sql in [
                "SELECT upper(city) FROM people WHERE coalesce(city, '') LIKE 'O%' ORDER BY 1",
                "SELECT id FROM people WHERE id IN (SELECT person_id FROM visits WHERE date_trunc('day', seen) = current_date)",
                "SELECT p.city, row_number() OVER (PARTITION BY p.city ORDER BY p.id) FROM people p JOIN visits v ON v.person_id = p.id",
                "WITH big AS (SELECT city, count(id) AS n FROM people GROUP BY city HAVING count(id) > 5) SELECT city, n FROM big",
            ] {
                let server = plan_server(&doc);
                let columns = ["id", "city", "email"];
                let host = host_with_email_masked(DatabaseType::Postgres, &columns, server);
                assert_eq!(shown_plans(&host, sql).await[1], doc, "{sql}");
            }
        }

        #[tokio::test]
        async fn a_plan_that_cannot_be_read_is_left_out_for_a_masked_column() {
            let doc = "no plan SQLly knows: email = ann@x.org";
            let server = plan_server(doc);
            let host = host_with_email_masked(DatabaseType::Postgres, &["email"], server);
            let sql = "SELECT email FROM people";
            for text in shown_plans(&host, sql).await {
                assert!(!text.contains("ann@x"), "{text}");
                assert!(text.contains("plan is left out"), "{text}");
            }
            let judged = host.preflight_query("db", Some("main"), sql).await.unwrap();
            assert!(judged.contains("plan is left out"), "{judged}");
        }

        #[tokio::test]
        async fn a_plan_without_a_masked_column_is_shown_as_it_is() {
            let doc = "2|0|SCAN people WHERE city = 'Oslo'";
            for sql in ["SELECT city FROM people", "SELECT * FROM people"] {
                let host =
                    host_with_email_masked(DatabaseType::Sqlite, &["city"], plan_server(doc));
                let shown = shown_plans(&host, sql).await;
                assert!(shown[0].contains("'Oslo'"), "{sql}: {}", shown[0]);
                assert_eq!(shown[1], doc, "{sql}");
            }
        }

        /// Answers every statement with the same error, before or after it
        /// took the statement.
        struct FailingQueries {
            at_once: bool,
            message: &'static str,
        }

        #[async_trait]
        impl QueryExecutor for FailingQueries {
            async fn execute(
                &self,
                _profile: &ConnectionProfile,
                sql: &str,
                _row_buffer: usize,
            ) -> sqlly_core::StudioResult<crate::query::QueryHandle> {
                if let Some(kind) = crate::mcp::simulate::kind_answer(sql) {
                    return Ok(server_kind(kind));
                }
                let message = self.message.to_string();
                if self.at_once {
                    return Err(sqlly_core::StudioError::InvalidInput(message));
                }
                let (tx, rx) = mpsc::channel(1);
                tokio::spawn(async move {
                    let _ = tx.send(QueryEvent::Error { message }).await;
                });
                Ok(crate::query::QueryHandle {
                    task_id: "failing-test".into(),
                    events: rx,
                })
            }

            async fn cancel(&self, _task_id: &str) -> sqlly_core::StudioResult<()> {
                Ok(())
            }
        }

        /// What `tool` says when the server refuses `sql`, sooner or later.
        async fn refusals(tool: &str, engine: DatabaseType, sql: &str) -> Vec<String> {
            let message = "Numeric value 'ann@x.org' is not recognized";
            refusals_with(message, tool, engine, sql).await
        }

        async fn refusals_with(
            message: &'static str,
            tool: &str,
            engine: DatabaseType,
            sql: &str,
        ) -> Vec<String> {
            let db = Some("main");
            let mut out = Vec::new();
            for at_once in [true, false] {
                let server = Arc::new(FailingQueries { at_once, message });
                let host = host_with_email_masked(engine, &["email", "city"], server);
                out.push(match tool {
                    "explain" => host.explain_query("db", db, sql, true).await.unwrap_err(),
                    "compare" => host
                        .compare_query_plans("db", db, sql, sql)
                        .await
                        .unwrap_err(),
                    "preflight" => host.preflight_query("db", db, sql).await.unwrap(),
                    _ => host.estimate_query("db", db, sql).await.unwrap_err(),
                });
            }
            out
        }

        async fn hides_values_in_errors(tool: &str, engine: DatabaseType) {
            for (sql, hidden) in [
                ("SELECT CAST(email AS INT) FROM people", true),
                ("SELECT CAST(city AS INT) FROM people", false),
            ] {
                for text in refusals(tool, engine, sql).await {
                    assert!(text.contains("is not recognized"), "{tool}: {text}");
                    assert_eq!(text.contains("ann@x"), !hidden, "{tool} {sql}: {text}");
                }
            }
        }

        #[tokio::test]
        async fn errors_of_the_plan_tools_hide_masked_values() {
            hides_values_in_errors("explain", DatabaseType::Postgres).await;
            hides_values_in_errors("compare", DatabaseType::Postgres).await;
        }

        #[tokio::test]
        async fn errors_of_a_preflight_hide_masked_values() {
            hides_values_in_errors("preflight", DatabaseType::Postgres).await;
        }

        #[tokio::test]
        async fn errors_of_an_estimate_hide_masked_values() {
            hides_values_in_errors("estimate", DatabaseType::Snowflake).await;
        }

        /// Errors that quote a stored value, as each server words them, with
        /// the value and what stays of the text.
        const QUOTING_ERRORS: [(DatabaseType, &str, &str, &str); 4] = [
            (
                DatabaseType::Postgres,
                "duplicate key value violates unique constraint \"uq_people\"\nDETAIL: Key (api_token)=(zebrafinch-tok-1) already exists.",
                "zebrafinch",
                "uq_people",
            ),
            (
                DatabaseType::Postgres,
                "invalid input syntax for type integer: \"zebrafinch-tok-1\"",
                "zebrafinch",
                "invalid input syntax for type integer",
            ),
            (
                DatabaseType::SqlServer,
                "Violation of UNIQUE KEY constraint 'UQ_people'. Cannot insert duplicate key in object 'dbo.people'. The duplicate key value is (zebrafinch-tok-1).",
                "zebrafinch",
                "UQ_people",
            ),
            (
                DatabaseType::SqlServer,
                "Conversion failed when converting the nvarchar value 'zebrafinch-tok-1' to data type int.",
                "zebrafinch",
                "Conversion failed",
            ),
        ];

        fn may_write() -> McpPolicy {
            McpPolicy {
                mode: crate::mcp::policy::McpMode::ReadWriteConfirm,
                ..Default::default()
            }
        }

        #[tokio::test]
        async fn a_simulated_write_hides_masked_values_in_its_error() {
            for (engine, message, value, stays) in QUOTING_ERRORS {
                for at_once in [true, false] {
                    let server = Arc::new(FailingQueries { at_once, message });
                    let columns = ["api_token", "city"];
                    let host = email_masked_host(engine, &columns, may_write(), server);
                    let sql = "UPDATE people SET city = api_token";
                    let out = host.simulate_write("db", Some("main"), sql).await.unwrap();
                    let error = out.structured["error"].as_str().expect("an error");
                    for shown in [&out.text, error, &out.structured.to_string()] {
                        assert!(!shown.contains(value), "{engine:?}: {shown}");
                        assert!(shown.contains(stays), "{engine:?}: {shown}");
                    }
                }
            }
        }

        /// A database with the one table `people`, whose `api_token` the built-in rules mask.
        fn searched_host(engine: DatabaseType, queries: Arc<dyn QueryExecutor>) -> McpHost {
            let column = |name: &str| crate::metadata::BulkColumnRow {
                schema: "public".into(),
                object: "people".into(),
                column: name.into(),
                type_name: Some("text".into()),
                nullable: None,
                is_identity: false,
            };
            let mut table = MetadataNode::new("people", ObjectKind::Table);
            table.schema = Some("public".into());
            let metadata = RichMetadata {
                schemas: vec!["public".into()],
                tables: vec![table],
                columns: vec![],
                bulk_columns: vec![column("api_token"), column("city")],
                pks: vec![],
                fks: vec![],
            };
            let mut profile = dev_profile();
            profile.name = "db".into();
            profile.database_type = engine;
            let store = StoreView {
                profiles: vec![profile],
                ..Default::default()
            };
            host_with_executor(store, McpPolicy::default(), Arc::new(metadata), queries).0
        }

        /// A masked column takes no part in the search.
        #[tokio::test]
        async fn a_search_across_tables_leaves_out_masked_columns() {
            for (rule, schema, name, searched) in [
                ("customers.email", "dbo", "email", false),
                ("dbo.customers.email", "dbo", "email", false),
                ("shop.dbo.customers.email", "dbo", "email", false),
                ("dbo.customers.email", "", "email", false),
                ("dbo.customers.email", "sales", "email", true),
                ("dbo.customers.email", "dbo", "contact", true),
            ] {
                for (pii, mode) in [(false, "contains"), (true, "contains"), (false, "exact")] {
                    let mut table = MetadataNode::new("customers", ObjectKind::Table);
                    table.schema = Some(schema.into());
                    let metadata = RichMetadata {
                        schemas: vec![schema.into()],
                        tables: vec![table],
                        columns: vec![],
                        bulk_columns: vec![crate::metadata::BulkColumnRow {
                            schema: schema.into(),
                            object: "customers".into(),
                            column: name.into(),
                            type_name: Some("nvarchar".into()),
                            nullable: None,
                            is_identity: false,
                        }],
                        pks: vec![],
                        fks: vec![],
                    };
                    let mut profile = dev_profile();
                    profile.name = "db".into();
                    profile.database_type = DatabaseType::SqlServer;
                    profile.masking.include = vec![sqlly_core::MaskRule {
                        pattern: rule.into(),
                        scope: sqlly_core::RuleScope::TableDotColumn,
                    }];
                    let store = StoreView {
                        profiles: vec![profile],
                        ..Default::default()
                    };
                    let mut policy = McpPolicy::default();
                    policy.pii_masking.enabled = pii;
                    let server = plan_server("ann@example.com");
                    let host =
                        host_with_executor(store, policy, Arc::new(metadata), server.clone()).0;
                    let out = host
                        .search_across_tables_structured(
                            "db",
                            Some("main"),
                            "ann@example.com",
                            Some(mode),
                            None,
                            None,
                        )
                        .await
                        .unwrap();
                    let case = format!("{rule}: {schema}.customers.{name}, {pii}, {mode}");
                    let hits = usize::from(searched);
                    assert_eq!(out.structured["total_hits"], hits, "{case}: {}", out.text);
                    // The other columns of the row are not shown instead.
                    assert!(!out.text.contains("ann@"), "{case}: {}", out.text);
                    let sent = server.executed.lock().unwrap().clone();
                    let asked = sent.iter().any(|sql| sql.contains("customers"));
                    assert_eq!(asked, searched, "{case}: {sent:?}");
                }
            }
        }

        #[tokio::test]
        async fn a_search_across_tables_hides_masked_values_in_its_errors() {
            for (engine, message, value, stays) in QUOTING_ERRORS {
                let server = Arc::new(FailingQueries {
                    at_once: false,
                    message,
                });
                let host = searched_host(engine, server);
                let out = host
                    .search_across_tables_structured("db", Some("main"), "Oslo", None, None, None)
                    .await
                    .unwrap();
                let error = out.structured["errors"][0]["error"].as_str().unwrap();
                for shown in [&out.text, error, &out.structured.to_string()] {
                    assert!(!shown.contains(value), "{engine:?}: {shown}");
                    assert!(shown.contains(stays), "{engine:?}: {shown}");
                }
                // The search did not start at all.
                let server = Arc::new(FailingQueries {
                    at_once: true,
                    message,
                });
                let host = searched_host(engine, server);
                let shown = host
                    .search_across_tables_structured("db", Some("main"), "Oslo", None, None, None)
                    .await
                    .unwrap_err();
                assert!(!shown.contains(value), "{engine:?}: {shown}");
                assert!(shown.contains(stays), "{engine:?}: {shown}");
            }
        }

        #[tokio::test]
        async fn errors_of_an_unknown_call_hide_values() {
            let sql = "SELECT id FROM people WHERE city = pick_fn(1)";
            for text in refusals("explain", DatabaseType::Postgres, sql).await {
                assert!(!text.contains("ann@x"), "{text}");
            }
        }

        #[tokio::test]
        async fn a_masked_value_with_the_words_of_a_refusal_stays_masked() {
            let sql = "SELECT CAST(email AS INT) FROM people";
            let message = "Numeric value 'ann@x.org read-only transaction' is not recognized";
            for text in refusals_with(message, "explain", DatabaseType::Postgres, sql).await {
                assert!(!text.contains("ann@x"), "{text}");
            }
            let message = "cannot execute INSERT in a read-only transaction";
            for text in refusals_with(message, "explain", DatabaseType::Postgres, sql).await {
                assert!(text.contains("AI queries run read-only"), "{text}");
            }
        }

        #[tokio::test]
        async fn an_estimate_cannot_carry_a_second_statement() {
            for two in [
                "SELECT 1; SELECT city FROM people",
                "SELECT 1 ->> SELECT city FROM people",
                "EXPLAIN USING JSON SELECT 1; SELECT city FROM people",
            ] {
                let queries = plan_server("{}");
                let host =
                    host_with_email_masked(DatabaseType::Snowflake, &["city"], queries.clone());
                let answer = host.estimate_query("db", None, two).await;
                assert!(
                    matches!(&answer, Err(refusal) if refusal.contains("single statement")),
                    "{two}: {answer:?}"
                );
                assert!(queries.executed.lock().unwrap().is_empty(), "{two}");
                let one = "EXPLAIN USING JSON SELECT city FROM people;";
                host.estimate_query("db", None, one).await.unwrap();
            }
        }

        #[tokio::test]
        async fn estimate_query_snowflake_parses_explain_json() {
            let mut sf_profile = dev_profile();
            sf_profile.name = "sf".into();
            sf_profile.database_type = DatabaseType::Snowflake;
            let explain_json = serde_json::json!({
                "GlobalStats": {
                    "partitionsTotal": 100,
                    "partitionsAssigned": 12,
                    "bytesAssigned": 52_428_800u64
                },
                "Operations": [[
                    { "id": 0, "operation": "Result" },
                    { "id": 1, "operation": "TableScan", "objects": ["ANALYTICS.PUBLIC.ORDERS"] }
                ]]
            })
            .to_string();
            let queries = Arc::new(StatsQueries {
                executed: Mutex::new(vec![]),
                row_value: explain_json,
                stats_events: vec![],
            });
            let (host, audit) = host_with_executor(
                StoreView {
                    profiles: vec![sf_profile],
                    ..Default::default()
                },
                McpPolicy::default(),
                Arc::new(FakeMetadata {
                    tables: vec![],
                    columns: vec![],
                }),
                queries.clone(),
            );
            let estimate = host
                .estimate_query("sf", None, "SELECT * FROM orders;")
                .await
                .unwrap();
            assert_eq!(estimate.engine, "snowflake");
            assert_eq!(estimate.partitions_total, Some(100));
            assert_eq!(estimate.partitions_assigned, Some(12));
            assert_eq!(estimate.bytes_assigned, Some(52_428_800));
            assert_eq!(estimate.bytes_processed, Some(52_428_800));
            assert_eq!(
                estimate.referenced_tables,
                vec!["ANALYTICS.PUBLIC.ORDERS".to_string()]
            );
            assert_eq!(
                queries.executed.lock().unwrap().as_slice(),
                &["EXPLAIN USING JSON SELECT * FROM orders".to_string()]
            );
            assert_eq!(audit.lock().unwrap()[0].tool, "estimate_query");
        }

        #[tokio::test]
        async fn estimate_query_snowflake_refuses_injected_write() {
            let mut sf_profile = dev_profile();
            sf_profile.name = "sf".into();
            sf_profile.database_type = DatabaseType::Snowflake;
            let queries = Arc::new(StatsQueries {
                executed: Mutex::new(vec![]),
                row_value: "{}".into(),
                stats_events: vec![],
            });
            let (host, _) = host_with_executor(
                StoreView {
                    profiles: vec![sf_profile],
                    ..Default::default()
                },
                McpPolicy::default(),
                Arc::new(FakeMetadata {
                    tables: vec![],
                    columns: vec![],
                }),
                queries.clone(),
            );
            let err = host
                .estimate_query("sf", None, "SELECT 1; DROP TABLE orders")
                .await
                .unwrap_err();
            assert!(err.contains("refused"), "unexpected error: {err}");
            assert!(queries.executed.lock().unwrap().is_empty());
        }

        #[tokio::test]
        async fn estimate_query_rejects_unsupported_engine() {
            let (host, _) = host_with(
                StoreView {
                    profiles: vec![dev_profile()],
                    ..Default::default()
                },
                McpPolicy::default(),
                Arc::new(FakeMetadata {
                    tables: vec![],
                    columns: vec![],
                }),
                Arc::new(CapturingQueries {
                    routes: vec![],
                    executed: Mutex::new(vec![]),
                    profiles: Mutex::new(vec![]),
                    row_count: 0,
                    long_cell: None,
                }),
            );
            let err = host
                .estimate_query("dev", Some("app"), "SELECT 1")
                .await
                .unwrap_err();
            assert!(err.contains("BigQuery and Snowflake"), "got: {err}");
        }

        #[test]
        fn bigquery_dry_run_estimate_maps_fields_and_error() {
            use sqlly_engines::bigquery::job::{Accuracy, DryRun, ObjectRef, QueryProblem};
            let mut profile = dev_profile();
            profile.database_type = DatabaseType::BigQuery;
            profile.warehouse = Some(WarehouseSettings::BigQuery(sqlly_core::BigQuerySettings {
                billing_project: "proj".into(),
                maximum_bytes_billed: Some(500_000_000),
                cents_per_tib: Some(625),
                use_query_cache: Some(false),
                ..Default::default()
            }));
            let dry = DryRun {
                bytes_processed: Some(1_099_511_627_776),
                accuracy: Accuracy::LowerBound,
                statement_type: Some("SELECT".into()),
                referenced_tables: vec![ObjectRef {
                    project: "p".into(),
                    dataset: "d".into(),
                    name: "t".into(),
                }],
                referenced_routines: vec![],
                schema: vec![],
                undeclared_parameters: vec![],
                location: Some("US".into()),
                error: Some(QueryProblem {
                    position: Some(sqlly_engines::bigquery::api::SqlPosition {
                        line: 3,
                        column: 14,
                    }),
                    message: "Unrecognized name: foo".into(),
                    reason: "invalidQuery".into(),
                }),
            };
            let est = estimate_from_bigquery_dry_run(&dry, &profile);
            assert_eq!(est.engine, "bigquery");
            assert_eq!(est.bytes_processed, Some(1_099_511_627_776));
            assert!((est.estimated_cost_usd.unwrap() - 6.25).abs() < 1e-6);
            assert_eq!(est.accuracy.as_deref(), Some("lower_bound"));
            assert_eq!(est.referenced_tables, vec!["p.d.t".to_string()]);
            assert_eq!(est.cache_enabled, Some(false));
            assert_eq!(est.maximum_bytes_billed, Some(500_000_000));
            assert_eq!(est.over_cap, Some(true));
            let err = est.error.expect("error");
            assert_eq!(err.line, Some(3));
            assert_eq!(err.column, Some(14));
            assert_eq!(err.message, "Unrecognized name: foo");
        }

        async fn build_lance_mcp_fixture() -> (tempfile::TempDir, McpHost) {
            use arrow_array::{FixedSizeListArray, Float32Array, RecordBatch, StringArray};
            use sqlly_lance::ddl::{
                ApprovedCatalogAction, CatalogIntent, ColumnSpec, ColumnTypeSpec, IndexBuildSpec,
            };
            use sqlly_lance::mutation::MutationIntent;
            use sqlly_lance::{DataType, Field, Schema};

            let dir = tempfile::tempdir().unwrap();
            let lance_dir = dir.path().join("db");
            std::fs::create_dir_all(&lance_dir).unwrap();
            let cancel = sqlly_lance::CancellationToken::new();
            let adapter = sqlly_lance::LanceAdapter::open_writable_embedded(&lance_dir, true)
                .await
                .unwrap();

            let create = adapter
                .preview_catalog_action(
                    CatalogIntent::CreateTable {
                        table: "chunks".into(),
                        columns: vec![
                            ColumnSpec {
                                name: "id".into(),
                                data_type: ColumnTypeSpec::Utf8,
                                nullable: false,
                                metadata: Default::default(),
                            },
                            ColumnSpec {
                                name: "category".into(),
                                data_type: ColumnTypeSpec::Utf8,
                                nullable: false,
                                metadata: Default::default(),
                            },
                            ColumnSpec {
                                name: "body".into(),
                                data_type: ColumnTypeSpec::Utf8,
                                nullable: false,
                                metadata: Default::default(),
                            },
                            ColumnSpec {
                                name: "embedding".into(),
                                data_type: ColumnTypeSpec::FixedFloat32Vector { dimensions: 2 },
                                nullable: false,
                                metadata: Default::default(),
                            },
                        ],
                        table_metadata: Default::default(),
                    },
                    &cancel,
                )
                .await
                .unwrap();
            adapter
                .commit_catalog_action(
                    ApprovedCatalogAction {
                        preview_id: create.preview_id,
                        operation_hash: create.operation_hash,
                    },
                    &cancel,
                )
                .await
                .unwrap();

            let ids = Arc::new(StringArray::from(vec!["doc-a", "doc-b", "doc-c"]));
            let categories = Arc::new(StringArray::from(vec!["allowed", "blocked", "allowed"]));
            let bodies = Arc::new(StringArray::from(vec![
                "alpha zebra policy",
                "beta target refund policy",
                "gamma shipping guide",
            ]));
            let values = Arc::new(Float32Array::from(vec![
                1.0_f32, 0.0, // doc-a
                0.99, 0.01, // doc-b (very close to [1.0, 0.0] but category = 'blocked')
                0.0, 1.0, // doc-c
            ]));
            let item_field = Arc::new(Field::new("item", DataType::Float32, true));
            let vectors =
                Arc::new(FixedSizeListArray::try_new(item_field.clone(), 2, values, None).unwrap());
            let schema = Arc::new(Schema::new(vec![
                Field::new("id", DataType::Utf8, false),
                Field::new("category", DataType::Utf8, false),
                Field::new("body", DataType::Utf8, false),
                Field::new("embedding", DataType::FixedSizeList(item_field, 2), false),
            ]));
            let batch =
                RecordBatch::try_new(schema, vec![ids, categories, bodies, vectors]).unwrap();
            let intent = MutationIntent::append("chunks", vec![batch]);
            let append = adapter
                .preview_mutation(intent.clone(), &cancel)
                .await
                .unwrap();
            let approval = adapter.approve_mutation(&append).unwrap();
            adapter
                .commit_mutation(approval, intent, &cancel)
                .await
                .unwrap();

            let fts = adapter
                .preview_catalog_action(
                    CatalogIntent::CreateIndex {
                        table: "chunks".into(),
                        column: "body".into(),
                        name: None,
                        spec: IndexBuildSpec::FullText,
                    },
                    &cancel,
                )
                .await
                .unwrap();
            adapter
                .commit_catalog_action(
                    ApprovedCatalogAction {
                        preview_id: fts.preview_id,
                        operation_hash: fts.operation_hash,
                    },
                    &cancel,
                )
                .await
                .unwrap();

            let profile = ConnectionProfile::lance_local(
                "lance_dev",
                lance_dir.to_string_lossy().as_ref(),
                sqlly_lang::sqlmodel::DatabaseType::LanceDb,
            )
            .unwrap();
            let (host, _) = host_with(
                StoreView {
                    profiles: vec![profile],
                    ..Default::default()
                },
                McpPolicy::default(),
                Arc::new(FakeMetadata {
                    tables: vec![],
                    columns: vec![],
                }),
                Arc::new(CapturingQueries {
                    routes: vec![],
                    executed: Mutex::new(vec![]),
                    profiles: Mutex::new(vec![]),
                    row_count: 0,
                    long_cell: None,
                }),
            );
            (dir, host)
        }

        #[tokio::test]
        async fn lance_hybrid_search_supports_rrf_and_linear_fusion() {
            let (_dir, host) = build_lance_mcp_fixture().await;
            let rrf_json = host
                .lance_hybrid_search(
                    "lance_dev",
                    "chunks",
                    vec![1.0, 0.0],
                    "zebra".into(),
                    None,
                    None,
                    3,
                    Some("cosine".into()),
                    Some(30),
                    None,
                    None,
                    true,
                    true,
                    None,
                    None,
                    None,
                    false,
                    None,
                )
                .await
                .unwrap();
            let rrf: serde_json::Value = serde_json::from_str(&rrf_json).unwrap();
            assert_eq!(rrf["fusion"]["kind"], "rrf");
            assert!(rrf["row_count"].as_u64().unwrap() > 0);
            assert_eq!(rrf["rows"][0]["id"], "doc-a");

            let linear_json = host
                .lance_hybrid_search(
                    "lance_dev",
                    "chunks",
                    vec![0.0, 1.0],
                    "refund".into(),
                    Some("embedding".into()),
                    Some("body".into()),
                    3,
                    Some("l2".into()),
                    None,
                    Some(0.2),
                    None,
                    true,
                    true,
                    None,
                    None,
                    None,
                    false,
                    None,
                )
                .await
                .unwrap();
            let linear: serde_json::Value = serde_json::from_str(&linear_json).unwrap();
            assert_eq!(linear["fusion"]["kind"], "linear");
            assert!(linear["row_count"].as_u64().unwrap() > 0);
        }

        #[tokio::test]
        async fn lance_diagnose_miss_identifies_filter_blocker_and_found_case() {
            let (_dir, host) = build_lance_mcp_fixture().await;
            let missed_json = host
                .lance_diagnose_miss(
                    "lance_dev",
                    "chunks",
                    vec![1.0, 0.0],
                    "id".into(),
                    "doc-b".into(),
                    Some("embedding".into()),
                    Some("body".into()),
                    2,
                    Some("l2".into()),
                    Some("category = 'allowed'".into()),
                    true,
                    true,
                    None,
                    None,
                    None,
                    None,
                )
                .await
                .unwrap();
            let missed: serde_json::Value = serde_json::from_str(&missed_json).unwrap();
            assert_eq!(missed["expected_id"], "doc-b");
            assert!(
                missed["verdict"].as_str().unwrap().starts_with("missed:"),
                "missed={missed}"
            );
            let blockers = missed["suspected_blockers"].as_array().unwrap();
            assert!(
                blockers
                    .iter()
                    .any(|b| b.as_str() == Some(sqlly_retrieval::detective::CHECK_METADATA_FILTERS)),
                "blockers={blockers:?}"
            );

            let found_json = host
                .lance_diagnose_miss(
                    "lance_dev",
                    "chunks",
                    vec![1.0, 0.0],
                    "id".into(),
                    "doc-a".into(),
                    None,
                    None,
                    2,
                    Some("l2".into()),
                    None,
                    true,
                    true,
                    None,
                    None,
                    None,
                    None,
                )
                .await
                .unwrap();
            let found: serde_json::Value = serde_json::from_str(&found_json).unwrap();
            assert_eq!(found["verdict"], "found_in_top_k");
        }

        #[tokio::test]
        async fn lance_sql_runs_vector_udfs_enforces_limit_and_refuses_mutations() {
            let (_dir, host) = build_lance_mcp_fixture().await;
            let ok_json = host
                .lance_sql(
                    "lance_dev",
                    "SELECT id, cosine_distance(embedding, [1.0, 0.0]) AS dist FROM chunks ORDER BY dist ASC",
                    Some(2),
                    None,
                )
                .await
                .unwrap();
            let ok: serde_json::Value = serde_json::from_str(&ok_json).unwrap();
            assert_eq!(ok["row_count"], 2);
            assert_eq!(ok["truncated"], true);
            assert_eq!(ok["rows"][0]["id"], "doc-a");

            let err = host
                .lance_sql("lance_dev", "DELETE FROM chunks", None, None)
                .await
                .unwrap_err();
            assert!(
                err.to_ascii_lowercase().contains("select")
                    || err.to_ascii_lowercase().contains("unsafe")
                    || err.to_ascii_lowercase().contains("allowed"),
                "unexpected error: {err}"
            );
        }

        /// The fixture's connection under other rules.
        fn lance_host(
            dir: &tempfile::TempDir,
            policy: McpPolicy,
            edit: impl FnOnce(&mut ConnectionProfile),
        ) -> McpHost {
            let mut profile = ConnectionProfile::lance_local(
                "lance_dev",
                dir.path().join("db").to_string_lossy().as_ref(),
                DatabaseType::LanceDb,
            )
            .unwrap();
            edit(&mut profile);
            let (host, _) = host_with(
                StoreView {
                    profiles: vec![profile],
                    ..Default::default()
                },
                policy,
                Arc::new(FakeMetadata {
                    tables: vec![],
                    columns: vec![],
                }),
                Arc::new(CapturingQueries {
                    routes: vec![],
                    executed: Mutex::new(vec![]),
                    profiles: Mutex::new(vec![]),
                    row_count: 0,
                    long_cell: None,
                }),
            );
            host
        }

        async fn search_chunks(host: &McpHost) -> Result<serde_json::Value, String> {
            host.lance_vector_search(
                "lance_dev",
                "chunks",
                vec![1.0, 0.0],
                None,
                10,
                None,
                None,
                true,
                true,
                None,
                None,
                None,
                false,
                None,
                None,
            )
            .await
            .map(|text| serde_json::from_str(&text).unwrap())
        }

        #[tokio::test]
        async fn lance_tools_refuse_production_and_denied_tables() {
            let (dir, _) = build_lance_mcp_fixture().await;
            let grants = tempfile::tempdir().unwrap();
            let production = lance_host(&dir, McpPolicy::default(), |profile| {
                profile.environment = ConnectionEnvironment::Production;
            })
            .with_break_glass_dir(grants.path().to_path_buf());
            let error = search_chunks(&production).await.unwrap_err();
            assert!(error.contains("marked Production"), "{error}");

            let mut policy = McpPolicy::default();
            policy.global_table_policy.deny = vec!["chunks".into()];
            let denied = lance_host(&dir, policy, |_| {});
            let error = search_chunks(&denied).await.unwrap_err();
            assert!(error.contains("denied by the MCP table policy"), "{error}");
            let error = denied
                .lance_sql("lance_dev", "SELECT id FROM chunks", None, None)
                .await
                .unwrap_err();
            assert!(error.contains("denied by the MCP table policy"), "{error}");
        }

        /// The error of a cast that fails on the stored `body` values.
        async fn failed_cast(host: &McpHost, tool: &str) -> String {
            let filter = Some("CAST(body AS INT) = 1".to_owned());
            match tool {
                "sql" => {
                    let sql = "SELECT CAST(body AS INT) AS n FROM chunks";
                    host.lance_sql("lance_dev", sql, None, None).await
                }
                "full text" => {
                    host.lance_fts_search(
                        "lance_dev",
                        "chunks",
                        "policy".into(),
                        None,
                        5,
                        filter,
                        None,
                    )
                    .await
                }
                _ => {
                    host.lance_vector_search(
                        "lance_dev",
                        "chunks",
                        vec![1.0, 0.0],
                        None,
                        5,
                        None,
                        filter,
                        true,
                        true,
                        None,
                        None,
                        None,
                        false,
                        None,
                        None,
                    )
                    .await
                }
            }
            .unwrap_err()
        }

        #[tokio::test]
        async fn lance_errors_tell_their_cause_only_when_nothing_is_masked() {
            let (dir, _) = build_lance_mcp_fixture().await;
            let plain = lance_host(&dir, McpPolicy::default(), |_| {});
            let masked = lance_host(&dir, McpPolicy::default(), |profile| {
                profile.masking.include.push(sqlly_core::MaskRule {
                    pattern: "body".into(),
                    scope: sqlly_core::RuleScope::ColumnName,
                });
            });
            let mut policy = McpPolicy::default();
            policy.pii_masking.enabled = true;
            policy.pii_masking.sensitive_columns.push("body".into());
            let sensitive = lance_host(&dir, policy, |_| {});
            for tool in ["sql", "full text", "vector"] {
                let error = failed_cast(&plain, tool).await;
                assert!(error.contains(" policy"), "{tool} tells no cause: {error}");
                for host in [&masked, &sensitive] {
                    let error = failed_cast(host, tool).await;
                    assert!(!error.contains(" policy"), "{tool}: {error}");
                    assert!(error.contains("The cause is left out"), "{tool}: {error}");
                }
            }
        }

        #[tokio::test]
        async fn lance_rows_are_masked_and_kept_within_policy_limits() {
            let (dir, _) = build_lance_mcp_fixture().await;
            let policy = McpPolicy {
                max_rows: 2,
                cell_char_limit: 5,
                ..McpPolicy::default()
            };
            let host = lance_host(&dir, policy, |profile| {
                profile.masking.include.push(sqlly_core::MaskRule {
                    pattern: "body".into(),
                    scope: sqlly_core::RuleScope::ColumnName,
                });
            });
            let found = search_chunks(&host).await.unwrap();
            assert_eq!(found["row_count"], 2);
            assert_eq!(found["masked_columns"], serde_json::json!(["body"]));
            assert!(!found.to_string().contains("zebra"), "{found}");
            assert_eq!(found["rows"][0]["embedding"], "[1.0,…");

            let renamed = host
                .lance_sql("lance_dev", "SELECT body AS note FROM chunks", None, None)
                .await
                .unwrap();
            assert!(!renamed.contains("zebra"), "{renamed}");

            let error = host
                .lance_diagnose_miss(
                    "lance_dev",
                    "chunks",
                    vec![1.0, 0.0],
                    "body".into(),
                    "gamma shipping guide".into(),
                    None,
                    None,
                    2,
                    None,
                    None,
                    true,
                    true,
                    None,
                    None,
                    None,
                    None,
                )
                .await
                .unwrap_err();
            assert!(error.contains("is masked"), "{error}");
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub use imp::*;
