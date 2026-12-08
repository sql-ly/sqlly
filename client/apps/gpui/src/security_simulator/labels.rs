//! Localized names for the simulator's service enums and the mapping from
//! service errors to catalog messages. The service crate keeps stable codes
//! (`Outcome::code`, `ProbeError`'s English `Display`) for reports, logs and
//! the CLI; everything shown in the workbench goes through these helpers.

use sqlly_core::DisplayMessage;
use sqlly_services::security_simulator::{
    CapabilityId, CapabilityStatus, DataOutcome, DiffTransition, Effect, EvidenceCategory,
    FindingSeverity, Outcome, PrincipalKind, ProbeError, ResourceKind, SimText, VerificationLevel,
};

use super::model::SimBadgeKind;
use crate::localization;

/// Service-generated simulator text in the active language: catalog messages are rendered from
/// their key and arguments, anything else (engine errors, identifiers) shows as is.
pub fn sim_text(text: &SimText) -> String {
    localization::stored_message_or(text.message(), text.as_str().to_string())
}

pub fn outcome_label(outcome: Outcome) -> String {
    let key = match outcome {
        Outcome::Allowed => "security_simulator.outcome.allowed",
        Outcome::Denied => "security_simulator.outcome.denied",
        Outcome::Conditional => "security_simulator.outcome.conditional",
        Outcome::Unknown => "security_simulator.outcome.unknown",
        Outcome::NotApplicable => "security_simulator.outcome.not_applicable",
        Outcome::Error => "security_simulator.outcome.error",
    };
    localization::text(key)
}

pub fn data_outcome_label(outcome: DataOutcome) -> String {
    let key = match outcome {
        DataOutcome::FullRows => "security_simulator.data_outcome.full_rows",
        DataOutcome::FilteredRows => "security_simulator.data_outcome.filtered_rows",
        DataOutcome::NoRows => "security_simulator.data_outcome.no_rows",
        DataOutcome::Masked => "security_simulator.data_outcome.masked",
        DataOutcome::Encrypted => "security_simulator.data_outcome.encrypted",
        DataOutcome::Redacted => "security_simulator.data_outcome.redacted",
        DataOutcome::Unknown => "security_simulator.data_outcome.unknown",
        DataOutcome::NotApplicable => "security_simulator.data_outcome.not_applicable",
    };
    localization::text(key)
}

/// Column access reuses the row outcomes, but "all rows" / "no rows" read
/// wrong for columns.
pub fn column_outcome_label(outcome: DataOutcome) -> String {
    match outcome {
        DataOutcome::FullRows => localization::text("security_simulator.data_outcome.all_columns"),
        DataOutcome::NoRows => localization::text("security_simulator.data_outcome.no_columns"),
        other => data_outcome_label(other),
    }
}

pub fn verification_label(level: VerificationLevel) -> String {
    let key = match level {
        VerificationLevel::StaticInferred => "security_simulator.verification.static_inferred",
        VerificationLevel::NativePermissionFunction => {
            "security_simulator.verification.native_permission_function"
        }
        VerificationLevel::ObservedBoundedRead => {
            "security_simulator.verification.observed_bounded_read"
        }
        VerificationLevel::ObservedSandboxWrite => {
            "security_simulator.verification.observed_sandbox_write"
        }
        VerificationLevel::Unavailable => "security_simulator.verification.unavailable",
    };
    localization::text(key)
}

pub fn diff_transition_label(transition: DiffTransition) -> String {
    let key = match transition {
        DiffTransition::NewlyAllowed => "security_simulator.diff.newly_allowed",
        DiffTransition::NewlyDenied => "security_simulator.diff.newly_denied",
        DiffTransition::NewlyConditional => "security_simulator.diff.newly_conditional",
        DiffTransition::NewlyUnknown => "security_simulator.diff.newly_unknown",
        DiffTransition::DataRestrictionChanged => {
            "security_simulator.diff.data_restriction_changed"
        }
        DiffTransition::DelegationChanged => "security_simulator.diff.delegation_changed",
        DiffTransition::ScopeHidden => "security_simulator.diff.scope_hidden",
        DiffTransition::Unchanged => "security_simulator.diff.unchanged",
    };
    localization::text(key)
}

