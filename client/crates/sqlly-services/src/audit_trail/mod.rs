//! The desktop audit trail. These types are the contract every writer uses;
//! the `production` stream owns storage, hash chaining, export and SIEM.
//!
//! [`record`] appends one entry to an append-only log every SQLly process on
//! this computer shares (see [`store`]). Each entry carries the hash of the
//! one before it, so [`verify::verify`] finds an entry that was edited,
//! removed, moved or cut off the end.
//!
//! That makes the log tamper-evident, not tamper-proof. Someone who can write
//! to the folder and rebuilds every hash and the head file leaves a log that
//! verifies. What catches that is a head kept elsewhere: [`forward`] sends
//! every entry with its hash to a log system, and `sqlly audit verify --head`
//! checks the log against a hash noted down earlier.

pub mod changes;
pub mod export;
pub mod forward;
pub mod rules;
pub mod store;
pub mod verify;

use std::path::PathBuf;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlly_core::{ConnectionProfile, DatabaseType};
use uuid::Uuid;

pub use store::{Head, Recovered, SealedEntry, Trail};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuditAction {
    Query,
    Export,
    Unmask,
    AgentCall,
    Approval,
    Refusal,
    Delivery,
}

impl AuditAction {
    pub const ALL: [Self; 7] = [
        Self::Query,
        Self::Export,
        Self::Unmask,
        Self::AgentCall,
        Self::Approval,
        Self::Refusal,
        Self::Delivery,
    ];

    /// The name in the log and on the command line, never translated.
    pub fn id(self) -> &'static str {
        match self {
            Self::Query => "query",
            Self::Export => "export",
            Self::Unmask => "unmask",
            Self::AgentCall => "agent_call",
            Self::Approval => "approval",
            Self::Refusal => "refusal",
            Self::Delivery => "delivery",
        }
    }
}

impl std::str::FromStr for AuditAction {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        let wanted = text.trim().to_ascii_lowercase().replace('-', "_");
        Self::ALL
            .into_iter()
            .find(|action| action.id() == wanted)
            .ok_or_else(|| {
                let known: Vec<&str> = Self::ALL.iter().map(|a| a.id()).collect();
                format!("{text:?} is not one of {}", known.join(", "))
            })
    }
}

/// One thing that happened. Never holds a secret or an unmasked value: SQL
/// goes in redacted, with its hash.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AuditEntry {
    pub at: DateTime<Utc>,
    pub action: AuditAction,
    /// Who: the OS user, or the agent's key name.
    pub actor: String,
    pub connection_id: Option<Uuid>,
    pub connection_name: Option<String>,
    pub database: Option<String>,
    pub sql_sha256: Option<String>,
    pub sql_redacted: Option<String>,
    pub rows: Option<u64>,
    /// File written, column unmasked, tool called: what the action touched.
    pub subject: Option<String>,
    /// The reason the person gave, for an unmask or an approval.
    pub reason: Option<String>,
}

const MAX_SQL_BYTES: usize = 8 * 1024;
const MAX_FIELD_BYTES: usize = 2 * 1024;

impl AuditEntry {
    /// `action` by the person at this computer, now.
    #[must_use]
    pub fn new(action: AuditAction) -> Self {
        Self {
            at: Utc::now(),
            action,
            actor: os_user(),
            connection_id: None,
            connection_name: None,
            database: None,
            sql_sha256: None,
            sql_redacted: None,
            rows: None,
            subject: None,
            reason: None,
        }
    }

    #[must_use]
    pub fn on(mut self, profile: &ConnectionProfile) -> Self {
        self.connection_id = Some(profile.id.0);
        self.connection_name = Some(profile.name.clone());
        self.database = profile.database.clone().filter(|d| !d.is_empty());
        self
    }

    /// Keep `sql` without its values, and the SHA-256 of its text with
    /// passwords masked. Whoever guesses the values can check the guess
    /// against that hash. Text that cannot be read with certainty leaves only
    /// the hash.
    #[must_use]
    pub fn sql(mut self, sql: &str, engine: DatabaseType) -> Self {
        let masked = sqlly_core::mask_statement_secrets(sql, engine);
        self.sql_sha256 = Some(crate::lance_util::sha256_hex(masked.as_bytes()));
        self.sql_redacted = sqlly_core::strip_statement_values(sql, engine);
        self
    }

    #[must_use]
    pub fn rows(mut self, rows: u64) -> Self {
        self.rows = Some(rows);
        self
    }

    #[must_use]
    pub fn subject(mut self, subject: impl Into<String>) -> Self {
        self.subject = Some(subject.into());
        self
    }

    #[must_use]
    pub fn reason(mut self, reason: impl Into<String>) -> Self {
        self.reason = Some(reason.into());
        self
    }

