//! What a review says about itself: warnings, reasons a place was not read, and why a change is
//! listed. Reviews store the code and its arguments, never a sentence, so the content hash and
//! the comparison are the same in every language. The app translates [`Notice::message`]; the
//! evidence files and the command line use its English text.

use serde::{Deserialize, Serialize};
use sqlly_core::DisplayMessage;

use super::gaps::GapKind;
use super::model::WarningLevel;
use super::record::scrub;
use super::same_way::TUNNEL_CHANGED;
use crate::security_simulator::CompletenessGap;
use crate::security_simulator::adapters::{
    CONNECTION_ENDED, DISCOVERY_CANCELLED, RESULT_TOO_LARGE,
};

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "code", rename_all = "snake_case")]
pub enum Notice {
    /// Text from the server or driver, shown as it came.
    ServerText {
        text: String,
    },
    ReadCancelled,
    ResultTooLarge,
    ConnectionEnded,
    TunnelChanged,
    NoDatabaseRead,
    DatabaseUnavailable {
        state: String,
    },
    DatabaseRefusesConnections,
    NoDatabaseAccess,
    DatabaseMissing,
    NoAccountsRead,
    ObjectLimit {
        limit: usize,
    },
    EffectiveLimit {
        limit: usize,
    },
    DatabaseListUnread {
        error: Box<Notice>,
    },
    LoginDatesUnread {
        error: Box<Notice>,
    },
    EndpointPermissionsUnread {
        error: Box<Notice>,
    },
    RoleAttributesUnread {
        error: Box<Notice>,
    },
    PasswordDatesUnread {
        error: Box<Notice>,
    },
    SignInDatesUnread {
        error: Box<Notice>,
    },
    OtherPermissionsUnread {
        error: Box<Notice>,
    },
    DatabasePrivilegesUnread {
        error: Box<Notice>,
    },
    CatalogUnread {
        source: String,
        error: Box<Notice>,
    },
    GrantsPartlyVisible {
        source: String,
        error: Box<Notice>,
    },
    CatalogUnexpectedShape {
        source: String,
    },
    PartialRevokesUnread,
    NoViewDefinition,
    NoViewAnyDefinition,
    OracleOwnLoginOnly {
        error: Box<Notice>,
    },
    OracleSchemaPrivilegesUnread,
    AccountsUnconfirmed,
    MembershipsUnconfirmed,
    PermissionsUnconfirmed,
    DuplicateConnection {
        connection: String,
    },
    SystemDatabasesSkipped {
        names: Vec<String>,
    },
    DefaultPrivileges {
        count: String,
    },
    AzureServerLevel,
    AzureEntraGroups,
    SqlServerNoSignInDates,
    PostgresNoSignInDates,
    PostgresSignInRules,
    MysqlNoSignInDates,
    OracleOsGroups,
    SqlServerOwners,
    PostgresOwners,
    OracleOwners,
    UnusedImportedGroups {
        names: Vec<String>,
    },
    DatabaseNamedTwice {
        name: String,
    },
    DatabaseElsewhere {
        name: String,
    },
    EntraGroup,
    NestedGroupNotInFile {
        name: String,
    },
    MembersWithoutType {
        count: String,
    },
    NestedGroupLimit {
        limit: usize,
    },
    GroupReadCancelled,
    GroupNameInvalid {
        name: String,
    },
    GroupNoAnswer {
        name: String,
    },
    GroupUnread {
        name: String,
        error: Box<Notice>,
    },
    NestedGroupsCaveat,
    AdditionUnconfirmed {
        reason: Box<Notice>,
    },
    RemovalUnconfirmed {
        reason: Box<Notice>,
    },
    PlaceNotReviewed,
    NotFullyRead,
    NowElevated,
    NowCritical,
    ElevatedToCritical,
    RoleNowElevated {
        entitlement: String,
        source: String,
    },
    RoleNowCritical {
        entitlement: String,
        source: String,
    },
    RightNowElevated {
        entitlement: String,
    },
    RightNowCritical {
        entitlement: String,
    },
    CanNowGrant,
    WasDisabled,
    WasExpired,
    CouldNotConnect,
    DatabaseGone,
    DenyRemoved,
    ExceptionRemoved,
    AccessReduced,
    RestrictionLeft,
    /// MySQL uses one grant or account of several that match, so losing it can bring another in.
    OtherMatchApplies,
    EarlierRestrictionsUnknown {
        place: String,
    },
    RemovedMeansGrant,
    AccessStays {
        ways: Vec<String>,
    },
    AnotherWayIn {
        ways: Vec<String>,
    },
    RowPoliciesMayOpen {
        policies: Vec<String>,
    },
    RowPoliciesUnread {
        places: Vec<String>,
    },
    SignInRulesUnread,
    NoChangesInWhatWasRead,
    OnlyRowPolicies,
    RowPoliciesChanged {
        places: Vec<String>,
    },
    FixedRoleGone {
        role: String,
    },
    SignInRulesMayOpen {
        names: Vec<String>,
    },
    MayBeTakenOver {
        accounts: Vec<String>,
    },
    RoleNowApplies,
    RoleCanBeSwitchedOn,
    LoginChanged {
        before: String,
        now: String,
    },
    CreatedAgain {
        before: String,
        now: String,
    },
    KindChanged {
        before: String,
        now: String,
    },
    AlsoGrantedBy {
        grantors: Vec<String>,
    },
    NowForEveryone,
    AlsoIncludes {
        rights: Vec<String>,
    },
    OlderFormat {
        name: String,
    },
    MemberThrough {
        path: Vec<String>,
    },
    EarlierGroupUnread,
    CurrentGroupUnread,
    ServerAdded {
        server: String,
    },
    ServerMissing {
        server: String,
    },
    ElsewhereUnread {
        place: String,
    },
    ServerAnswersDifferently {
        server: String,
        now: String,
        before: String,
    },
    ServerChangeAccepted {
        server: String,
        now: String,
        before: String,
        name: String,
        time: String,
        because: String,
    },
    CollectorChanged {
        server: String,
        now: String,
        before: String,
    },
    GroupNowFromFile {
        group: String,
    },
    GroupNowFromServer {
        group: String,
    },
    EarlierIsLater,
    DatabaseListPartial,
    DatabaseOwnerUnknown,
    DatabaseFilterIgnored,
    GroupMemberUnnamed {
        name: String,
    },
    CurrentIncomplete,
    EarlierIncomplete,
    OraclePdbsUnread {
        names: Vec<String>,
    },
    OraclePdbsUnknown,
    OracleOnePdb {
        name: String,
    },
    AmbiguousName {
        name: String,
    },
    CurrentGroupUnverified,
    MariadbRoleAdminOmitted {
        count: String,
    },
    PossiblySameServer {
        connection: String,
        other: String,
    },
    OtherRightsUnread {
        error: Box<Notice>,
    },
    BuiltInRights {
        count: String,
    },
    BuiltInChanged,
    ProviderDatabases {
        names: Vec<String>,
    },
    WayOutGroups,
    WayOutUnreadGroups,
    UnreadGroup {
        group: String,
    },
    UnreadGroupPartly {
        group: String,
    },
    UnreadGroupFullControl {
        server: String,
    },
    UnreadGroupShutOut {
        group: String,
    },
    GroupNotCompared {
        group: String,
        server: String,
    },
    WayOutSystemDatabases,
    WayOutAzure,
    WayOutRights,
    WayOutOtherServer,
}

