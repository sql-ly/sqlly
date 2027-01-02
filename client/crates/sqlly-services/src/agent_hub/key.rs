//! One agent's key and what it may reach.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::mcp::policy::{ConnectionScope, MAX_ROWS_HARD_CAP, McpMode, McpPolicy};
use crate::mcp::table_policy::{TablePolicy, matches_glob};

/// Every key starts with this, so secret scanners can recognise one.
pub const KEY_PREFIX: &str = "sqlly_ak_";

/// A new key: the text to show once, and what is stored of it.
pub struct NewSecret {
    pub text: String,
    pub hash: String,
    pub hint: String,
}

pub fn new_secret() -> NewSecret {
    let bytes: [u8; 32] = rand::random();
    let text = format!("{KEY_PREFIX}{}", hex(&bytes));
    NewSecret {
        hash: hash_secret(&text),
        hint: text[text.len() - 4..].to_string(),
        text,
    }
}

/// The key has 256 random bits, so a plain digest cannot be searched.
pub fn hash_secret(secret: &str) -> String {
    hex(Sha256::digest(secret.trim().as_bytes()).as_slice())
}

pub(super) fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut out, byte| {
        let _ = write!(out, "{byte:02x}");
        out
    })
}

/// Which columns of the tables matching `table` a key may use.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ColumnRule {
    /// `schema.table` or a bare table name, with `*` and `?`.
    pub table: String,
    /// When not empty, only these columns.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allow: Vec<String>,
    /// Never these, whatever `allow` says.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deny: Vec<String>,
}

fn any_match(patterns: &[String], name: &str) -> bool {
    patterns
        .iter()
        .any(|pattern| !pattern.trim().is_empty() && matches_glob(pattern.trim(), name))
}

/// Whether one `schema.table` pattern covers a table.
fn covers(pattern: &str, schema: &str, table: &str) -> bool {
    !TablePolicy {
        deny: vec![pattern.to_string()],
        ..TablePolicy::default()
    }
    .allows_table(Some(schema), table)
}

/// Everything a key may reach. An empty list means "no limit of this kind",
/// except [`Self::connections`], where nothing is allowed until it is named.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentScope {
    #[serde(default = "no_connections")]
    pub connections: ConnectionScope,
    /// Database names, with `*` and `?`.
    #[serde(default)]
    pub databases: Vec<String>,
    /// `schema.table` patterns; `sales.*` is a whole schema.
    #[serde(default)]
    pub tables: TablePolicy,
    #[serde(default)]
    pub columns: Vec<ColumnRule>,
    /// Views the owner vouches for. Any other view is looked through: it is
    /// refused when it reads something the key may not.
    #[serde(default)]
    pub trusted_views: Vec<String>,
    /// Tool names; empty means every tool except those that have to be named,
    /// see [`super::tools::named_only`].
    #[serde(default)]
    pub tools: Vec<String>,
    /// May propose changes, which a person approves in SQLLY.
    #[serde(default)]
    pub propose_changes: bool,
    #[serde(default = "yes")]
    pub mask_personal_data: bool,
    /// Saved queries, snippets and query history, from every connection.
    #[serde(default)]
    pub saved_resources: bool,
    #[serde(default = "hundred")]
    pub max_rows: usize,
    #[serde(default = "sixty")]
    pub queries_per_minute: u32,
    #[serde(default = "five")]
    pub changes_per_minute: u32,
    /// Rows its queries may read from databases in one UTC day.
    #[serde(default)]
    pub rows_per_day: Option<u64>,
}

fn no_connections() -> ConnectionScope {
    ConnectionScope::Allow(Vec::new())
}
fn yes() -> bool {
    true
}
fn hundred() -> usize {
    MAX_ROWS_HARD_CAP
}
fn sixty() -> u32 {
    60
}
fn five() -> u32 {
    5
}

impl Default for AgentScope {
    fn default() -> Self {
        Self {
            connections: no_connections(),
            databases: Vec::new(),
            tables: TablePolicy::default(),
            columns: Vec::new(),
            trusted_views: Vec::new(),
            tools: Vec::new(),
            propose_changes: false,
            mask_personal_data: true,
            saved_resources: false,
            max_rows: hundred(),
            queries_per_minute: sixty(),
            changes_per_minute: five(),
            rows_per_day: None,
        }
    }
}

fn is_blank(patterns: &[String]) -> bool {
    patterns.iter().all(|pattern| pattern.trim().is_empty())
}

impl AgentScope {
    pub fn allows_connection(&self, id: Uuid) -> bool {
        match &self.connections {
            ConnectionScope::All => true,
            ConnectionScope::Allow(ids) => ids.contains(&id),
        }
    }

    /// Whether statements have to be followed to the tables and columns they
    /// read. A list of blank patterns still counts: it allows nothing.
    pub fn restricts_objects(&self) -> bool {
        !self.databases.is_empty() || !self.tables.is_empty() || !self.columns.is_empty()
    }

    pub fn allows_database(&self, name: &str) -> bool {
        self.databases.is_empty() || any_match(&self.databases, name)
    }

    pub fn allows_table(&self, schema: &str, table: &str) -> bool {
        self.tables.allows_table(Some(schema), table)
    }

    pub fn trusts_view(&self, schema: &str, view: &str) -> bool {
        self.trusted_views
            .iter()
            .any(|pattern| covers(pattern, schema, view))
    }

    /// Whether a column rule speaks about this table.
    pub fn has_column_rule(&self, schema: &str, table: &str) -> bool {
        self.columns
            .iter()
            .any(|rule| covers(&rule.table, schema, table))
    }

