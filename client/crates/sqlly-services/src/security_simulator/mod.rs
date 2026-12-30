/// Keyed simulator text:
/// `sim_text!("services.security_simulator.area.message", "English {name}", name = value)`.
/// The English template is also the catalog's `en` value, so placeholders are named and values
/// only enter through them. Keys are written out in full so the translation coverage test sees
/// them.
macro_rules! sim_text {
    ($key:literal, $template:literal $(, $name:ident = $value:expr)* $(,)?) => {
        $crate::security_simulator::core::SimText::keyed(
            $key,
            $template,
            vec![$((stringify!($name), ::std::string::ToString::to_string(&$value))),*],
        )
    };
}

pub mod adapters;
pub mod core;
pub mod fixtures;
pub mod policy;
pub mod probes;
pub mod query_inspector;
pub mod report;
pub mod scenarios;
pub mod store;

pub use adapters::{
    CancelToken, ChangeScript, DiscoveryScope, ProbeError, ProbeKind, ProbePlan, SecurityAdapter,
    UnsupportedChange, adapter_for,
};
pub use core::{
    AccessRequest, ActionCategory, CapabilityEntry, CapabilityId, CapabilitySet, CapabilityStatus,
    CatalogProvenance, CompletenessGap, DataOutcome, Decision, DecisionCache, Effect,
    EngineSecurityConfig, EngineVersion, Evidence, EvidenceCategory, EvidenceCompleteness,
    ExecutionSecurityMode, Grant, GrantPath, IdentityMapping, IdentityMappingKind, MaskKind,
    MaskingRule, Membership, MembershipClosure, MembershipOptions, NativeAction, NativeId, Outcome,
    PolicyCommand, PolicyModality, PolicyRule, PrerequisiteStatus, Principal, PrincipalAttributes,
    PrincipalKind, RejectedPath, Resource, ResourceAttributes, ResourceKind, ScopeId,
    SecuritySnapshot, SessionContext, SimText, SqlServerPredicateKind, VerificationLevel,
};
pub use fixtures::{
    demo_postgres_snapshot, demo_redis_snapshot, demo_snapshot_for, demo_sqlserver_snapshot,
};
pub use policy::{
    EvalEnvironment, PolicyLabResult, PolicyLabScenario, PredicateEval, PredicateValue,
    build_standard_tenant_scenarios, evaluate_predicate_static, export_results_csv,
    import_scenarios_csv, import_scenarios_json, run_policy_lab_scenario,
};
pub use probes::{
    BridgeProbePolicy, PROBE_LANE_PREFIX, ProbeApproval, ProbeAuditRecord, ProbeExecutionResult,
    execute_authorized_probe, validate_probe_safety,
};
pub use query_inspector::{
    ExecutionContextTransition, QueryAuthorizationReport, RequiredPrivilege,
    inspect_query_authorization,
};
pub use report::{
    ExportOptions, ExportedSecurityReport, JsonExportDetail, REDACTED_MARKER, ReportFormat,
    export_security_review, export_security_review_with_detail, redact_sensitive_text,
};
pub use scenarios::{
    ComparisonReport, DecisionDiffEntry, DiffTransition, FindingConfidence, FindingSeverity,
    FindingSuppression, HypotheticalChange, RiskFinding, apply_hypothetical_overlay,
    compare_principals, compare_snapshots, evaluate_risk_findings,
};
#[cfg(all(test, not(target_arch = "wasm32")))]
pub(crate) use store::load_or_create_once;
#[cfg(not(target_arch = "wasm32"))]
pub use store::{
    EncryptedSnapshotStore, KeyringSnapshotKey, MemorySnapshotKey, SnapshotKeyProvider,
    SnapshotMasterKey, snapshot_key_lock, snapshots_folder,
};
pub use store::{
    SignedSnapshotManifest, SnapshotStoreError, is_snapshot_stale,
    preserve_known_facts_on_partial_failure, sign_snapshot_manifest, verify_snapshot_manifest,
};
#[cfg(not(target_arch = "wasm32"))]
pub(crate) use store::{lock_file, open_sealed, seal_to_file};