impl Notice {
    /// An error from a read, with secrets removed.
    pub(super) fn error(error: &str) -> Self {
        match error {
            DISCOVERY_CANCELLED => Self::ReadCancelled,
            RESULT_TOO_LARGE => Self::ResultTooLarge,
            CONNECTION_ENDED => Self::ConnectionEnded,
            TUNNEL_CHANGED => Self::TunnelChanged,
            other => Self::ServerText { text: scrub(other) },
        }
    }

    pub(super) fn cause(error: &str) -> Box<Self> {
        Box::new(Self::error(error))
    }

    /// How a note that something is limited counts. What was asked for and not read is
    /// [`WarningLevel::Incomplete`] and is decided where it happens.
    pub(super) fn limit_level(&self) -> WarningLevel {
        match self {
            _ if self.may_hide().is_some() => WarningLevel::MayHide,
            Self::OracleOsGroups
            | Self::SqlServerOwners
            | Self::PostgresOwners
            | Self::OracleOwners
            | Self::BuiltInRights { .. }
            | Self::ProviderDatabases { .. }
            | Self::PostgresSignInRules
            | Self::AzureEntraGroups
            | Self::SqlServerNoSignInDates
            | Self::PostgresNoSignInDates
            | Self::MysqlNoSignInDates => WarningLevel::NotCovered,
            _ => WarningLevel::Information,
        }
    }

