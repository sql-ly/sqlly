use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use sqlly_core::{DatabaseType, StoredMessage};

/// Simulator text shown to people: English for reports, the CLI and logs, plus the catalog key
/// and named arguments the workbench renders in the active language (keys live under
/// `services.security_simulator.` in the translation catalogs). Text without a key (engine error
/// text, object names, SQL) shows as is. Build keyed text with the `sim_text!` macro.
///
/// Serializes as the plain English string, so exports and older readers see the same shape as
/// before; deserialized text carries no key.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SimText {
    text: String,
    message: Option<StoredMessage>,
}

impl SimText {
    /// Text that is not a catalog message (engine output, identifiers, SQL).
    pub fn raw(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            message: None,
        }
    }

    /// A catalog message: `template` is the English catalog value (`{name}` placeholders,
    /// `{{`/`}}` for literal braces) and is filled from `arguments` for the English rendering.
    /// Prefer the `sim_text!` macro, which keeps the key, template and arguments together.
    pub fn keyed(key: &str, template: &str, arguments: Vec<(&'static str, String)>) -> Self {
        Self {
            text: fill_template(template, &arguments),
            message: Some(StoredMessage {
                key: key.to_string(),
                arguments: arguments
                    .into_iter()
                    .map(|(name, value)| (name.to_string(), value))
                    .collect(),
            }),
        }
    }

    /// The English rendering.
    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// The catalog key and arguments, when the text is a catalog message.
    pub fn message(&self) -> Option<&StoredMessage> {
        self.message.as_ref()
    }

    pub fn into_string(self) -> String {
        self.text
    }
}

/// Fills `{name}` placeholders from `arguments` the way the translation catalog formats
/// messages; `{{` and `}}` are literal braces. An unknown placeholder is left as written.
fn fill_template(template: &str, arguments: &[(&'static str, String)]) -> String {
    let mut out = String::with_capacity(template.len() + 32);
    let mut rest = template;
    while let Some(index) = rest.find(['{', '}']) {
        out.push_str(&rest[..index]);
        rest = &rest[index..];
        if rest.starts_with("{{") || rest.starts_with("}}") {
            out.push_str(&rest[..1]);
            rest = &rest[2..];
            continue;
        }
        if rest.starts_with('{')
            && let Some(end) = rest.find('}')
            && let Some((_, value)) = arguments.iter().find(|(name, _)| *name == &rest[1..end])
        {
            out.push_str(value);
            rest = &rest[end + 1..];
            continue;
        }
        out.push_str(&rest[..1]);
        rest = &rest[1..];
    }
    out.push_str(rest);
    out
}

impl std::fmt::Display for SimText {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}

impl std::ops::Deref for SimText {
    type Target = str;

    fn deref(&self) -> &str {
        &self.text
    }
}

impl AsRef<str> for SimText {
    fn as_ref(&self) -> &str {
        &self.text
    }
}

impl PartialEq<str> for SimText {
    fn eq(&self, other: &str) -> bool {
        self.text == other
    }
}

impl PartialEq<&str> for SimText {
    fn eq(&self, other: &&str) -> bool {
        self.text == *other
    }
}

impl Serialize for SimText {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.text)
    }
}

impl<'de> Deserialize<'de> for SimText {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer).map(Self::raw)
    }
}

/// Engine-native identifier preserving case, quoting, host qualification, and scope.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct NativeId(pub String);

impl NativeId {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for NativeId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<&str> for NativeId {
    fn from(value: &str) -> Self {
        Self(value.to_string())
    }
}

impl From<String> for NativeId {
    fn from(value: String) -> Self {
        Self(value)
    }
}

/// Hierarchical scope boundary for principals and resources.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ScopeId {
    pub connection_id: String,
    pub server: Option<String>,
    pub catalog: Option<String>,
    pub database: Option<String>,
    pub schema: Option<String>,
}

impl ScopeId {
    pub fn server(connection_id: impl Into<String>, server: impl Into<String>) -> Self {
        Self {
            connection_id: connection_id.into(),
            server: Some(server.into()),
            catalog: None,
            database: None,
            schema: None,
        }
    }

    pub fn database(connection_id: impl Into<String>, database: impl Into<String>) -> Self {
        Self {
            connection_id: connection_id.into(),
            server: None,
            catalog: None,
            database: Some(database.into()),
            schema: None,
        }
    }

    pub fn schema(
        connection_id: impl Into<String>,
        database: impl Into<String>,
        schema: impl Into<String>,
    ) -> Self {
        Self {
            connection_id: connection_id.into(),
            server: None,
            catalog: None,
            database: Some(database.into()),
            schema: Some(schema.into()),
        }
    }