pub fn severity_label(severity: FindingSeverity) -> String {
    let key = match severity {
        FindingSeverity::High => "security_simulator.severity.high",
        FindingSeverity::Medium => "security_simulator.severity.medium",
        FindingSeverity::Low => "security_simulator.severity.low",
        FindingSeverity::Advisory => "security_simulator.severity.advisory",
    };
    localization::text(key)
}

pub fn capability_status_label(status: CapabilityStatus) -> String {
    let key = match status {
        CapabilityStatus::Supported => "security_simulator.capability_status.supported",
        CapabilityStatus::Partial => "security_simulator.capability_status.partial",
        CapabilityStatus::Unsupported => "security_simulator.capability_status.unsupported",
        CapabilityStatus::Unavailable => "security_simulator.capability_status.unavailable",
        CapabilityStatus::Unknown => "security_simulator.capability_status.unknown",
    };
    localization::text(key)
}

pub fn capability_label(capability: CapabilityId) -> String {
    let key = match capability {
        CapabilityId::PrincipalInventory => "security_simulator.capability.principal_inventory",
        CapabilityId::RoleGraph => "security_simulator.capability.role_graph",
        CapabilityId::ExplicitDenial => "security_simulator.capability.explicit_denial",
        CapabilityId::ColumnGrants => "security_simulator.capability.column_grants",
        CapabilityId::RoleActivation => "security_simulator.capability.role_activation",
        CapabilityId::RowPolicyDiscovery => "security_simulator.capability.row_policy_discovery",
        CapabilityId::RowEvaluation => "security_simulator.capability.row_evaluation",
        CapabilityId::WritePredicateEvaluation => {
            "security_simulator.capability.write_predicate_evaluation"
        }
        CapabilityId::Masks => "security_simulator.capability.masks",
        CapabilityId::NativePermissionCheck => {
            "security_simulator.capability.native_permission_check"
        }
        CapabilityId::Impersonation => "security_simulator.capability.impersonation",
        CapabilityId::DelegatedExecution => "security_simulator.capability.delegated_execution",
        CapabilityId::FutureGrants => "security_simulator.capability.future_grants",
        CapabilityId::ExternalIam => "security_simulator.capability.external_iam",
        CapabilityId::EffectiveAccessExplanation => {
            "security_simulator.capability.effective_access_explanation"
        }
        CapabilityId::WhatIfSimulation => "security_simulator.capability.what_if_simulation",
        CapabilityId::PolicyDiff => "security_simulator.capability.policy_diff",
        CapabilityId::Audit => "security_simulator.capability.audit",
    };
    localization::text(key)
}

pub fn evidence_category_label(category: EvidenceCategory) -> String {
    let key = match category {
        EvidenceCategory::Principals => "security_simulator.evidence_category.principals",
        EvidenceCategory::RoleMemberships => {
            "security_simulator.evidence_category.role_memberships"
        }
        EvidenceCategory::ServerPermissions => {
            "security_simulator.evidence_category.server_permissions"
        }
        EvidenceCategory::ObjectPermissions => {
            "security_simulator.evidence_category.object_permissions"
        }
        EvidenceCategory::ColumnPermissions => {
            "security_simulator.evidence_category.column_permissions"
        }
        EvidenceCategory::Ownership => "security_simulator.evidence_category.ownership",
        EvidenceCategory::RowPolicies => "security_simulator.evidence_category.row_policies",
        EvidenceCategory::ColumnMasks => "security_simulator.evidence_category.column_masks",
        EvidenceCategory::EncryptionMetadata => {
            "security_simulator.evidence_category.encryption_metadata"
        }
        EvidenceCategory::RoutinesAndViews => {
            "security_simulator.evidence_category.routines_and_views"
        }
        EvidenceCategory::ExternalIam => "security_simulator.evidence_category.external_iam",
        EvidenceCategory::SessionContext => "security_simulator.evidence_category.session_context",
    };
    localization::text(key)
}

