//! The event session behind a capture: which events, which filters, and the
//! exact T-SQL. Every value that came from a person is a quoted literal.

/// Session names SQLly creates start with this, so a leftover from a crash
/// can be recognized. Someone else's running capture has it too: never drop
/// one without asking.
pub const PROFILER_SESSION_PREFIX: &str = "SQLly_Profiler_";

/// Comment inside the profiler's own polling query, where statement-level
/// events keep it too. Events carrying it are the
/// profiler watching itself and are left out of the capture.
pub const PROFILER_MARKER: &str = "SQLly query profiler";

/// Ring size on the server. Microsoft recommends 1,024 KB or less: a larger
/// ring does not fit the 4 MB document it is read as.
const RING_MEMORY_KB: u32 = 1_024;

/// Longest value a filter field accepts.
const MAX_FILTER_CHARS: usize = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProfilerScope {
    /// SQL Server and Managed Instance: one session for the whole server.
    Server,
    /// Azure SQL Database and Fabric SQL: sessions belong to a database.
    Database,
}

impl ProfilerScope {
    /// Where a connection of this kind keeps its sessions.
    pub fn for_database(database: sqlly_core::DatabaseType) -> Self {
        match database {
            sqlly_core::DatabaseType::AzureSqlDatabase => Self::Database,
            _ => Self::Server,
        }
    }

    fn keyword(self) -> &'static str {
        match self {
            Self::Server => "SERVER",
            Self::Database => "DATABASE",
        }
    }

    fn catalog(self) -> &'static str {
        match self {
            Self::Server => "sys.server_event_sessions",
            Self::Database => "sys.database_event_sessions",
        }
    }

    fn live(self) -> &'static str {
        match self {
            Self::Server => "sys.dm_xe_sessions",
            Self::Database => "sys.dm_xe_database_sessions",
        }
    }

    fn live_targets(self) -> &'static str {
        match self {
            Self::Server => "sys.dm_xe_session_targets",
            Self::Database => "sys.dm_xe_database_session_targets",
        }
    }
}

/// What a capture listens for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProfilerTemplate {
    /// Finished batches and remote procedure calls: what applications sent.
    Queries,
    /// The same plus every statement inside batches and procedures.
    Statements,
    /// Errors, cancelled or timed-out requests, and deadlocks.
    Problems,
}

impl ProfilerTemplate {
    pub const ALL: [Self; 3] = [Self::Queries, Self::Statements, Self::Problems];

    pub fn id(self) -> &'static str {
        match self {
            Self::Queries => "queries",
            Self::Statements => "statements",
            Self::Problems => "problems",
        }
    }

    fn events(self, scope: ProfilerScope) -> Vec<EventSpec> {
        let batch = EventSpec::timed("sql_batch_completed", "[batch_text]");
        let rpc = EventSpec::timed("rpc_completed", "[statement]");
        match self {
            Self::Queries => vec![rpc, batch],
            Self::Statements => vec![
                rpc,
                batch,
                EventSpec {
                    set: Some("collect_object_name=(1)"),
                    ..EventSpec::timed("sp_statement_completed", "[statement]")
                },
                EventSpec::timed("sql_statement_completed", "[statement]"),
            ],
            Self::Problems => vec![
                EventSpec {
                    extra: Some("[severity]>=(11)"),
                    ..EventSpec::problem("error_reported")
                },
                EventSpec::problem("attention"),
                EventSpec {
                    name: match scope {
                        ProfilerScope::Server => "xml_deadlock_report",
                        ProfilerScope::Database => "database_xml_deadlock_report",
                    },
                    set: None,
                    text: None,
                    timed: false,
                    sql_text: false,
                    // The server raises these itself; no client to filter on.
                    extra: None,
                },
            ],
        }
    }
}

struct EventSpec {
    name: &'static str,
    set: Option<&'static str>,
    /// Predicate source of the statement text; `None` for events that no
    /// client raised, which take no filters.
    text: Option<&'static str>,
    timed: bool,
    sql_text: bool,
    extra: Option<&'static str>,
}

impl EventSpec {
    fn timed(name: &'static str, text: &'static str) -> Self {
        Self {
            name,
            set: None,
            text: Some(text),
            timed: true,
            sql_text: false,
            extra: None,
        }
    }

    fn problem(name: &'static str) -> Self {
        Self {
            name,
            set: None,
            text: Some("[sqlserver].[sql_text]"),
            timed: false,
            sql_text: true,
            extra: None,
        }
    }
}