    /// Which kind of access this limit may hide. `None` for limits that hide none, and for those
    /// no run could ever remove.
    pub fn may_hide(&self) -> Option<GapKind> {
        Some(match self {
            Self::NestedGroupsCaveat => GapKind::UnverifiedGroups,
            Self::SystemDatabasesSkipped { .. } => GapKind::SystemDatabases,
            Self::AzureServerLevel => GapKind::AzureServerLevel,
            Self::MariadbRoleAdminOmitted { .. } | Self::OtherRightsUnread { .. } => {
                GapKind::UnlistedRights
            }
            _ => return None,
        })
    }

    pub fn message(&self) -> DisplayMessage {
        let say = match self {
            Self::ServerText { text } => return DisplayMessage::raw(text.as_str()),
            Self::ReadCancelled => say("services.access_review.read_cancelled", "the read was cancelled"),
            Self::ResultTooLarge => say("services.access_review.result_too_large", "the result was too large to read in full"),
            Self::ConnectionEnded => say("services.access_review.connection_ended", "the connection ended before the result was complete"),
            Self::TunnelChanged => say("services.access_review.tunnel_changed", "the saved tunnel of this connection was changed during the collection, so this may be another server; collect again"),
            Self::NoDatabaseRead => say("services.access_review.no_database_read", "No database could be read on this server."),
            Self::DatabaseUnavailable { state } => say("services.access_review.database_unavailable", "The database is not available ({state}).").arg("state", state),
            Self::DatabaseRefusesConnections => say("services.access_review.database_refuses_connections", "The database does not allow connections."),
            Self::NoDatabaseAccess => say("services.access_review.no_database_access", "The collecting account has no access to this database."),
            Self::DatabaseMissing => say("services.access_review.database_missing", "This database does not exist, or the collecting account cannot see it."),
            Self::NoAccountsRead => say("services.access_review.no_accounts_read", "No accounts could be read."),
            Self::ObjectLimit { limit } => say("services.access_review.object_limit", "More than {limit} objects; ownership of the rest was not read.").arg("limit", limit),
            Self::EffectiveLimit { limit } => say("services.access_review.effective_limit", "Effective access was cut at {limit} rows; direct assignments are complete.").arg("limit", limit),
            Self::DatabaseListUnread { error } => say("services.access_review.database_list_unread", "The database list could not be read: {error}").inner("error", error),
            Self::LoginDatesUnread { error } => say("services.access_review.login_dates_unread", "Login dates could not be read: {error}").inner("error", error),
            Self::EndpointPermissionsUnread { error } => say("services.access_review.endpoint_permissions_unread", "Endpoint and availability group permissions could not be read: {error}").inner("error", error),
            Self::RoleAttributesUnread { error } => say("services.access_review.role_attributes_unread", "Role attributes could not be read: {error}").inner("error", error),
            Self::PasswordDatesUnread { error } => say("services.access_review.password_dates_unread", "Password dates could not be read: {error}").inner("error", error),
            Self::SignInDatesUnread { error } => say("services.access_review.sign_in_dates_unread", "Last sign-in dates could not be read: {error}").inner("error", error),
            Self::OtherPermissionsUnread { error } => say("services.access_review.other_permissions_unread", "Permissions on types, certificates, keys and assemblies could not be read: {error}").inner("error", error),
            Self::DatabasePrivilegesUnread { error } => say("services.access_review.database_privileges_unread", "Database-level privileges could not be read: {error}").inner("error", error),
            Self::CatalogUnread { source, error } => say("services.access_review.catalog_unread", "{source} could not be read: {error}").arg("source", source).inner("error", error),
            Self::GrantsPartlyVisible { source, error } => say("services.access_review.grants_partly_visible", "Grants in {source} are only partly visible: {error}").arg("source", source).inner("error", error),
            Self::CatalogUnexpectedShape { source } => say("services.access_review.catalog_unexpected_shape", "{source} does not have the expected columns, so its grants were not read.").arg("source", source),
            Self::PartialRevokesUnread => say("services.access_review.partial_revokes_unread", "partial_revokes is ON, but the restrictions in mysql.user could not be read, so some global rights may be narrower than shown."),
            Self::NoViewDefinition => say("services.access_review.no_view_definition", "The collecting account has no VIEW DEFINITION permission on this database, so it sees only part of the accounts and permissions."),
            Self::NoViewAnyDefinition => say("services.access_review.no_view_any_definition", "The collecting account has no VIEW ANY DEFINITION permission, so it sees only its own login and the fixed server roles."),
            Self::OracleOwnLoginOnly { error } => say("services.access_review.oracle_own_login_only", "The DBA_ views could not be read ({error}), so only what the collecting account itself can see is listed.").inner("error", error),
            Self::OracleSchemaPrivilegesUnread => say("services.access_review.oracle_schema_privileges_unread", "Privileges granted on whole schemas could not be read."),
            Self::AccountsUnconfirmed => say("services.access_review.accounts_unconfirmed", "It is not certain that all accounts were read."),
            Self::MembershipsUnconfirmed => say("services.access_review.memberships_unconfirmed", "It is not certain that all role memberships were read."),
            Self::PermissionsUnconfirmed => say("services.access_review.permissions_unconfirmed", "It is not certain that all permissions were read."),
            Self::DuplicateConnection { connection } => say("services.access_review.duplicate_connection", "{connection} points at a server already in this review, so it was read once.").arg("connection", connection),
            Self::SystemDatabasesSkipped { names } => say("services.access_review.system_databases_skipped", "System databases were left out of scope: {names}.").arg("names", names.join(", ")),
            Self::DefaultPrivileges { count } => say("services.access_review.default_privileges", "Default privilege rules (ALTER DEFAULT PRIVILEGES) that will grant access on objects created later: {count}. They are not listed as access.").arg("count", count),
            Self::AzureServerLevel => say("services.access_review.azure_server_level", "Azure SQL Database does not show server-level logins and roles from inside a database, and the server admin appears as dbo. Review the server admin and Azure role assignments in Azure."),
            Self::AzureEntraGroups => say("services.access_review.azure_entra_groups", "Azure SQL Database cannot list the members of Microsoft Entra groups from T-SQL."),
            Self::SqlServerNoSignInDates => say("services.access_review.sql_server_no_sign_in_dates", "SQL Server keeps no lasting last-sign-in date, so unused logins cannot be identified from this review."),
            Self::PostgresNoSignInDates => say("services.access_review.postgres_no_sign_in_dates", "PostgreSQL records no last-sign-in date."),
            Self::MysqlNoSignInDates => say("services.access_review.mysql_no_sign_in_dates", "MySQL and MariaDB record no last-sign-in date."),
            Self::UnusedImportedGroups { names } => say("services.access_review.unused_imported_groups", "The membership file lists groups that hold no access here; check the spelling, including the domain: {names}.").arg("names", names.join(", ")),
            Self::DatabaseNamedTwice { name } => say("services.access_review.database_named_twice", "{name} names a database that was already named with other upper and lower case letters. It is in this review once.").arg("name", name),
            Self::DatabaseElsewhere { name } => say("services.access_review.database_elsewhere", "{name} is not listed on this server, so it was read only where it is.").arg("name", name),
            Self::EntraGroup => say("services.access_review.entra_group", "This is a Microsoft Entra group. Its members are not visible from the database; import a membership file exported from Entra to list them."),
            Self::NestedGroupNotInFile { name } => say("services.access_review.nested_group_not_in_file", "{name} is nested in this group, but the membership file does not list its members.").arg("name", name),
            Self::MembersWithoutType { count } => say("services.access_review.members_without_type", "Members listed without a type: {count}. They are shown as people, but any of them may be a group whose members are missing here. Fill in the member_type column with user or group.").arg("count", count),
            Self::NestedGroupLimit { limit } => say("services.access_review.nested_group_limit", "More than {limit} nested groups; the rest were not read.").arg("limit", limit),
            Self::GroupReadCancelled => say("services.access_review.group_read_cancelled", "Collection was cancelled before this group was read."),
            Self::GroupNameInvalid { name } => say("services.access_review.group_name_invalid", "{name} is not a name SQL Server can look up.").arg("name", name),
            Self::GroupNoAnswer { name } => say("services.access_review.group_no_answer", "SQL Server returned no members for {name}. That can mean an empty group, a group it cannot read, or an unreachable domain controller.").arg("name", name),
            Self::GroupUnread { name, error } => say("services.access_review.group_unread", "{name} could not be read: {error}").arg("name", name).inner("error", error),
            Self::NestedGroupsCaveat => say("services.access_review.nested_groups_caveat", "SQL Server lists the members it can resolve and may leave out nested domain groups and universal groups. Import a membership file from the directory to be sure."),
            Self::AdditionUnconfirmed { reason } => say("services.access_review.addition_unconfirmed", "The earlier review could not confirm this: {reason}").inner("reason", reason),
            Self::RemovalUnconfirmed { reason } => say("services.access_review.removal_unconfirmed", "Not seen this time, but not confirmed as removed: {reason}").inner("reason", reason),
            Self::PlaceNotReviewed => say("services.access_review.place_not_reviewed", "this place was not part of the review."),
            Self::NotFullyRead => say("services.access_review.not_fully_read", "it was not fully read."),
            Self::NowElevated => say("services.access_review.now_elevated", "The account had no elevated rights on this server before; now it does."),
            Self::NowCritical => say("services.access_review.now_critical", "The account had no elevated rights on this server before; now it holds a critical one."),
            Self::ElevatedToCritical => say("services.access_review.elevated_to_critical", "The strongest right this account held on this server was elevated; now it is critical."),
            Self::RoleNowElevated { entitlement, source } => say("services.access_review.role_now_elevated", "{entitlement} now carries elevated rights ({source}).").arg("entitlement", entitlement).arg("source", source),
            Self::RoleNowCritical { entitlement, source } => say("services.access_review.role_now_critical", "{entitlement} now carries critical rights ({source}).").arg("entitlement", entitlement).arg("source", source),
            Self::RightNowElevated { entitlement } => say("services.access_review.right_now_elevated", "{entitlement} now counts as elevated.").arg("entitlement", entitlement),
            Self::RightNowCritical { entitlement } => say("services.access_review.right_now_critical", "{entitlement} now counts as critical.").arg("entitlement", entitlement),
            Self::CanNowGrant => say("services.access_review.can_now_grant", "Can now pass this right on to others."),
            Self::WasDisabled => say("services.access_review.was_disabled", "Was disabled, now can sign in."),
            Self::WasExpired => say("services.access_review.was_expired", "Was expired, now can sign in."),
            Self::CouldNotConnect => say("services.access_review.could_not_connect", "Could not connect before, now can sign in."),
            Self::DatabaseGone => say("services.access_review.database_gone", "The database is no longer listed on the server."),
            Self::ExceptionRemoved => say("services.access_review.exception_removed", "A column that was closed to this account may be within reach again."),
            Self::AccessReduced => say("services.access_review.access_reduced", "This takes access away."),
            Self::RestrictionLeft => say("services.access_review.restriction_left", "This role or group also held access back, so more may be open now."),
            Self::OtherMatchApplies => say("services.access_review.other_match_applies", "The server uses only the best match. Another grant or account that also matches may apply now and give more."),
            Self::EarlierRestrictionsUnknown { place } => say("services.access_review.earlier_restrictions_unknown", "The earlier review did not fully read {place}. A DENY or another limit may have been there and be gone now, without showing up as a change.").arg("place", place),
            Self::RemovedMeansGrant => say("services.access_review.removed_means_grant", "\"Removed\" means that this row is gone. The account may still have access another way."),
            Self::AccessStays { ways } => say("services.access_review.access_stays", "This grant is gone, but the account still has the same access, or part of it, another way: {ways}.").arg("ways", ways.join(", ")),
            Self::AnotherWayIn { ways } => say("services.access_review.another_way_in", "This account is gone, but the same person may come in as {ways} now.").arg("ways", ways.join(", ")),
            Self::RowPoliciesMayOpen { policies } => say("services.access_review.row_policies_may_open", "Row security policies can check roles and rights, so more rows may be visible now: {policies}.").arg("policies", policies.join(", ")),
            Self::RowPoliciesUnread { places } => say("services.access_review.row_policies_unread", "Row security policies can check roles and rights, and those of {places} were not read. More rows may be visible now.").arg("places", places.join(", ")),
            Self::SignInRulesUnread => say("services.access_review.sign_in_rules_unread", "Sign-in rules in pg_hba.conf were not read. Another rule may apply now, which may let the account in or ask for less."),
            Self::NoChangesInWhatWasRead => say("services.access_review.no_changes_in_what_was_read", "No changes in what was read."),
            Self::OnlyRowPolicies => say("services.access_review.only_row_policies", "No access was added or removed in the rows compared. See the note about row security policies."),
            Self::RowPoliciesChanged { places } => say("services.access_review.row_policies_changed", "Row security policies are not the same as before, too many to compare, or were not read, in {places}. Someone may see more rows now.").arg("places", places.join(", ")),
            Self::FixedRoleGone { role } => say("services.access_review.fixed_role_gone", "SQLly does not know everything the role {role} gives, so it cannot tell what this changed.").arg("role", role),
            Self::SignInRulesMayOpen { names } => say("services.access_review.sign_in_rules_may_open", "Sign-in rules in pg_hba.conf name {names}. Another rule applies now, which may let the account in or ask for less.").arg("names", names.join(", ")),
            Self::MayBeTakenOver { accounts } => say("services.access_review.may_be_taken_over", "These accounts may be able to change this one now, such as its password: {accounts}.").arg("accounts", accounts.join(", ")),
            Self::RoleNowApplies => say("services.access_review.role_now_applies", "The role did not apply by itself before, now it does."),
            Self::RoleCanBeSwitchedOn => say("services.access_review.role_can_be_switched_on", "Could not switch to this role before, now can."),
            Self::LoginChanged { before, now } => say("services.access_review.login_changed", "Belonged to {before} before, now to {now}, who gets this access.").arg("before", before).arg("now", now),
            Self::CreatedAgain { before, now } => say("services.access_review.created_again", "Created on {before} in the earlier review and on {now} in this one, so it may be a different account with the same name.").arg("before", before).arg("now", now),
            Self::KindChanged { before, now } => say("services.access_review.kind_changed", "Was of the type {before}, now {now}. Others may have this access.").arg("before", before).arg("now", now),
            Self::AlsoGrantedBy { grantors } => say("services.access_review.also_granted_by", "Now also granted by {grantors}. That grant may include a column that was left out before.").arg("grantors", grantors.join(", ")),
            Self::AlsoIncludes { rights } => say("services.access_review.also_includes", "Now also includes {rights}.").arg("rights", rights.join(", ")),
            Self::NowForEveryone => say("services.access_review.now_for_everyone", "Now applies to everyone."),
            Self::OlderFormat { name } => say("services.access_review.older_format", "The review {name} is in an older format. It does not record columns taken out of a SQL Server right or when a role applies, so changes to those may be missing. Collect a new review to compare them.").arg("name", name),
            Self::DenyRemoved => say("services.access_review.deny_removed", "A DENY was removed, so access it blocked may now work."),
            Self::MemberThrough { path } => say("services.access_review.member_through", "Through {path}.").arg("path", path.join(" > ")),
            Self::EarlierGroupUnread => say("services.access_review.earlier_group_unread", "The earlier review could not fully read this group."),
            Self::CurrentGroupUnread => say("services.access_review.current_group_unread", "This group could not be fully read this time."),
            Self::ServerAdded { server } => say("services.access_review.server_added", "{server} was not in the earlier review.").arg("server", server),
            Self::ServerMissing { server } => say("services.access_review.server_missing", "{server} was in the earlier review and is missing from this one.").arg("server", server),
            Self::ElsewhereUnread { place } => say("services.access_review.elsewhere_unread", "{place} was not read in full, and the access may be there now.").arg("place", place),
            Self::ServerAnswersDifferently { server, now, before } => say("services.access_review.server_answers_differently", "{server} now answers as {now}; in the earlier review it was {before}. This may be a different server, but also a failover or a recreated container. The comparison is not confirmed.").arg("server", server).arg("now", now).arg("before", before),
            Self::ServerChangeAccepted { server, now, before, name, time, because } => say("services.access_review.server_change_accepted", "Another server accepted for this review by {name}, {time}: {server} answered as {now}, before that as {before}. Reason: {because}").arg("name", name).arg("time", time).arg("server", server).arg("now", now).arg("before", before).arg("because", because),
            Self::CollectorChanged { server, now, before } => say("services.access_review.collector_changed", "{server} was read as {now}; the earlier review used {before}. The two accounts may see different things.").arg("server", server).arg("now", now).arg("before", before),
            Self::GroupNowFromFile { group } => say("services.access_review.group_now_from_file", "Members of {group} came from an imported file this time and from the server last time.").arg("group", group),
            Self::GroupNowFromServer { group } => say("services.access_review.group_now_from_server", "Members of {group} came from the server this time and from an imported file last time.").arg("group", group),
            Self::EarlierIsLater => say("services.access_review.earlier_is_later", "The earlier review was collected after this one; check that they are the right way round."),
            Self::DatabaseListPartial => say("services.access_review.database_list_partial", "The server shows this account only some of its databases, so others may be missing from this review."),
            Self::DatabaseOwnerUnknown => say("services.access_review.database_owner_unknown", "The owner of this database could not be read."),
            Self::DatabaseFilterIgnored => say("services.access_review.database_filter_ignored", "MySQL, MariaDB and Oracle keep accounts for the whole server, so the choice of databases was not applied here."),
            Self::GroupMemberUnnamed { name } => say("services.access_review.group_member_unnamed", "SQL Server returned a member of {name} without a name.").arg("name", name),
            Self::CurrentIncomplete => say("services.access_review.current_incomplete", "This review is incomplete, so some differences may be missing."),
            Self::EarlierIncomplete => say("services.access_review.earlier_incomplete", "The earlier review is incomplete, so some differences may be missing."),
            Self::OraclePdbsUnread { names } => say("services.access_review.oracle_pdbs_unread", "This connection reads only the root container. These pluggable databases were not read: {names}. Add a connection for each one.").arg("names", names.join(", ")),
            Self::OraclePdbsUnknown => say("services.access_review.oracle_pdbs_unknown", "This connection reads only the root container, and the collecting account cannot see which pluggable databases there are, so some may be missing from this review."),
            Self::OracleOnePdb { name } => say("services.access_review.oracle_one_pdb", "Only the pluggable database {name} was read. Others in the same container database need their own connections.").arg("name", name),
            Self::AmbiguousName { name } => say("services.access_review.ambiguous_name", "The account name {name} reads like the id of another account, so rows for the two may be mixed up.").arg("name", name),
            Self::CurrentGroupUnverified => say("services.access_review.current_group_unverified", "SQL Server may have left this member out of its list; check the directory."),
            Self::MariadbRoleAdminOmitted { count } => say("services.access_review.mariadb_role_admin_omitted", "MariaDB does not show administrative rights added in 10.5 or later, such as READ_ONLY ADMIN, for roles, and this server has roles ({count}). For accounts they are listed.").arg("count", count),
            Self::PossiblySameServer { connection, other } => say("services.access_review.possibly_same_server", "{connection} and {other} may reach the same server. Nothing proves it, so both were read, and the same access may be listed twice.").arg("connection", connection).arg("other", other),
            Self::OtherRightsUnread { error } => say("services.access_review.other_rights_unread", "Rights on built-in objects and other less common rights, such as proxy accounts, could not be read: {error}").inner("error", error),
            Self::WayOutGroups => say("services.access_review.way_out_groups", "Collect again with a membership file exported from the directory."),
            Self::WayOutUnreadGroups => say("services.access_review.way_out_unread_groups", "Look the members up in the directory or on the server's operating system, and collect again with them in a group members file."),
            Self::UnreadGroup { group } => say("services.access_review.unread_group", "Who is in {group} is not known, so anyone could be.").arg("group", group),
            Self::UnreadGroupPartly { group } => say("services.access_review.unread_group_partly", "Only some members of {group} could be read, so others could be in it as well.").arg("group", group),
            Self::UnreadGroupFullControl { server } => say("services.access_review.unread_group_full_control", "Its members would have full control of {server}.").arg("server", server),
            Self::UnreadGroupShutOut { group } => say("services.access_review.unread_group_shut_out", "{group} is disabled or denied login, so its members do not get in through it for now.").arg("group", group),
            Self::GroupNotCompared { group, server } => say("services.access_review.group_not_compared", "At least one of the two reviews could not fully read {group} on {server}, so who joined or left it is not known.").arg("group", group).arg("server", server),
            Self::WayOutSystemDatabases => say("services.access_review.way_out_system_databases", "Collect again with system databases included."),
            Self::WayOutAzure => say("services.access_review.way_out_azure", "Check the server admin, server logins and role assignments in Azure."),
            Self::WayOutRights => say("services.access_review.way_out_rights", "Check these rights on the server with an account that can read them."),
            Self::WayOutOtherServer => say("services.access_review.way_out_other_server", "Check that this server stands in for the earlier one, for example as the other node after a failover. If not, compare with a review of this server."),
            Self::BuiltInRights { count } => say("services.access_review.built_in_rights", "Rights that come with the server ({count}), such as those of PUBLIC on system objects, are kept in a separate list and not reviewed one by one. The server does not say whether someone added one of them before this review; one added later shows up as a change in the next comparison.").arg("count", count),
            Self::OracleOsGroups => say("services.access_review.oracle_os_groups", "Members of the operating system groups OSDBA and OSOPER can sign in as administrators, and no query shows who they are. Check these groups on the database host."),
            Self::SqlServerOwners => say("services.access_review.sql_server_owners", "Owners are listed for databases, schemas, tables, views, sequences, procedures and functions. Whoever owns something else, such as a role, certificate, assembly, synonym or endpoint, controls it too and is not listed as its owner."),
            Self::PostgresOwners => say("services.access_review.postgres_owners", "Owners are listed for databases, schemas, tables, views, sequences, procedures and functions. Whoever owns something else, such as a type, an aggregate, a tablespace, a foreign server or an extension with its functions, controls it too and is not listed as its owner."),
            Self::OracleOwners => say("services.access_review.oracle_owners", "Every Oracle user owns the schema with its own name; no extra row says so. Not listed either: rights that Oracle’s own accounts and roles have on Oracle’s own objects, and rights PUBLIC has on single columns of those objects."),
            Self::PostgresSignInRules => say("services.access_review.postgres_sign_in_rules", "Access also depends on pg_hba.conf or the cloud provider’s sign-in rules, which a database query does not show in full. Check them on the server or with the provider."),
            Self::ProviderDatabases { names } => say("services.access_review.provider_databases", "The cloud provider keeps these databases for itself and lets no customer account in, so they were not read: {names}.").arg("names", names.join(", ")),
            Self::BuiltInChanged => say("services.access_review.built_in_changed", "A right of a role or account that comes with the server; it is not among the access to decide on."),
        };
        say.build()
    }
}