pub fn principal_kind_label(kind: PrincipalKind) -> String {
    let key = match kind {
        PrincipalKind::Login => "security_simulator.principal_kind.login",
        PrincipalKind::DatabaseUser => "security_simulator.principal_kind.database_user",
        PrincipalKind::Role => "security_simulator.principal_kind.role",
        PrincipalKind::Group => "security_simulator.principal_kind.group",
        PrincipalKind::ServiceAccount => "security_simulator.principal_kind.service_account",
        PrincipalKind::ManagedIdentity => "security_simulator.principal_kind.managed_identity",
        PrincipalKind::ExternalIdentity => "security_simulator.principal_kind.external_identity",
        PrincipalKind::ApplicationRole => "security_simulator.principal_kind.application_role",
        PrincipalKind::PublicPseudoRole => "security_simulator.principal_kind.public_pseudo_role",
        PrincipalKind::RedisAclUser => "security_simulator.principal_kind.redis_acl_user",
        PrincipalKind::SystemPrincipal => "security_simulator.principal_kind.system_principal",
    };
    localization::text(key)
}

pub fn resource_kind_label(kind: ResourceKind) -> String {
    let key = match kind {
        ResourceKind::Server => "security_simulator.resource_kind.server",
        ResourceKind::Cluster => "security_simulator.resource_kind.cluster",
        ResourceKind::Catalog => "security_simulator.resource_kind.catalog",
        ResourceKind::Database => "security_simulator.resource_kind.database",
        ResourceKind::Schema => "security_simulator.resource_kind.schema",
        ResourceKind::Table => "security_simulator.resource_kind.table",
        ResourceKind::View => "security_simulator.resource_kind.view",
        ResourceKind::MaterializedView => "security_simulator.resource_kind.materialized_view",
        ResourceKind::Column => "security_simulator.resource_kind.column",
        ResourceKind::Procedure => "security_simulator.resource_kind.procedure",
        ResourceKind::Function => "security_simulator.resource_kind.function",
        ResourceKind::Sequence => "security_simulator.resource_kind.sequence",
        ResourceKind::Type => "security_simulator.resource_kind.type_object",
        ResourceKind::ForeignDataWrapper => "security_simulator.resource_kind.foreign_data_wrapper",
        ResourceKind::ForeignServer => "security_simulator.resource_kind.foreign_server",
        ResourceKind::LinkedServer => "security_simulator.resource_kind.linked_server",
        ResourceKind::Synonym => "security_simulator.resource_kind.synonym",
        ResourceKind::RedisKey => "security_simulator.resource_kind.redis_key",
        ResourceKind::RedisChannel => "security_simulator.resource_kind.redis_channel",
        ResourceKind::RedisCommand => "security_simulator.resource_kind.redis_command",
        ResourceKind::FileDatabase => "security_simulator.resource_kind.file_database",
        ResourceKind::ExternalLocation => "security_simulator.resource_kind.external_location",
    };
    localization::text(key)
}

pub fn effect_label(effect: Effect) -> String {
    let key = match effect {
        Effect::Allow => "security_simulator.effect.allow",
        Effect::Deny => "security_simulator.effect.deny",
        Effect::Revoke => "security_simulator.effect.revoke",
    };
    localization::text(key)
}

pub fn badge_label(kind: SimBadgeKind) -> String {
    let key = match kind {
        SimBadgeKind::Partial => "security_simulator.badge.partial",
        SimBadgeKind::Stale => "security_simulator.badge.stale",
        SimBadgeKind::Info => "security_simulator.badge.info",
        SimBadgeKind::Warn => "security_simulator.badge.warning",
        SimBadgeKind::Cycle => "security_simulator.badge.cycle",
        SimBadgeKind::Iam => "security_simulator.badge.external_iam",
        SimBadgeKind::BypassWarn => "security_simulator.badge.bypass",
        SimBadgeKind::DynamicSql => "security_simulator.badge.dynamic_sql",
        SimBadgeKind::Limitation => "security_simulator.badge.limitation",
        SimBadgeKind::Demo => "security_simulator.badge.demo",
    };
    localization::text(key)
}

