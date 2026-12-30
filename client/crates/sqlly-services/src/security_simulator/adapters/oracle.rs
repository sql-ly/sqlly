use std::collections::{BTreeMap, BTreeSet};

use async_trait::async_trait;
use sqlly_core::{ConnectionProfile, DatabaseType};
use uuid::Uuid;

use crate::query::QueryExecutor;

use super::{
    CancelToken, ChangeScript, CollectedResultSet, DiscoveryScope, ProbeError, ProbeKind,
    ProbePlan, SecurityAdapter, UnsupportedChange, cell_str, quote_ansi_ident, quote_ansi_parts,
    resource_name_parts, run_discovery_query, session_roles, split_qualified_parts,
};
use crate::security_simulator::core::{
    AccessRequest, CapabilityId, CapabilitySet, CapabilityStatus, CatalogProvenance,
    CompletenessGap, DataOutcome, Decision, Effect, EngineVersion, Evidence, EvidenceCategory,
    EvidenceCompleteness, ExecutionSecurityMode, Grant, GrantPath, MaskKind, MaskingRule,
    Membership, MembershipOptions, NativeAction, NativeId, Outcome, PolicyCommand, PolicyModality,
    PolicyRule, PrerequisiteStatus, Principal, PrincipalAttributes, PrincipalKind, RejectedPath,
    Resource, ResourceAttributes, ResourceKind, SecuritySnapshot, SessionContext, SimText,
    VerificationLevel,
};
use crate::security_simulator::scenarios::HypotheticalChange;

/// Grants of system privileges are stored against this pseudo-resource.
const SYSTEM_RESOURCE: &str = "SYSTEM";
const PUBLIC: &str = "PUBLIC";
/// Invoker-rights dependency chains deeper than this are reported UNKNOWN.
const MAX_DEPENDENCY_DEPTH: usize = 16;

pub struct OracleSecurityAdapter;

#[async_trait]
impl SecurityAdapter for OracleSecurityAdapter {
    fn database_type(&self) -> DatabaseType {
        DatabaseType::Oracle
    }

    fn adapter_name(&self) -> &'static str {
        "oracle"
    }

    fn capabilities(&self, _version: &EngineVersion) -> CapabilitySet {
        let mut caps = CapabilitySet::new(DatabaseType::Oracle, "oracle");
        caps.set(
            CapabilityId::PrincipalInventory,
            CapabilityStatus::Supported,
            sim_text!(
                "services.security_simulator.oracle.capability.discovers_dba_users_dba_roles_fallback",
                "Discovers DBA_USERS / DBA_ROLES with fallback to ALL_USERS and the session's role views (reported partial)."
            ),
            VerificationLevel::StaticInferred,
        )
        .set(
            CapabilityId::RoleGraph,
            CapabilityStatus::Supported,
            sim_text!(
                "services.security_simulator.oracle.capability.discovers_dba_role_privs_fallback_user",
                "Discovers DBA_ROLE_PRIVS (fallback USER_ROLE_PRIVS / ROLE_ROLE_PRIVS) including ADMIN_OPTION, DEFAULT_ROLE and nested roles."
            ),
            VerificationLevel::StaticInferred,
        )
        .set(
            CapabilityId::ExplicitDenial,
            CapabilityStatus::Partial,
            sim_text!(
                "services.security_simulator.oracle.capability.oracle_uses_additive_grants_database_vault",
                "Oracle uses additive grants; Database Vault realms and VPD predicates enforce restrictions."
            ),
            VerificationLevel::StaticInferred,
        )
        .set(
            CapabilityId::ColumnGrants,
            CapabilityStatus::Supported,
            sim_text!(
                "services.security_simulator.oracle.capability.discovers_insert_update_references_column_grants",
                "Discovers INSERT, UPDATE, and REFERENCES column grants from DBA_COL_PRIVS / ALL_COL_PRIVS."
            ),
            VerificationLevel::StaticInferred,
        )
        .set(
            CapabilityId::RoleActivation,
            CapabilityStatus::Supported,
            sim_text!(
                "services.security_simulator.oracle.capability.default_roles_active_login_non_default",
                "Default roles are active at login; non-default, password-protected and secure application roles need SET ROLE (or their package) and report CONDITIONAL."
            ),
            VerificationLevel::StaticInferred,
        )
        .set(
            CapabilityId::RowPolicyDiscovery,
            CapabilityStatus::Supported,
            sim_text!(
                "services.security_simulator.oracle.capability.discovers_virtual_private_database_vpd_policies",
                "Discovers Virtual Private Database (VPD) policies and their statement types from DBA_POLICIES / ALL_POLICIES."
            ),
            VerificationLevel::StaticInferred,
        )
        .set(
            CapabilityId::RowEvaluation,
            CapabilityStatus::Partial,
            sim_text!(
                "services.security_simulator.oracle.capability.vpd_policy_functions_run_pl_sql",
                "VPD policy functions run PL/SQL dynamically; missing SYS_CONTEXT attributes yield unknown row visibility."
            ),
            VerificationLevel::StaticInferred,
        )
        .set(
            CapabilityId::WritePredicateEvaluation,
            CapabilityStatus::Partial,
            sim_text!(
                "services.security_simulator.oracle.capability.models_vpd_update_check_policies",
                "Models VPD UPDATE_CHECK policies."
            ),
            VerificationLevel::StaticInferred,
        )
        .set(
            CapabilityId::Masks,
            CapabilityStatus::Supported,
            sim_text!(
                "services.security_simulator.oracle.capability.discovers_oracle_data_redaction_policies_where",
                "Discovers Oracle Data Redaction policies where dictionary access permits; honours EXEMPT REDACTION POLICY."
            ),
            VerificationLevel::StaticInferred,
        )
        .set(
            CapabilityId::NativePermissionCheck,
            CapabilityStatus::Partial,
            sim_text!(
                "services.security_simulator.oracle.capability.queries_session_privs_session_roles_current",
                "Queries SESSION_PRIVS and SESSION_ROLES for current session context."
            ),
            VerificationLevel::NativePermissionFunction,
        )
        .set(
            CapabilityId::Impersonation,
            CapabilityStatus::Partial,
            sim_text!(
                "services.security_simulator.oracle.capability.alter_session_set_current_schema_changes",
                "ALTER SESSION SET CURRENT_SCHEMA changes name resolution only, never authenticated identity; proxy login required for true impersonation."
            ),
            VerificationLevel::Unavailable,
        )
        .set(
            CapabilityId::DelegatedExecution,
            CapabilityStatus::Supported,
            sim_text!(
                "services.security_simulator.oracle.capability.models_authid_definer_units_views_roles",
                "Models AUTHID DEFINER units and views (roles disabled; direct owner grants only) vs AUTHID CURRENT_USER from DBA_PROCEDURES / DBA_DEPENDENCIES."
            ),
            VerificationLevel::StaticInferred,
        )
        .set(
            CapabilityId::FutureGrants,
            CapabilityStatus::Unsupported,
            sim_text!(
                "services.security_simulator.oracle.capability.oracle_uses_system_privileges_schema_privileges",
                "Oracle uses ANY system privileges or schema privileges rather than future-grant catalogs."
            ),
            VerificationLevel::Unavailable,
        )
        .set(
            CapabilityId::ExternalIam,
            CapabilityStatus::Partial,
            sim_text!(
                "services.security_simulator.oracle.capability.enterprise_iam_global_users_database_vault",
                "Enterprise/IAM global users and Database Vault realms may reside outside standard dictionary views."
            ),
            VerificationLevel::Unavailable,
        )
        .set(
            CapabilityId::EffectiveAccessExplanation,
            CapabilityStatus::Supported,
            sim_text!(
                "services.security_simulator.oracle.capability.explains_object_column_system_schema_privileges",
                "Explains object, column, system ANY and schema privileges, PUBLIC, default vs non-default roles, definer-rights role disabling, CURRENT_SCHEMA vs identity, and VPD."
            ),
            VerificationLevel::StaticInferred,
        )
        .set(
            CapabilityId::WhatIfSimulation,
            CapabilityStatus::Supported,
            sim_text!(
                "services.security_simulator.oracle.capability.simulates_system_object_grants_role_memberships",
                "Simulates system/object grants, role memberships, and VPD policies."
            ),
            VerificationLevel::StaticInferred,
        )
        .set(
            CapabilityId::PolicyDiff,
            CapabilityStatus::Supported,
            sim_text!(
                "services.security_simulator.oracle.capability.compares_principals_snapshots",
                "Compares principals and snapshots."
            ),
            VerificationLevel::StaticInferred,
        )
        .set(
            CapabilityId::Audit,
            CapabilityStatus::Supported,
            sim_text!(
                "services.security_simulator.oracle.capability.exports_redacted_snapshots_audit_manifests",
                "Exports redacted snapshots and audit manifests."
            ),
            VerificationLevel::StaticInferred,
        );
        caps
    }

    fn default_matrix_actions(&self) -> Vec<NativeAction> {
        vec![
            NativeAction::new("CREATE SESSION"),
            NativeAction::new("SELECT"),
            NativeAction::new("INSERT"),
            NativeAction::new("UPDATE"),
            NativeAction::new("DELETE"),
            NativeAction::new("EXECUTE"),
        ]
    }

    async fn discover(
        &self,
        executor: &dyn QueryExecutor,
        profile: &ConnectionProfile,
        scope: &DiscoveryScope,
        cancel: &CancelToken,
    ) -> SecuritySnapshot {
        let mut d = Discovery {
            executor,
            profile,
            cancel,
            now: chrono::Utc::now().to_rfc3339(),
            snap: SecuritySnapshot::empty(
                format!("ora-{}", Uuid::new_v4()),
                profile.id.0.to_string(),
                profile.name.clone(),
                DatabaseType::Oracle,
                scope.scope.clone(),
            ),
            role_auth: BTreeMap::new(),
            include_system: scope.include_system_objects,
            max_objects: scope.max_objects.max(1),
        };
        d.snap.captured_at_utc = d.now.clone();
        d.snap.principals.push(Principal {
            id: NativeId::new(PUBLIC),
            display_name: PUBLIC.to_string(),
            kind: PrincipalKind::PublicPseudoRole,
            scope: d.snap.scope.clone(),
            attributes: PrincipalAttributes {
                inherit_privileges: true,
                ..Default::default()
            },
            provenance: None,
        });

        d.session_context().await;
        d.principals().await;
        d.role_grants().await;
        d.system_privileges().await;
        d.schema_privileges().await;
        d.object_privileges().await;
        d.column_privileges().await;
        d.objects().await;
        d.vpd_policies().await;
        d.redaction().await;
        d.administrative_privileges().await;
        d.snap
    }

    fn evaluate(&self, snapshot: &SecuritySnapshot, request: &AccessRequest) -> Decision {
        let mut stack = Vec::new();
        evaluate_inner(snapshot, request, &mut stack)
    }

    fn plan_probe(
        &self,
        snapshot: &SecuritySnapshot,
        request: &AccessRequest,
        kind: ProbeKind,
    ) -> Result<ProbePlan, ProbeError> {
        match kind {
            ProbeKind::NativePermissionCheck => Ok(ProbePlan {
                kind,
                verification_level: VerificationLevel::NativePermissionFunction,
                target_principal: request.principal.clone(),
                target_resource: request.resource.clone(),
                requires_ephemeral_connection: true,
                requires_impersonation: false,
                statements: vec!["SELECT PRIVILEGE FROM SESSION_PRIVS".to_string()],
                cleanup_statements: Vec::new(),
                row_limit: 200,
                timeout_ms: 5_000,
                notes: vec![
                    "Inspects SESSION_PRIVS for the current authenticated login; Oracle does not allow arbitrary identity impersonation via ALTER SESSION SET CURRENT_SCHEMA."
                        .to_string(),
                ],
            }),
            ProbeKind::BoundedRead => {
                if !request.action.as_str().trim().eq_ignore_ascii_case("SELECT") {
                    return Err(ProbeError::Unsupported {
                        reason: "Bounded read probes support SELECT only.".to_string(),
                    });
                }
                let resource_id = resolve_resource(snapshot, &request.resource);
                let obj = quote_ansi_parts(&resource_name_parts(Some(snapshot), resource_id.as_str()))?;
                let proj = if let Some(col) = &request.column {
                    let stored = snapshot
                        .resource(&resource_id)
                        .and_then(|r| {
                            r.attributes
                                .columns
                                .iter()
                                .find(|c| c.eq_ignore_ascii_case(col))
                                .cloned()
                        })
                        .unwrap_or_else(|| oracle_fold(col));
                    quote_ansi_ident(&stored)?
                } else {
                    "1 AS probe_marker".to_string()
                };
                Ok(ProbePlan {
                    kind,
                    verification_level: VerificationLevel::ObservedBoundedRead,
                    target_principal: request.principal.clone(),
                    target_resource: request.resource.clone(),
                    requires_ephemeral_connection: true,
                    requires_impersonation: false,
                    statements: vec![format!("SELECT {proj} FROM {obj} FETCH FIRST 1 ROWS ONLY")],
                    cleanup_statements: Vec::new(),
                    row_limit: 1,
                    timeout_ms: 5_000,
                    notes: vec![
                        "Executes bounded FETCH FIRST 1 ROWS ONLY on an ephemeral connection."
                            .to_string(),
                    ],
                })
            }
            ProbeKind::SandboxWrite => Err(ProbeError::Unsupported {
                reason: "Live write probes are blocked outside disposable sandbox schemas."
                    .to_string(),
            }),
        }
    }

    fn render_change(
        &self,
        change: &HypotheticalChange,
    ) -> Result<ChangeScript, UnsupportedChange> {
        let map_q = |r: Result<String, ProbeError>| {
            r.map_err(|e| UnsupportedChange {
                reason: SimText::raw(e.to_string()),
            })
        };
        let grantee = |subject: &NativeId| -> Result<String, UnsupportedChange> {
            if subject.as_str().eq_ignore_ascii_case(PUBLIC) {
                Ok(PUBLIC.to_string())
            } else {
                map_q(quote_ansi_ident(&oracle_fold(subject.as_str())))
            }
        };
        match change {
            HypotheticalChange::GrantPrivilege {
                subject,
                resource,
                action,
                columns,
                with_grant_option,
            } => {
                let subj = grantee(subject)?;
                let target = privilege_target(resource, action)?;
                let action = target.action();
                if let PrivilegeTarget::System { .. } | PrivilegeTarget::Schema { .. } = target {
                    if !columns.is_empty() {
                        return Err(UnsupportedChange {
                            reason: sim_text!(
                                "services.security_simulator.oracle.unsupported.system_schema_privileges_cannot_column_scoped",
                                "System and schema privileges cannot be column-scoped."
                            ),
                        });
                    }
                    let on = target.on_clause()?;
                    let admin = if *with_grant_option {
                        " WITH ADMIN OPTION"
                    } else {
                        ""
                    };
                    return Ok(ChangeScript {
                        dialect: "oracle".to_string(),
                        forward_sql: vec![format!("GRANT {action}{on} TO {subj}{admin};")],
                        rollback_guidance: vec![format!("REVOKE {action}{on} FROM {subj};")],
                        prerequisites: Vec::new(),
                        warnings: vec![sim_text!(
                            "services.security_simulator.oracle.warning.revoking_system_privilege_does_not_cascade",
                            "Revoking a system privilege does not cascade to users it was passed on to WITH ADMIN OPTION."
                        )],
                    });
                }
                let obj = target.on_clause()?;
                let cols = if columns.is_empty() {
                    String::new()
                } else {
                    if !matches!(action, "INSERT" | "UPDATE" | "REFERENCES") {
                        return Err(UnsupportedChange {
                            reason: sim_text!(
                                "services.security_simulator.oracle.unsupported.oracle_supports_column_level_grants_insert",
                                "Oracle supports column-level grants only for INSERT, UPDATE and REFERENCES, not {action}; grant on a view that projects the columns instead.",
                                action = action
                            ),
                        });
                    }
                    let cs = columns
                        .iter()
                        .map(|c| map_q(quote_ansi_ident(&oracle_fold(c))))
                        .collect::<Result<Vec<_>, _>>()?;
                    format!(" ({})", cs.join(", "))
                };
                let wgo = if *with_grant_option {
                    " WITH GRANT OPTION"
                } else {
                    ""
                };
                Ok(ChangeScript {
                    dialect: "oracle".to_string(),
                    forward_sql: vec![format!("GRANT {action}{cols}{obj} TO {subj}{wgo};")],
                    rollback_guidance: vec![format!("REVOKE {action}{obj} FROM {subj};")],
                    prerequisites: Vec::new(),
                    warnings: vec![sim_text!(
                        "services.security_simulator.oracle.warning.note_oracle_revoke_operates_object_level",
                        "Note: Oracle REVOKE operates at object level for column-granted privileges, and definer-rights PL/SQL requires direct grants rather than roles."
                    )],
                })
            }
            HypotheticalChange::RevokePrivilege {
                subject,
                resource,
                action,
                columns,
            } => {
                let subj = grantee(subject)?;
                let target = privilege_target(resource, action)?;
                let action = target.action();
                let on = target.on_clause()?;
                let mut warnings: Vec<SimText> = vec![match target {
                    PrivilegeTarget::Object { .. } => {
                        sim_text!(
                            "services.security_simulator.oracle.warning.oracle_cascades_dependent_grant_option_revocations",
                            "Oracle cascades dependent WITH GRANT OPTION revocations automatically."
                        )
                    }
                    _ => sim_text!(
                        "services.security_simulator.oracle.warning.system_privilege_revoke_does_not_cascade",
                        "Revoking a system privilege does not cascade to users it was passed on to WITH ADMIN OPTION."
                    ),
                }];
                if !columns.is_empty() {
                    warnings.push(sim_text!(
                        "services.security_simulator.oracle.warning.oracle_cannot_revoke_individual_columns_revokes",
                        "Oracle cannot revoke {action} from individual columns; this revokes it from every column of the object.",
                        action = action
                    ));
                }
                Ok(ChangeScript {
                    dialect: "oracle".to_string(),
                    forward_sql: vec![format!("REVOKE {action}{on} FROM {subj};")],
                    rollback_guidance: vec![format!("GRANT {action}{on} TO {subj};")],
                    prerequisites: Vec::new(),
                    warnings,
                })
            }
            HypotheticalChange::AddRoleMember {
                member,
                role,
                options,
            } => {
                let m = grantee(member)?;
                let r = map_q(quote_ansi_ident(&oracle_fold(role.as_str())))?;
                let admin = if options.admin_option {
                    " WITH ADMIN OPTION"
                } else {
                    ""
                };
                let mut warnings: Vec<SimText> = Vec::new();
                if !options.default_active {
                    warnings.push(
                        sim_text!(
                            "services.security_simulator.oracle.warning.newly_granted_role_default_role_user",
                            "A newly granted role is a default role only when the user has DEFAULT ROLE ALL; otherwise it needs SET ROLE in each session."
                        ),
                    );
                }
                Ok(ChangeScript {
                    dialect: "oracle".to_string(),
                    forward_sql: vec![format!("GRANT {r} TO {m}{admin};")],
                    rollback_guidance: vec![format!("REVOKE {r} FROM {m};")],
                    prerequisites: Vec::new(),
                    warnings,
                })
            }
            HypotheticalChange::RemoveRoleMember { member, role } => {
                let m = grantee(member)?;
                let r = map_q(quote_ansi_ident(&oracle_fold(role.as_str())))?;
                Ok(ChangeScript {
                    dialect: "oracle".to_string(),
                    forward_sql: vec![format!("REVOKE {r} FROM {m};")],
                    rollback_guidance: vec![format!("GRANT {r} TO {m};")],
                    prerequisites: Vec::new(),
                    warnings: Vec::new(),
                })
            }
            _ => Err(UnsupportedChange {
                reason: sim_text!(
                    "services.security_simulator.oracle.unsupported.use_oracle_dbms_rls_role_ddl",
                    "Use Oracle DBMS_RLS or role DDL directly in a reviewed query tab."
                ),
            }),
        }
    }
}