    pub fn display_path(&self) -> String {
        let mut parts = Vec::new();
        if let Some(s) = &self.server {
            parts.push(s.as_str());
        }
        if let Some(c) = &self.catalog {
            parts.push(c.as_str());
        }
        if let Some(d) = &self.database {
            parts.push(d.as_str());
        }
        if let Some(sc) = &self.schema {
            parts.push(sc.as_str());
        }
        if parts.is_empty() {
            self.connection_id.clone()
        } else {
            parts.join(".")
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrincipalKind {
    Login,
    DatabaseUser,
    Role,
    Group,
    ServiceAccount,
    ManagedIdentity,
    ExternalIdentity,
    ApplicationRole,
    PublicPseudoRole,
    RedisAclUser,
    SystemPrincipal,
}

impl PrincipalKind {
    pub fn code(self) -> &'static str {
        match self {
            Self::Login => "login",
            Self::DatabaseUser => "database_user",
            Self::Role => "role",
            Self::Group => "group",
            Self::ServiceAccount => "service_account",
            Self::ManagedIdentity => "managed_identity",
            Self::ExternalIdentity => "external_identity",
            Self::ApplicationRole => "application_role",
            Self::PublicPseudoRole => "public",
            Self::RedisAclUser => "redis_acl_user",
            Self::SystemPrincipal => "system",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrincipalAttributes {
    pub is_disabled: bool,
    pub is_superuser: bool,
    pub bypass_rls: bool,
    pub can_login: bool,
    pub inherit_privileges: bool,
    pub is_fixed_role: bool,
    pub is_orphaned: bool,
    pub external_membership_uncertain: bool,
    pub host_pattern: Option<String>,
    pub sid_hex: Option<String>,
    pub mapped_login: Option<NativeId>,
    /// The principal signs in through a server-level login the collector could
    /// not see, so server roles and permissions it may hold are unknown.
    #[serde(default)]
    pub mapped_login_unresolved: bool,
    pub default_schema: Option<String>,
    pub default_roles: Vec<NativeId>,
    pub default_role_all: bool,
    pub container_scope: Option<String>,
    pub expires_at_utc: Option<String>,
    pub redis_commands: Vec<String>,
    pub redis_key_patterns: Vec<String>,
    pub redis_read_key_patterns: Vec<String>,
    pub redis_write_key_patterns: Vec<String>,
    pub redis_channel_patterns: Vec<String>,
    pub redis_selectors: Vec<RedisSelectorRule>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RedisSelectorRule {
    pub commands: Vec<String>,
    pub key_patterns: Vec<String>,
    pub read_key_patterns: Vec<String>,
    pub write_key_patterns: Vec<String>,
    pub channel_patterns: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Principal {
    pub id: NativeId,
    pub display_name: String,
    pub kind: PrincipalKind,
    pub scope: ScopeId,
    pub attributes: PrincipalAttributes,
    pub provenance: Option<CatalogProvenance>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceKind {
    Server,
    Cluster,
    Catalog,
    Database,
    Schema,
    Table,
    View,
    MaterializedView,
    Column,
    Procedure,
    Function,
    Sequence,
    Type,
    ForeignDataWrapper,
    ForeignServer,
    LinkedServer,
    Synonym,
    RedisKey,
    RedisChannel,
    RedisCommand,
    FileDatabase,
    ExternalLocation,
}

impl ResourceKind {
    pub fn code(self) -> &'static str {
        match self {
            Self::Server => "server",
            Self::Cluster => "cluster",
            Self::Catalog => "catalog",
            Self::Database => "database",
            Self::Schema => "schema",
            Self::Table => "table",
            Self::View => "view",
            Self::MaterializedView => "materialized_view",
            Self::Column => "column",
            Self::Procedure => "procedure",
            Self::Function => "function",
            Self::Sequence => "sequence",
            Self::Type => "type",
            Self::ForeignDataWrapper => "fdw",
            Self::ForeignServer => "foreign_server",
            Self::LinkedServer => "linked_server",
            Self::Synonym => "synonym",
            Self::RedisKey => "redis_key",
            Self::RedisChannel => "redis_channel",
            Self::RedisCommand => "redis_command",
            Self::FileDatabase => "file_database",
            Self::ExternalLocation => "external_location",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionSecurityMode {
    Invoker,
    Definer {
        run_as: NativeId,
        roles_disabled: bool,
    },
    OwnerChained,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceAttributes {
    pub owner: Option<NativeId>,
    pub rls_enabled: bool,
    pub force_rls: bool,
    pub has_explicit_empty_acl: bool,
    pub has_null_default_acl: bool,
    pub security_mode: Option<ExecutionSecurityMode>,
    pub has_dynamic_sql: bool,
    pub is_signed_module: bool,
    pub signing_principal: Option<NativeId>,
    pub pinned_search_path: Option<String>,
    pub check_option: bool,
    pub authorized_view_grants_base: bool,
    pub target_resource: Option<NativeId>,
    pub dependencies: Vec<NativeId>,
    pub columns: Vec<String>,
    pub sensitive_classification: Option<String>,
    pub is_tenant_scoped: bool,
    pub tenant_column: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resource {
    pub id: NativeId,
    pub display_name: String,
    pub kind: ResourceKind,
    pub scope: ScopeId,
    pub parent: Option<NativeId>,
    pub attributes: ResourceAttributes,
    pub provenance: Option<CatalogProvenance>,
}

/// Normalized UI grouping category; never replaces `NativeAction` in evaluation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionCategory {
    Connect,
    Discover,
    Read,
    Insert,
    Update,
    Delete,
    Execute,
    Create,
    Alter,
    Drop,
    Administer,
    Delegate,
    Impersonate,
    ExternalAccess,
}

/// Engine-native privilege name preserved verbatim so distinct actions never merge.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct NativeAction(pub String);

impl NativeAction {
    pub fn new(action: impl Into<String>) -> Self {
        Self(action.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn category(&self) -> ActionCategory {
        match self.0.trim().to_ascii_uppercase().as_str() {
            "CONNECT" | "CREATE SESSION" | "PING" | "AUTH" => ActionCategory::Connect,
            "USAGE" | "USE CATALOG" | "USE SCHEMA" | "VIEW DEFINITION" | "VIEW ANY DATABASE"
            | "SHOW DATABASES" | "SHOW VIEW" | "TRAVERSE" | "MATCH" => ActionCategory::Discover,
            "SELECT" | "SELECT ANY TABLE" | "READ" | "GET" | "MGET" | "HGET" | "HGETALL"
            | "LRANGE" | "SMEMBERS" | "ZRANGE" | "SCAN" | "FIND" => ActionCategory::Read,
            "INSERT" | "INSERT ANY TABLE" | "WRITE" | "SET" | "MSET" | "HSET" | "LPUSH"
            | "RPUSH" | "SADD" | "ZADD" => ActionCategory::Insert,
            "UPDATE" | "UPDATE ANY TABLE" | "INCR" | "DECR" => ActionCategory::Update,
            "DELETE" | "DELETE ANY TABLE" | "TRUNCATE" | "DEL" | "UNLINK" => ActionCategory::Delete,
            "EXECUTE" | "EXEC" | "CALL" | "BOOSTED_EXECUTE" => ActionCategory::Execute,
            "CREATE" | "CREATE TABLE" | "CREATE VIEW" | "CREATE PROCEDURE" | "CREATE SCHEMA"
            | "CREATE ROLE" | "CREATE USER" => ActionCategory::Create,
            "ALTER" | "ALTER ANY SCHEMA" | "REFERENCES" | "INDEX" | "TRIGGER" => {
                ActionCategory::Alter
            }
            "DROP" | "DROP TABLE" => ActionCategory::Drop,
            "CONTROL" | "CONTROL SERVER" | "SUPER" | "SUPERUSER" | "ALL" | "ALL PRIVILEGES"
            | "MANAGE" | "DBA" | "SYSADMIN" | "UNMASK" | "BYPASSRLS" => ActionCategory::Administer,
            "GRANT OPTION" | "WITH GRANT OPTION" | "ADMIN OPTION" | "MANAGE GRANTS" => {
                ActionCategory::Delegate
            }
            "IMPERSONATE" | "PROXY" | "SET ROLE" | "RUN AS" => ActionCategory::Impersonate,
            _ => ActionCategory::ExternalAccess,
        }
    }
}

impl std::fmt::Display for NativeAction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<&str> for NativeAction {
    fn from(value: &str) -> Self {
        Self(value.to_string())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Effect {
    Allow,
    Deny,
    Revoke,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Grant {
    pub subject: NativeId,
    pub resource: NativeId,
    pub action: NativeAction,
    pub columns: Vec<String>,
    pub effect: Effect,
    pub grantor: Option<NativeId>,
    pub delegable: bool,
    pub is_default_acl: bool,
    pub is_future_grant: bool,
    pub host_scope: Option<String>,
    pub condition: Option<String>,
    pub provenance: Option<CatalogProvenance>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MembershipOptions {
    pub inherit: bool,
    pub can_set_role: bool,
    pub admin_option: bool,
    pub default_active: bool,
}

impl Default for MembershipOptions {
    fn default() -> Self {
        Self {
            inherit: true,
            can_set_role: true,
            admin_option: false,
            default_active: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Membership {
    pub member: NativeId,
    pub role: NativeId,
    pub options: MembershipOptions,
    /// Who granted it, on engines that keep one grant for each grantor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grantor: Option<NativeId>,
    pub provenance: Option<CatalogProvenance>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PolicyModality {
    Permissive,
    Restrictive,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PolicyCommand {
    All,
    Select,
    Insert,
    Update,
    Delete,
}

impl PolicyCommand {
    pub fn applies_to(self, action: &NativeAction) -> bool {
        if self == Self::All {
            return true;
        }
        match action.0.trim().to_ascii_uppercase().as_str() {
            "SELECT" | "READ" => self == Self::Select,
            "INSERT" => self == Self::Insert,
            "UPDATE" => self == Self::Update,
            "DELETE" => self == Self::Delete,
            _ => false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SqlServerPredicateKind {
    Filter,
    BlockAfterInsert,
    BlockAfterUpdate,
    BlockBeforeUpdate,
    BlockBeforeDelete,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyRule {
    pub id: NativeId,
    pub name: String,
    pub resource: NativeId,
    pub enabled: bool,
    pub modality: PolicyModality,
    pub command: PolicyCommand,
    pub sql_server_kind: Option<SqlServerPredicateKind>,
    /// Roles this policy targets; empty means `PUBLIC` / all roles.
    pub target_roles: Vec<NativeId>,
    pub using_predicate: Option<String>,
    pub check_predicate: Option<String>,
    pub context_requirements: Vec<String>,
    pub provenance: Option<CatalogProvenance>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MaskKind {
    DynamicDataMask,
    AlwaysEncryptedDeterministic,
    AlwaysEncryptedRandomized,
    OracleRedaction,
    PolicyTagMask,
    CustomMaskFunction,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MaskingRule {
    pub id: NativeId,
    pub resource: NativeId,
    pub column: String,
    pub kind: MaskKind,
    pub mask_expression: String,
    /// Native privilege or role that bypasses masking (e.g. SQL Server `UNMASK`).
    pub unmask_action: Option<NativeAction>,
    pub unmask_roles: Vec<NativeId>,
    pub requires_client_key: bool,
    pub provenance: Option<CatalogProvenance>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IdentityMappingKind {
    LoginToDatabaseUserSid,
    ProxyUser,
    ForeignServerUserMapping,
    LinkedServerLogin,
    ExternalGroupMapping,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdentityMapping {
    pub from_principal: NativeId,
    pub to_principal: NativeId,
    pub kind: IdentityMappingKind,
    pub target_scope: Option<String>,
    pub verified: bool,
    pub provenance: Option<CatalogProvenance>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum Outcome {
    Allowed,
    Denied,
    Conditional,
    Unknown,
    NotApplicable,
    Error,
}

impl Outcome {
    pub fn code(self) -> &'static str {
        match self {
            Self::Allowed => "ALLOWED",
            Self::Denied => "DENIED",
            Self::Conditional => "CONDITIONAL",
            Self::Unknown => "UNKNOWN",
            Self::NotApplicable => "NOT_APPLICABLE",
            Self::Error => "ERROR",
        }
    }

    pub fn symbol(self) -> &'static str {
        match self {
            Self::Allowed => "[ALLOW]",
            Self::Denied => "[DENY]",
            Self::Conditional => "[COND]",
            Self::Unknown => "[?]",
            Self::NotApplicable => "[N/A]",
            Self::Error => "[ERR]",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DataOutcome {
    FullRows,
    FilteredRows,
    NoRows,
    Masked,
    Encrypted,
    Redacted,
    Unknown,
    NotApplicable,
}

impl DataOutcome {
    pub fn code(self) -> &'static str {
        match self {
            Self::FullRows => "full_rows",
            Self::FilteredRows => "filtered_rows",
            Self::NoRows => "none",
            Self::Masked => "masked",
            Self::Encrypted => "encrypted",
            Self::Redacted => "redacted",
            Self::Unknown => "unknown",
            Self::NotApplicable => "not_applicable",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerificationLevel {
    StaticInferred,
    NativePermissionFunction,
    ObservedBoundedRead,
    ObservedSandboxWrite,
    Unavailable,
}

impl VerificationLevel {
    pub fn code(self) -> &'static str {
        match self {
            Self::StaticInferred => "static_inferred",
            Self::NativePermissionFunction => "native_permission_function",
            Self::ObservedBoundedRead => "observed_bounded_read",
            Self::ObservedSandboxWrite => "observed_sandbox_write",
            Self::Unavailable => "unavailable",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogProvenance {
    pub source_object: String,
    pub query_or_api: String,
    pub observed_at_utc: String,
    pub raw_detail: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceCategory {
    Principals,
    RoleMemberships,
    ServerPermissions,
    ObjectPermissions,
    ColumnPermissions,
    Ownership,
    RowPolicies,
    ColumnMasks,
    EncryptionMetadata,
    RoutinesAndViews,
    ExternalIam,
    SessionContext,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceCompleteness {
    Complete,
    Partial { reason: String },
    Unavailable { reason: String },
}

impl EvidenceCompleteness {
    pub fn is_complete(&self) -> bool {
        matches!(self, Self::Complete)
    }
}

/// Why a category is incomplete, in a form callers can translate. Set beside the English
/// [`EvidenceCompleteness`] reason when an adapter words that reason itself; absent when the
/// reason is the server's own error text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompletenessGap {
    NoViewDefinition,
    NoViewAnyDefinition,
    Unread {
        source: String,
        error: String,
    },
    PartlyVisible {
        source: String,
        error: String,
    },
    UnexpectedShape {
        source: String,
    },
    PartialRevokesUnread,
    /// Oracle fell back to the views that show only the session's own rights.
    OwnLoginOnly {
        error: String,
    },
    SchemaPrivilegesUnread,
    ObjectLimit {
        limit: usize,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Evidence {
    pub category: EvidenceCategory,
    pub summary: SimText,
    pub source: String,
    pub is_runtime_observed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrantPath {
    pub chain: Vec<NativeId>,
    pub grant_resource: NativeId,
    pub grant_action: NativeAction,
    pub effect: Effect,
    pub delegable: bool,
    pub explanation: SimText,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RejectedPath {
    pub chain: Vec<NativeId>,
    pub reason: SimText,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrerequisiteStatus {
    pub resource: NativeId,
    pub action: NativeAction,
    pub outcome: Outcome,
    pub detail: SimText,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Decision {
    pub principal: NativeId,
    pub resource: NativeId,
    pub action: NativeAction,
    pub column: Option<String>,
    pub authorization: Outcome,
    pub row_access: DataOutcome,
    pub column_access: DataOutcome,
    pub write_check_access: DataOutcome,
    pub active_roles: Vec<NativeId>,
    pub activatable_roles: Vec<NativeId>,
    pub effective_execution_principal: Option<NativeId>,
    pub winning_paths: Vec<GrantPath>,
    pub alternate_paths: Vec<GrantPath>,
    pub rejected_paths: Vec<RejectedPath>,
    pub prerequisites: Vec<PrerequisiteStatus>,
    pub applied_policies: Vec<String>,
    pub applied_masks: Vec<String>,
    pub delegable: bool,
    pub cycle_detected: bool,
    pub evidence: Vec<Evidence>,
    pub limitations: Vec<SimText>,
    pub verification: VerificationLevel,
}

impl Decision {
    /// An `Unknown` decision for `request` with no paths, evidence or limitations yet;
    /// adapters fill in what they establish.
    pub fn unknown(request: &AccessRequest) -> Self {
        Self {
            principal: request.principal.clone(),
            resource: request.resource.clone(),
            action: request.action.clone(),
            column: request.column.clone(),
            authorization: Outcome::Unknown,
            row_access: DataOutcome::Unknown,
            column_access: DataOutcome::Unknown,
            write_check_access: DataOutcome::Unknown,
            active_roles: Vec::new(),
            activatable_roles: Vec::new(),
            effective_execution_principal: None,
            winning_paths: Vec::new(),
            alternate_paths: Vec::new(),
            rejected_paths: Vec::new(),
            prerequisites: Vec::new(),
            applied_policies: Vec::new(),
            applied_masks: Vec::new(),
            delegable: false,
            cycle_detected: false,
            evidence: Vec::new(),
            limitations: Vec::new(),
            verification: VerificationLevel::StaticInferred,
        }
    }

    pub fn summary_chain(&self) -> String {
        let mut parts = Vec::new();
        if let Some(first) = self.winning_paths.first() {
            parts.push(
                first
                    .chain
                    .iter()
                    .map(NativeId::as_str)
                    .collect::<Vec<_>>()
                    .join(" -> "),
            );
            parts.push(format!("{} on {}", self.action, self.resource));
        } else {
            parts.push(format!(
                "{} -> {} on {} ({})",
                self.principal,
                self.action,
                self.resource,
                self.authorization.code()
            ));
        }
        if !self.applied_policies.is_empty() {
            parts.push(format!("policies: {}", self.applied_policies.join(", ")));
        }
        if !self.applied_masks.is_empty() {
            parts.push(format!("masks: {}", self.applied_masks.join(", ")));
        }
        parts.join(" -> ")
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionContext {
    pub activated_roles: Option<Vec<NativeId>>,
    pub secondary_roles_all: bool,
    pub current_schema: Option<String>,
    pub client_host: Option<String>,
    pub tenant_id: Option<String>,
    pub attributes: BTreeMap<String, String>,
    pub has_client_encryption_keys: bool,
    pub pooled_dirty_attributes: BTreeMap<String, String>,
}

impl SessionContext {
    pub fn fingerprint(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccessRequest {
    pub principal: NativeId,
    pub resource: NativeId,
    pub action: NativeAction,
    pub column: Option<String>,
    pub session: SessionContext,
}

impl AccessRequest {
    pub fn new(
        principal: impl Into<NativeId>,
        resource: impl Into<NativeId>,
        action: impl Into<NativeAction>,
    ) -> Self {
        Self {
            principal: principal.into(),
            resource: resource.into(),
            action: action.into(),
            column: None,
            session: SessionContext::default(),
        }
    }

    pub fn with_column(mut self, column: impl Into<String>) -> Self {
        self.column = Some(column.into());
        self
    }

    pub fn with_session(mut self, session: SessionContext) -> Self {
        self.session = session;
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityId {
    PrincipalInventory,
    RoleGraph,
    ExplicitDenial,
    ColumnGrants,
    RoleActivation,
    RowPolicyDiscovery,
    RowEvaluation,
    WritePredicateEvaluation,
    Masks,
    NativePermissionCheck,
    Impersonation,
    DelegatedExecution,
    FutureGrants,
    ExternalIam,
    EffectiveAccessExplanation,
    WhatIfSimulation,
    PolicyDiff,
    Audit,
}

impl CapabilityId {
    pub const ALL: [CapabilityId; 18] = [
        Self::PrincipalInventory,
        Self::RoleGraph,
        Self::ExplicitDenial,
        Self::ColumnGrants,
        Self::RoleActivation,
        Self::RowPolicyDiscovery,
        Self::RowEvaluation,
        Self::WritePredicateEvaluation,
        Self::Masks,
        Self::NativePermissionCheck,
        Self::Impersonation,
        Self::DelegatedExecution,
        Self::FutureGrants,
        Self::ExternalIam,
        Self::EffectiveAccessExplanation,
        Self::WhatIfSimulation,
        Self::PolicyDiff,
        Self::Audit,
    ];
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityStatus {
    Supported,
    Partial,
    Unsupported,
    Unavailable,
    Unknown,
}

impl CapabilityStatus {
    pub fn code(self) -> &'static str {
        match self {
            Self::Supported => "supported",
            Self::Partial => "partial",
            Self::Unsupported => "unsupported",
            Self::Unavailable => "unavailable",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityEntry {
    pub capability: CapabilityId,
    pub status: CapabilityStatus,
    pub reason: SimText,
    pub version_constraints: Option<String>,
    pub collector_requirements: Option<String>,
    pub verification_method: VerificationLevel,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilitySet {
    pub database_type: DatabaseType,
    pub adapter_name: String,
    pub entries: BTreeMap<CapabilityId, CapabilityEntry>,
    pub warnings: Vec<SimText>,
}

impl CapabilitySet {
    pub fn new(database_type: DatabaseType, adapter_name: impl Into<String>) -> Self {
        Self {
            database_type,
            adapter_name: adapter_name.into(),
            entries: BTreeMap::new(),
            warnings: Vec::new(),
        }
    }

    pub fn set(
        &mut self,
        capability: CapabilityId,
        status: CapabilityStatus,
        reason: SimText,
        verification_method: VerificationLevel,
    ) -> &mut Self {
        self.entries.insert(
            capability,
            CapabilityEntry {
                capability,
                status,
                reason,
                version_constraints: None,
                collector_requirements: None,
                verification_method,
            },
        );
        self
    }

    pub fn status(&self, capability: CapabilityId) -> CapabilityStatus {
        self.entries
            .get(&capability)
            .map(|e| e.status)
            .unwrap_or(CapabilityStatus::Unknown)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EngineVersion {
    pub raw: String,
    pub major: Option<u32>,
    pub minor: Option<u32>,
    pub edition: Option<String>,
    pub is_managed_cloud: bool,
}

impl EngineVersion {
    pub fn parse(raw: impl Into<String>, edition: Option<String>, is_managed_cloud: bool) -> Self {
        let raw = raw.into();
        let mut major = None;
        let mut minor = None;
        for token in raw.split(|c: char| !c.is_ascii_digit() && c != '.') {
            if token.is_empty() {
                continue;
            }
            let mut nums = token.split('.');
            if let Some(first) = nums.next().and_then(|s| s.parse::<u32>().ok()) {
                major = Some(first);
                minor = nums.next().and_then(|s| s.parse::<u32>().ok());
                break;
            }
        }
        Self {
            raw,
            major,
            minor,
            edition,
            is_managed_cloud,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EngineSecurityConfig {
    pub cross_db_ownership_chaining: bool,
    pub database_trustworthy: bool,
    pub mysql_partial_revokes: bool,
    pub sqlite_read_only: bool,
    pub duckdb_external_access: Option<bool>,
    pub authorizer_name: Option<String>,
    /// Redis/Valkey command catalogue and ACL facts captured at discovery (owned by the Redis adapter).
    #[serde(default)]
    pub redis: Option<super::adapters::redis::RedisSecurityConfig>,
    /// SQL Server 'common criteria compliance enabled': when on, a table-level DENY
    /// beats a column-level GRANT held by the same principal.
    #[serde(default)]
    pub sqlserver_common_criteria: bool,
    /// Each membership's `inherit` option alone decides inheritance (PostgreSQL 16+
    /// `pg_auth_members.inherit_option`); the member's own `inherit_privileges` attribute
    /// only supplied the default when the grant was made.
    #[serde(default)]
    pub membership_inherit_per_grant: bool,
}

/// Immutable discovered authorization facts and evidence completeness.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecuritySnapshot {
    pub id: String,
    pub connection_id: String,
    pub connection_name: String,
    pub database_type: DatabaseType,
    pub engine_version: EngineVersion,
    pub captured_at_utc: String,
    pub collector_identity: String,
    pub scope: ScopeId,
    pub config: EngineSecurityConfig,
    pub principals: Vec<Principal>,
    pub resources: Vec<Resource>,
    pub grants: Vec<Grant>,
    pub memberships: Vec<Membership>,
    pub policies: Vec<PolicyRule>,
    pub masks: Vec<MaskingRule>,
    pub identity_mappings: Vec<IdentityMapping>,
    pub completeness: BTreeMap<EvidenceCategory, EvidenceCompleteness>,
    #[serde(skip)]
    pub gaps: BTreeMap<EvidenceCategory, CompletenessGap>,
    pub partial_errors: Vec<String>,
    pub is_hypothetical_overlay: bool,
}

impl SecuritySnapshot {
    pub fn empty(
        id: impl Into<String>,
        connection_id: impl Into<String>,
        connection_name: impl Into<String>,
        database_type: DatabaseType,
        scope: ScopeId,
    ) -> Self {
        Self {
            id: id.into(),
            connection_id: connection_id.into(),
            connection_name: connection_name.into(),
            database_type,
            engine_version: EngineVersion::default(),
            captured_at_utc: "1970-01-01T00:00:00Z".to_string(),
            collector_identity: "unknown".to_string(),
            scope,
            config: EngineSecurityConfig::default(),
            principals: Vec::new(),
            resources: Vec::new(),
            grants: Vec::new(),
            memberships: Vec::new(),
            policies: Vec::new(),
            masks: Vec::new(),
            identity_mappings: Vec::new(),
            completeness: BTreeMap::new(),
            gaps: BTreeMap::new(),
            partial_errors: Vec::new(),
            is_hypothetical_overlay: false,
        }
    }

    pub fn principal(&self, id: &NativeId) -> Option<&Principal> {
        self.principals.iter().find(|p| &p.id == id)
    }

    pub fn resource(&self, id: &NativeId) -> Option<&Resource> {
        self.resources.iter().find(|r| &r.id == id)
    }

    pub fn resource_ancestors(&self, id: &NativeId) -> Vec<NativeId> {
        let mut chain = Vec::new();
        let mut seen = BTreeSet::new();
        let mut cursor = Some(id.clone());
        while let Some(curr) = cursor {
            if !seen.insert(curr.clone()) {
                break;
            }
            chain.push(curr.clone());
            cursor = self.resource(&curr).and_then(|r| r.parent.clone());
        }
        chain
    }

    /// Whether each membership's `inherit` option alone decides inheritance: set by discovery
    /// on PostgreSQL 16+, and inferred from the engine version for snapshots that predate the flag.
    pub fn membership_inherit_per_grant(&self) -> bool {
        self.config.membership_inherit_per_grant
            || (self.database_type == DatabaseType::Postgres
                && self.engine_version.major.is_some_and(|m| m >= 16))
    }

    pub fn has_incomplete_discovery(&self) -> bool {
        !self.partial_errors.is_empty()
            || self.completeness.is_empty()
            || self.completeness.values().any(|c| !c.is_complete())
    }

    /// Records a supporting read that failed. The category becomes partial, unless something worse
    /// or earlier is already recorded for it.
    pub fn note_unread(&mut self, category: EvidenceCategory, source: &str, error: &str) {
        let reason = format!("{source} could not be read: {error}");
        self.partial_errors.push(reason.clone());
        if self
            .completeness
            .get(&category)
            .is_none_or(EvidenceCompleteness::is_complete)
        {
            self.gaps.insert(
                category,
                CompletenessGap::Unread {
                    source: source.to_string(),
                    error: error.to_string(),
                },
            );
            self.completeness
                .insert(category, EvidenceCompleteness::Partial { reason });
        }
    }

    pub fn category_complete(&self, category: EvidenceCategory) -> bool {
        self.completeness
            .get(&category)
            .is_some_and(EvidenceCompleteness::is_complete)
    }

    /// Computes cycle-safe role closure distinguishing inherited active roles from activatable roles.
    ///
    /// Runs in O(V + E): every `(role, active)` state is expanded once. `active_paths` keeps the
    /// shortest chain first plus up to [`MAX_EVIDENCE_PATHS`]` - 1` alternates found through other
    /// predecessors, instead of enumerating every simple path (exponential on dense role graphs).
    pub fn membership_closure(
        &self,
        principal_id: &NativeId,
        session: &SessionContext,
    ) -> MembershipClosure {
        let mut outgoing: BTreeMap<&NativeId, Vec<&Membership>> = BTreeMap::new();
        for edge in &self.memberships {
            outgoing.entry(&edge.member).or_default().push(edge);
        }
        let inherits_of: BTreeMap<&NativeId, bool> = self
            .principals
            .iter()
            .map(|p| (&p.id, p.attributes.inherit_privileges))
            .collect();

        let per_grant_inherit = self.membership_inherit_per_grant();

        let explicit_activated: Option<BTreeSet<NativeId>> = session
            .activated_roles
            .as_ref()
            .map(|list| list.iter().cloned().collect());

        let mut active_roles = BTreeSet::new();
        let mut activatable_roles = BTreeSet::new();
        let mut admin_roles = BTreeSet::new();
        let mut active_paths: BTreeMap<NativeId, Vec<Vec<NativeId>>> = BTreeMap::new();
        // Shortest known chain for each expanded (role, active) state.
        let mut best_path: BTreeMap<(NativeId, bool), Vec<NativeId>> = BTreeMap::new();

        active_roles.insert(principal_id.clone());
        active_paths.insert(principal_id.clone(), vec![vec![principal_id.clone()]]);
        best_path.insert((principal_id.clone(), true), vec![principal_id.clone()]);

        let cycles = detect_cycles(principal_id, &outgoing);

        let mut queue: VecDeque<(NativeId, bool)> = VecDeque::new();
        queue.push_back((principal_id.clone(), true));

        while let Some((curr, currently_active)) = queue.pop_front() {
            let path = best_path
                .get(&(curr.clone(), currently_active))
                .cloned()
                .unwrap_or_else(|| vec![curr.clone()]);
            let curr_inherits = inherits_of.get(&curr).copied().unwrap_or(true);

            let Some(edges) = outgoing.get(&curr) else {
                continue;
            };
            for edge in edges {
                if path.contains(&edge.role) {
                    continue;
                }
                if edge.options.admin_option && currently_active {
                    admin_roles.insert(edge.role.clone());
                }

                let edge_active_by_session = match &explicit_activated {
                    Some(set) => set.contains(&edge.role),
                    None => edge.options.default_active,
                };
                let edge_inherits = if per_grant_inherit {
                    edge.options.inherit
                } else {
                    curr_inherits && edge.options.inherit
                };
                let next_active = currently_active
                    && ((edge_inherits && edge_active_by_session)
                        || (session.secondary_roles_all && edge.options.can_set_role)
                        || explicit_activated.as_ref().is_some_and(|set| {
                            set.contains(&edge.role) && edge.options.can_set_role
                        }));

                if !next_active && !(edge.options.can_set_role || edge.options.inherit) {
                    continue;
                }
                let mut next_path = path.clone();
                next_path.push(edge.role.clone());

                if next_active {
                    active_roles.insert(edge.role.clone());
                    let entry = active_paths.entry(edge.role.clone()).or_default();
                    if entry.len() < MAX_EVIDENCE_PATHS && !entry.contains(&next_path) {
                        entry.push(next_path.clone());
                    }
                } else {
                    activatable_roles.insert(edge.role.clone());
                }

                let state = (edge.role.clone(), next_active);
                if !best_path.contains_key(&state) && next_path.len() <= MAX_CHAIN_LEN {
                    best_path.insert(state.clone(), next_path);
                    queue.push_back(state);
                }
            }
        }

        for role in &active_roles {
            activatable_roles.remove(role);
        }

        MembershipClosure {
            active_roles: active_roles.into_iter().collect(),
            activatable_roles: activatable_roles.into_iter().collect(),
            admin_roles: admin_roles.into_iter().collect(),
            active_paths,
            cycles,
        }
    }
}

/// Evidence chains kept per active role (shortest first).
pub const MAX_EVIDENCE_PATHS: usize = 8;
/// Longest membership chain followed; deeper roles are left out of the closure.
const MAX_CHAIN_LEN: usize = 64;
/// Distinct cycles reported; enough to flag the problem without flooding the evidence.
const MAX_REPORTED_CYCLES: usize = 32;

/// Iterative DFS over the membership graph from `start`, reporting each back edge as a cycle.
/// Iterative so long chains cannot overflow the thread stack.
fn detect_cycles(
    start: &NativeId,
    outgoing: &BTreeMap<&NativeId, Vec<&Membership>>,
) -> Vec<Vec<NativeId>> {
    let mut cycles: Vec<Vec<NativeId>> = Vec::new();
    let mut visited: BTreeSet<&NativeId> = BTreeSet::new();
    let mut on_stack: BTreeSet<&NativeId> = BTreeSet::new();
    // Each frame is (node, index of the next outgoing edge to inspect).
    let mut stack: Vec<(&NativeId, usize)> = vec![(start, 0)];
    visited.insert(start);
    on_stack.insert(start);

    while let Some(frame) = stack.last_mut() {
        let node = frame.0;
        let edges = outgoing.get(node).map(Vec::as_slice).unwrap_or(&[]);
        let Some(edge) = edges.get(frame.1) else {
            on_stack.remove(node);
            stack.pop();
            continue;
        };
        frame.1 += 1;
        let next = &edge.role;
        if on_stack.contains(next) {
            if cycles.len() < MAX_REPORTED_CYCLES
                && let Some(pos) = stack.iter().position(|(n, _)| *n == next)
            {
                let mut cyc: Vec<NativeId> =
                    stack[pos..].iter().map(|(n, _)| (*n).clone()).collect();
                cyc.push(next.clone());
                if !cycles.contains(&cyc) {
                    cycles.push(cyc);
                }
            }
        } else if visited.insert(next) {
            on_stack.insert(next);
            stack.push((next, 0));
        }
    }
    cycles
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MembershipClosure {
    pub active_roles: Vec<NativeId>,
    pub activatable_roles: Vec<NativeId>,
    pub admin_roles: Vec<NativeId>,
    pub active_paths: BTreeMap<NativeId, Vec<Vec<NativeId>>>,
    pub cycles: Vec<Vec<NativeId>>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct CacheKey {
    database_type_code: String,
    engine_version: String,
    snapshot_id: String,
    principal: NativeId,
    resource: NativeId,
    action: NativeAction,
    column: Option<String>,
    session_fingerprint: String,
}

/// Bounded decision cache invalidated whenever snapshot ID, engine version, or session context changes.
#[derive(Clone, Default)]
pub struct DecisionCache {
    inner: Arc<Mutex<BTreeMap<CacheKey, Decision>>>,
}

impl DecisionCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get_or_compute(
        &self,
        snapshot: &SecuritySnapshot,
        request: &AccessRequest,
        compute: impl FnOnce() -> Decision,
    ) -> Decision {
        let key = CacheKey {
            database_type_code: format!("{:?}", snapshot.database_type),
            engine_version: snapshot.engine_version.raw.clone(),
            snapshot_id: snapshot.id.clone(),
            principal: request.principal.clone(),
            resource: request.resource.clone(),
            action: request.action.clone(),
            column: request.column.clone(),
            session_fingerprint: request.session.fingerprint(),
        };
        if let Some(hit) = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&key)
        {
            return hit.clone();
        }
        let decision = compute();
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.len() >= 16_384 {
            guard.clear();
        }
        guard.insert(key, decision.clone());
        decision
    }

    pub fn invalidate_snapshot(&self, snapshot_id: &str) {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|k, _| k.snapshot_id != snapshot_id);
    }

    pub fn clear(&self) {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }

    pub fn len(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod sim_text_tests {
    use super::*;

    #[test]
    fn keyed_text_fills_the_english_template_and_keeps_its_arguments() {
        let text = sim_text!(
            "services.security_simulator.postgres.limitation.role_membership_cycle_detected_bounded",
            "Role '{role}' {{literal}} on {resource}; {missing} stays",
            role = "r1",
            resource = NativeId::new("app.t")
        );
        assert_eq!(
            text.as_str(),
            "Role 'r1' {literal} on app.t; {missing} stays"
        );
        let message = text.message().expect("catalog message");
        assert_eq!(
            message.arguments,
            vec![
                ("role".to_string(), "r1".to_string()),
                ("resource".to_string(), "app.t".to_string())
            ]
        );
        // Serialized as the English string only, so exports keep their shape.
        assert_eq!(
            serde_json::to_string(&text).unwrap(),
            "\"Role 'r1' {literal} on app.t; {missing} stays\""
        );
        let back: SimText = serde_json::from_str("\"plain\"").unwrap();
        assert_eq!(back, SimText::raw("plain"));
        assert!(back.message().is_none());
    }
}