/// Filters the server applies before an event costs anything. Empty text and
/// `None` mean no filter.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct ServerFilter {
    /// Exact database name. Ignored in database scope.
    pub database: String,
    /// Part of the application name.
    pub application: String,
    /// Part of the login name.
    pub login: String,
    /// Part of the client computer's name.
    pub host: String,
    /// Part of the statement text.
    pub text: String,
    /// Only statements that ran at least this long. Does not apply to
    /// errors, timeouts and deadlocks.
    pub min_duration_ms: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilterField {
    Database,
    Application,
    Login,
    Host,
    Text,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionPlanError {
    /// A filter is longer than [`MAX_FILTER_CHARS`] or holds a control
    /// character.
    BadFilter(FilterField),
}

/// The scripts of one capture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionPlan {
    pub session_name: String,
    pub scope: ProfilerScope,
    /// Creates and starts the session.
    pub start_sql: String,
    /// Removes it, and does nothing when it is already gone.
    pub drop_sql: String,
}

impl SessionPlan {
    pub fn new(
        session_name: String,
        scope: ProfilerScope,
        template: ProfilerTemplate,
        filter: &ServerFilter,
    ) -> Result<Self, SessionPlanError> {
        for (field, value) in [
            (FilterField::Database, &filter.database),
            (FilterField::Application, &filter.application),
            (FilterField::Login, &filter.login),
            (FilterField::Host, &filter.host),
            (FilterField::Text, &filter.text),
        ] {
            if value.chars().count() > MAX_FILTER_CHARS || value.chars().any(char::is_control) {
                return Err(SessionPlanError::BadFilter(field));
            }
        }
        let events = template
            .events(scope)
            .iter()
            .map(|event| event_clause(event, scope, filter))
            .collect::<Vec<_>>()
            .join(",\n");
        let name = quote_name(&session_name);
        let on = scope.keyword();
        let start_sql = format!(
            "/* {PROFILER_MARKER} */\n\
             CREATE EVENT SESSION {name} ON {on}\n{events}\n\
             ADD TARGET package0.ring_buffer(SET max_memory=({RING_MEMORY_KB}))\n\
             WITH (MAX_MEMORY=4096 KB, EVENT_RETENTION_MODE=ALLOW_SINGLE_EVENT_LOSS, \
             MAX_DISPATCH_LATENCY=1 SECONDS, STARTUP_STATE=OFF);\n\
             ALTER EVENT SESSION {name} ON {on} STATE = START;"
        );
        Ok(Self {
            drop_sql: drop_session_sql(scope, &session_name),
            session_name,
            scope,
            start_sql,
        })
    }
}

fn event_clause(event: &EventSpec, scope: ProfilerScope, filter: &ServerFilter) -> String {
    let mut actions = vec![
        "package0.event_sequence",
        "sqlserver.client_app_name",
        "sqlserver.client_hostname",
        "sqlserver.session_id",
    ];
    match scope {
        ProfilerScope::Server => {
            actions.push("sqlserver.database_name");
            actions.push("sqlserver.server_principal_name");
        }
        ProfilerScope::Database => actions.push("sqlserver.username"),
    }
    if event.sql_text {
        actions.push("sqlserver.sql_text");
    }
    let mut predicates = Vec::new();
    if let Some(text) = event.text {
        predicates.push("[package0].[equal_boolean]([sqlserver].[is_system],(0))".to_string());
        if scope == ProfilerScope::Server && !filter.database.trim().is_empty() {
            predicates.push(format!(
                "[sqlserver].[equal_i_sql_unicode_string]([sqlserver].[database_name],{})",
                quote_literal(filter.database.trim())
            ));
        }
        let login = match scope {
            ProfilerScope::Server => "[sqlserver].[server_principal_name]",
            ProfilerScope::Database => "[sqlserver].[username]",
        };
        for (source, value) in [
            ("[sqlserver].[client_app_name]", &filter.application),
            (login, &filter.login),
            ("[sqlserver].[client_hostname]", &filter.host),
            (text, &filter.text),
        ] {
            if !value.trim().is_empty() {
                predicates.push(format!(
                    "[sqlserver].[like_i_sql_unicode_string]({source},{})",
                    quote_literal(&format!("%{}%", escape_like(value.trim())))
                ));
            }
        }
        if event.timed
            && let Some(ms) = filter.min_duration_ms.filter(|ms| *ms > 0)
        {
            predicates.push(format!("[duration]>=({})", u64::from(ms) * 1_000));
        }
    }
    if let Some(extra) = event.extra {
        predicates.push(extra.to_string());
    }
    let mut sql = format!("ADD EVENT sqlserver.{}(", event.name);
    if let Some(set) = event.set {
        sql.push_str(&format!("SET {set}\n    "));
    }
    sql.push_str(&format!("ACTION({})", actions.join(", ")));
    if !predicates.is_empty() {
        sql.push_str(&format!("\n    WHERE ({})", predicates.join(" AND ")));
    }
    sql.push(')');
    sql
}