// ---------------------------------------------------------------------------
// Discovery
// ---------------------------------------------------------------------------

struct Discovery<'a> {
    executor: &'a dyn QueryExecutor,
    profile: &'a ConnectionProfile,
    cancel: &'a CancelToken,
    now: String,
    snap: SecuritySnapshot,
    /// Role name -> DBA_ROLES.AUTHENTICATION_TYPE (NONE, PASSWORD, APPLICATION, EXTERNAL, GLOBAL).
    role_auth: BTreeMap<String, String>,
    include_system: bool,
    max_objects: usize,
}

/// Runs each query in turn until one succeeds; returns its index and rows plus the errors seen.
async fn first_ok(
    executor: &dyn QueryExecutor,
    profile: &ConnectionProfile,
    cancel: &CancelToken,
    queries: &[&str],
) -> (Option<(usize, CollectedResultSet)>, Vec<String>) {
    let mut errors = Vec::new();
    for (i, sql) in queries.iter().enumerate() {
        match run_discovery_query(executor, profile, sql, cancel).await {
            Ok(rs) => return (Some((i, rs)), errors),
            Err(e) => errors.push(e),
        }
    }
    (None, errors)
}

/// The errors as one text, saying the same thing once.
fn distinct(errors: &[String]) -> String {
    let mut seen: Vec<&str> = errors.iter().map(String::as_str).collect();
    seen.dedup();
    seen.join("; ")
}

fn yes(row: &[sqlly_core::CellValue], idx: usize) -> bool {
    cell_str(row, idx).is_some_and(|s| {
        let s = s.trim();
        s.eq_ignore_ascii_case("YES") || s.eq_ignore_ascii_case("Y") || s == "1"
    })
}