impl std::fmt::Display for Notice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message().fallback())
    }
}

impl From<&CompletenessGap> for Notice {
    fn from(gap: &CompletenessGap) -> Self {
        match gap {
            CompletenessGap::NoViewDefinition => Self::NoViewDefinition,
            CompletenessGap::NoViewAnyDefinition => Self::NoViewAnyDefinition,
            CompletenessGap::Unread { source, error } => Self::CatalogUnread {
                source: source.clone(),
                error: Self::cause(error),
            },
            CompletenessGap::PartlyVisible { source, error } => Self::GrantsPartlyVisible {
                source: source.clone(),
                error: Self::cause(error),
            },
            CompletenessGap::UnexpectedShape { source } => Self::CatalogUnexpectedShape {
                source: source.clone(),
            },
            CompletenessGap::PartialRevokesUnread => Self::PartialRevokesUnread,
            CompletenessGap::OwnLoginOnly { error } => Self::OracleOwnLoginOnly {
                error: Self::cause(error),
            },
            CompletenessGap::SchemaPrivilegesUnread => Self::OracleSchemaPrivilegesUnread,
            CompletenessGap::ObjectLimit { limit } => Self::ObjectLimit { limit: *limit },
        }
    }
}

/// Several notices as one line of English.
pub fn english(notices: &[Notice]) -> String {
    let lines: Vec<String> = notices.iter().map(Notice::to_string).collect();
    lines.join(" ")
}

