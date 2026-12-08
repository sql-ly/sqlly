use async_trait::async_trait;
use sqlly_core::{ConnectionProfile, DatabaseType};
use uuid::Uuid;

use crate::query::QueryExecutor;

use super::{
    CancelToken, ChangeScript, DiscoveryScope, ProbeError, ProbeKind, ProbePlan, SecurityAdapter,
    UnsupportedChange, cell_bool_flag, cell_str, mark_category_complete, note_discovery_failure,
    run_discovery_query,
};
use crate::security_simulator::core::{
    AccessRequest, CapabilityId, CapabilitySet, CapabilityStatus, DataOutcome, Decision,
    EngineVersion, Evidence, EvidenceCategory, NativeAction, NativeId, Outcome, Principal,
    PrincipalAttributes, PrincipalKind, Resource, ResourceAttributes, ResourceKind,
    SecuritySnapshot, SimText, VerificationLevel,
};
use crate::security_simulator::scenarios::HypotheticalChange;

pub struct EmbeddedSecurityAdapter {
    database_type: DatabaseType,
}

impl EmbeddedSecurityAdapter {
    pub fn new(database_type: DatabaseType) -> Self {
        Self { database_type }
    }
}

#[async_trait]
impl SecurityAdapter for EmbeddedSecurityAdapter {
    fn database_type(&self) -> DatabaseType {
        self.database_type
    }