impl Discovery<'_> {
    async fn query(&self, queries: &[&str]) -> (Option<(usize, CollectedResultSet)>, Vec<String>) {
        first_ok(self.executor, self.profile, self.cancel, queries).await
    }

    fn provenance(
        &self,
        source: &str,
        sql: &str,
        raw: Option<String>,
    ) -> Option<CatalogProvenance> {
        Some(CatalogProvenance {
            source_object: source.to_string(),
            query_or_api: sql.to_string(),
            observed_at_utc: self.now.clone(),
            raw_detail: raw,
        })
    }

    /// Owner filter that drops Oracle-maintained schemas unless system objects were requested.
    fn owner_filter(&self, column: &str, users_view: &str) -> String {
        if self.include_system {
            String::new()
        } else {
            format!(
                " AND {column} NOT IN (SELECT USERNAME FROM {users_view} WHERE ORACLE_MAINTAINED = 'Y')"
            )
        }
    }

    fn mark(&mut self, category: EvidenceCategory, fallback_used: bool, errors: &[String]) {
        self.snap.gaps.remove(&category);
        let status = if fallback_used {
            let error = distinct(errors);
            self.snap
                .gaps
                .insert(category, CompletenessGap::OwnLoginOnly { error });
            EvidenceCompleteness::Partial {
                reason: format!(
                    "DBA_ dictionary views unavailable ({}); used the session's USER_/ALL_/ROLE_ views, which only cover this login.",
                    errors.join("; ")
                ),
            }
        } else {
            EvidenceCompleteness::Complete
        };
        self.snap.completeness.insert(category, status);
    }

    fn fail(&mut self, category: EvidenceCategory, label: &str, errors: Vec<String>) {
        let reason = format!("{label} unavailable: {}", errors.join("; "));
        let error = distinct(&errors);
        self.snap.gaps.insert(
            category,
            CompletenessGap::Unread {
                source: label.to_string(),
                error,
            },
        );
        self.snap.partial_errors.push(reason.clone());
        self.snap
            .completeness
            .insert(category, EvidenceCompleteness::Unavailable { reason });
    }

    fn ensure_role_principal(&mut self, name: &str) {
        if self.snap.principals.iter().any(|p| p.id.as_str() == name) {
            return;
        }
        self.snap.principals.push(Principal {
            id: NativeId::new(name),
            display_name: name.to_string(),
            kind: PrincipalKind::Role,
            scope: self.snap.scope.clone(),
            attributes: PrincipalAttributes {
                inherit_privileges: true,
                ..Default::default()
            },
            provenance: None,
        });
    }

    async fn session_context(&mut self) {
        let sql = "SELECT SYS_CONTEXT('USERENV', 'SESSION_USER'), SYS_CONTEXT('USERENV', 'CURRENT_SCHEMA'), SYS_CONTEXT('USERENV', 'CON_NAME') FROM dual";
        match run_discovery_query(self.executor, self.profile, sql, self.cancel).await {
            Ok(rs) => {
                let mut container = None;
                if let Some(row) = rs.rows.first() {
                    let su = cell_str(row, 0).unwrap_or_default();
                    let cs = cell_str(row, 1).unwrap_or_default();
                    container = cell_str(row, 2);
                    self.snap.collector_identity = format!("{su} (current_schema: {cs})");
                }
                let (version, _) = self
                    .query(&[
                        "SELECT VERSION_FULL FROM PRODUCT_COMPONENT_VERSION WHERE ROWNUM = 1",
                        "SELECT VERSION FROM PRODUCT_COMPONENT_VERSION WHERE ROWNUM = 1",
                    ])
                    .await;
                let raw = version
                    .and_then(|(_, rs)| rs.rows.first().and_then(|r| cell_str(r, 0)))
                    .unwrap_or_default();
                self.snap.engine_version =
                    EngineVersion::parse(raw, container.map(|c| format!("Container: {c}")), false);
                self.snap.completeness.insert(
                    EvidenceCategory::SessionContext,
                    EvidenceCompleteness::Complete,
                );
            }
            Err(e) => self.fail(EvidenceCategory::SessionContext, "SYS_CONTEXT", vec![e]),
        }
    }

    async fn principals(&mut self) {
        let users_sql = "SELECT USERNAME, ACCOUNT_STATUS, COMMON, ORACLE_MAINTAINED FROM DBA_USERS";
        let roles_sql =
            "SELECT ROLE, AUTHENTICATION_TYPE, COMMON, ORACLE_MAINTAINED FROM DBA_ROLES";
        let (users, user_errors) = self
            .query(&[
                users_sql,
                "SELECT USERNAME, 'OPEN', COMMON, ORACLE_MAINTAINED FROM ALL_USERS",
            ])
            .await;
        let Some((users_idx, users)) = users else {
            self.fail(
                EvidenceCategory::Principals,
                "DBA_USERS / ALL_USERS",
                user_errors,
            );
            return;
        };
        for row in &users.rows {
            let Some(name) = cell_str(row, 0) else {
                continue;
            };
            let status = cell_str(row, 1).unwrap_or_default().to_ascii_uppercase();
            self.snap.principals.push(Principal {
                id: NativeId::new(&name),
                display_name: name.clone(),
                kind: PrincipalKind::DatabaseUser,
                scope: self.snap.scope.clone(),
                attributes: PrincipalAttributes {
                    is_disabled: status.contains("LOCKED"),
                    // SYS bypasses every privilege check; SYSTEM and DBA-role holders
                    // get their power from discovered system privileges instead.
                    is_superuser: name == "SYS",
                    can_login: true,
                    inherit_privileges: true,
                    is_fixed_role: yes(row, 3),
                    container_scope: cell_str(row, 2),
                    ..Default::default()
                },
                provenance: self.provenance(
                    if users_idx == 0 {
                        "DBA_USERS"
                    } else {
                        "ALL_USERS"
                    },
                    users_sql,
                    Some(format!("ACCOUNT_STATUS={status}")),
                ),
            });
        }

        let (roles, role_errors) = self.query(&[roles_sql]).await;
        let roles_ok = roles.is_some();
        if let Some((_, roles)) = roles {
            for row in &roles.rows {
                let Some(name) = cell_str(row, 0) else {
                    continue;
                };
                let auth = cell_str(row, 1)
                    .unwrap_or_else(|| "NONE".to_string())
                    .to_ascii_uppercase();
                self.role_auth.insert(name.clone(), auth.clone());
                self.snap.principals.push(Principal {
                    id: NativeId::new(&name),
                    display_name: name.clone(),
                    kind: PrincipalKind::Role,
                    scope: self.snap.scope.clone(),
                    attributes: PrincipalAttributes {
                        inherit_privileges: true,
                        is_fixed_role: yes(row, 3),
                        external_membership_uncertain: matches!(
                            auth.as_str(),
                            "EXTERNAL" | "GLOBAL"
                        ),
                        container_scope: cell_str(row, 2),
                        ..Default::default()
                    },
                    provenance: self.provenance(
                        "DBA_ROLES",
                        roles_sql,
                        Some(format!("AUTHENTICATION_TYPE={auth}")),
                    ),
                });
            }
        }
        let mut errors = user_errors;
        errors.extend(role_errors);
        self.mark(
            EvidenceCategory::Principals,
            users_idx > 0 || !roles_ok,
            &errors,
        );
    }

    async fn role_grants(&mut self) {
        let dba_sql =
            "SELECT GRANTEE, GRANTED_ROLE, ADMIN_OPTION, DEFAULT_ROLE FROM DBA_ROLE_PRIVS";
        let fallback_sql = "SELECT USERNAME, GRANTED_ROLE, ADMIN_OPTION, DEFAULT_ROLE FROM USER_ROLE_PRIVS UNION ALL SELECT ROLE, GRANTED_ROLE, ADMIN_OPTION, 'YES' FROM ROLE_ROLE_PRIVS";
        let (rs, errors) = self.query(&[dba_sql, fallback_sql]).await;
        let Some((idx, rs)) = rs else {
            self.fail(
                EvidenceCategory::RoleMemberships,
                "DBA_ROLE_PRIVS / USER_ROLE_PRIVS",
                errors,
            );
            return;
        };
        let role_names: BTreeSet<String> = self
            .snap
            .principals
            .iter()
            .filter(|p| p.kind == PrincipalKind::Role)
            .map(|p| p.id.0.clone())
            .collect();
        for row in &rs.rows {
            let (Some(member), Some(role)) = (cell_str(row, 0), cell_str(row, 1)) else {
                continue;
            };
            let default_role = yes(row, 3);
            let auth = self
                .role_auth
                .get(&role)
                .cloned()
                .unwrap_or_else(|| "NONE".to_string());
            let member_is_role = role_names.contains(&member);
            self.ensure_role_principal(&role);
            let options = MembershipOptions {
                inherit: true,
                // Secure application, external and global roles cannot be enabled with a plain SET ROLE.
                can_set_role: !matches!(auth.as_str(), "APPLICATION" | "EXTERNAL" | "GLOBAL"),
                admin_option: yes(row, 2),
                // Roles granted to an enabled role are enabled with it.
                default_active: member_is_role || default_role,
            };
            let raw = format!(
                "DEFAULT_ROLE={}; AUTHENTICATION_TYPE={auth}",
                if default_role { "YES" } else { "NO" }
            );
            self.snap.memberships.push(Membership {
                grantor: None,
                member: NativeId::new(member),
                role: NativeId::new(role),
                options,
                provenance: self.provenance(
                    if idx == 0 {
                        "DBA_ROLE_PRIVS"
                    } else {
                        "USER_ROLE_PRIVS"
                    },
                    if idx == 0 { dba_sql } else { fallback_sql },
                    Some(raw),
                ),
            });
        }
        self.mark(EvidenceCategory::RoleMemberships, idx > 0, &errors);
    }

    async fn system_privileges(&mut self) {
        let dba_sql = "SELECT GRANTEE, PRIVILEGE, ADMIN_OPTION FROM DBA_SYS_PRIVS";
        let fallback_sql = "SELECT USERNAME, PRIVILEGE, ADMIN_OPTION FROM USER_SYS_PRIVS UNION ALL SELECT ROLE, PRIVILEGE, ADMIN_OPTION FROM ROLE_SYS_PRIVS";
        let (rs, errors) = self.query(&[dba_sql, fallback_sql]).await;
        let Some((idx, rs)) = rs else {
            self.fail(
                EvidenceCategory::ServerPermissions,
                "DBA_SYS_PRIVS / USER_SYS_PRIVS",
                errors,
            );
            return;
        };
        for row in &rs.rows {
            let (Some(subject), Some(privilege)) = (cell_str(row, 0), cell_str(row, 1)) else {
                continue;
            };
            let grant = Grant {
                subject: NativeId::new(subject),
                resource: NativeId::new(SYSTEM_RESOURCE),
                action: NativeAction::new(privilege),
                columns: Vec::new(),
                effect: Effect::Allow,
                grantor: None,
                delegable: yes(row, 2),
                is_default_acl: false,
                is_future_grant: false,
                host_scope: None,
                condition: None,
                provenance: self.provenance(
                    if idx == 0 {
                        "DBA_SYS_PRIVS"
                    } else {
                        "USER_SYS_PRIVS"
                    },
                    if idx == 0 { dba_sql } else { fallback_sql },
                    None,
                ),
            };
            self.snap.grants.push(grant);
        }
        self.mark(EvidenceCategory::ServerPermissions, idx > 0, &errors);
    }

    /// Schema-level privileges (`GRANT SELECT ANY TABLE ON SCHEMA hr`), Oracle 23ai and later.
    async fn schema_privileges(&mut self) {
        let dba_sql = "SELECT GRANTEE, PRIVILEGE, SCHEMA, ADMIN_OPTION FROM DBA_SCHEMA_PRIVS";
        let fallback_sql = "SELECT USERNAME, PRIVILEGE, SCHEMA, ADMIN_OPTION FROM USER_SCHEMA_PRIVS UNION ALL SELECT ROLE, PRIVILEGE, SCHEMA, ADMIN_OPTION FROM ROLE_SCHEMA_PRIVS";
        let (rs, errors) = self.query(&[dba_sql, fallback_sql]).await;
        let Some((idx, rs)) = rs else {
            if self.snap.engine_version.major.is_some_and(|m| m >= 23) {
                self.snap.partial_errors.push(format!(
                    "Schema privileges (DBA_SCHEMA_PRIVS) unavailable: {}",
                    errors.join("; ")
                ));
                self.snap.gaps.insert(
                    EvidenceCategory::ServerPermissions,
                    CompletenessGap::SchemaPrivilegesUnread,
                );
                self.snap.completeness.insert(
                    EvidenceCategory::ServerPermissions,
                    EvidenceCompleteness::Partial {
                        reason: "Schema-level ANY privileges could not be read.".to_string(),
                    },
                );
            }
            return;
        };
        for row in &rs.rows {
            let (Some(subject), Some(privilege), Some(schema)) =
                (cell_str(row, 0), cell_str(row, 1), cell_str(row, 2))
            else {
                continue;
            };
            self.snap.grants.push(Grant {
                subject: NativeId::new(subject),
                resource: NativeId::new(format!("schema:{schema}")),
                action: NativeAction::new(privilege),
                columns: Vec::new(),
                effect: Effect::Allow,
                grantor: None,
                delegable: yes(row, 3),
                is_default_acl: false,
                is_future_grant: false,
                host_scope: None,
                condition: None,
                provenance: self.provenance("DBA_SCHEMA_PRIVS", dba_sql, None),
            });
        }
        if idx > 0 {
            self.mark(EvidenceCategory::ServerPermissions, true, &errors);
        }
    }

    async fn object_privileges(&mut self) {
        let dba_sql = format!(
            "SELECT GRANTEE, OWNER, TABLE_NAME, PRIVILEGE, GRANTABLE, GRANTOR FROM DBA_TAB_PRIVS WHERE 1 = 1{}",
            self.owner_filter("OWNER", "DBA_USERS")
        );
        let fallback_sql = format!(
            "SELECT GRANTEE, TABLE_SCHEMA, TABLE_NAME, PRIVILEGE, GRANTABLE, GRANTOR FROM ALL_TAB_PRIVS WHERE 1 = 1{} UNION ALL SELECT ROLE, OWNER, TABLE_NAME, PRIVILEGE, GRANTABLE, NULL FROM ROLE_TAB_PRIVS WHERE COLUMN_NAME IS NULL{}",
            self.owner_filter("TABLE_SCHEMA", "ALL_USERS"),
            self.owner_filter("OWNER", "ALL_USERS")
        );
        let (rs, errors) = self.query(&[&dba_sql, &fallback_sql]).await;
        let Some((idx, rs)) = rs else {
            self.fail(
                EvidenceCategory::ObjectPermissions,
                "DBA_TAB_PRIVS / ALL_TAB_PRIVS",
                errors,
            );
            return;
        };
        for row in &rs.rows {
            let (Some(subject), Some(owner), Some(name), Some(privilege)) = (
                cell_str(row, 0),
                cell_str(row, 1),
                cell_str(row, 2),
                cell_str(row, 3),
            ) else {
                continue;
            };
            let grant = Grant {
                subject: NativeId::new(subject),
                resource: NativeId::new(format!("{owner}.{name}")),
                action: NativeAction::new(privilege),
                columns: Vec::new(),
                effect: Effect::Allow,
                grantor: cell_str(row, 5).map(NativeId::new),
                delegable: yes(row, 4),
                is_default_acl: false,
                is_future_grant: false,
                host_scope: None,
                condition: None,
                provenance: self.provenance(
                    if idx == 0 {
                        "DBA_TAB_PRIVS"
                    } else {
                        "ALL_TAB_PRIVS"
                    },
                    if idx == 0 { &dba_sql } else { &fallback_sql },
                    None,
                ),
            };
            self.snap.grants.push(grant);
        }
        self.mark(EvidenceCategory::ObjectPermissions, idx > 0, &errors);
    }

    async fn column_privileges(&mut self) {
        let dba_sql = format!(
            "SELECT GRANTEE, OWNER, TABLE_NAME, COLUMN_NAME, PRIVILEGE, GRANTABLE, GRANTOR FROM DBA_COL_PRIVS WHERE 1 = 1{}",
            self.owner_filter("OWNER", "DBA_USERS")
        );
        let fallback_sql = format!(
            "SELECT GRANTEE, TABLE_SCHEMA, TABLE_NAME, COLUMN_NAME, PRIVILEGE, GRANTABLE, GRANTOR FROM ALL_COL_PRIVS WHERE 1 = 1{} UNION ALL SELECT ROLE, OWNER, TABLE_NAME, COLUMN_NAME, PRIVILEGE, GRANTABLE, NULL FROM ROLE_TAB_PRIVS WHERE COLUMN_NAME IS NOT NULL{}",
            self.owner_filter("TABLE_SCHEMA", "ALL_USERS"),
            self.owner_filter("OWNER", "ALL_USERS")
        );
        let (rs, errors) = self.query(&[&dba_sql, &fallback_sql]).await;
        let Some((idx, rs)) = rs else {
            self.fail(
                EvidenceCategory::ColumnPermissions,
                "DBA_COL_PRIVS / ALL_COL_PRIVS",
                errors,
            );
            return;
        };
        for row in &rs.rows {
            let (Some(subject), Some(owner), Some(name), Some(column), Some(privilege)) = (
                cell_str(row, 0),
                cell_str(row, 1),
                cell_str(row, 2),
                cell_str(row, 3),
                cell_str(row, 4),
            ) else {
                continue;
            };
            self.snap.grants.push(Grant {
                subject: NativeId::new(subject),
                resource: NativeId::new(format!("{owner}.{name}")),
                action: NativeAction::new(privilege),
                columns: vec![column],
                effect: Effect::Allow,
                grantor: cell_str(row, 6).map(NativeId::new),
                delegable: yes(row, 5),
                is_default_acl: false,
                is_future_grant: false,
                host_scope: None,
                condition: None,
                provenance: self.provenance(
                    if idx == 0 {
                        "DBA_COL_PRIVS"
                    } else {
                        "ALL_COL_PRIVS"
                    },
                    if idx == 0 { &dba_sql } else { &fallback_sql },
                    None,
                ),
            });
        }
        self.mark(EvidenceCategory::ColumnPermissions, idx > 0, &errors);
    }

    async fn objects(&mut self) {
        let types = "'TABLE','VIEW','MATERIALIZED VIEW','PROCEDURE','FUNCTION','PACKAGE','SEQUENCE','SYNONYM','TYPE'";
        let limit = self.max_objects;
        let dba_sql = format!(
            "SELECT OWNER, OBJECT_NAME, OBJECT_TYPE FROM DBA_OBJECTS WHERE OBJECT_TYPE IN ({types}){} ORDER BY OWNER, OBJECT_NAME FETCH FIRST {limit} ROWS ONLY",
            self.owner_filter("OWNER", "DBA_USERS")
        );
        let fallback_sql = format!(
            "SELECT OWNER, OBJECT_NAME, OBJECT_TYPE FROM ALL_OBJECTS WHERE OBJECT_TYPE IN ({types}){} ORDER BY OWNER, OBJECT_NAME FETCH FIRST {limit} ROWS ONLY",
            self.owner_filter("OWNER", "ALL_USERS")
        );
        let (rs, errors) = self.query(&[&dba_sql, &fallback_sql]).await;
        let Some((idx, rs)) = rs else {
            self.fail(
                EvidenceCategory::Ownership,
                "DBA_OBJECTS / ALL_OBJECTS",
                errors,
            );
            return;
        };
        let truncated = rs.rows.len() >= limit;
        let mut by_id: BTreeMap<String, Resource> = BTreeMap::new();
        let mut owners = BTreeSet::new();
        for row in &rs.rows {
            let (Some(owner), Some(name), Some(otype)) =
                (cell_str(row, 0), cell_str(row, 1), cell_str(row, 2))
            else {
                continue;
            };
            let kind = match otype.as_str() {
                "VIEW" => ResourceKind::View,
                "MATERIALIZED VIEW" => ResourceKind::MaterializedView,
                "PROCEDURE" | "PACKAGE" => ResourceKind::Procedure,
                "FUNCTION" => ResourceKind::Function,
                "SEQUENCE" => ResourceKind::Sequence,
                "SYNONYM" => ResourceKind::Synonym,
                "TYPE" => ResourceKind::Type,
                _ => ResourceKind::Table,
            };
            let id = format!("{owner}.{name}");
            // A materialized view also appears as its container TABLE; keep the MV entry.
            if by_id
                .get(&id)
                .is_some_and(|r| r.kind == ResourceKind::MaterializedView)
            {
                continue;
            }
            owners.insert(owner.clone());
            let security_mode =
                (kind == ResourceKind::View).then(|| ExecutionSecurityMode::Definer {
                    run_as: NativeId::new(&owner),
                    roles_disabled: true,
                });
            by_id.insert(
                id.clone(),
                Resource {
                    id: NativeId::new(&id),
                    display_name: id.clone(),
                    kind,
                    scope: self.snap.scope.clone(),
                    parent: Some(NativeId::new(format!("schema:{owner}"))),
                    attributes: ResourceAttributes {
                        owner: Some(NativeId::new(&owner)),
                        security_mode,
                        ..Default::default()
                    },
                    provenance: self.provenance(
                        if idx == 0 {
                            "DBA_OBJECTS"
                        } else {
                            "ALL_OBJECTS"
                        },
                        if idx == 0 { &dba_sql } else { &fallback_sql },
                        Some(format!("OBJECT_TYPE={otype}")),
                    ),
                },
            );
        }

        // AUTHID of top-level PL/SQL units.
        let auth_sql = format!(
            "SELECT OWNER, OBJECT_NAME, AUTHID FROM {} WHERE PROCEDURE_NAME IS NULL AND OBJECT_TYPE IN ('PROCEDURE','FUNCTION','PACKAGE'){}",
            if idx == 0 {
                "DBA_PROCEDURES"
            } else {
                "ALL_PROCEDURES"
            },
            self.owner_filter("OWNER", if idx == 0 { "DBA_USERS" } else { "ALL_USERS" })
        );
        let (auth, auth_errors) = self.query(&[&auth_sql]).await;
        if let Some((_, auth)) = &auth {
            for row in &auth.rows {
                let (Some(owner), Some(name), Some(authid)) =
                    (cell_str(row, 0), cell_str(row, 1), cell_str(row, 2))
                else {
                    continue;
                };
                if let Some(res) = by_id.get_mut(&format!("{owner}.{name}")) {
                    res.attributes.security_mode =
                        Some(if authid.eq_ignore_ascii_case("CURRENT_USER") {
                            ExecutionSecurityMode::Invoker
                        } else {
                            ExecutionSecurityMode::Definer {
                                run_as: NativeId::new(&owner),
                                roles_disabled: true,
                            }
                        });
                }
            }
        }

        // Dependencies of views and PL/SQL units on collected objects.
        let dep_sql = format!(
            "SELECT OWNER, NAME, REFERENCED_OWNER, REFERENCED_NAME FROM {} WHERE TYPE IN ('VIEW','PROCEDURE','FUNCTION','PACKAGE','PACKAGE BODY','MATERIALIZED VIEW') AND REFERENCED_TYPE IN ('TABLE','VIEW','MATERIALIZED VIEW','PROCEDURE','FUNCTION','PACKAGE','SEQUENCE','TYPE') AND NOT (OWNER = REFERENCED_OWNER AND NAME = REFERENCED_NAME){}",
            if idx == 0 {
                "DBA_DEPENDENCIES"
            } else {
                "ALL_DEPENDENCIES"
            },
            self.owner_filter("OWNER", if idx == 0 { "DBA_USERS" } else { "ALL_USERS" })
        );
        let (deps, dep_errors) = self.query(&[&dep_sql]).await;
        if let Some((_, deps)) = &deps {
            for row in &deps.rows {
                let (Some(owner), Some(name), Some(ref_owner), Some(ref_name)) = (
                    cell_str(row, 0),
                    cell_str(row, 1),
                    cell_str(row, 2),
                    cell_str(row, 3),
                ) else {
                    continue;
                };
                let dep_id = NativeId::new(format!("{ref_owner}.{ref_name}"));
                // Dependencies on objects outside the collected set (for example SYS
                // packages reached through PUBLIC synonyms) cannot be checked.
                if !by_id.contains_key(dep_id.as_str()) {
                    continue;
                }
                if let Some(res) = by_id.get_mut(&format!("{owner}.{name}"))
                    && !res.attributes.dependencies.contains(&dep_id)
                {
                    res.attributes.dependencies.push(dep_id);
                }
            }
        }

        for owner in owners {
            self.snap.resources.push(Resource {
                id: NativeId::new(format!("schema:{owner}")),
                display_name: owner.clone(),
                kind: ResourceKind::Schema,
                scope: self.snap.scope.clone(),
                parent: None,
                attributes: ResourceAttributes {
                    owner: Some(NativeId::new(&owner)),
                    ..Default::default()
                },
                provenance: None,
            });
        }
        self.snap.resources.extend(by_id.into_values());

        if truncated {
            self.snap.partial_errors.push(format!(
                "Object discovery stopped at {limit} objects; ownership of further objects is unknown."
            ));
            self.snap.gaps.insert(
                EvidenceCategory::Ownership,
                CompletenessGap::ObjectLimit { limit },
            );
            self.snap.completeness.insert(
                EvidenceCategory::Ownership,
                EvidenceCompleteness::Partial {
                    reason: format!("Object list truncated at {limit} entries."),
                },
            );
        } else {
            self.mark(EvidenceCategory::Ownership, idx > 0, &errors);
        }
        let mut routine_errors = auth_errors;
        routine_errors.extend(dep_errors);
        if auth.is_none() || deps.is_none() {
            self.fail(
                EvidenceCategory::RoutinesAndViews,
                "DBA_PROCEDURES / DBA_DEPENDENCIES",
                routine_errors,
            );
        } else {
            self.mark(EvidenceCategory::RoutinesAndViews, idx > 0, &errors);
        }
    }

    async fn vpd_policies(&mut self) {
        let cols = "OBJECT_OWNER, OBJECT_NAME, POLICY_NAME, PF_OWNER, PACKAGE, FUNCTION, SEL, INS, UPD, DEL, CHK_OPTION, ENABLE";
        let dba_sql = format!("SELECT {cols} FROM DBA_POLICIES");
        let fallback_sql = format!("SELECT {cols} FROM ALL_POLICIES");
        let (rs, errors) = self.query(&[&dba_sql, &fallback_sql]).await;
        let Some((idx, rs)) = rs else {
            self.fail(
                EvidenceCategory::RowPolicies,
                "DBA_POLICIES / ALL_POLICIES",
                errors,
            );
            return;
        };
        for row in &rs.rows {
            let (Some(own), Some(obj), Some(pname)) =
                (cell_str(row, 0), cell_str(row, 1), cell_str(row, 2))
            else {
                continue;
            };
            let fn_owner = cell_str(row, 3).unwrap_or_default();
            let func = match (cell_str(row, 4), cell_str(row, 5)) {
                (Some(pkg), Some(f)) => format!("{fn_owner}.{pkg}.{f}"),
                (None, Some(f)) => format!("{fn_owner}.{f}"),
                _ => fn_owner,
            };
            let commands = vpd_commands(yes(row, 6), yes(row, 7), yes(row, 8), yes(row, 9));
            let update_check = yes(row, 10);
            let enabled = yes(row, 11);
            for command in commands {
                let suffix = match command {
                    PolicyCommand::All => String::new(),
                    other => format!(":{other:?}").to_ascii_lowercase(),
                };
                let writes = matches!(
                    command,
                    PolicyCommand::All | PolicyCommand::Insert | PolicyCommand::Update
                );
                self.snap.policies.push(PolicyRule {
                    id: NativeId::new(format!("vpd:{own}.{obj}:{pname}{suffix}")),
                    name: pname.clone(),
                    resource: NativeId::new(format!("{own}.{obj}")),
                    enabled,
                    modality: PolicyModality::Restrictive,
                    command,
                    sql_server_kind: None,
                    target_roles: Vec::new(),
                    using_predicate: Some(format!("/* VPD PL/SQL function {func} */")),
                    check_predicate: (update_check && writes)
                        .then(|| format!("/* UPDATE_CHECK via {func} */")),
                    context_requirements: vec!["SYS_CONTEXT".to_string()],
                    provenance: self.provenance(
                        if idx == 0 {
                            "DBA_POLICIES"
                        } else {
                            "ALL_POLICIES"
                        },
                        if idx == 0 { &dba_sql } else { &fallback_sql },
                        None,
                    ),
                });
            }
        }
        self.mark(EvidenceCategory::RowPolicies, idx > 0, &errors);
    }

    async fn redaction(&mut self) {
        let sql =
            "SELECT OBJECT_OWNER, OBJECT_NAME, COLUMN_NAME, FUNCTION_TYPE FROM REDACTION_COLUMNS";
        let (rs, errors) = self.query(&[sql]).await;
        let Some((_, rs)) = rs else {
            self.fail(EvidenceCategory::ColumnMasks, "REDACTION_COLUMNS", errors);
            return;
        };
        for row in &rs.rows {
            if let (Some(own), Some(obj), Some(col), Some(ftype)) = (
                cell_str(row, 0),
                cell_str(row, 1),
                cell_str(row, 2),
                cell_str(row, 3),
            ) {
                self.snap.masks.push(MaskingRule {
                    id: NativeId::new(format!("redact:{own}.{obj}.{col}")),
                    resource: NativeId::new(format!("{own}.{obj}")),
                    column: col,
                    kind: MaskKind::OracleRedaction,
                    mask_expression: ftype,
                    unmask_action: Some(NativeAction::new("EXEMPT REDACTION POLICY")),
                    unmask_roles: Vec::new(),
                    requires_client_key: false,
                    provenance: self.provenance("REDACTION_COLUMNS", sql, None),
                });
            }
        }
        self.snap.completeness.insert(
            EvidenceCategory::ColumnMasks,
            EvidenceCompleteness::Complete,
        );
    }

    /// SYSDBA / SYSOPER etc. only apply to `AS SYSDBA` connections; recorded as evidence.
    async fn administrative_privileges(&mut self) {
        const ALL: [&str; 6] = ["SYSDBA", "SYSOPER", "SYSASM", "SYSBACKUP", "SYSDG", "SYSKM"];
        let full =
            "SELECT USERNAME, SYSDBA, SYSOPER, SYSASM, SYSBACKUP, SYSDG, SYSKM FROM V$PWFILE_USERS";
        // Before 12c the view has only the first two or three of these columns.
        let basic = "SELECT USERNAME, SYSDBA, SYSOPER FROM V$PWFILE_USERS";
        let (rs, errors) = self.query(&[full, basic]).await;
        let read = rs.as_ref().map(|(idx, _)| *idx);
        if read != Some(0) {
            self.snap.note_unread(
                EvidenceCategory::ServerPermissions,
                "V$PWFILE_USERS",
                &distinct(&errors),
            );
        }
        let Some((_, rs)) = rs else {
            return;
        };
        let sql = if read == Some(0) { full } else { basic };
        for row in &rs.rows {
            let Some(user) = cell_str(row, 0) else {
                continue;
            };
            for (n, privilege) in ALL.into_iter().enumerate() {
                if cell_str(row, n + 1).is_some_and(|v| v.eq_ignore_ascii_case("TRUE")) {
                    self.snap.grants.push(Grant {
                        subject: NativeId::new(&user),
                        resource: NativeId::new(SYSTEM_RESOURCE),
                        action: NativeAction::new(privilege),
                        columns: Vec::new(),
                        effect: Effect::Allow,
                        grantor: None,
                        delegable: false,
                        is_default_acl: false,
                        is_future_grant: false,
                        host_scope: None,
                        condition: Some(format!("AS {privilege} connections only")),
                        provenance: self.provenance("V$PWFILE_USERS", sql, None),
                    });
                }
            }
        }
    }
}