/// A catalog message under construction: the English text is the template with its arguments
/// filled in.
struct Say {
    key: &'static str,
    template: &'static str,
    arguments: Vec<(&'static str, DisplayMessage)>,
}

fn say(key: &'static str, template: &'static str) -> Say {
    Say {
        key,
        template,
        arguments: Vec::new(),
    }
}

impl Say {
    fn arg(mut self, name: &'static str, value: impl ToString) -> Self {
        self.arguments
            .push((name, DisplayMessage::raw(value.to_string())));
        self
    }

    fn inner(mut self, name: &'static str, notice: &Notice) -> Self {
        self.arguments.push((name, notice.message()));
        self
    }

    fn build(self) -> DisplayMessage {
        let mut english = String::new();
        let mut rest = self.template;
        // One pass, so braces inside an argument are left alone.
        while let Some((before, after)) = rest.split_once('{') {
            let (name, after) = after.split_once('}').unwrap_or((after, ""));
            english.push_str(before);
            if let Some((_, value)) = self.arguments.iter().find(|(n, _)| *n == name) {
                english.push_str(value.fallback());
            }
            rest = after;
        }
        english.push_str(rest);
        self.arguments.into_iter().fold(
            DisplayMessage::new(self.key, english),
            |message, (name, value)| message.with_message_arg(name, value),
        )
    }
}