    fn adapter_name(&self) -> &'static str {
        match self.database_type {
            DatabaseType::Sqlite => "sqlite",
            DatabaseType::DuckDb => "duckdb",
            DatabaseType::LibSql => "libsql",
            _ => "embedded",
        }
    }

    fn capabilities(&self, _version: &EngineVersion) -> CapabilitySet {
        let mut caps = CapabilitySet::new(self.database_type, self.adapter_name());
        for cap in CapabilityId::ALL {
            caps.set(
                cap,
                CapabilityStatus::Unsupported,
                sim_text!(
                    "services.security_simulator.embedded.capability.engine_no_native_multi_user_sql",
                    "Engine has no native multi-user SQL GRANT/REVOKE catalog; access is governed by OS file permissions, connection tokens (libSQL), or host application authorizers."
                ),
                VerificationLevel::Unavailable,
            );
        }
        caps.set(
            CapabilityId::EffectiveAccessExplanation,
            CapabilityStatus::Supported,
            sim_text!(
                "services.security_simulator.embedded.capability.reports_not_applicable_sql_grants_surfaces",
                "Reports NOT_APPLICABLE for SQL grants and surfaces filesystem/process/extension boundary settings."
            ),
            VerificationLevel::StaticInferred,
        )
        .set(
            CapabilityId::Audit,
            CapabilityStatus::Supported,
            sim_text!(
                "services.security_simulator.embedded.capability.exports_attached_database_configuration_boundary_inventory",
                "Exports attached-database and configuration boundary inventory."
            ),
            VerificationLevel::StaticInferred,
        );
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
        executor: &dyn QueryExecutor,
        profile: &ConnectionProfile,
        scope: &DiscoveryScope,
        cancel: &CancelToken,
    ) -> SecuritySnapshot {
        let now = chrono::Utc::now().to_rfc3339();
        let mut snap = SecuritySnapshot::empty(
            format!("{}-{}", self.adapter_name(), Uuid::new_v4()),
            profile.id.0.to_string(),
            profile.name.clone(),
            self.database_type,
            scope.scope.clone(),
        );
        snap.captured_at_utc = now;
        snap.collector_identity = "os_process".to_string();

        snap.principals.push(Principal {
            id: NativeId::new("os_process"),
            display_name: "Host OS / Connection Process".to_string(),
            kind: PrincipalKind::SystemPrincipal,
            scope: snap.scope.clone(),
            attributes: PrincipalAttributes {
                can_login: true,
                inherit_privileges: true,
                ..Default::default()
            },
            provenance: None,
        });

        match self.database_type {
            DatabaseType::Sqlite | DatabaseType::LibSql => {
                match run_discovery_query(executor, profile, "PRAGMA database_list", cancel).await {
                    Ok(rs) => {
                        for row in &rs.rows {
                            if let Some(name) = cell_str(row, 1) {
                                let file = cell_str(row, 2).unwrap_or_default();
                                snap.resources.push(Resource {
                                    id: NativeId::new(format!("attached:{name}")),
                                    display_name: if file.is_empty() {
                                        format!("{name} (in-memory)")
                                    } else {
                                        format!("{name} ({file})")
                                    },
                                    kind: ResourceKind::FileDatabase,
                                    scope: snap.scope.clone(),
                                    parent: None,
                                    attributes: ResourceAttributes::default(),
                                    provenance: None,
                                });
                            }
                        }
                    }
                    Err(e) => note_discovery_failure(
                        &mut snap,
                        EvidenceCategory::ObjectPermissions,
                        "PRAGMA database_list",
                        &e,
                    ),
                }
                match run_discovery_query(executor, profile, "PRAGMA query_only", cancel).await {
                    Ok(rs) => {
                        if let Some(row) = rs.rows.first() {
                            snap.config.sqlite_read_only = cell_bool_flag(row, 0);
                        }
                    }
                    Err(e) => note_discovery_failure(
                        &mut snap,
                        EvidenceCategory::SessionContext,
                        "PRAGMA query_only",
                        &e,
                    ),
                }
            }
            DatabaseType::DuckDb => {
                match run_discovery_query(
                    executor,
                    profile,
                    "SELECT value FROM duckdb_settings() WHERE name = 'enable_external_access'",
                    cancel,
                )
                .await
                {
                    Ok(rs) => {
                        if let Some(row) = rs.rows.first() {
                            snap.config.duckdb_external_access = Some(cell_bool_flag(row, 0));
                        }
                    }
                    Err(e) => note_discovery_failure(
                        &mut snap,
                        EvidenceCategory::SessionContext,
                        "duckdb_settings()",
                        &e,
                    ),
                }
                snap.resources.push(Resource {
                    id: NativeId::new("duckdb:database"),
                    display_name: profile
                        .database
                        .clone()
                        .unwrap_or_else(|| "memory".to_string()),
                    kind: ResourceKind::FileDatabase,
                    scope: snap.scope.clone(),
                    parent: None,
                    attributes: ResourceAttributes::default(),
                    provenance: None,
                });
            }
            _ => {}
        }

        // Failed queries above already downgraded their category; these only fill the rest.
        mark_category_complete(&mut snap, EvidenceCategory::SessionContext);
        mark_category_complete(&mut snap, EvidenceCategory::Principals);
        mark_category_complete(&mut snap, EvidenceCategory::ObjectPermissions);
        snap
    }

    fn evaluate(&self, snapshot: &SecuritySnapshot, request: &AccessRequest) -> Decision {
        // AC35: Embedded engines without native SQL GRANT return NOT_APPLICABLE, never "insecure by default" or false DENIED.
        let mut limitations: Vec<SimText> = vec![sim_text!(
            "services.security_simulator.embedded.limitation.no_native_sql_user_role_grant",
            "{database_type} has no native SQL user/role GRANT catalog; access is controlled by OS filesystem permissions, connection read-only flags, and application authorizers.",
            database_type = format!("{:?}", self.database_type)
        )];
        if snapshot.config.sqlite_read_only {
            limitations.push(sim_text!(
                "services.security_simulator.embedded.limitation.pragma_query_1_active_session",
                "PRAGMA query_only = 1 is active on this session."
            ));
        }
        if let Some(ext) = snapshot.config.duckdb_external_access {
            limitations.push(sim_text!(
                "services.security_simulator.embedded.limitation.duckdb_enable_external_access",
                "DuckDB enable_external_access = {ext}.",
                ext = ext
            ));
        }

        Decision {
            authorization: Outcome::NotApplicable,
            row_access: DataOutcome::NotApplicable,
            column_access: DataOutcome::NotApplicable,
            write_check_access: DataOutcome::NotApplicable,
            active_roles: vec![request.principal.clone()],
            evidence: vec![Evidence {
                category: EvidenceCategory::SessionContext,
                summary: sim_text!(
                    "services.security_simulator.embedded.evidence.sql_grant_revoke_authorization_semantics_do",
                    "SQL GRANT/REVOKE authorization semantics do not apply to embedded file/token engines."
                ),
                source: self.adapter_name().to_string(),
                is_runtime_observed: false,
            }],
            limitations,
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
            reason:
                "Native SQL principal/impersonation probes are not applicable on embedded engines."
                    .to_string(),
        })
    }

    fn render_change(
        &self,
        _change: &HypotheticalChange,
    ) -> Result<ChangeScript, UnsupportedChange> {
        Err(UnsupportedChange {
            reason: sim_text!(
                "services.security_simulator.embedded.unsupported.sqlite_duckdb_libsql_do_not_implement",
                "SQLite, DuckDB, and libSQL do not implement SQL GRANT/REVOKE user DDL; manage OS file permissions, sqlite3_set_authorizer, or DuckDB configuration settings instead."
            ),
        })
    }
}