/// Maps DBA_POLICIES SEL/INS/UPD/DEL flags to policy commands. All four collapse to `All`;
/// a policy with only IDX (CREATE INDEX) set yields nothing relevant to DML.
fn vpd_commands(sel: bool, ins: bool, upd: bool, del: bool) -> Vec<PolicyCommand> {
    if sel && ins && upd && del {
        return vec![PolicyCommand::All];
    }
    let mut out = Vec::new();
    if sel {
        out.push(PolicyCommand::Select);
    }
    if ins {
        out.push(PolicyCommand::Insert);
    }
    if upd {
        out.push(PolicyCommand::Update);
    }
    if del {
        out.push(PolicyCommand::Delete);
    }
    out
}

// ---------------------------------------------------------------------------
// Evaluation
// ---------------------------------------------------------------------------

/// `SET ROLE ALL` enables directly granted roles except password-protected and
/// package/externally enabled ones.
fn oracle_set_role_all_allowed(snapshot: &SecuritySnapshot, edge: &Membership) -> bool {
    edge.options.can_set_role
        && !matches!(
            role_auth_type(snapshot, &edge.role).as_deref(),
            Some("PASSWORD")
        )
}

fn role_auth_type(snapshot: &SecuritySnapshot, role: &NativeId) -> Option<String> {
    let raw = snapshot
        .principal(role)?
        .provenance
        .as_ref()?
        .raw_detail
        .as_ref()?;
    raw.split(';')
        .find_map(|part| part.trim().strip_prefix("AUTHENTICATION_TYPE="))
        .map(|s| s.trim().to_string())
}

