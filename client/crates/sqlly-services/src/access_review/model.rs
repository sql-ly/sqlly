use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlly_core::DatabaseType;

use super::gaps::Acceptance;
use super::notice::Notice;
use crate::security_simulator::PrincipalKind;
use crate::security_simulator::adapters::mysql::parse_mysql_account;

pub const REVIEW_FORMAT: &str = "sqlly-access-review";
/// Version 3 records columns taken out of a SQL Server grant, and when a role applies.
pub const REVIEW_VERSION: u32 = 3;
/// Rows about row policies read from one database. A list this long may be cut.
pub(super) const MAX_ROW_POLICIES: usize = 500;
/// Version 1 identifies servers differently and is refused.
const OLDEST_VERSION: u32 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssignmentKind {
    /// The login, user or account itself: it exists and may connect.
    Account,
    RoleMembership,
    Permission,
    Ownership,
    /// An engine attribute held outside the grant system (PostgreSQL SUPERUSER, CREATEROLE…).
    Attribute,
}

impl AssignmentKind {
    pub fn code(self) -> &'static str {
        match self {
            Self::Account => "account",
            Self::RoleMembership => "role_membership",
            Self::Permission => "permission",
            Self::Ownership => "ownership",
            Self::Attribute => "attribute",
        }
    }
}

#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum Elevation {
    #[default]
    None,
    /// Broad rights over one database, or rights that change who has access.
    Elevated,
    /// Control of the whole server, or a direct route to it.
    Critical,
}

impl Elevation {
    pub fn code(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Elevated => "elevated",
            Self::Critical => "critical",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountFlag {
    Disabled,
    /// Locked for a while after failed sign-ins. The lock ends by itself, so the access remains.
    TemporarilyLocked,
    Expired,
    Orphaned,
    /// Exists but holds no right to connect.
    CannotConnect,
    /// The engine records sign-ins and this account has none in the stale window.
    Stale,
    /// Shipped with the engine rather than created by someone.
    System,
    /// Everyone who can connect holds this.
    Public,
    /// A Windows or Entra group: the people behind it are listed separately.
    DirectoryGroup,
}

impl AccountFlag {
    pub fn code(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::TemporarilyLocked => "temporarily_locked",
            Self::Expired => "expired",
            Self::Orphaned => "orphaned",
            Self::CannotConnect => "cannot_connect",
            Self::Stale => "stale",
            Self::System => "system",
            Self::Public => "public",
            Self::DirectoryGroup => "directory_group",
        }
    }
}

/// One direct assignment a reviewer can keep or revoke.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccessItem {
    /// Stable across collections: derived from what is assigned, never from names of reviews.
    pub key: String,
    /// Address the connection uses (host, port or instance), not the name the server reports.
    pub server: String,
    /// `None` when the assignment is server-wide.
    pub database: Option<String>,
    pub kind: AssignmentKind,
    pub principal: String,
    /// Engine-native id, as the security adapters spell it. Needed to script a revoke.
    pub principal_id: String,
    pub principal_kind: PrincipalKind,
    /// The role, permission, attribute, or `CONNECT` for an account.
    pub entitlement: String,
    pub entitlement_id: String,
    pub resource: Option<String>,
    pub resource_id: Option<String>,
    #[serde(default)]
    pub columns: Vec<String>,
    /// A DENY: it takes access away, so revoking it would widen access.
    #[serde(default)]
    pub denied: bool,
    /// SQL Server only: columns revoked while the right on the table stayed. It blocks them for this
    /// account, though not through a role. `denied` is set as well.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub exception: bool,
    /// Memberships only, where the engine can leave a role switched off. `None` when it always works.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activation: Option<Activation>,
    /// MySQL's `ALL PRIVILEGES` only: rights the account also has that the name does not promise.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub includes: Vec<String>,
    #[serde(default)]
    pub can_grant: bool,
    #[serde(default)]
    pub elevation: Elevation,
    /// Which right makes a role elevated when its own name does not say so.
    #[serde(default)]
    pub elevation_source: Option<String>,
    #[serde(default)]
    pub flags: BTreeSet<AccountFlag>,
    #[serde(default)]
    pub facts: AccountFacts,
    /// Who granted it, where the engine keeps one grant for each grantor: a revoke has to name
    /// every one of them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub grantors: Vec<String>,
    /// Who owns the resource; their own grants need no grantor in a revoke. PostgreSQL only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_owner: Option<String>,
    /// The SQL Server login a database user belongs to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub login: Option<String>,
    /// SQL Server account rows only: what lets the account connect besides its own CONNECT.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub connects_through: Vec<ConnectRoute>,
    /// SQL Server account rows only: not everything that decides whether it connects was read.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub connection_unknown: bool,
}