/// A session name nobody else is using.
pub fn new_session_name() -> String {
    let id = uuid::Uuid::new_v4().simple().to_string();
    format!("{PROFILER_SESSION_PREFIX}{}", &id[..12])
}

pub fn drop_session_sql(scope: ProfilerScope, session_name: &str) -> String {
    format!(
        "/* {PROFILER_MARKER} */\nIF EXISTS (SELECT 1 FROM {} WHERE name = {})\n    DROP EVENT SESSION {} ON {};",
        scope.catalog(),
        quote_literal(session_name),
        quote_name(session_name),
        scope.keyword()
    )
}

/// Every session with SQLly's name, running or not: name, then when it
/// started (empty when it is stopped). A capture that was killed leaves its
/// session behind, but one of these can also belong to a capture that is
/// running somewhere else.
pub fn leftover_sessions_sql(scope: ProfilerScope) -> String {
    format!(
        "SELECT /* {PROFILER_MARKER} */ c.name, CONVERT(varchar(19), s.create_time, 120) AS started \
         FROM {} AS c LEFT JOIN {} AS s ON s.name = c.name \
         WHERE LEFT(c.name, {}) = {} ORDER BY c.name;",
        scope.catalog(),
        scope.live(),
        PROFILER_SESSION_PREFIX.len(),
        quote_literal(PROFILER_SESSION_PREFIX)
    )
}

/// Running sessions that have a ring buffer, which is what can be watched:
/// name, then when it started.
pub fn list_sessions_sql(scope: ProfilerScope) -> String {
    format!(
        "SELECT /* {PROFILER_MARKER} */ s.name, CONVERT(varchar(19), s.create_time, 120) AS started \
         FROM {} AS s WHERE EXISTS (SELECT 1 FROM {} AS t \
         WHERE t.event_session_address = s.address AND t.target_name = N'ring_buffer') \
         ORDER BY s.name;",
        scope.live(),
        scope.live_targets()
    )
}

/// One read of a session's ring: the document, then how many events the
/// session dropped before they reached it. No row means the session is not
/// running.
pub fn read_ring_sql(scope: ProfilerScope, session_name: &str) -> String {
    format!(
        "SELECT /* {PROFILER_MARKER} */ CAST(t.target_data AS nvarchar(max)) AS target_data, \
         CAST(s.dropped_event_count AS bigint) AS dropped_event_count \
         FROM {} AS s INNER JOIN {} AS t ON t.event_session_address = s.address \
         WHERE s.name = {} AND t.target_name = N'ring_buffer';",
        scope.live(),
        scope.live_targets(),
        quote_literal(session_name)
    )
}

/// Whether the server refused for want of a permission, so the app can name
/// the ones a capture needs.
pub fn is_missing_permission(error: &str) -> bool {
    let error = error.to_ascii_lowercase();
    error.contains("permission") || error.contains("not authorized")
}

fn quote_name(name: &str) -> String {
    format!("[{}]", name.replace(']', "]]"))
}

fn quote_literal(value: &str) -> String {
    format!("N'{}'", value.replace('\'', "''"))
}