/// Why a grant held through a role that is not enabled by default does not apply yet, and how
/// that role gets enabled (plain, password-protected, secure application or external role).
fn role_not_enabled_note(snapshot: &SecuritySnapshot, g: &Grant, role: &NativeId) -> SimText {
    match role_auth_type(snapshot, role).as_deref() {
        Some("PASSWORD") => sim_text!(
            "services.security_simulator.oracle.limitation.role_not_enabled_needs_password",
            "{action} on {resource} is held through role '{holder}', which is not enabled by default; it needs SET ROLE {role} IDENTIFIED BY <password>.",
            action = g.action,
            resource = g.resource,
            holder = g.subject,
            role = role
        ),
        Some("APPLICATION") => sim_text!(
            "services.security_simulator.oracle.limitation.role_not_enabled_needs_package",
            "{action} on {resource} is held through role '{holder}', which is not enabled by default; it needs its authorizing PL/SQL package to call DBMS_SESSION.SET_ROLE('{role}').",
            action = g.action,
            resource = g.resource,
            holder = g.subject,
            role = role
        ),
        Some("EXTERNAL") | Some("GLOBAL") => sim_text!(
            "services.security_simulator.oracle.limitation.role_not_enabled_needs_directory",
            "{action} on {resource} is held through role '{holder}', which is not enabled by default; it needs the external/enterprise directory to enable {role}.",
            action = g.action,
            resource = g.resource,
            holder = g.subject,
            role = role
        ),
        _ => sim_text!(
            "services.security_simulator.oracle.limitation.role_not_enabled_needs_set_role",
            "{action} on {resource} is held through role '{holder}', which is not enabled by default; it needs SET ROLE {role}.",
            action = g.action,
            resource = g.resource,
            holder = g.subject,
            role = role
        ),
    }
}

fn normalize_action(action: &NativeAction) -> String {
    action
        .as_str()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_uppercase()
}

const OBJECT_PRIVILEGES: &[&str] = &[
    "ALTER",
    "DEBUG",
    "DELETE",
    "EXECUTE",
    "FLASHBACK",
    "INDEX",
    "INHERIT PRIVILEGES",
    "INHERIT REMOTE PRIVILEGES",
    "INSERT",
    "KEEP SEQUENCE",
    "MERGE VIEW",
    "ON COMMIT REFRESH",
    "QUERY REWRITE",
    "READ",
    "REFERENCES",
    "SELECT",
    "TRANSLATE SQL",
    "UNDER",
    "UPDATE",
    "USE",
    "WRITE",
];

fn is_object_privilege(action: &str) -> bool {
    OBJECT_PRIVILEGES.contains(&action)
}

/// Leading keyword of every Oracle system / administrative privilege name.
const SYSTEM_PRIVILEGE_VERBS: &[&str] = &[
    "ADMINISTER",
    "ADVISOR",
    "ALTER",
    "ANALYZE",
    "AUDIT",
    "BACKUP",
    "BECOME",
    "CHANGE",
    "COMMENT",
    "CREATE",
    "DEBUG",
    "DELETE",
    "DEQUEUE",
    "DROP",
    "ENQUEUE",
    "EXECUTE",
    "EXEMPT",
    "EXPORT",
    "FLASHBACK",
    "FORCE",
    "GRANT",
    "IMPORT",
    "INHERIT",
    "INSERT",
    "KEEP",
    "LOCK",
    "LOGMINING",
    "MANAGE",
    "MERGE",
    "ON",
    "PURGE",
    "QUERY",
    "READ",
    "REDEFINE",
    "RESTRICTED",
    "RESUMABLE",
    "SELECT",
    "SET",
    "SYSASM",
    "SYSBACKUP",
    "SYSDBA",
    "SYSDG",
    "SYSKM",
    "SYSOPER",
    "SYSRAC",
    "TEXT",
    "TRANSLATE",
    "UNDER",
    "UNLIMITED",
    "UPDATE",
    "USE",
];

/// System privilege names are 1-6 upper-case words led by a known verb; nothing
/// else (quotes, punctuation, comments) can reach a rendered script.
fn is_system_privilege_name(action: &str) -> bool {
    let words: Vec<&str> = action.split(' ').collect();
    !words.is_empty()
        && words.len() <= 6
        && words
            .iter()
            .all(|w| !w.is_empty() && w.chars().all(|c| c.is_ascii_uppercase() || c == '_'))
        && SYSTEM_PRIVILEGE_VERBS.contains(&words[0])
}

/// ANY system privileges (and their schema-level forms) that cover `action` on an object of `kind`.
fn any_privileges_for(action: &str, kind: Option<ResourceKind>) -> &'static [&'static str] {
    use ResourceKind as K;
    match (action, kind) {
        ("SELECT", Some(K::Sequence)) => &["SELECT ANY SEQUENCE"],
        ("SELECT", _) => &["SELECT ANY TABLE", "READ ANY TABLE"],
        ("READ", _) => &["READ ANY TABLE", "SELECT ANY TABLE"],
        ("INSERT", _) => &["INSERT ANY TABLE"],
        ("UPDATE", _) => &["UPDATE ANY TABLE"],
        ("DELETE", _) => &["DELETE ANY TABLE"],
        ("EXECUTE", Some(K::Type)) => &["EXECUTE ANY TYPE"],
        ("EXECUTE", _) => &["EXECUTE ANY PROCEDURE"],
        ("ALTER", Some(K::Procedure | K::Function)) => &["ALTER ANY PROCEDURE"],
        ("ALTER", Some(K::Sequence)) => &["ALTER ANY SEQUENCE"],
        ("ALTER", Some(K::Type)) => &["ALTER ANY TYPE"],
        ("ALTER", _) => &["ALTER ANY TABLE"],
        ("INDEX", _) => &["CREATE ANY INDEX"],
        ("FLASHBACK", _) => &["FLASHBACK ANY TABLE"],
        ("DEBUG", _) => &["DEBUG ANY PROCEDURE"],
        ("REFERENCES", _) => &[],
        _ => &[],
    }
}

/// Object privilege a definer/invoker needs on a dependency of the given kind.
fn required_dependency_action(kind: Option<ResourceKind>) -> &'static str {
    match kind {
        Some(ResourceKind::Procedure | ResourceKind::Function | ResourceKind::Type) => "EXECUTE",
        _ => "SELECT",
    }
}

fn owner_of(snapshot: &SecuritySnapshot, resource: &NativeId) -> Option<NativeId> {
    if let Some(owner) = snapshot
        .resource(resource)
        .and_then(|r| r.attributes.owner.clone())
    {
        return Some(owner);
    }
    let s = resource.as_str();
    if s.starts_with("schema:") || s == SYSTEM_RESOURCE {
        return None;
    }
    s.split_once('.').map(|(owner, _)| NativeId::new(owner))
}

enum GrantMatch {
    /// The grant covers the request completely.
    Full(SimText),
    /// The grant covers only some columns of the object.
    ColumnScoped(SimText),
}

/// Whether one grant (ignoring who holds it) covers the request.
fn grant_match(
    g: &Grant,
    resource: &NativeId,
    action: &str,
    owner: Option<&NativeId>,
    kind: Option<ResourceKind>,
    column: Option<&str>,
) -> Option<GrantMatch> {
    if g.effect != Effect::Allow {
        return None;
    }
    let g_action = normalize_action(&g.action);
    // Administrative privileges only apply to AS SYSDBA / AS SYSOPER connections.
    if g.resource.as_str() == SYSTEM_RESOURCE && matches!(g_action.as_str(), "SYSDBA" | "SYSOPER") {
        return None;
    }
    if &g.resource == resource {
        let action_ok = g_action == action || (action == "SELECT" && g_action == "READ");
        if !action_ok {
            return None;
        }
        let via_read = g_action != action;
        if g.columns.is_empty() {
            return Some(GrantMatch::Full(if via_read {
                sim_text!(
                    "services.security_simulator.oracle.explanation.object_privilege_read_allows_queries_but",
                    "Object privilege READ on {resource} (allows queries but not SELECT ... FOR UPDATE)",
                    resource = resource
                )
            } else {
                sim_text!(
                    "services.security_simulator.oracle.explanation.object_privilege",
                    "Object privilege {privilege} on {resource}",
                    privilege = g_action,
                    resource = resource
                )
            }));
        }
        let cols = g.columns.join(", ");
        return match column {
            Some(c) if g.columns.iter().any(|gc| gc.eq_ignore_ascii_case(c)) => {
                Some(GrantMatch::Full(sim_text!(
                    "services.security_simulator.oracle.explanation.column_privilege",
                    "Column privilege {privilege} ({columns}) on {resource}",
                    privilege = g_action,
                    columns = cols,
                    resource = resource
                )))
            }
            Some(_) => None,
            None => Some(GrantMatch::ColumnScoped(sim_text!(
                "services.security_simulator.oracle.explanation.column_privilege_limited",
                "Column privilege {privilege} limited to ({columns}) on {resource}",
                privilege = g_action,
                columns = cols,
                resource = resource
            ))),
        };
    }
    if g.resource.as_str() == SYSTEM_RESOURCE {
        // A request for a system privilege itself (CREATE SESSION, CREATE TABLE ...).
        if g_action == action && !is_object_privilege(action) {
            return Some(GrantMatch::Full(sim_text!(
                "services.security_simulator.oracle.explanation.system_privilege",
                "System privilege {privilege}",
                privilege = g_action
            )));
        }
        if !is_object_privilege(action) {
            return None;
        }
        let owner_is_sys = owner.is_some_and(|o| o.as_str() == "SYS");
        if owner_is_sys {
            // O7_DICTIONARY_ACCESSIBILITY is FALSE: ANY privileges skip SYS objects.
            return (matches!(action, "SELECT" | "READ") && g_action == "SELECT ANY DICTIONARY")
                .then(|| {
                    GrantMatch::Full(sim_text!(
                        "services.security_simulator.oracle.explanation.system_privilege_select_dictionary",
                        "System privilege SELECT ANY DICTIONARY"
                    ))
                });
        }
        if any_privileges_for(action, kind).contains(&g_action.as_str()) {
            return Some(GrantMatch::Full(sim_text!(
                "services.security_simulator.oracle.explanation.system_privilege",
                "System privilege {privilege}",
                privilege = g_action
            )));
        }
        return None;
    }
    if let (Some(schema), Some(owner)) = (g.resource.as_str().strip_prefix("schema:"), owner)
        && schema == owner.as_str()
        && owner.as_str() != "SYS"
        && is_object_privilege(action)
        && any_privileges_for(action, kind).contains(&g_action.as_str())
    {
        return Some(GrantMatch::Full(sim_text!(
            "services.security_simulator.oracle.explanation.schema_privilege_schema",
            "Schema privilege {privilege} ON SCHEMA {schema}",
            privilege = g_action,
            schema = schema
        )));
    }
    None
}

/// Matches `name` against snapshot principals exactly, then case-insensitively, then by Oracle folding.
fn resolve_principal(snapshot: &SecuritySnapshot, name: &NativeId) -> NativeId {
    if snapshot.principal(name).is_some() {
        return name.clone();
    }
    let matches: Vec<&Principal> = snapshot
        .principals
        .iter()
        .filter(|p| p.id.as_str().eq_ignore_ascii_case(name.as_str()))
        .collect();
    if matches.len() == 1 {
        return matches[0].id.clone();
    }
    NativeId::new(oracle_fold(name.as_str()))
}

/// Resolves a typed `owner.object` to the catalog's stored name: exact match,
/// then a unique case-insensitive match, then Oracle's unquoted-name folding.
fn resolve_resource(snapshot: &SecuritySnapshot, id: &NativeId) -> NativeId {
    let known = |candidate: &str| {
        snapshot
            .resources
            .iter()
            .any(|r| r.id.as_str() == candidate)
            || snapshot
                .grants
                .iter()
                .any(|g| g.resource.as_str() == candidate)
    };
    if known(id.as_str()) {
        return id.clone();
    }
    let matches: Vec<&Resource> = snapshot
        .resources
        .iter()
        .filter(|r| r.id.as_str().eq_ignore_ascii_case(id.as_str()))
        .collect();
    if matches.len() == 1 {
        return matches[0].id.clone();
    }
    if id.as_str().starts_with("schema:") || id.as_str() == SYSTEM_RESOURCE {
        return id.clone();
    }
    NativeId::new(
        id.as_str()
            .split('.')
            .map(oracle_fold)
            .collect::<Vec<_>>()
            .join("."),
    )
}