/// Catalog message for a live-probe refusal or failure. The service's reason
/// text is technical detail (engine names, SQL fragments) and stays as is.
pub fn probe_error_message(error: &ProbeError) -> DisplayMessage {
    match error {
        ProbeError::Unsupported { reason } => localization::deferred(
            "security_simulator.probe_errors.unsupported",
            &[("reason", reason.as_str())],
        ),
        ProbeError::InvalidIdentifier { reason } => localization::deferred(
            "security_simulator.probe_errors.invalid_identifier",
            &[("reason", reason.as_str())],
        ),
        ProbeError::UnsafeRoutineOrSideEffect { detail } => localization::deferred(
            "security_simulator.probe_errors.unsafe_routine",
            &[("detail", detail.as_str())],
        ),
        ProbeError::ProductionWriteBlocked { reason } => localization::deferred(
            "security_simulator.probe_errors.production_write_blocked",
            &[("reason", reason.as_str())],
        ),
        ProbeError::ApprovalRequired { reason } => localization::deferred(
            "security_simulator.probe_errors.approval_required",
            &[("reason", reason.as_str())],
        ),
        ProbeError::BridgePolicyDenied { reason } => localization::deferred(
            "security_simulator.probe_errors.bridge_policy_denied",
            &[("reason", reason.as_str())],
        ),
        ProbeError::ExecutionFailed { detail } => localization::deferred(
            "security_simulator.probe_errors.execution_failed",
            &[("detail", detail.as_str())],
        ),
        ProbeError::Cancelled => {
            localization::deferred_text("security_simulator.probe_errors.cancelled")
        }
        ProbeError::TimedOut { timeout_ms } => localization::deferred(
            "security_simulator.probe_errors.timed_out",
            &[("timeout_ms", timeout_ms.to_string())],
        ),
    }
}

/// Catalog message for a snapshot store failure. Built on the background
/// thread that ran the store call, so it uses deferred messages.
#[cfg(not(target_arch = "wasm32"))]
pub fn store_error_message(
    error: &sqlly_services::security_simulator::store::SnapshotStoreError,
) -> DisplayMessage {
    use sqlly_services::security_simulator::store::SnapshotStoreError as E;
    match error {
        E::NoDataDirectory => {
            localization::deferred_text("security_simulator.store_errors.no_data_directory")
        }
        E::CreateDirectory { detail } => localization::deferred(
            "security_simulator.store_errors.create_directory",
            &[("detail", detail.as_str())],
        ),
        E::KeyringUnavailable { detail } => localization::deferred(
            "security_simulator.store_errors.keyring_unavailable",
            &[("detail", detail.as_str())],
        ),
        E::KeyringRead { detail } => localization::deferred(
            "security_simulator.store_errors.keyring_read",
            &[("detail", detail.as_str())],
        ),
        E::KeyringWrite { detail } => localization::deferred(
            "security_simulator.store_errors.keyring_write",
            &[("detail", detail.as_str())],
        ),
        E::KeyCorrupted => {
            localization::deferred_text("security_simulator.store_errors.key_corrupted")
        }
        E::Serialize { detail } => localization::deferred(
            "security_simulator.store_errors.serialize",
            &[("detail", detail.as_str())],
        ),
        E::Encrypt => localization::deferred_text("security_simulator.store_errors.encrypt"),
        E::Write { detail } => localization::deferred(
            "security_simulator.store_errors.write",
            &[("detail", detail.as_str())],
        ),
        E::Read {
            snapshot_id,
            detail,
        } => localization::deferred(
            "security_simulator.store_errors.read",
            &[
                ("snapshot_id", snapshot_id.as_str()),
                ("detail", detail.as_str()),
            ],
        ),
        E::Truncated => localization::deferred_text("security_simulator.store_errors.truncated"),
        E::BadMagic => localization::deferred_text("security_simulator.store_errors.bad_magic"),
        E::UnsupportedVersion { version } => localization::deferred(
            "security_simulator.store_errors.unsupported_version",
            &[("version", version.to_string())],
        ),
        E::Decrypt => localization::deferred_text("security_simulator.store_errors.decrypt"),
        E::InvalidSnapshot { detail } => localization::deferred(
            "security_simulator.store_errors.invalid_snapshot",
            &[("detail", detail.as_str())],
        ),
        E::List { detail } => localization::deferred(
            "security_simulator.store_errors.list",
            &[("detail", detail.as_str())],
        ),
    }
}