/// When a member has the rights of a role.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Activation {
    /// In every session, without doing anything.
    pub automatic: bool,
    /// After `SET ROLE`.
    pub by_switching: bool,
}

/// A right that lets an account connect even after its own CONNECT is gone.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ConnectRoute {
    /// The right or fixed role that lets it in: `db_owner`, `CONTROL`, `CONNECT`.
    pub right: String,
    /// The role or group the account itself is in on the way there. `None` when it holds the right.
    pub member_of: Option<String>,
    /// Held by the login, so it works in every database.
    pub server_wide: bool,
}

impl AccessItem {
    /// Folds in the same right held through another grant.
    pub(super) fn add_grant(&mut self, other: &Self) {
        // A login is seen through every database; one that read everything settles it.
        if self.connection_unknown && !other.connection_unknown {
            self.connection_unknown = false;
            if other.has_flag(AccountFlag::CannotConnect) {
                self.flags.insert(AccountFlag::CannotConnect);
            }
        }
        self.can_grant |= other.can_grant;
        if let (Some(mine), Some(theirs)) = (&mut self.activation, other.activation) {
            mine.automatic |= theirs.automatic;
            mine.by_switching |= theirs.by_switching;
        }
        for route in &other.connects_through {
            if !self.connects_through.contains(route) {
                self.connects_through.push(route.clone());
            }
        }
        self.connects_through.sort();
        for grantor in &other.grantors {
            if !self.grantors.contains(grantor) {
                self.grantors.push(grantor.clone());
            }
        }
        self.grantors.sort();
    }

    pub fn is_elevated(&self) -> bool {
        self.elevation > Elevation::None && !self.denied
    }

    pub fn has_flag(&self, flag: AccountFlag) -> bool {
        self.flags.contains(&flag)
    }

    /// `SELECT on schema:sales (a, b)`: what is held, in one line. `SELECT on dbo.pay except (a)`
    /// for columns taken out of a grant.
    pub fn describe(&self) -> String {
        let mut out = self.describe_without_columns();
        if !self.columns.is_empty() {
            let except = if self.exception { " except" } else { "" };
            out.push_str(&format!("{except} ({})", self.columns.join(", ")));
        }
        out
    }

    /// The part before the columns, for a caller that words those itself.
    pub fn describe_without_columns(&self) -> String {
        let mut out = String::new();
        if self.denied && !self.exception {
            out.push_str("DENY ");
        }
        out.push_str(&self.entitlement);
        if let Some(resource) = &self.resource {
            out.push_str(" on ");
            out.push_str(resource);
        }
        out
    }

    pub fn compute_key(&self) -> String {
        let columns = self.columns.join("\u{1e}");
        let parts = [
            self.server.as_str(),
            self.database.as_deref().unwrap_or(""),
            self.kind.code(),
            self.principal_id.as_str(),
            self.entitlement_id.as_str(),
            self.resource_id.as_deref().unwrap_or(""),
            columns.as_str(),
            match (self.exception, self.denied) {
                (true, _) => "except",
                (_, true) => "deny",
                _ => "allow",
            },
        ];
        let mut hasher = Sha256::new();
        for part in parts {
            // Length-prefixed so no two different part lists hash alike.
            hasher.update((part.len() as u64).to_le_bytes());
            hasher.update(part.as_bytes());
        }
        // The letter keeps a spreadsheet from reading a key as a number.
        format!("k{}", &hex(&hasher.finalize())[..23])
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountFacts {
    pub created: Option<String>,
    pub last_login: Option<String>,
    pub password_changed: Option<String>,
    pub expires: Option<String>,
}

/// One right a principal ends up with, and the chain that gives it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct EffectiveAccess {
    pub server: String,
    pub database: Option<String>,
    pub principal: String,
    pub entitlement: String,
    pub resource: Option<String>,
    pub columns: Vec<String>,
    /// Columns this right does not reach, because they were taken out of the holder's grant.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub except: Vec<String>,
    /// Role chain from the principal to the holder; one entry when the right is direct.
    pub via: Vec<String>,
    /// `ALLOWED`, `DENIED`, `CONDITIONAL` or `UNKNOWN`, as the engine rules resolve it.
    pub verdict: String,
}

impl EffectiveAccess {
    /// ` (a, b)` when the right reaches only those columns, ` except (c)` when it misses one.
    pub fn columns_text(&self) -> String {
        let mut out = self.columns_only_text();
        if !self.except.is_empty() {
            out.push_str(&format!(" except ({})", self.except.join(", ")));
        }
        out
    }