/// Oracle stores unquoted identifiers in upper case. A name typed entirely in
/// lower case that is a valid unquoted identifier is folded; anything else
/// (mixed case, special characters) is taken as the exact stored name.
fn oracle_fold(name: &str) -> String {
    // Written in double quotes, a name is exact. No Oracle name can contain one.
    if let Some(exact) = name
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
    {
        return exact.to_string();
    }
    let mut chars = name.chars();
    let valid_unquoted = chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '$' | '#'))
        && name.len() <= 128;
    if valid_unquoted && !name.chars().any(|c| c.is_ascii_uppercase()) {
        name.to_ascii_uppercase()
    } else {
        name.to_string()
    }
}

/// The ` ON ...` clause and canonical privilege name of a hypothetical grant.
enum PrivilegeTarget {
    System { action: String },
    Schema { action: String, schema: String },
    Object { action: String, object: String },
}

impl PrivilegeTarget {
    fn action(&self) -> &str {
        match self {
            Self::System { action } | Self::Schema { action, .. } | Self::Object { action, .. } => {
                action
            }
        }
    }

    fn on_clause(&self) -> Result<String, UnsupportedChange> {
        let map_q = |r: Result<String, ProbeError>| {
            r.map_err(|e| UnsupportedChange {
                reason: SimText::raw(e.to_string()),
            })
        };
        Ok(match self {
            Self::System { .. } => String::new(),
            Self::Schema { schema, .. } => {
                format!(
                    " ON SCHEMA {}",
                    map_q(quote_ansi_ident(&oracle_fold(schema)))?
                )
            }
            Self::Object { object, .. } => {
                // Unquoted parts fold to upper case like Oracle does; quoted parts stay as written.
                let folded: Vec<String> = split_qualified_parts(object)
                    .into_iter()
                    .map(|p| {
                        if p.quoted {
                            p.text
                        } else {
                            oracle_fold(&p.text)
                        }
                    })
                    .collect();
                format!(" ON {}", map_q(quote_ansi_parts(&folded))?)
            }
        })
    }
}

/// Validates the privilege keyword against Oracle's privilege vocabulary.
fn privilege_target(
    resource: &NativeId,
    action: &NativeAction,
) -> Result<PrivilegeTarget, UnsupportedChange> {
    let action = normalize_action(action);
    let action = if action == "ALL PRIVILEGES" {
        "ALL".to_string()
    } else {
        action
    };
    let res = resource.as_str();
    if res.eq_ignore_ascii_case(SYSTEM_RESOURCE) {
        if !is_system_privilege_name(&action) || is_object_privilege(&action) {
            return Err(UnsupportedChange {
                reason: sim_text!(
                    "services.security_simulator.oracle.unsupported.not_oracle_system_privilege",
                    "'{action}' is not an Oracle system privilege.",
                    action = action
                ),
            });
        }
        return Ok(PrivilegeTarget::System { action });
    }
    if let Some(schema) = res.strip_prefix("schema:") {
        if !(is_system_privilege_name(&action) && action.contains(" ANY ")) {
            return Err(UnsupportedChange {
                reason: sim_text!(
                    "services.security_simulator.oracle.unsupported.not_oracle_schema_privilege",
                    "'{action}' is not an Oracle schema (ANY) privilege.",
                    action = action
                ),
            });
        }
        return Ok(PrivilegeTarget::Schema {
            action,
            schema: schema.to_string(),
        });
    }
    if action != "ALL" && !is_object_privilege(&action) {
        return Err(UnsupportedChange {
            reason: sim_text!(
                "services.security_simulator.oracle.unsupported.not_oracle_object_privilege",
                "'{action}' is not an Oracle object privilege.",
                action = action
            ),
        });
    }
    super::validate_no_nul(res).map_err(|e| UnsupportedChange {
        reason: SimText::raw(e.to_string()),
    })?;
    Ok(PrivilegeTarget::Object {
        action,
        object: res.to_string(),
    })
}