    /// Take the numbers out of the SQL, whoever redacted it, and cut every
    /// text to its limit, so one entry cannot fill the log.
    fn bounded(mut self) -> Self {
        self.sql_redacted = self.sql_redacted.map(|sql| without_numbers(&sql));
        cut(&mut self.actor, MAX_FIELD_BYTES);
        for (field, max) in [
            (&mut self.connection_name, MAX_FIELD_BYTES),
            (&mut self.database, MAX_FIELD_BYTES),
            (&mut self.sql_sha256, MAX_FIELD_BYTES),
            (&mut self.sql_redacted, MAX_SQL_BYTES),
            (&mut self.subject, MAX_FIELD_BYTES),
            (&mut self.reason, MAX_FIELD_BYTES),
        ] {
            if let Some(text) = field {
                cut(text, max);
            }
        }
        self
    }
}

/// `sql` with `?` for every number outside a quoted name: an account or
/// identity number is a value like any other, and redaction keeps numbers.
///
/// `[` begins a name on some engines and an index on others, and the engine is
/// not known here. So a number stays only where both readings have it inside
/// quotes.
fn without_numbers(sql: &str) -> String {
    let mut out = String::with_capacity(sql.len());
    let mut chars = sql.chars().peekable();
    // The character that ends the open name, with `[` as an index and as the
    // beginning of a name.
    let (mut index, mut name) = (None, None);
    let mut in_word = false;
    while let Some(c) = chars.next() {
        let quoted = index.is_some() && matches!(name, Some('"' | '`'));
        if !quoted && !in_word && c.is_ascii_digit() {
            while chars
                .next_if(|n| n.is_alphanumeric() || matches!(n, '.' | '_'))
                .is_some()
            {}
            out.push('?');
            continue;
        }
        out.push(c);
        if c == ']' && name == Some(']') && chars.next_if_eq(&']').is_some() {
            // `]]` is a bracket inside the name.
            out.push(']');
        } else if name == Some(c) {
            name = None;
        } else if name.is_none() {
            name = match c {
                '"' | '`' => Some(c),
                '[' => Some(']'),
                _ => None,
            };
        }
        if index == Some(c) {
            index = None;
        } else if index.is_none() && matches!(c, '"' | '`') {
            index = Some(c);
        }
        // `t1`, `$1` and `@p1` are names.
        in_word = c.is_alphanumeric() || matches!(c, '_' | '$' | '@' | '#');
    }
    out
}

fn cut(text: &mut String, max: usize) {
    if text.len() <= max {
        return;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    text.push('…');
}

/// The entry was not written. A feature that promises an audit trail stops.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum AuditError {
    #[error("another process has held the audit log for too long")]
    Busy,
    #[error("audit log {}: {message}", .path.display())]
    Io { path: PathBuf, message: String },
}

impl AuditError {
    fn io(path: &std::path::Path, error: &std::io::Error) -> Self {
        Self::Io {
            path: path.to_path_buf(),
            message: error.to_string(),
        }
    }
}

/// Append `entry` to this computer's audit trail. `Ok` means it is on disk.
///
/// Blocks for two disk syncs, and up to a few seconds when other processes
/// are writing, so call it off the UI thread where the caller can wait.
pub fn record(entry: AuditEntry) -> Result<(), AuditError> {
    if !is_on() {
        return Ok(());
    }
    // The app is about to delete the log: what is written now would be lost.
    if !cfg!(test)
        && let Err(message) = crate::pending_reset::may_save()
    {
        let path = trail_dir();
        return Err(AuditError::Io { path, message });
    }
    Trail::default_location().append(entry).map(|_| ())
}

/// Whether this release keeps the trail and follows its rules. The tests of
/// this crate always do.
#[must_use]
pub fn is_on() -> bool {
    use sqlly_core::release::{Feature, is_released};
    cfg!(test) || is_released(Feature::AuditTrail)
}

/// `<data dir>/SQLLY/audit-trail`, or `SQLLY_AUDIT_DIR`. Tests of this crate
/// use a folder of their own.
#[must_use]
pub fn trail_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("SQLLY_AUDIT_DIR").filter(|d| !d.is_empty()) {
        return PathBuf::from(dir);
    }
    if cfg!(test) {
        return std::env::temp_dir().join(format!("sqlly-audit-tests-{}", std::process::id()));
    }
    dirs::data_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("SQLLY")
        .join("audit-trail")
}

/// The signed-in account's name as the system reports it. It says who used
/// this computer's account; it is not proof of a person.
#[must_use]
pub fn os_user() -> String {
    ["USER", "USERNAME", "LOGNAME"]
        .into_iter()
        .filter_map(|name| std::env::var(name).ok())
        .map(|name| name.trim().to_string())
        .find(|name| !name.is_empty())
        .unwrap_or_else(|| "unknown".to_string())
}
