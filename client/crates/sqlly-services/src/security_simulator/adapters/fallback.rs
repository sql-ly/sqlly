use async_trait::async_trait;
use sqlly_core::{ConnectionProfile, DatabaseType};
use uuid::Uuid;

use crate::query::QueryExecutor;

use super::{
    CancelToken, ChangeScript, DiscoveryScope, ProbeError, ProbeKind, ProbePlan, SecurityAdapter,
    UnsupportedChange,
};
use crate::security_simulator::core::{
    AccessRequest, CapabilityId, CapabilitySet, CapabilityStatus, Decision, EngineVersion,
    Evidence, EvidenceCategory, EvidenceCompleteness, NativeAction, SecuritySnapshot, SimText,
    VerificationLevel,
};
use crate::security_simulator::scenarios::HypotheticalChange;

/// Safe fallback adapter for engines whose wire protocol must not be conflated with identical authorization semantics.
pub struct FallbackSecurityAdapter {
    database_type: DatabaseType,
}

impl FallbackSecurityAdapter {
    pub fn new(database_type: DatabaseType) -> Self {
        Self { database_type }
    }
}

#[async_trait]
impl SecurityAdapter for FallbackSecurityAdapter {
    fn database_type(&self) -> DatabaseType {
        self.database_type
    }

    fn adapter_name(&self) -> &'static str {
        "fallback-unknown-semantics"
    }

    fn capabilities(&self, version: &EngineVersion) -> CapabilitySet {
        let mut caps = CapabilitySet::new(self.database_type, self.adapter_name());
        let warning: SimText = if version.raw.is_empty() {
            sim_text!(
                "services.security_simulator.fallback.capability_warning.engine_semantics_unverified_version",
                "{engine} (unverified version) uses engine-specific authorization semantics not inferred from wire protocol alone; unsupported decision rules return UNKNOWN.",
                engine = format!("{:?}", self.database_type)
            )
        } else {
            sim_text!(
                "services.security_simulator.fallback.capability_warning.engine_semantics_not_inferred",
                "{engine} ({version}) uses engine-specific authorization semantics not inferred from wire protocol alone; unsupported decision rules return UNKNOWN.",
                engine = format!("{:?}", self.database_type),
                version = version.raw
            )
        };
        caps.warnings.push(warning.clone());
        for cap in CapabilityId::ALL {
            caps.set(
                cap,
                CapabilityStatus::Unknown,
                warning.clone(),
                VerificationLevel::Unavailable,
            );
        }
        caps
    }

    fn default_matrix_actions(&self) -> Vec<NativeAction> {
        vec![
            NativeAction::new("SELECT"),
            NativeAction::new("INSERT"),
            NativeAction::new("UPDATE"),
            NativeAction::new("DELETE"),
        ]
    }

    async fn discover(
        &self,
        _executor: &dyn QueryExecutor,
        profile: &ConnectionProfile,
        scope: &DiscoveryScope,
        _cancel: &CancelToken,
    ) -> SecuritySnapshot {
        let mut snap = SecuritySnapshot::empty(
            format!("fallback-{}", Uuid::new_v4()),
            profile.id.0.to_string(),
            profile.name.clone(),
            self.database_type,
            scope.scope.clone(),
        );
        snap.captured_at_utc = chrono::Utc::now().to_rfc3339();
        snap.completeness.insert(
            EvidenceCategory::ObjectPermissions,
            EvidenceCompleteness::Unavailable {
                reason: format!(
                    "Dedicated deep security adapter for {:?} is not yet enabled; wire compatibility is never used to fabricate authorization certainty.",
                    self.database_type
                ),
            },
        );
        snap.partial_errors.push(format!(
            "Engine {:?} uses fallback inventory; effective permission evaluation returns UNKNOWN.",
            self.database_type
        ));
        snap
    }

    fn evaluate(&self, _snapshot: &SecuritySnapshot, request: &AccessRequest) -> Decision {
        Decision {
            active_roles: vec![request.principal.clone()],
            evidence: vec![Evidence {
                category: EvidenceCategory::ObjectPermissions,
                summary: sim_text!(
                    "services.security_simulator.fallback.evidence.engine_authorization_semantics_not_inferred_wire",
                    "Engine {database_type} authorization semantics are not inferred from wire protocol compatibility.",
                    database_type = format!("{:?}", self.database_type)
                ),
                source: "fallback-adapter".to_string(),
                is_runtime_observed: false,
            }],
            limitations: vec![sim_text!(
                "services.security_simulator.fallback.limitation.dedicated_conformance_rules_unavailable_decision_explicitly",
                "Dedicated {database_type} conformance rules are unavailable; decision is explicitly UNKNOWN.",
                database_type = format!("{:?}", self.database_type)
            )],
            verification: VerificationLevel::Unavailable,
            ..Decision::unknown(request)
        }
    }

    fn plan_probe(
        &self,
        _snapshot: &SecuritySnapshot,
        _request: &AccessRequest,
        _kind: ProbeKind,
    ) -> Result<ProbePlan, ProbeError> {
        Err(ProbeError::Unsupported {
            reason: format!(
                "Live authorization probes are not supported on fallback adapter ({:?}).",
                self.database_type
            ),
        })
    }

    fn render_change(
        &self,
        _change: &HypotheticalChange,
    ) -> Result<ChangeScript, UnsupportedChange> {
        Err(UnsupportedChange {
            reason: sim_text!(
                "services.security_simulator.fallback.unsupported.native_ddl_generation_disabled_fallback_adapter",
                "Native DDL generation is disabled for fallback adapter ({database_type}).",
                database_type = format!("{:?}", self.database_type)
            ),
        })
    }
}