fn evaluate_inner(
    snapshot: &SecuritySnapshot,
    request: &AccessRequest,
    stack: &mut Vec<NativeId>,
) -> Decision {
    let mut d = Decision::unknown(request);
    let principal_id = resolve_principal(snapshot, &request.principal);
    let resource_id = resolve_resource(snapshot, &request.resource);
    let action = normalize_action(&request.action);

    // AC23: ALTER SESSION SET CURRENT_SCHEMA only changes unqualified name resolution, never identity.
    if let Some(cs) = &request.session.current_schema
        && !cs.eq_ignore_ascii_case(principal_id.as_str())
    {
        d.evidence.push(Evidence {
            category: EvidenceCategory::SessionContext,
            summary: sim_text!(
                "services.security_simulator.oracle.evidence.current_schema_set_oracle_changes_default",
                "CURRENT_SCHEMA is set to '{schema}'; Oracle changes default object name resolution only and confers zero privileges of schema '{schema}' to '{principal}'.",
                schema = cs,
                principal = principal_id
            ),
            source: "USERENV.CURRENT_SCHEMA".to_string(),
            is_runtime_observed: false,
        });
    }

    let roles = session_roles(snapshot, &principal_id, &request.session, |edge| {
        oracle_set_role_all_allowed(snapshot, edge)
    });
    d.active_roles = roles.active_ids();
    d.activatable_roles = roles.activatable_ids();

    let Some(principal) = snapshot.principal(&principal_id) else {
        d.limitations.push(sim_text!(
            "services.security_simulator.oracle.limitation.oracle_user_role_not_found_snapshot",
            "Oracle user/role '{principal}' not found in snapshot.",
            principal = request.principal
        ));
        return d;
    };

    if principal.attributes.is_disabled {
        d.authorization = Outcome::Denied;
        d.row_access = DataOutcome::NoRows;
        d.column_access = DataOutcome::NotApplicable;
        d.write_check_access = DataOutcome::NoRows;
        d.rejected_paths.push(RejectedPath {
            chain: vec![principal_id.clone()],
            reason: sim_text!(
                "services.security_simulator.oracle.reason.oracle_account_locked",
                "Oracle account is LOCKED."
            ),
        });
        return d;
    }

    if principal.attributes.is_superuser {
        d.authorization = Outcome::Allowed;
        d.row_access = DataOutcome::FullRows;
        d.column_access = DataOutcome::FullRows;
        d.write_check_access = DataOutcome::FullRows;
        d.delegable = true;
        d.winning_paths.push(GrantPath {
            chain: vec![principal_id.clone()],
            grant_resource: resource_id.clone(),
            grant_action: request.action.clone(),
            effect: Effect::Allow,
            delegable: true,
            explanation: sim_text!(
                "services.security_simulator.oracle.explanation.sys_bypasses_privilege_checks_vpd_data",
                "SYS bypasses privilege checks, VPD and Data Redaction."
            ),
        });
        return d;
    }

    let resource = snapshot.resource(&resource_id);
    let kind = resource.map(|r| r.kind);
    let owner = owner_of(snapshot, &resource_id);
    let object_action = is_object_privilege(&action) && resource_id.as_str() != SYSTEM_RESOURCE;

    let mut full: Vec<GrantPath> = Vec::new();
    let mut conditional: Vec<(GrantPath, SimText)> = Vec::new();

    if object_action && owner.as_ref() == Some(&principal_id) {
        full.push(GrantPath {
            chain: vec![principal_id.clone()],
            grant_resource: resource_id.clone(),
            grant_action: request.action.clone(),
            effect: Effect::Allow,
            delegable: true,
            explanation: sim_text!(
                "services.security_simulator.oracle.explanation.authenticated_schema_owner_holds_every_privilege",
                "Authenticated schema owner holds every privilege on owned objects."
            ),
        });
    }

    let subject_state = |subject: &NativeId| -> Option<(bool, Vec<NativeId>)> {
        if subject.as_str() == PUBLIC {
            return Some((true, vec![principal_id.clone(), subject.clone()]));
        }
        if let Some(path) = roles.active.get(subject) {
            return Some((true, path.clone()));
        }
        roles.activatable.get(subject).map(|p| (false, p.clone()))
    };

    for g in &snapshot.grants {
        let Some((active, chain)) = subject_state(&g.subject) else {
            continue;
        };
        let Some(m) = grant_match(
            g,
            &resource_id,
            &action,
            owner.as_ref(),
            kind,
            request.column.as_deref(),
        ) else {
            continue;
        };
        let (explanation, column_scoped) = match m {
            GrantMatch::Full(e) => (e, false),
            GrantMatch::ColumnScoped(e) => (e, true),
        };
        let path = GrantPath {
            chain: chain.clone(),
            grant_resource: g.resource.clone(),
            grant_action: g.action.clone(),
            effect: Effect::Allow,
            delegable: g.delegable,
            explanation: explanation.clone(),
        };
        if !active {
            let role = chain.get(1).cloned().unwrap_or_else(|| g.subject.clone());
            let why = role_not_enabled_note(snapshot, g, &role);
            conditional.push((path, why));
        } else if column_scoped {
            conditional.push((
                path,
                sim_text!(
                    "services.security_simulator.oracle.limitation.column_scoped_grant_needs_named_columns",
                    "{action} on {resource} covers only some columns; the statement succeeds only when it names those columns.",
                    action = g.action,
                    resource = g.resource
                ),
            ));
        } else {
            full.push(path);
        }
    }

    // The DBA role holds every ANY privilege; trust it when system privileges were not readable.
    let server_perms_incomplete = snapshot
        .completeness
        .get(&EvidenceCategory::ServerPermissions)
        .is_some_and(|c| !c.is_complete());
    if full.is_empty()
        && server_perms_incomplete
        && object_action
        && owner.as_ref().is_none_or(|o| o.as_str() != "SYS")
        && let Some(path) = roles.active.get(&NativeId::new("DBA"))
    {
        full.push(GrantPath {
            chain: path.clone(),
            grant_resource: NativeId::new(SYSTEM_RESOURCE),
            grant_action: request.action.clone(),
            effect: Effect::Allow,
            delegable: false,
            explanation: sim_text!(
                "services.security_simulator.oracle.explanation.dba_role_holds_system_privileges_dba",
                "DBA role (holds the ANY system privileges; DBA_SYS_PRIVS not readable)."
            ),
        });
    }

    let has_active_system_privilege = |name: &str| {
        snapshot.grants.iter().any(|g| {
            g.resource.as_str() == SYSTEM_RESOURCE
                && normalize_action(&g.action) == name
                && subject_state(&g.subject).is_some_and(|(active, _)| active)
        })
    };

    if snapshot.grants.iter().any(|g| {
        g.subject == principal_id
            && g.resource.as_str() == SYSTEM_RESOURCE
            && matches!(normalize_action(&g.action).as_str(), "SYSDBA" | "SYSOPER")
    }) {
        d.evidence.push(Evidence {
            category: EvidenceCategory::ServerPermissions,
            summary: sim_text!(
                "services.security_simulator.oracle.evidence.password_file_may_connect_sysdba_sysoper",
                "'{principal_id}' is in the password file and may connect AS SYSDBA/SYSOPER, which runs as SYS/PUBLIC rather than this account; this verdict is for a normal session.",
                principal_id = principal_id
            ),
            source: "V$PWFILE_USERS".to_string(),
            is_runtime_observed: false,
        });
    }

    let incomplete = |cat: EvidenceCategory, required: bool| match snapshot.completeness.get(&cat) {
        Some(c) => !c.is_complete(),
        None => required,
    };
    let evidence_missing = incomplete(EvidenceCategory::ObjectPermissions, true)
        || incomplete(EvidenceCategory::RoleMemberships, true)
        || incomplete(EvidenceCategory::ServerPermissions, false)
        || (request.column.is_some() && incomplete(EvidenceCategory::ColumnPermissions, false));
    // Grants on Oracle-maintained schemas are skipped unless system objects were collected.
    let uncollected_system_object = object_action
        && resource.is_none()
        && owner
            .as_ref()
            .and_then(|o| snapshot.principal(o))
            .is_some_and(|p| p.attributes.is_fixed_role);

    d.authorization = if !full.is_empty() {
        Outcome::Allowed
    } else if !conditional.is_empty() {
        Outcome::Conditional
    } else if evidence_missing {
        d.limitations.push(
            sim_text!(
                "services.security_simulator.oracle.limitation.some_privilege_role_dictionary_views_not",
                "Some privilege or role dictionary views were not readable; access through them cannot be ruled out."
            ),
        );
        Outcome::Unknown
    } else if uncollected_system_object {
        d.limitations.push(sim_text!(
            "services.security_simulator.oracle.limitation.belongs_oracle_maintained_schema_whose_grants",
            "'{resource_id}' belongs to an Oracle-maintained schema whose grants were not collected (enable system objects in discovery).",
            resource_id = resource_id
        ));
        Outcome::Unknown
    } else {
        Outcome::Denied
    };
    if d.authorization == Outcome::Conditional {
        for (_, why) in &conditional {
            d.limitations.push(why.clone());
        }
    }
    d.winning_paths = if full.is_empty() {
        conditional.iter().map(|(p, _)| p.clone()).take(1).collect()
    } else {
        full.iter().take(1).cloned().collect()
    };
    d.alternate_paths = full
        .iter()
        .skip(1)
        .cloned()
        .chain(
            conditional
                .iter()
                .map(|(p, _)| p.clone())
                .skip(usize::from(full.is_empty())),
        )
        .collect();
    d.delegable = d.authorization == Outcome::Allowed && full.iter().any(|g| g.delegable);

    // AC24: definer-rights units and views run with the owner's direct grants only;
    // invoker-rights units check dependencies against the caller.
    let mut prerequisite_denied = false;
    let mut prerequisite_unknown = false;
    if let Some(res) = resource
        && matches!(
            res.kind,
            ResourceKind::Procedure
                | ResourceKind::Function
                | ResourceKind::View
                | ResourceKind::MaterializedView
        )
    {
        match &res.attributes.security_mode {
            Some(ExecutionSecurityMode::Definer {
                run_as,
                roles_disabled,
            }) => {
                d.effective_execution_principal = Some(run_as.clone());
                for dep_id in &res.attributes.dependencies {
                    let dep = snapshot.resource(dep_id);
                    let dep_kind = dep.map(|r| r.kind);
                    let dep_action = required_dependency_action(dep_kind);
                    let dep_owner = owner_of(snapshot, dep_id);
                    let owner_ok = dep_owner.as_ref() == Some(run_as);
                    let direct_ok = snapshot.grants.iter().any(|g| {
                        (g.subject == *run_as || g.subject.as_str() == PUBLIC)
                            && matches!(
                                grant_match(
                                    g,
                                    dep_id,
                                    dep_action,
                                    dep_owner.as_ref(),
                                    dep_kind,
                                    None
                                ),
                                Some(GrantMatch::Full(_))
                            )
                    });
                    let role_ok = !*roles_disabled && {
                        let definer_roles =
                            session_roles(snapshot, run_as, &SessionContext::default(), |_| false);
                        snapshot.grants.iter().any(|g| {
                            definer_roles.active.contains_key(&g.subject)
                                && matches!(
                                    grant_match(
                                        g,
                                        dep_id,
                                        dep_action,
                                        dep_owner.as_ref(),
                                        dep_kind,
                                        None
                                    ),
                                    Some(GrantMatch::Full(_))
                                )
                        })
                    };
                    if owner_ok || direct_ok || role_ok {
                        continue;
                    }
                    d.rejected_paths.push(RejectedPath {
                        chain: vec![run_as.clone(), dep_id.clone()],
                        reason: sim_text!(
                            "services.security_simulator.oracle.reason.definer_rights_disable_roles_inside_owner",
                            "Definer rights disable roles inside '{res_name}'; owner '{run_as}' lacks a direct {dep_action} grant on '{dep_id}'.",
                            res_name = res.display_name,
                            run_as = run_as,
                            dep_action = dep_action,
                            dep_id = dep_id
                        ),
                    });
                    d.prerequisites.push(PrerequisiteStatus {
                        resource: dep_id.clone(),
                        action: NativeAction::new(dep_action),
                        outcome: Outcome::Denied,
                        detail: sim_text!(
                            "services.security_simulator.oracle.prerequisite.definer_requires_direct_grant_not_via",
                            "Definer '{run_as}' requires a direct grant (not via role) of {dep_action} on '{dep_id}'.",
                            run_as = run_as,
                            dep_action = dep_action,
                            dep_id = dep_id
                        ),
                    });
                    prerequisite_denied = true;
                }
            }
            Some(ExecutionSecurityMode::Invoker) => {
                stack.push(resource_id.clone());
                for dep_id in &res.attributes.dependencies {
                    let dep_action =
                        required_dependency_action(snapshot.resource(dep_id).map(|r| r.kind));
                    let (outcome, detail): (Outcome, SimText) = if stack.contains(dep_id) {
                        d.cycle_detected = true;
                        (
                            Outcome::Unknown,
                            sim_text!(
                                "services.security_simulator.oracle.prerequisite.dependency_cycle_through_invoker_rights_chain",
                                "Dependency cycle through '{dep_id}'; the invoker-rights chain cannot be evaluated statically.",
                                dep_id = dep_id
                            ),
                        )
                    } else if stack.len() >= MAX_DEPENDENCY_DEPTH {
                        (
                            Outcome::Unknown,
                            sim_text!(
                                "services.security_simulator.oracle.prerequisite.invoker_rights_dependency_chain_deeper_levels",
                                "Invoker-rights dependency chain deeper than {max_dependency_depth} levels.",
                                max_dependency_depth = MAX_DEPENDENCY_DEPTH
                            ),
                        )
                    } else {
                        let dep_req = AccessRequest::new(
                            request.principal.clone(),
                            dep_id.clone(),
                            NativeAction::new(dep_action),
                        )
                        .with_session(request.session.clone());
                        let dep_dec = evaluate_inner(snapshot, &dep_req, stack);
                        d.cycle_detected |= dep_dec.cycle_detected;
                        (
                            dep_dec.authorization,
                            sim_text!(
                                "services.security_simulator.oracle.prerequisite.authid_current_user_evaluates_underlying_object",
                                "AUTHID CURRENT_USER evaluates the underlying object against the caller's enabled roles."
                            ),
                        )
                    };
                    match outcome {
                        Outcome::Denied => prerequisite_denied = true,
                        Outcome::Unknown | Outcome::Error => prerequisite_unknown = true,
                        _ => {}
                    }
                    d.prerequisites.push(PrerequisiteStatus {
                        resource: dep_id.clone(),
                        action: NativeAction::new(dep_action),
                        outcome,
                        detail,
                    });
                }
                stack.pop();
            }
            _ => {}
        }
    }
    if prerequisite_denied && d.authorization != Outcome::Denied {
        d.authorization = Outcome::Denied;
    } else if prerequisite_unknown && d.authorization == Outcome::Allowed {
        d.authorization = Outcome::Unknown;
        d.limitations.push(sim_text!(
            "services.security_simulator.oracle.limitation.underlying_dependency_could_not_evaluated",
            "An underlying dependency could not be evaluated."
        ));
    }

    // AC25: VPD policies run a PL/SQL function per statement; without its
    // application context the visible row set is unknown.
    let exempt_vpd = has_active_system_privilege("EXEMPT ACCESS POLICY");
    let granted = matches!(d.authorization, Outcome::Allowed | Outcome::Conditional);
    d.row_access = if granted {
        DataOutcome::FullRows
    } else {
        DataOutcome::NoRows
    };
    d.write_check_access = d.row_access;
    if granted {
        for pol in &snapshot.policies {
            if !(pol.enabled
                && pol.resource == resource_id
                && pol.command.applies_to(&request.action))
            {
                continue;
            }
            if exempt_vpd {
                d.evidence.push(Evidence {
                    category: EvidenceCategory::RowPolicies,
                    summary: sim_text!(
                        "services.security_simulator.oracle.evidence.vpd_policy_bypassed_exempt_access_policy",
                        "VPD policy '{pol_name}' is bypassed: EXEMPT ACCESS POLICY is enabled for this session.",
                        pol_name = pol.name
                    ),
                    source: "DBA_SYS_PRIVS".to_string(),
                    is_runtime_observed: false,
                });
                continue;
            }
            d.applied_policies.push(pol.name.clone());
            let missing_ctx = pol.context_requirements.iter().any(|req_key| {
                !request
                    .session
                    .attributes
                    .keys()
                    .any(|k| k.eq_ignore_ascii_case(req_key))
            });
            if missing_ctx {
                d.row_access = DataOutcome::Unknown;
                d.limitations.push(sim_text!(
                    "services.security_simulator.oracle.limitation.oracle_vpd_policy_depends_application_context",
                    "Oracle VPD policy '{pol_name}' depends on application context ({context_requirements_list}) not present in static session.",
                    pol_name = pol.name,
                    context_requirements_list = pol.context_requirements.join(", ")
                ));
            } else if d.row_access != DataOutcome::Unknown {
                d.row_access = DataOutcome::FilteredRows;
            }
            if pol.check_predicate.is_some() && matches!(action.as_str(), "INSERT" | "UPDATE") {
                d.write_check_access = DataOutcome::Unknown;
            }
        }
        if d.write_check_access == DataOutcome::FullRows
            && matches!(action.as_str(), "UPDATE" | "DELETE")
        {
            d.write_check_access = d.row_access;
        }
    }

    let exempt_redaction = has_active_system_privilege("EXEMPT REDACTION POLICY");
    d.column_access = if d.authorization == Outcome::Denied {
        DataOutcome::NotApplicable
    } else {
        DataOutcome::FullRows
    };
    if d.authorization != Outcome::Denied && matches!(action.as_str(), "SELECT" | "READ") {
        for m in &snapshot.masks {
            if m.resource == resource_id
                && request
                    .column
                    .as_deref()
                    .is_none_or(|c| m.column.eq_ignore_ascii_case(c))
            {
                if exempt_redaction {
                    d.evidence.push(Evidence {
                        category: EvidenceCategory::ColumnMasks,
                        summary: sim_text!(
                            "services.security_simulator.oracle.evidence.data_redaction_bypassed_exempt_redaction_policy",
                            "Data Redaction on '{column}' is bypassed: EXEMPT REDACTION POLICY is enabled.",
                            column = m.column
                        ),
                        source: "DBA_SYS_PRIVS".to_string(),
                        is_runtime_observed: false,
                    });
                    continue;
                }
                d.applied_masks
                    .push(format!("{} ({})", m.column, m.mask_expression));
                d.column_access = DataOutcome::Redacted;
            }
        }
    }

    d
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::security_simulator::core::ScopeId;

    fn snap() -> SecuritySnapshot {
        let mut s = SecuritySnapshot::empty(
            "s",
            "c",
            "c",
            DatabaseType::Oracle,
            ScopeId::database("c", "FREEPDB1"),
        );
        for cat in [
            EvidenceCategory::Principals,
            EvidenceCategory::RoleMemberships,
            EvidenceCategory::ServerPermissions,
            EvidenceCategory::ObjectPermissions,
            EvidenceCategory::ColumnPermissions,
            EvidenceCategory::Ownership,
            EvidenceCategory::RowPolicies,
            EvidenceCategory::RoutinesAndViews,
        ] {
            s.completeness.insert(cat, EvidenceCompleteness::Complete);
        }
        s.principals.push(Principal {
            id: NativeId::new(PUBLIC),
            display_name: PUBLIC.into(),
            kind: PrincipalKind::PublicPseudoRole,
            scope: s.scope.clone(),
            attributes: PrincipalAttributes::default(),
            provenance: None,
        });
        s
    }

    fn user(s: &mut SecuritySnapshot, name: &str) {
        s.principals.push(Principal {
            id: NativeId::new(name),
            display_name: name.into(),
            kind: PrincipalKind::DatabaseUser,
            scope: s.scope.clone(),
            attributes: PrincipalAttributes {
                can_login: true,
                inherit_privileges: true,
                is_superuser: name == "SYS",
                ..Default::default()
            },
            provenance: None,
        });
    }

    fn role(s: &mut SecuritySnapshot, name: &str, auth: &str) {
        s.principals.push(Principal {
            id: NativeId::new(name),
            display_name: name.into(),
            kind: PrincipalKind::Role,
            scope: s.scope.clone(),
            attributes: PrincipalAttributes::default(),
            provenance: Some(CatalogProvenance {
                source_object: "DBA_ROLES".into(),
                query_or_api: String::new(),
                observed_at_utc: String::new(),
                raw_detail: Some(format!("AUTHENTICATION_TYPE={auth}")),
            }),
        });
    }

    fn member(s: &mut SecuritySnapshot, m: &str, r: &str, default_active: bool) {
        s.memberships.push(Membership {
            grantor: None,
            member: NativeId::new(m),
            role: NativeId::new(r),
            options: MembershipOptions {
                default_active,
                ..Default::default()
            },
            provenance: None,
        });
    }

    fn table(s: &mut SecuritySnapshot, owner: &str, name: &str, kind: ResourceKind) {
        s.resources.push(Resource {
            id: NativeId::new(format!("{owner}.{name}")),
            display_name: format!("{owner}.{name}"),
            kind,
            scope: s.scope.clone(),
            parent: None,
            attributes: ResourceAttributes {
                owner: Some(NativeId::new(owner)),
                ..Default::default()
            },
            provenance: None,
        });
    }

    fn grant(s: &mut SecuritySnapshot, subj: &str, res: &str, action: &str, cols: &[&str]) {
        s.grants.push(Grant {
            subject: NativeId::new(subj),
            resource: NativeId::new(res),
            action: NativeAction::new(action),
            columns: cols.iter().map(|c| c.to_string()).collect(),
            effect: Effect::Allow,
            grantor: None,
            delegable: false,
            is_default_acl: false,
            is_future_grant: false,
            host_scope: None,
            condition: None,
            provenance: None,
        });
    }

    fn eval(s: &SecuritySnapshot, p: &str, r: &str, a: &str) -> Decision {
        OracleSecurityAdapter.evaluate(s, &AccessRequest::new(p, r, a))
    }

    #[test]
    fn nested_default_role_grants_apply_and_non_default_roles_are_conditional() {
        let mut s = snap();
        user(&mut s, "U1");
        role(&mut s, "PARENT", "NONE");
        role(&mut s, "NESTED", "NONE");
        role(&mut s, "ND", "NONE");
        role(&mut s, "PW", "PASSWORD");
        role(&mut s, "APP", "APPLICATION");
        table(&mut s, "HR", "EMP", ResourceKind::Table);
        member(&mut s, "U1", "PARENT", true);
        member(&mut s, "PARENT", "NESTED", true);
        member(&mut s, "U1", "ND", false);
        member(&mut s, "U1", "PW", false);
        member(&mut s, "U1", "APP", false);
        grant(&mut s, "NESTED", "HR.EMP", "SELECT", &[]);
        grant(&mut s, "ND", "HR.EMP", "DELETE", &[]);
        grant(&mut s, "PW", "HR.EMP", "UPDATE", &[]);
        grant(&mut s, "APP", "HR.EMP", "INSERT", &[]);

        let sel = eval(&s, "U1", "HR.EMP", "SELECT");
        assert_eq!(sel.authorization, Outcome::Allowed);
        assert_eq!(
            sel.winning_paths[0].chain,
            vec![
                NativeId::new("U1"),
                NativeId::new("PARENT"),
                NativeId::new("NESTED")
            ]
        );
        let del = eval(&s, "U1", "HR.EMP", "DELETE");
        assert_eq!(del.authorization, Outcome::Conditional);
        assert!(del.limitations.iter().any(|l| l.contains("SET ROLE ND")));
        let upd = eval(&s, "U1", "HR.EMP", "UPDATE");
        assert_eq!(upd.authorization, Outcome::Conditional);
        assert!(upd.limitations.iter().any(|l| l.contains("IDENTIFIED BY")));
        let ins = eval(&s, "U1", "HR.EMP", "INSERT");
        assert_eq!(ins.authorization, Outcome::Conditional);
        assert!(
            ins.limitations
                .iter()
                .any(|l| l.contains("DBMS_SESSION.SET_ROLE"))
        );

        // SET ROLE ND makes it active, and disables PARENT/NESTED.
        let session = SessionContext {
            activated_roles: Some(vec![NativeId::new("ND")]),
            ..Default::default()
        };
        let req = |a: &str| AccessRequest::new("U1", "HR.EMP", a).with_session(session.clone());
        assert_eq!(
            OracleSecurityAdapter
                .evaluate(&s, &req("DELETE"))
                .authorization,
            Outcome::Allowed
        );
        assert_eq!(
            OracleSecurityAdapter
                .evaluate(&s, &req("SELECT"))
                .authorization,
            Outcome::Conditional
        );
        // SET ROLE ALL skips password and application roles.
        let all = SessionContext {
            secondary_roles_all: true,
            ..Default::default()
        };
        let req = |a: &str| AccessRequest::new("U1", "HR.EMP", a).with_session(all.clone());
        assert_eq!(
            OracleSecurityAdapter
                .evaluate(&s, &req("DELETE"))
                .authorization,
            Outcome::Allowed
        );
        assert_eq!(
            OracleSecurityAdapter
                .evaluate(&s, &req("UPDATE"))
                .authorization,
            Outcome::Conditional
        );
    }

    #[test]
    fn public_any_schema_and_owner_privileges() {
        let mut s = snap();
        for u in ["OWNER1", "ANYU", "SCHU", "NOBODY", "PUBU", "DICT"] {
            user(&mut s, u);
        }
        user(&mut s, "SYS");
        table(&mut s, "OWNER1", "T", ResourceKind::Table);
        table(&mut s, "OWNER1", "T2", ResourceKind::Table);
        table(&mut s, "SYS", "OBJ$", ResourceKind::Table);
        grant(&mut s, "ANYU", SYSTEM_RESOURCE, "SELECT ANY TABLE", &[]);
        grant(&mut s, "SCHU", "schema:OWNER1", "SELECT ANY TABLE", &[]);
        grant(&mut s, PUBLIC, "OWNER1.T2", "SELECT", &[]);
        grant(
            &mut s,
            "DICT",
            SYSTEM_RESOURCE,
            "SELECT ANY DICTIONARY",
            &[],
        );
        grant(&mut s, "NOBODY", SYSTEM_RESOURCE, "CREATE SESSION", &[]);

        assert_eq!(
            eval(&s, "OWNER1", "OWNER1.T", "DELETE").authorization,
            Outcome::Allowed
        );
        assert_eq!(
            eval(&s, "ANYU", "OWNER1.T", "SELECT").authorization,
            Outcome::Allowed
        );
        assert_eq!(
            eval(&s, "ANYU", "OWNER1.T", "UPDATE").authorization,
            Outcome::Denied
        );
        // ANY privileges never reach SYS-owned objects; SELECT ANY DICTIONARY does.
        assert_eq!(
            eval(&s, "ANYU", "SYS.OBJ$", "SELECT").authorization,
            Outcome::Denied
        );
        assert_eq!(
            eval(&s, "DICT", "SYS.OBJ$", "SELECT").authorization,
            Outcome::Allowed
        );
        assert_eq!(
            eval(&s, "SCHU", "OWNER1.T", "SELECT").authorization,
            Outcome::Allowed
        );
        assert_eq!(
            eval(&s, "PUBU", "OWNER1.T2", "SELECT").authorization,
            Outcome::Allowed
        );
        assert_eq!(
            eval(&s, "PUBU", "OWNER1.T", "SELECT").authorization,
            Outcome::Denied
        );
        assert_eq!(
            eval(&s, "NOBODY", SYSTEM_RESOURCE, "CREATE SESSION").authorization,
            Outcome::Allowed
        );
        assert_eq!(
            eval(&s, "PUBU", SYSTEM_RESOURCE, "CREATE SESSION").authorization,
            Outcome::Denied
        );
        assert_eq!(
            eval(&s, "SYS", "OWNER1.T", "DELETE").authorization,
            Outcome::Allowed
        );
        // Lower-case typed names resolve to the stored upper-case catalog names.
        assert_eq!(
            eval(&s, "anyu", "owner1.t", "select").authorization,
            Outcome::Allowed
        );
    }

    #[test]
    fn column_grants_are_column_scoped() {
        let mut s = snap();
        user(&mut s, "C");
        table(&mut s, "HR", "EMP", ResourceKind::Table);
        grant(&mut s, "C", "HR.EMP", "UPDATE", &["NAME"]);
        assert_eq!(
            eval(&s, "C", "HR.EMP", "UPDATE").authorization,
            Outcome::Conditional
        );
        let named = OracleSecurityAdapter.evaluate(
            &s,
            &AccessRequest::new("C", "HR.EMP", "UPDATE").with_column("NAME"),
        );
        assert_eq!(named.authorization, Outcome::Allowed);
        let other = OracleSecurityAdapter.evaluate(
            &s,
            &AccessRequest::new("C", "HR.EMP", "UPDATE").with_column("SSN"),
        );
        assert_eq!(other.authorization, Outcome::Denied);
    }

    #[test]
    fn missing_evidence_is_unknown_not_denied() {
        let mut s = snap();
        user(&mut s, "U");
        table(&mut s, "HR", "EMP", ResourceKind::Table);
        s.completeness.insert(
            EvidenceCategory::ServerPermissions,
            EvidenceCompleteness::Partial { reason: "x".into() },
        );
        assert_eq!(
            eval(&s, "U", "HR.EMP", "SELECT").authorization,
            Outcome::Unknown
        );
    }

    #[test]
    fn vpd_statement_types_are_respected() {
        assert_eq!(
            vpd_commands(true, true, true, true),
            vec![PolicyCommand::All]
        );
        assert_eq!(
            vpd_commands(false, true, false, false),
            vec![PolicyCommand::Insert]
        );
        assert!(vpd_commands(false, false, false, false).is_empty());

        let mut s = snap();
        user(&mut s, "U");
        table(&mut s, "HR", "EMP", ResourceKind::Table);
        grant(&mut s, "U", "HR.EMP", "SELECT", &[]);
        grant(&mut s, "U", "HR.EMP", "INSERT", &[]);
        s.policies.push(PolicyRule {
            id: NativeId::new("vpd:HR.EMP:P:insert"),
            name: "P".into(),
            resource: NativeId::new("HR.EMP"),
            enabled: true,
            modality: PolicyModality::Restrictive,
            command: PolicyCommand::Insert,
            sql_server_kind: None,
            target_roles: Vec::new(),
            using_predicate: None,
            check_predicate: None,
            context_requirements: vec!["SYS_CONTEXT".into()],
            provenance: None,
        });
        let sel = eval(&s, "U", "HR.EMP", "SELECT");
        assert_eq!(sel.row_access, DataOutcome::FullRows);
        assert!(sel.applied_policies.is_empty());
        let ins = eval(&s, "U", "HR.EMP", "INSERT");
        assert_eq!(ins.applied_policies, vec!["P".to_string()]);
        assert_eq!(ins.authorization, Outcome::Allowed);
        assert_eq!(ins.row_access, DataOutcome::Unknown);

        grant(&mut s, "U", SYSTEM_RESOURCE, "EXEMPT ACCESS POLICY", &[]);
        assert!(
            eval(&s, "U", "HR.EMP", "INSERT")
                .applied_policies
                .is_empty()
        );
    }

    #[test]
    fn invoker_dependency_cycle_is_unknown_not_stack_overflow() {
        let mut s = snap();
        user(&mut s, "U");
        for name in ["A", "B"] {
            s.resources.push(Resource {
                id: NativeId::new(format!("HR.{name}")),
                display_name: name.into(),
                kind: ResourceKind::Procedure,
                scope: s.scope.clone(),
                parent: None,
                attributes: ResourceAttributes {
                    owner: Some(NativeId::new("HR")),
                    security_mode: Some(ExecutionSecurityMode::Invoker),
                    dependencies: vec![NativeId::new(if name == "A" { "HR.B" } else { "HR.A" })],
                    ..Default::default()
                },
                provenance: None,
            });
            grant(&mut s, "U", &format!("HR.{name}"), "EXECUTE", &[]);
        }
        let d = eval(&s, "U", "HR.A", "EXECUTE");
        assert!(d.cycle_detected);
        assert_eq!(d.authorization, Outcome::Unknown);
    }

    #[test]
    fn definer_view_needs_direct_owner_grant() {
        let mut s = snap();
        user(&mut s, "U");
        user(&mut s, "V_OWNER");
        role(&mut s, "R", "NONE");
        table(&mut s, "HR", "EMP", ResourceKind::Table);
        s.resources.push(Resource {
            id: NativeId::new("V_OWNER.V"),
            display_name: "V".into(),
            kind: ResourceKind::View,
            scope: s.scope.clone(),
            parent: None,
            attributes: ResourceAttributes {
                owner: Some(NativeId::new("V_OWNER")),
                security_mode: Some(ExecutionSecurityMode::Definer {
                    run_as: NativeId::new("V_OWNER"),
                    roles_disabled: true,
                }),
                dependencies: vec![NativeId::new("HR.EMP")],
                ..Default::default()
            },
            provenance: None,
        });
        grant(&mut s, "U", "V_OWNER.V", "SELECT", &[]);
        member(&mut s, "V_OWNER", "R", true);
        grant(&mut s, "R", "HR.EMP", "SELECT", &[]);
        assert_eq!(
            eval(&s, "U", "V_OWNER.V", "SELECT").authorization,
            Outcome::Denied
        );
        grant(&mut s, "V_OWNER", "HR.EMP", "SELECT", &[]);
        assert_eq!(
            eval(&s, "U", "V_OWNER.V", "SELECT").authorization,
            Outcome::Allowed
        );
    }

    #[test]
    fn fold_and_quote_use_catalog_names() {
        assert_eq!(oracle_fold("employees"), "EMPLOYEES");
        assert_eq!(oracle_fold("lower_t"), "LOWER_T");
        assert_eq!(oracle_fold("MixedCase"), "MixedCase");
        assert_eq!(oracle_fold("has space"), "has space");
        let mut s = snap();
        table(&mut s, "HR", "lower_t", ResourceKind::Table);
        table(&mut s, "HR", "EMPLOYEES", ResourceKind::Table);
        assert_eq!(
            resolve_resource(&s, &NativeId::new("HR.lower_t")).as_str(),
            "HR.lower_t"
        );
        assert_eq!(
            resolve_resource(&s, &NativeId::new("hr.employees")).as_str(),
            "HR.EMPLOYEES"
        );
        let plan = OracleSecurityAdapter
            .plan_probe(
                &s,
                &AccessRequest::new("U", "hr.employees", "SELECT"),
                ProbeKind::BoundedRead,
            )
            .unwrap();
        assert!(plan.statements[0].contains("FROM \"HR\".\"EMPLOYEES\""));
    }

    #[test]
    fn render_change_rejects_injected_actions() {
        let grant = |resource: &str, action: &str, columns: Vec<String>| {
            HypotheticalChange::GrantPrivilege {
                subject: NativeId::new("app"),
                resource: NativeId::new(resource),
                action: NativeAction::new(action),
                columns,
                with_grant_option: false,
            }
        };
        let a = OracleSecurityAdapter;
        assert!(
            a.render_change(&grant("HR.EMP", "SELECT ON x TO y; DROP USER z --", vec![]))
                .is_err()
        );
        assert!(
            a.render_change(&grant("HR.EMP", "CREATE SESSION", vec![]))
                .is_err()
        );
        assert!(
            a.render_change(&grant(SYSTEM_RESOURCE, "SELECT", vec![]))
                .is_err()
        );
        assert!(
            a.render_change(&grant("HR.EMP", "SELECT", vec!["SSN".into()]))
                .is_err()
        );
        let ok = a.render_change(&grant("hr.emp", "select", vec![])).unwrap();
        assert_eq!(
            ok.forward_sql,
            vec!["GRANT SELECT ON \"HR\".\"EMP\" TO \"APP\";"]
        );
        let sys = a
            .render_change(&grant(SYSTEM_RESOURCE, "create session", vec![]))
            .unwrap();
        assert_eq!(sys.forward_sql, vec!["GRANT CREATE SESSION TO \"APP\";"]);
        let sch = a
            .render_change(&grant("schema:HR", "SELECT ANY TABLE", vec![]))
            .unwrap();
        assert_eq!(
            sch.forward_sql,
            vec!["GRANT SELECT ANY TABLE ON SCHEMA \"HR\" TO \"APP\";"]
        );
        let col = a
            .render_change(&grant("HR.EMP", "UPDATE", vec!["name".into()]))
            .unwrap();
        assert_eq!(
            col.forward_sql,
            vec!["GRANT UPDATE (\"NAME\") ON \"HR\".\"EMP\" TO \"APP\";"]
        );
    }
}