/// A LIKE pattern matching `value` as typed.
fn escape_like(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '%' | '_' | '[' => {
                out.push('[');
                out.push(ch);
                out.push(']');
            }
            _ => out.push(ch),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan(scope: ProfilerScope, template: ProfilerTemplate, filter: &ServerFilter) -> String {
        SessionPlan::new("SQLly_Profiler_x".into(), scope, template, filter)
            .unwrap()
            .start_sql
    }

    #[test]
    fn queries_template_on_a_server() {
        let sql = plan(
            ProfilerScope::Server,
            ProfilerTemplate::Queries,
            &ServerFilter::default(),
        );
        assert_eq!(
            sql,
            "/* SQLly query profiler */\n\
             CREATE EVENT SESSION [SQLly_Profiler_x] ON SERVER\n\
             ADD EVENT sqlserver.rpc_completed(ACTION(package0.event_sequence, sqlserver.client_app_name, sqlserver.client_hostname, sqlserver.session_id, sqlserver.database_name, sqlserver.server_principal_name)\n    \
             WHERE ([package0].[equal_boolean]([sqlserver].[is_system],(0)))),\n\
             ADD EVENT sqlserver.sql_batch_completed(ACTION(package0.event_sequence, sqlserver.client_app_name, sqlserver.client_hostname, sqlserver.session_id, sqlserver.database_name, sqlserver.server_principal_name)\n    \
             WHERE ([package0].[equal_boolean]([sqlserver].[is_system],(0))))\n\
             ADD TARGET package0.ring_buffer(SET max_memory=(1024))\n\
             WITH (MAX_MEMORY=4096 KB, EVENT_RETENTION_MODE=ALLOW_SINGLE_EVENT_LOSS, MAX_DISPATCH_LATENCY=1 SECONDS, STARTUP_STATE=OFF);\n\
             ALTER EVENT SESSION [SQLly_Profiler_x] ON SERVER STATE = START;"
        );
    }

    #[test]
    fn database_scope_uses_what_azure_sql_has() {
        let sql = plan(
            ProfilerScope::Database,
            ProfilerTemplate::Problems,
            &ServerFilter {
                database: "ignored".into(),
                login: "app".into(),
                ..Default::default()
            },
        );
        assert!(sql.contains("ON DATABASE\n"));
        assert!(sql.contains("database_xml_deadlock_report"));
        assert!(sql.contains("[sqlserver].[username],N'%app%'"));
        assert!(!sql.contains("server_principal_name"));
        assert!(!sql.contains("ignored"));
    }

    #[test]
    fn filters_are_quoted_and_like_wildcards_are_literal() {
        let sql = plan(
            ProfilerScope::Server,
            ProfilerTemplate::Queries,
            &ServerFilter {
                database: "it's".into(),
                application: "50%_[x]'); DROP TABLE t;--".into(),
                min_duration_ms: Some(250),
                ..Default::default()
            },
        );
        assert!(sql.contains("[database_name],N'it''s')"));
        assert!(sql.contains("N'%50[%][_][[]x]''); DROP TABLE t;--%'"));
        assert!(sql.contains("[duration]>=(250000)"));
    }

    #[test]
    fn duration_never_filters_problems_and_deadlocks_take_no_filter() {
        let sql = plan(
            ProfilerScope::Server,
            ProfilerTemplate::Problems,
            &ServerFilter {
                host: "web1".into(),
                min_duration_ms: Some(5),
                ..Default::default()
            },
        );
        assert!(!sql.contains("[duration]"));
        assert!(sql.contains("[severity]>=(11)"));
        let deadlock = &sql[sql.find("xml_deadlock_report").unwrap()..];
        assert!(!deadlock.contains("WHERE"));
    }

    #[test]
    fn unusable_filters_are_refused() {
        for (field, filter) in [
            (
                FilterField::Text,
                ServerFilter {
                    text: "x".repeat(201),
                    ..Default::default()
                },
            ),
            (
                FilterField::Host,
                ServerFilter {
                    host: "a\nb".into(),
                    ..Default::default()
                },
            ),
        ] {
            assert_eq!(
                SessionPlan::new(
                    "s".into(),
                    ProfilerScope::Server,
                    ProfilerTemplate::Queries,
                    &filter
                ),
                Err(SessionPlanError::BadFilter(field))
            );
        }
    }

    #[test]
    fn names_are_quoted_everywhere() {
        let sql = drop_session_sql(ProfilerScope::Database, "a]b'c");
        assert_eq!(
            sql,
            "/* SQLly query profiler */\nIF EXISTS (SELECT 1 FROM sys.database_event_sessions WHERE name = N'a]b''c')\n    \
             DROP EVENT SESSION [a]]b'c] ON DATABASE;"
        );
        assert!(read_ring_sql(ProfilerScope::Server, "a'b").contains("s.name = N'a''b'"));
        // Inside the statement, not ahead of it: a statement event reports the
        // text from SELECT on, and the marker is how the profiler skips itself.
        assert!(
            read_ring_sql(ProfilerScope::Server, "a")
                .starts_with("SELECT /* SQLly query profiler */")
        );
    }

    #[test]
    fn session_names_are_recognizable_and_distinct() {
        let (a, b) = (new_session_name(), new_session_name());
        assert!(a.starts_with(PROFILER_SESSION_PREFIX));
        assert_ne!(a, b);
    }
}