    /// Only the ` (a, b)`, for a caller that words the rest itself.
    pub fn columns_only_text(&self) -> String {
        if self.columns.is_empty() {
            String::new()
        } else {
            format!(" ({})", self.columns.join(", "))
        }
    }
}

/// A right the engine gives its own roles and accounts, or everyone, on its own objects.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct BuiltInRight {
    pub server: String,
    pub database: Option<String>,
    pub principal: String,
    /// The right, or the role for a membership.
    pub entitlement: String,
    pub resource: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub denied: bool,
}

impl BuiltInRight {
    pub(super) fn is_master_or_none(&self) -> bool {
        matches!(self.database.as_deref(), None | Some("master"))
    }

    /// The same right in SQL Server's `master`, where a review keeps the one copy.
    pub(super) fn in_master(&self) -> Self {
        Self {
            database: Some("master".to_string()),
            ..self.clone()
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemberKind {
    Person,
    Group,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct GroupMember {
    pub name: String,
    pub kind: MemberKind,
    /// Groups passed through, starting with the group that holds the access.
    pub path: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GroupStatus {
    Expanded,
    /// The database server listed members and reported no problem, but it can leave some out.
    Unverified,
    /// Some members are listed and something below could not be read.
    Partial,
    NotExpanded,
}

impl GroupStatus {
    pub fn code(self) -> &'static str {
        match self {
            Self::Expanded => "expanded",
            Self::Unverified => "unverified",
            Self::Partial => "partial",
            Self::NotExpanded => "not_expanded",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GroupSource {
    /// The database server asked the directory (`xp_logininfo`).
    Server,
    /// A membership file supplied by the person running the review.
    ImportedFile,
    Unread,
}

impl GroupSource {
    pub fn code(self) -> &'static str {
        match self {
            Self::Server => "server",
            Self::ImportedFile => "imported_file",
            Self::Unread => "unread",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupExpansion {
    pub server: String,
    pub group: String,
    pub status: GroupStatus,
    pub source: GroupSource,
    /// Why members are missing. Always set unless the status is `Expanded`.
    pub notes: Vec<Notice>,
    pub members: Vec<GroupMember>,
}

impl GroupExpansion {
    /// Whether members are known to be missing. An unverified group may miss some, which a person
    /// can accept.
    pub fn has_gap(&self) -> bool {
        matches!(self.status, GroupStatus::Partial | GroupStatus::NotExpanded)
    }

    pub fn people(&self) -> impl Iterator<Item = &GroupMember> {
        self.members.iter().filter(|m| m.kind == MemberKind::Person)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScopeState {
    Complete,
    Partial,
    Failed,
}

impl ScopeState {
    pub fn code(self) -> &'static str {
        match self {
            Self::Complete => "complete",
            Self::Partial => "partial",
            Self::Failed => "failed",
        }
    }
}

/// How fully one server (`database: None`) or database was read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopeStatus {
    pub server: String,
    pub database: Option<String>,
    pub state: ScopeState,
    pub reasons: Vec<Notice>,
    pub collected_at_utc: String,
    /// Policies that decide which rows someone sees, the first few of them. They can depend on who
    /// is in a role. `None` when they were not read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub row_policies: Option<Vec<String>>,
    /// Stands for the definitions of all these policies, so that one that kept its name and says
    /// something else is noticed. `None` when one of them was not read or there are too many.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub row_policies_sha256: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerRecord {
    pub address: String,
    pub connection_name: String,
    pub engine: DatabaseType,
    /// The name the server gives itself; the same address answering differently is reported.
    pub reported_name: Option<String>,
    pub version: Option<String>,
    pub edition: Option<String>,
    pub collector: Option<String>,
    pub server_time_utc: Option<String>,
    /// Every database the collector could list, collected or not. Empty when not listed.
    pub databases_seen: Vec<String>,
    /// Roles whose members PostgreSQL's sign-in rules treat differently. `None` when the rules were
    /// not read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sign_in_roles: Option<Vec<String>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WarningLevel {
    /// The review is missing something it asked for.
    Incomplete,
    /// A limit that may hide access. The review is incomplete until someone accepts it.
    MayHide,
    /// A question no run of this tool can answer on this engine, with where to look instead.
    NotCovered,
    /// Something a reader should know that hides no access.
    Information,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewWarning {
    pub level: WarningLevel,
    pub server: Option<String>,
    pub database: Option<String>,
    pub message: Notice,
}

/// One statement that ran, with every place it ran.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordedQuery {
    pub sql: String,
    pub runs: Vec<QueryRun>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueryRun {
    pub server: String,
    pub database: Option<String>,
    pub started_at_utc: String,
    pub rows: u64,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    Keep,
    Revoke,
    FollowUp,
}

impl Decision {
    pub const ALL: [Decision; 3] = [Self::Keep, Self::Revoke, Self::FollowUp];

    pub fn code(self) -> &'static str {
        match self {
            Self::Keep => "keep",
            Self::Revoke => "revoke",
            Self::FollowUp => "follow_up",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw
            .trim()
            .to_ascii_lowercase()
            .replace([' ', '-'], "_")
            .as_str()
        {
            "keep" => Some(Self::Keep),
            "revoke" => Some(Self::Revoke),
            "follow_up" | "followup" | "needs_follow_up" => Some(Self::FollowUp),
            _ => None,
        }
    }
}

/// One act by a reviewer, covering one or many items. Records are only ever appended, and each
/// carries the hash of the one before it, so an edited or dropped record breaks the chain.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecisionRecord {
    pub sequence: u64,
    pub items: Vec<String>,
    pub decision: Decision,
    /// Typed by the person using the app; SQLly does not verify who they are.
    pub reviewer: String,
    pub note: String,
    pub decided_at_utc: String,
    pub previous_hash: String,
    pub hash: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BaselineRef {
    pub review_id: String,
    /// Which copy in the library, when that review has a second one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub library_copy_id: Option<String>,
    pub name: String,
    pub finished_at_utc: String,
    pub content_sha256: String,
}

impl BaselineRef {
    /// The key of that review in the library.
    pub fn library_id(&self) -> &str {
        self.library_copy_id.as_deref().unwrap_or(&self.review_id)
    }
}

/// Marks a second copy of a review in the library: somebody decided differently on the same
/// review, in a file, another window or another SQLly. Its own key, so the review keeps its id and
/// every hash still verifies.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LibraryCopy {
    pub id: String,
    /// Name of the file it was opened from, or who decided last and when, to tell it from the
    /// first copy.
    pub file: String,
}

impl LibraryCopy {
    pub fn of_file(file: &str) -> Self {
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            file: file.to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccessReview {
    pub format: String,
    pub format_version: u32,
    pub id: String,
    pub name: String,
    pub started_at_utc: String,
    pub finished_at_utc: String,
    pub tool_version: String,
    pub servers: Vec<ServerRecord>,
    pub scopes: Vec<ScopeStatus>,
    pub items: Vec<AccessItem>,
    pub effective: Vec<EffectiveAccess>,
    /// Rights that come with the server. Kept so a comparison shows one that was added.
    #[serde(default)]
    pub built_in: Vec<BuiltInRight>,
    pub groups: Vec<GroupExpansion>,
    pub warnings: Vec<ReviewWarning>,
    pub queries: Vec<RecordedQuery>,
    /// SHA-256 of everything above, fixed when collection finished.
    pub content_sha256: String,
    /// Which review this one was compared with. Outside the content hash: chosen later.
    #[serde(default)]
    pub baseline: Option<BaselineRef>,
    #[serde(default)]
    pub decisions: Vec<DecisionRecord>,
    /// Limits of this review a person has accepted.
    #[serde(default)]
    pub acceptances: Vec<Acceptance>,
    /// Only in the library of the app, never in a review file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub library_copy: Option<LibraryCopy>,
}

/// Fields that change after collection and so stay out of the content hash.
const MUTABLE_FIELDS: [&str; 5] = [
    "content_sha256",
    "baseline",
    "decisions",
    "acceptances",
    "library_copy",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReviewFileError {
    NotJson { detail: String },
    NotAReview,
    NewerFormat { version: u64 },
    OlderFormat { version: u64 },
    Malformed { detail: String },
}

impl std::fmt::Display for ReviewFileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotJson { detail } => write!(f, "not valid JSON: {detail}"),
            Self::NotAReview => write!(f, "not a SQLly access review file"),
            Self::NewerFormat { version } => write!(
                f,
                "saved by a newer version of SQLly (format {version}); update SQLly to open it"
            ),
            Self::OlderFormat { version } => write!(
                f,
                "saved by an earlier build of SQLly (format {version}), which identified servers and accounts differently; collect the review again"
            ),
            Self::Malformed { detail } => write!(f, "damaged access review file: {detail}"),
        }
    }
}

impl std::error::Error for ReviewFileError {}

/// Whether the parts of a review file still match the hashes stored in it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Integrity {
    pub content_matches: bool,
    pub decisions_match: bool,
    pub acceptances_match: bool,
}

impl Integrity {
    pub fn is_intact(self) -> bool {
        self.content_matches && self.decisions_match && self.acceptances_match
    }
}

impl AccessReview {
    pub fn content_hash(&self) -> String {
        let value = serde_json::to_value(self).unwrap_or(Value::Null);
        content_hash_of(&value)
    }

    pub fn seal(&mut self) {
        self.content_sha256 = self.content_hash();
    }

    /// The key of this copy in the library.
    pub fn library_id(&self) -> &str {
        self.library_copy.as_ref().map_or(&self.id, |c| &c.id)
    }

    /// The name, with where it came from when the library holds another copy.
    pub fn library_name(&self) -> String {
        match &self.library_copy {
            Some(copy) => format!("{} ({})", self.name, copy.file),
            None => self.name.clone(),
        }
    }

    /// Whether this copy has every decision and acceptance `other` has, so that keeping only
    /// this one loses nothing. Putting two copies together can change the order of a log.
    pub fn holds(&self, other: &Self) -> bool {
        self.content_sha256 == other.content_sha256 && super::merge::has_all(self, other)
    }

    /// As a review file: without what only this library knows.
    pub fn to_json(&self) -> String {
        let of_library = self.library_copy.is_some()
            || (self.baseline.as_ref()).is_some_and(|b| b.library_copy_id.is_some());
        if !of_library {
            return self.to_library_json();
        }
        let mut file = self.clone();
        file.library_copy = None;
        if let Some(baseline) = &mut file.baseline {
            baseline.library_copy_id = None;
        }
        file.to_library_json()
    }

    pub(super) fn to_library_json(&self) -> String {
        serde_json::to_string_pretty(self).unwrap_or_default()
    }

    /// Reads a review and checks its hashes against the file as written, not as parsed: a field
    /// added by a later version would otherwise be dropped before hashing and look like tampering.
    pub fn from_json(raw: &str) -> Result<(Self, Integrity), ReviewFileError> {
        let value: Value = serde_json::from_str(raw).map_err(|e| ReviewFileError::NotJson {
            detail: e.to_string(),
        })?;
        if value.get("format").and_then(Value::as_str) != Some(REVIEW_FORMAT) {
            return Err(ReviewFileError::NotAReview);
        }
        let version = value
            .get("format_version")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        if version > u64::from(REVIEW_VERSION) {
            return Err(ReviewFileError::NewerFormat { version });
        }
        if version < u64::from(OLDEST_VERSION) {
            return Err(ReviewFileError::OlderFormat { version });
        }
        let actual = content_hash_of(&value);
        let review: Self =
            serde_json::from_value(value).map_err(|e| ReviewFileError::Malformed {
                detail: e.to_string(),
            })?;
        let integrity = Integrity {
            content_matches: actual == review.content_sha256,
            decisions_match: super::decisions::verify_decision_log(&review),
            acceptances_match: super::gaps::verify_acceptances(&review),
        };
        Ok((review, integrity))
    }

    /// Whether it lacks what [`REVIEW_VERSION`] added. It opens, but cannot answer for those.
    pub fn is_older_format(&self) -> bool {
        self.format_version < REVIEW_VERSION
    }

    pub fn item(&self, key: &str) -> Option<&AccessItem> {
        self.items.iter().find(|i| i.key == key)
    }

    pub fn scope(&self, server: &str, database: Option<&str>) -> Option<&ScopeStatus> {
        self.scopes
            .iter()
            .find(|s| s.server == server && s.database.as_deref() == database)
    }

    pub fn group(&self, server: &str, name: &str) -> Option<&GroupExpansion> {
        self.groups
            .iter()
            .find(|g| g.server == server && g.group.eq_ignore_ascii_case(name))
    }

    /// Everything one person ends up with, directly or through a directory group. The second value
    /// names the groups they may also be in: those not known to be listed in full.
    pub fn access_for_person(&self, person: &str) -> (Vec<EffectiveAccess>, Vec<String>) {
        let mut via_group: BTreeMap<(String, String), Vec<String>> = BTreeMap::new();
        let mut unread = Vec::new();
        for group in &self.groups {
            match group.people().find(|m| same_account(&m.name, person)) {
                Some(member) => {
                    via_group.insert(
                        (group.server.clone(), group.group.to_lowercase()),
                        member.path.clone(),
                    );
                }
                None if group.status != GroupStatus::Expanded => {
                    unread.push(format!("{} ({})", group.group, group.server));
                }
                None => {}
            }
        }
        let mut rows = Vec::new();
        for row in &self.effective {
            if same_account(&row.principal, person) {
                rows.push(row.clone());
            } else if let Some(path) =
                via_group.get(&(row.server.clone(), row.principal.to_lowercase()))
            {
                let mut row = row.clone();
                let mut via = path.clone();
                via.extend(row.via.iter().skip(1).cloned());
                row.via = via;
                rows.push(row);
            }
        }
        (rows, unread)
    }
}

/// Matches `CORP\ann` with `CORP\ANN`, and with a bare `ann` when one side has no domain. A MySQL
/// `'ann'@'%'` matches `ann@%` and a bare `ann` too.
pub fn same_account(a: &str, b: &str) -> bool {
    let (a, b) = (a.trim().to_lowercase(), b.trim().to_lowercase());
    if a.is_empty() || b.is_empty() {
        return false;
    }
    if a == b {
        return true;
    }
    let mysql = |name: &str| {
        name.starts_with('\'')
            .then(|| parse_mysql_account(name))
            .flatten()
            .and_then(|(user, host)| Some((user, host?)))
    };
    let matches = |(user, host): (String, String), other: &str| {
        !user.is_empty() && (user == other || format!("{user}@{host}") == other)
    };
    match (mysql(&a), mysql(&b)) {
        (Some(_), Some(_)) => return false,
        (Some(account), None) => return matches(account, &b),
        (None, Some(account)) => return matches(account, &a),
        (None, None) => {}
    }
    match (a.split_once('\\'), b.split_once('\\')) {
        (Some((_, name)), None) => name == b,
        (None, Some((_, name))) => name == a,
        _ => false,
    }
}

pub(super) fn content_hash_of(value: &Value) -> String {
    let mut out = String::new();
    write_canonical(value, true, &mut out);
    sha256_hex(out.as_bytes())
}

/// JSON with object keys sorted, so the hash does not depend on field order or on whether some
/// crate in the build turns on `serde_json/preserve_order`.
fn write_canonical(value: &Value, top_level: bool, out: &mut String) {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map
                .keys()
                .filter(|k| !(top_level && MUTABLE_FIELDS.contains(&k.as_str())))
                .collect();
            keys.sort();
            out.push('{');
            for (n, key) in keys.into_iter().enumerate() {
                if n > 0 {
                    out.push(',');
                }
                out.push_str(&Value::String(key.clone()).to_string());
                out.push(':');
                write_canonical(&map[key], false, out);
            }
            out.push('}');
        }
        Value::Array(items) => {
            out.push('[');
            for (n, item) in items.iter().enumerate() {
                if n > 0 {
                    out.push(',');
                }
                write_canonical(item, false, out);
            }
            out.push(']');
        }
        scalar => out.push_str(&scalar.to_string()),
    }
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut out, b| {
        let _ = write!(out, "{b:02x}");
        out
    })
}