    /// Every rule that covers the table has to let the column through.
    pub fn allows_column(&self, schema: &str, table: &str, column: &str) -> bool {
        self.columns
            .iter()
            .filter(|rule| covers(&rule.table, schema, table))
            .all(|rule| {
                !any_match(&rule.deny, column)
                    && (rule.allow.is_empty() || any_match(&rule.allow, column))
            })
    }

    /// What is wrong with the scope, in words for the person who wrote it. A
    /// pattern that can never match would look like a limit and be none.
    pub fn problem(&self) -> Option<String> {
        let blank = |patterns: &[String]| !patterns.is_empty() && is_blank(patterns);
        let dotted = |pattern: &String| pattern.matches('.').count() > 1;
        if blank(&self.databases) || blank(&self.tables.allow) || blank(&self.tables.deny) {
            return Some("a list of names has only blank entries".into());
        }
        for pattern in self
            .tables
            .allow
            .iter()
            .chain(&self.tables.deny)
            .chain(&self.trusted_views)
            .chain(self.columns.iter().map(|rule| &rule.table))
        {
            if pattern.trim().is_empty() {
                return Some("a table name is blank".into());
            }
            if dotted(pattern) {
                return Some(format!(
                    "`{pattern}` has too many parts; write schema.table and name databases separately"
                ));
            }
        }
        for rule in &self.columns {
            if is_blank(&rule.allow) && is_blank(&rule.deny) {
                return Some(format!(
                    "the column rule for `{}` names no columns",
                    rule.table
                ));
            }
            if let Some(name) = rule
                .allow
                .iter()
                .chain(&rule.deny)
                .find(|c| c.contains('.'))
            {
                return Some(format!(
                    "`{name}` is not a column name; leave out the table"
                ));
            }
        }
        (self.max_rows == 0).then(|| "the row limit has to be at least 1".into())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyStatus {
    Active,
    Expired,
    Revoked,
}

impl KeyStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Expired => "expired",
            Self::Revoked => "revoked",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentKey {
    pub id: Uuid,
    pub name: String,
    /// SHA-256 of the key. The key itself is never stored.
    pub hash: String,
    /// The last four characters, to tell keys apart.
    pub hint: String,
    pub created_at: DateTime<Utc>,
    #[serde(default)]
    pub expires_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub revoked_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub scope: AgentScope,
}

impl AgentKey {
    pub fn status(&self, now: DateTime<Utc>) -> KeyStatus {
        if self.revoked_at.is_some() {
            KeyStatus::Revoked
        } else if self.expires_at.is_some_and(|at| at <= now) {
            KeyStatus::Expired
        } else {
            KeyStatus::Active
        }
    }

    /// How the key is named in logs and approval dialogs. The hint keeps two
    /// keys with one name apart.
    pub fn label(&self) -> String {
        format!("{} (key …{})", self.name, self.hint)
    }

    /// `policy` as it applies to this key. Every field ends up equal or
    /// stricter. The key's list of allowed tables is left out: merging two
    /// lists of patterns can widen one of them, so the gate checks the key's
    /// list on its own.
    pub fn narrow(&self, mut policy: McpPolicy) -> McpPolicy {
        let scope = &self.scope;
        policy.connections = match (&policy.connections, &scope.connections) {
            (all, ConnectionScope::All) => all.clone(),
            (ConnectionScope::All, own) => own.clone(),
            (ConnectionScope::Allow(ids), ConnectionScope::Allow(own)) => {
                ConnectionScope::Allow(ids.iter().filter(|id| own.contains(id)).copied().collect())
            }
        };
        if !scope.propose_changes {
            policy.mode = McpMode::ReadOnly;
        }
        policy.max_rows = policy.max_rows.min(scope.max_rows);
        policy.max_queries_per_minute = policy.max_queries_per_minute.min(scope.queries_per_minute);
        policy.max_writes_per_minute = policy.max_writes_per_minute.min(scope.changes_per_minute);
        policy.max_ddl_per_minute = policy.max_ddl_per_minute.min(scope.changes_per_minute);
        policy.pii_masking.enabled |= scope.mask_personal_data;
        policy.expose_saved_resources &= scope.saved_resources;
        policy
            .global_table_policy
            .deny
            .extend(scope.tables.deny.iter().cloned());
        policy.clamped()
    }
}

/// The policy of a key that is no longer good: nothing is open.
pub fn closed(mut policy: McpPolicy) -> McpPolicy {
    policy.connections = ConnectionScope::Allow(Vec::new());
    policy.production_full_access.clear();
    policy.allow_break_glass = false;
    policy.expose_saved_resources = false;
    policy.mode = McpMode::ReadOnly;
    policy
}

/// Reads `schema.table: a, b; other: c`, the way column rules are typed.
pub fn parse_columns(text: &str) -> Result<Vec<(String, Vec<String>)>, String> {
    text.split([';', '\n'])
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(|part| {
            let (table, columns) = part.split_once(':').unwrap_or((part, ""));
            let columns = parse_names(columns);
            if table.trim().is_empty() || columns.is_empty() {
                return Err(format!(
                    "`{part}` is not of the form schema.table: column, column"
                ));
            }
            Ok((table.trim().to_string(), columns))
        })
        .collect()
}

pub fn parse_names(text: &str) -> Vec<String> {
    text.split([',', '\n'])
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .collect()
}

pub fn show_columns(rules: &[ColumnRule], pick: impl Fn(&ColumnRule) -> &Vec<String>) -> String {
    rules
        .iter()
        .filter(|rule| !pick(rule).is_empty())
        .map(|rule| format!("{}: {}", rule.table, pick(rule).join(", ")))
        .collect::<Vec<_>>()
        .join("; ")
}
