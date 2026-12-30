use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use sqlly_core::{CellValue, ConnectionProfile, DatabaseType};
use uuid::Uuid;

use crate::query::QueryExecutor;

use super::{
    CancelToken, ChangeScript, DiscoveryScope, ProbeError, ProbeKind, ProbePlan, SecurityAdapter,
    SessionRoles, UnsupportedChange, cell_bool_flag, cell_str, quote_backtick_ident,
    quote_backtick_parts, resource_name_parts, run_discovery_query, session_roles,
};
use crate::security_simulator::core::{
    AccessRequest, CapabilityId, CapabilitySet, CapabilityStatus, CatalogProvenance, DataOutcome,
    Decision, Effect, EngineVersion, Evidence, EvidenceCategory, EvidenceCompleteness, Grant,
    GrantPath, Membership, MembershipOptions, NativeAction, NativeId, Outcome, PolicyCommand,
    PolicyModality, PolicyRule, Principal, PrincipalAttributes, PrincipalKind, RejectedPath,
    Resource, ResourceAttributes, ResourceKind, SecuritySnapshot, SimText, VerificationLevel,
};
use crate::security_simulator::scenarios::HypotheticalChange;

/// Marks a `system.grants` row whose database/table name is a prefix wildcard (`db.tab*`).
const WILDCARD_CONDITION: &str = "wildcard";

pub struct ClickHouseSecurityAdapter;

#[async_trait]
impl SecurityAdapter for ClickHouseSecurityAdapter {
    fn database_type(&self) -> DatabaseType {
        DatabaseType::ClickHouse
    }

    fn adapter_name(&self) -> &'static str {
        "clickhouse"
    }

    fn capabilities(&self, _version: &EngineVersion) -> CapabilitySet {
        let mut caps = CapabilitySet::new(DatabaseType::ClickHouse, "clickhouse");
        caps.set(
            CapabilityId::PrincipalInventory,
            CapabilityStatus::Supported,
            sim_text!(
                "services.security_simulator.clickhouse.capability.discovers_system_users_system_roles",
                "Discovers system.users and system.roles."
            ),
            VerificationLevel::StaticInferred,
        )
        .set(
            CapabilityId::RoleGraph,
            CapabilityStatus::Supported,
            sim_text!(
                "services.security_simulator.clickhouse.capability.discovers_system_role_grants_including_admin",
                "Discovers system.role_grants including with_admin_option and default roles (granted_role_is_default)."
            ),
            VerificationLevel::StaticInferred,
        )
        .set(
            CapabilityId::ExplicitDenial,
            CapabilityStatus::Supported,
            sim_text!(
                "services.security_simulator.clickhouse.capability.models_partial_revokes_partial_revoke_1",
                "Models partial revokes (is_partial_revoke = 1) in system.grants; the most specific rule wins per grantee and grantees combine as a union."
            ),
            VerificationLevel::StaticInferred,
        )
        .set(
            CapabilityId::ColumnGrants,
            CapabilityStatus::Supported,
            sim_text!(
                "services.security_simulator.clickhouse.capability.models_column_scoped_grants_column_level",
                "Models column-scoped grants and column-level partial revokes in system.grants."
            ),
            VerificationLevel::StaticInferred,
        )
        .set(
            CapabilityId::RoleActivation,
            CapabilityStatus::Supported,
            sim_text!(
                "services.security_simulator.clickhouse.capability.models_active_default_roles_nested_roles",
                "Models active default roles, nested roles and SET ROLE activation."
            ),
            VerificationLevel::StaticInferred,
        )
        .set(
            CapabilityId::RowPolicyDiscovery,
            CapabilityStatus::Supported,
            sim_text!(
                "services.security_simulator.clickhouse.capability.discovers_system_row_policies_permissive_restrictive",
                "Discovers system.row_policies (permissive and restrictive) with their TO / EXCEPT targets."
            ),
            VerificationLevel::StaticInferred,
        )
        .set(
            CapabilityId::RowEvaluation,
            CapabilityStatus::Supported,
            sim_text!(
                "services.security_simulator.clickhouse.capability.applies_row_policies_target_user_enabled",
                "Applies row policies that target the user or an enabled role: permissive filters OR together, restrictive filters AND on top."
            ),
            VerificationLevel::StaticInferred,
        )
        .set(
            CapabilityId::WritePredicateEvaluation,
            CapabilityStatus::Unsupported,
            sim_text!(
                "services.security_simulator.clickhouse.capability.clickhouse_row_policies_filter_select_reads",
                "ClickHouse row policies filter SELECT reads only."
            ),
            VerificationLevel::Unavailable,
        )
        .set(
            CapabilityId::Masks,
            CapabilityStatus::Unsupported,
            sim_text!(
                "services.security_simulator.clickhouse.capability.clickhouse_does_not_expose_column_level",
                "ClickHouse does not expose column-level dynamic data masking in system.grants."
            ),
            VerificationLevel::Unavailable,
        )
        .set(
            CapabilityId::NativePermissionCheck,
            CapabilityStatus::Supported,
            sim_text!(
                "services.security_simulator.clickhouse.capability.supports_check_grant_current_session_context",
                "Supports CHECK GRANT in current session context."
            ),
            VerificationLevel::NativePermissionFunction,
        )
        .set(
            CapabilityId::Impersonation,
            CapabilityStatus::Partial,
            sim_text!(
                "services.security_simulator.clickhouse.capability.supports_authorized_set_role_isolated_sessions",
                "Supports authorized SET ROLE on isolated sessions."
            ),
            VerificationLevel::ObservedBoundedRead,
        )
        .set(
            CapabilityId::DelegatedExecution,
            CapabilityStatus::Partial,
            sim_text!(
                "services.security_simulator.clickhouse.capability.parameterized_materialized_views_execute_under_creator",
                "Parameterized/materialized views execute under creator or invoker rules depending on view kind."
            ),
            VerificationLevel::StaticInferred,
        )
        .set(
            CapabilityId::FutureGrants,
            CapabilityStatus::Unsupported,
            sim_text!(
                "services.security_simulator.clickhouse.capability.wildcard_database_grants_cover_future_tables",
                "Wildcard database.* grants cover future tables."
            ),
            VerificationLevel::Unavailable,
        )
        .set(
            CapabilityId::ExternalIam,
            CapabilityStatus::Partial,
            sim_text!(
                "services.security_simulator.clickhouse.capability.external_ldap_kerberos_role_directories_may",
                "External LDAP/Kerberos role directories may not enumerate all members in system.users."
            ),
            VerificationLevel::Unavailable,
        )
        .set(
            CapabilityId::EffectiveAccessExplanation,
            CapabilityStatus::Supported,
            sim_text!(
                "services.security_simulator.clickhouse.capability.explains_grants_partial_revokes_column_scope",
                "Explains grants, partial revokes, column scope, active roles, and row policies."
            ),
            VerificationLevel::StaticInferred,
        )
        .set(
            CapabilityId::WhatIfSimulation,
            CapabilityStatus::Supported,
            sim_text!(
                "services.security_simulator.clickhouse.capability.simulates_grants_partial_revokes_role_grants",
                "Simulates grants, partial revokes, role grants, and row policies."
            ),
            VerificationLevel::StaticInferred,
        )
        .set(
            CapabilityId::PolicyDiff,
            CapabilityStatus::Supported,
            sim_text!(
                "services.security_simulator.clickhouse.capability.diffs_principals_snapshots",
                "Diffs principals and snapshots."
            ),
            VerificationLevel::StaticInferred,
        )
        .set(
            CapabilityId::Audit,
            CapabilityStatus::Supported,
            sim_text!(
                "services.security_simulator.clickhouse.capability.exports_redacted_snapshots_reviews",
                "Exports redacted snapshots and reviews."
            ),
            VerificationLevel::StaticInferred,
        );
        caps
    }

    fn default_matrix_actions(&self) -> Vec<NativeAction> {
        vec![
            NativeAction::new("SELECT"),
            NativeAction::new("INSERT"),
            NativeAction::new("ALTER"),
            NativeAction::new("CREATE TABLE"),
            NativeAction::new("DROP TABLE"),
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
            format!("ch-{}", Uuid::new_v4()),
            profile.id.0.to_string(),
            profile.name.clone(),
            DatabaseType::ClickHouse,
            scope.scope.clone(),
        );
        snap.captured_at_utc = now.clone();
        let prov = |source: &str, sql: &str, raw: Option<String>| {
            Some(CatalogProvenance {
                source_object: source.to_string(),
                query_or_api: sql.to_string(),
                observed_at_utc: now.clone(),
                raw_detail: raw,
            })
        };
        let fail = |snap: &mut SecuritySnapshot, cat: EvidenceCategory, label: &str, e: String| {
            let reason = format!("{label} unavailable: {e}");
            snap.partial_errors.push(reason.clone());
            snap.completeness
                .insert(cat, EvidenceCompleteness::Unavailable { reason });
        };

        let sql = "SELECT currentUser(), version()";
        match run_discovery_query(executor, profile, sql, cancel).await {
            Ok(rs) => {
                if let Some(row) = rs.rows.first() {
                    snap.collector_identity = cell_str(row, 0).unwrap_or_default();
                    snap.engine_version =
                        EngineVersion::parse(cell_str(row, 1).unwrap_or_default(), None, false);
                }
                snap.completeness.insert(
                    EvidenceCategory::SessionContext,
                    EvidenceCompleteness::Complete,
                );
            }
            Err(e) => fail(
                &mut snap,
                EvidenceCategory::SessionContext,
                "Session context",
                e,
            ),
        }

        let sql = "SELECT name, 'user' AS kind, default_roles_all FROM system.users UNION ALL SELECT name, 'role' AS kind, 1 FROM system.roles";
        match run_discovery_query(executor, profile, sql, cancel).await {
            Ok(rs) => {
                for row in &rs.rows {
                    if let (Some(name), Some(kind_s)) = (cell_str(row, 0), cell_str(row, 1)) {
                        let is_role = kind_s == "role";
                        snap.principals.push(Principal {
                            id: NativeId::new(&name),
                            display_name: name,
                            kind: if is_role {
                                PrincipalKind::Role
                            } else {
                                PrincipalKind::Login
                            },
                            scope: snap.scope.clone(),
                            attributes: PrincipalAttributes {
                                can_login: !is_role,
                                inherit_privileges: true,
                                default_role_all: cell_bool_flag(row, 2),
                                ..Default::default()
                            },
                            provenance: prov("system.users / system.roles", sql, None),
                        });
                    }
                }
                snap.completeness
                    .insert(EvidenceCategory::Principals, EvidenceCompleteness::Complete);
            }
            Err(e) => fail(&mut snap, EvidenceCategory::Principals, "system.users", e),
        }

        let sql = "SELECT COALESCE(user_name, role_name), granted_role_name, with_admin_option, granted_role_is_default, role_name IS NOT NULL FROM system.role_grants";
        match run_discovery_query(executor, profile, sql, cancel).await {
            Ok(rs) => {
                for row in &rs.rows {
                    if let (Some(member), Some(role)) = (cell_str(row, 0), cell_str(row, 1)) {
                        let member_is_role = cell_bool_flag(row, 4);
                        snap.memberships.push(Membership {
                            grantor: None,
                            member: NativeId::new(member),
                            role: NativeId::new(role),
                            options: MembershipOptions {
                                inherit: true,
                                can_set_role: true,
                                admin_option: cell_bool_flag(row, 2),
                                // Roles granted to an enabled role are always enabled with it.
                                default_active: member_is_role || cell_bool_flag(row, 3),
                            },
                            provenance: prov("system.role_grants", sql, None),
                        });
                    }
                }
                snap.completeness.insert(
                    EvidenceCategory::RoleMemberships,
                    EvidenceCompleteness::Complete,
                );
            }
            Err(e) => fail(
                &mut snap,
                EvidenceCategory::RoleMemberships,
                "system.role_grants",
                e,
            ),
        }

        // `is_wildcard` (prefix grants such as `db.tab*`) only exists on newer servers.
        let base = "SELECT COALESCE(user_name, role_name), access_type, COALESCE(database, '*'), COALESCE(table, '*'), column, is_partial_revoke, grant_option";
        let with_wildcard = format!("{base}, is_wildcard FROM system.grants");
        let without_wildcard = format!("{base}, 0 FROM system.grants");
        let mut grants = run_discovery_query(executor, profile, &with_wildcard, cancel).await;
        let mut grants_sql = with_wildcard.as_str();
        if grants.is_err() {
            grants = run_discovery_query(executor, profile, &without_wildcard, cancel).await;
            grants_sql = without_wildcard.as_str();
        }
        match grants {
            Ok(rs) => {
                for row in &rs.rows {
                    if let (Some(subj), Some(act), Some(db), Some(tb)) = (
                        cell_str(row, 0),
                        cell_str(row, 1),
                        cell_str(row, 2),
                        cell_str(row, 3),
                    ) {
                        let col = cell_str(row, 4);
                        let is_revoke = cell_bool_flag(row, 5);
                        snap.grants.push(Grant {
                            subject: NativeId::new(subj),
                            resource: NativeId::new(format!("{db}.{tb}")),
                            action: NativeAction::new(act),
                            columns: col.into_iter().collect(),
                            effect: if is_revoke {
                                Effect::Revoke
                            } else {
                                Effect::Allow
                            },
                            grantor: None,
                            delegable: cell_bool_flag(row, 6),
                            is_default_acl: false,
                            is_future_grant: false,
                            host_scope: None,
                            condition: cell_bool_flag(row, 7)
                                .then(|| WILDCARD_CONDITION.to_string()),
                            provenance: prov("system.grants", grants_sql, None),
                        });
                    }
                }
                snap.completeness.insert(
                    EvidenceCategory::ObjectPermissions,
                    EvidenceCompleteness::Complete,
                );
                snap.completeness.insert(
                    EvidenceCategory::ColumnPermissions,
                    EvidenceCompleteness::Complete,
                );
            }
            Err(e) => {
                fail(
                    &mut snap,
                    EvidenceCategory::ObjectPermissions,
                    "system.grants",
                    e.clone(),
                );
                fail(
                    &mut snap,
                    EvidenceCategory::ColumnPermissions,
                    "system.grants",
                    e,
                );
            }
        }

        let sql = "SELECT database, table, short_name, select_filter, is_restrictive, apply_to_all, apply_to_list, apply_to_except FROM system.row_policies";
        match run_discovery_query(executor, profile, sql, cancel).await {
            Ok(rs) => {
                for row in &rs.rows {
                    let (Some(db), Some(tb), Some(pname)) =
                        (cell_str(row, 0), cell_str(row, 1), cell_str(row, 2))
                    else {
                        continue;
                    };
                    let targets = RowPolicyTargets {
                        apply_to_all: cell_bool_flag(row, 5),
                        apply_to_list: cell_string_array(row.get(6)),
                        apply_to_except: cell_string_array(row.get(7)),
                    };
                    snap.policies.push(PolicyRule {
                        id: NativeId::new(format!("{db}.{tb}:{pname}")),
                        name: pname,
                        resource: NativeId::new(format!("{db}.{tb}")),
                        // A policy with an empty TO list applies to nobody.
                        enabled: targets.apply_to_all || !targets.apply_to_list.is_empty(),
                        modality: if cell_bool_flag(row, 4) {
                            PolicyModality::Restrictive
                        } else {
                            PolicyModality::Permissive
                        },
                        command: PolicyCommand::Select,
                        sql_server_kind: None,
                        target_roles: if targets.apply_to_all {
                            Vec::new()
                        } else {
                            targets.apply_to_list.iter().map(NativeId::new).collect()
                        },
                        using_predicate: cell_str(row, 3),
                        check_predicate: None,
                        context_requirements: Vec::new(),
                        provenance: prov(
                            "system.row_policies",
                            sql,
                            serde_json::to_string(&targets).ok(),
                        ),
                    });
                }
                snap.completeness.insert(
                    EvidenceCategory::RowPolicies,
                    EvidenceCompleteness::Complete,
                );
            }
            Err(e) => fail(
                &mut snap,
                EvidenceCategory::RowPolicies,
                "system.row_policies",
                e,
            ),
        }

        let system_filter = if scope.include_system_objects {
            ""
        } else {
            " WHERE database NOT IN ('system','INFORMATION_SCHEMA','information_schema')"
        };
        let sql = format!(
            "SELECT database, name, engine FROM system.tables{system_filter} LIMIT {}",
            scope.max_objects.max(1)
        );
        match run_discovery_query(executor, profile, &sql, cancel).await {
            Ok(rs) => {
                for row in &rs.rows {
                    if let (Some(db), Some(name)) = (cell_str(row, 0), cell_str(row, 1)) {
                        let eng = cell_str(row, 2).unwrap_or_default();
                        snap.resources.push(Resource {
                            id: NativeId::new(format!("{db}.{name}")),
                            display_name: format!("{db}.{name}"),
                            kind: if eng == "MaterializedView" {
                                ResourceKind::MaterializedView
                            } else if eng.contains("View") {
                                ResourceKind::View
                            } else {
                                ResourceKind::Table
                            },
                            scope: snap.scope.clone(),
                            parent: Some(NativeId::new(format!("{db}.*"))),
                            attributes: ResourceAttributes::default(),
                            provenance: prov("system.tables", &sql, None),
                        });
                    }
                }
                snap.completeness
                    .insert(EvidenceCategory::Ownership, EvidenceCompleteness::Complete);
            }
            Err(e) => fail(&mut snap, EvidenceCategory::Ownership, "system.tables", e),
        }

        snap
    }

    fn evaluate(&self, snapshot: &SecuritySnapshot, request: &AccessRequest) -> Decision {
        let roles = session_roles(snapshot, &request.principal, &request.session, |_| true);
        let mut d = Decision {
            write_check_access: DataOutcome::NotApplicable,
            active_roles: roles.active_ids(),
            activatable_roles: roles.activatable_ids(),
            ..Decision::unknown(request)
        };

        if snapshot.principal(&request.principal).is_none() {
            d.limitations.push(sim_text!(
                "services.security_simulator.clickhouse.limitation.principal_not_found_clickhouse_snapshot",
                "Principal not found in ClickHouse snapshot."
            ));
            return d;
        }

        let action = ch_canonical_action(request.action.as_str());
        let target = ChTarget::parse(request.resource.as_str(), request.column.as_deref());

        let active = access_for(snapshot, &roles, true, &action, &target);
        let latent = access_for(snapshot, &roles, false, &action, &target);

        let incomplete = |cat: EvidenceCategory| !snapshot.category_complete(cat);
        d.authorization = match (&active.level, &latent.level) {
            (Access::Full, _) => Outcome::Allowed,
            (Access::Partial, _) => {
                d.limitations.push(sim_text!(
                    "services.security_simulator.clickhouse.limitation.some_columns_covered_statements_touch_other",
                    "Only some columns of {resource} are covered for {action}; statements that touch other columns (including SELECT *) fail, while column-free reads such as count() succeed.",
                    resource = request.resource,
                    action = action
                ));
                Outcome::Conditional
            }
            (Access::None, Access::Full | Access::Partial) => {
                let roles = latent
                    .paths
                    .iter()
                    .filter_map(|p| p.chain.get(1).map(|r| r.to_string()))
                    .collect::<Vec<_>>()
                    .join(", ");
                d.limitations.push(sim_text!(
                    "services.security_simulator.clickhouse.limitation.held_through_roles_not_enabled_session",
                    "{action} is held only through roles that are not enabled in this session; it needs SET ROLE {roles}.",
                    action = action,
                    roles = roles
                ));
                Outcome::Conditional
            }
            (Access::None, Access::None)
                if incomplete(EvidenceCategory::ObjectPermissions)
                    || incomplete(EvidenceCategory::RoleMemberships) =>
            {
                d.limitations.push(
                    sim_text!(
                        "services.security_simulator.clickhouse.limitation.system_grants_system_role_grants_could",
                        "system.grants or system.role_grants could not be read; access cannot be ruled out."
                    ),
                );
                Outcome::Unknown
            }
            (Access::None, Access::None) => Outcome::Denied,
        };

        let chosen = if active.level != Access::None {
            active
        } else {
            latent
        };
        let mut paths = chosen.paths.into_iter();
        d.winning_paths.extend(paths.next());
        d.alternate_paths.extend(paths);
        d.rejected_paths = chosen.rejected;
        d.delegable =
            d.authorization == Outcome::Allowed && d.winning_paths.iter().any(|g| g.delegable);

        // Row policies only filter reads.
        let granted = matches!(d.authorization, Outcome::Allowed | Outcome::Conditional);
        d.row_access = if granted {
            DataOutcome::FullRows
        } else {
            DataOutcome::NoRows
        };
        d.column_access = match d.authorization {
            Outcome::Allowed => DataOutcome::FullRows,
            Outcome::Conditional => DataOutcome::Unknown,
            Outcome::Unknown => DataOutcome::Unknown,
            _ => DataOutcome::NotApplicable,
        };
        if granted && action == "SELECT" {
            let enabled: Vec<&NativeId> = roles.active.keys().collect();
            let applicable: Vec<&PolicyRule> = snapshot
                .policies
                .iter()
                .filter(|p| {
                    p.enabled
                        && p.resource == request.resource
                        && row_policy_applies(p, &request.principal, &enabled)
                })
                .collect();
            if !applicable.is_empty() {
                let (permissive, restrictive): (Vec<&PolicyRule>, Vec<&PolicyRule>) = applicable
                    .iter()
                    .partition(|p| p.modality == PolicyModality::Permissive);
                let describe = |ps: &[&PolicyRule], joiner: &str| {
                    ps.iter()
                        .map(|p| {
                            format!(
                                "{} ({})",
                                p.name,
                                p.using_predicate.as_deref().unwrap_or("true")
                            )
                        })
                        .collect::<Vec<_>>()
                        .join(joiner)
                };
                let mut summary = String::new();
                if !permissive.is_empty() {
                    summary.push_str(&format!("permissive: {}", describe(&permissive, " OR ")));
                }
                if !restrictive.is_empty() {
                    if !summary.is_empty() {
                        summary.push_str("; ");
                    }
                    summary.push_str(&format!("restrictive: {}", describe(&restrictive, " AND ")));
                }
                d.evidence.push(Evidence {
                    category: EvidenceCategory::RowPolicies,
                    summary: sim_text!(
                        "services.security_simulator.clickhouse.evidence.clickhouse_row_policies_apply",
                        "ClickHouse row policies apply ({summary}).",
                        summary = summary
                    ),
                    source: "system.row_policies".to_string(),
                    is_runtime_observed: false,
                });
                d.applied_policies = applicable.iter().map(|p| p.name.clone()).collect();
                d.row_access = DataOutcome::FilteredRows;
            } else if snapshot
                .policies
                .iter()
                .any(|p| p.resource == request.resource)
            {
                d.evidence.push(Evidence {
                    category: EvidenceCategory::RowPolicies,
                    summary: sim_text!(
                        "services.security_simulator.clickhouse.evidence.table_row_policies_but_none_target",
                        "The table has row policies but none target this user or its enabled roles; all rows are visible unless the server sets users_without_row_policies_can_read_rows = false."
                    ),
                    source: "system.row_policies".to_string(),
                    is_runtime_observed: false,
                });
            }
            if !snapshot.category_complete(EvidenceCategory::RowPolicies) {
                d.row_access = DataOutcome::Unknown;
                d.limitations.push(sim_text!(
                    "services.security_simulator.clickhouse.limitation.system_row_policies_could_not_read",
                    "system.row_policies could not be read."
                ));
            }
        }
        d
    }

    fn plan_probe(
        &self,
        snapshot: &SecuritySnapshot,
        request: &AccessRequest,
        kind: ProbeKind,
    ) -> Result<ProbePlan, ProbeError> {
        let obj = quote_backtick_parts(&resource_name_parts(
            Some(snapshot),
            request.resource.as_str(),
        ))?;
        match kind {
            ProbeKind::NativePermissionCheck => {
                if !supports_check_grant(&snapshot.engine_version) {
                    return Err(ProbeError::Unsupported {
                        reason: format!(
                            "CHECK GRANT needs ClickHouse 24.11 or later (server is {}).",
                            snapshot.engine_version.raw
                        ),
                    });
                }
                let action = ch_validated_action(request.action.as_str()).ok_or_else(|| {
                    ProbeError::InvalidIdentifier {
                        reason: format!(
                            "'{}' is not a ClickHouse privilege.",
                            request.action.as_str()
                        ),
                    }
                })?;
                let cols = match &request.column {
                    Some(c) => format!("({})", quote_backtick_ident(c)?),
                    None => String::new(),
                };
                Ok(ProbePlan {
                    kind,
                    verification_level: VerificationLevel::NativePermissionFunction,
                    target_principal: request.principal.clone(),
                    target_resource: request.resource.clone(),
                    requires_ephemeral_connection: true,
                    requires_impersonation: false,
                    statements: vec![format!("CHECK GRANT {action}{cols} ON {obj}")],
                    cleanup_statements: Vec::new(),
                    row_limit: 1,
                    timeout_ms: 5_000,
                    notes: vec![
                        "Runs ClickHouse CHECK GRANT in current session context.".to_string(),
                    ],
                })
            }
            ProbeKind::BoundedRead => {
                let proj = if let Some(col) = &request.column {
                    quote_backtick_ident(col)?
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
                    statements: vec![format!("SELECT {proj} FROM {obj} LIMIT 1")],
                    cleanup_statements: Vec::new(),
                    row_limit: 1,
                    timeout_ms: 5_000,
                    notes: Vec::new(),
                })
            }
            ProbeKind::SandboxWrite => Err(ProbeError::Unsupported {
                reason: "Write probes are disabled.".to_string(),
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
        let privilege = |action: &NativeAction, columns: &[String]| {
            let a = ch_validated_action(action.as_str()).ok_or_else(|| UnsupportedChange {
                reason: sim_text!(
                    "services.security_simulator.clickhouse.unsupported.not_clickhouse_privilege",
                    "'{action}' is not a ClickHouse privilege.",
                    action = action.as_str()
                ),
            })?;
            if columns.is_empty() {
                return Ok(a);
            }
            let cs = columns
                .iter()
                .map(|c| map_q(quote_backtick_ident(c)))
                .collect::<Result<Vec<_>, _>>()?;
            Ok(format!("{a}({})", cs.join(", ")))
        };
        match change {
            HypotheticalChange::GrantPrivilege {
                subject,
                resource,
                action,
                columns,
                with_grant_option,
            } => {
                let subj = map_q(quote_backtick_ident(subject.as_str()))?;
                let obj = map_q(ch_quote_resource(resource.as_str()))?;
                let p = privilege(action, columns)?;
                let wgo = if *with_grant_option {
                    " WITH GRANT OPTION"
                } else {
                    ""
                };
                Ok(ChangeScript {
                    dialect: "clickhouse".to_string(),
                    forward_sql: vec![format!("GRANT {p} ON {obj} TO {subj}{wgo};")],
                    rollback_guidance: vec![format!("REVOKE {p} ON {obj} FROM {subj};")],
                    prerequisites: Vec::new(),
                    warnings: Vec::new(),
                })
            }
            HypotheticalChange::RevokePrivilege {
                subject,
                resource,
                action,
                columns,
            }
            | HypotheticalChange::DenyPrivilege {
                subject,
                resource,
                action,
                columns,
            } => {
                let subj = map_q(quote_backtick_ident(subject.as_str()))?;
                let obj = map_q(ch_quote_resource(resource.as_str()))?;
                let p = privilege(action, columns)?;
                Ok(ChangeScript {
                    dialect: "clickhouse".to_string(),
                    forward_sql: vec![format!("REVOKE {p} ON {obj} FROM {subj};")],
                    rollback_guidance: vec![format!("GRANT {p} ON {obj} TO {subj};")],
                    prerequisites: Vec::new(),
                    warnings: vec![sim_text!(
                        "services.security_simulator.clickhouse.warning.revoking_narrower_scope_existing_grant_records",
                        "Revoking a narrower scope than an existing grant records a partial revoke; the most specific rule wins for this grantee, but other roles can still grant access."
                    )],
                })
            }
            HypotheticalChange::AddRoleMember {
                member,
                role,
                options,
            } => {
                let m = map_q(quote_backtick_ident(member.as_str()))?;
                let r = map_q(quote_backtick_ident(role.as_str()))?;
                let admin = if options.admin_option {
                    " WITH ADMIN OPTION"
                } else {
                    ""
                };
                Ok(ChangeScript {
                    dialect: "clickhouse".to_string(),
                    forward_sql: vec![format!("GRANT {r} TO {m}{admin};")],
                    rollback_guidance: vec![format!("REVOKE {r} FROM {m};")],
                    prerequisites: Vec::new(),
                    warnings: if options.default_active {
                        Vec::new()
                    } else {
                        vec![sim_text!(
                            "services.security_simulator.clickhouse.warning.granted_roles_become_default_roles_while",
                            "Granted roles become default roles only while the user's DEFAULT ROLE is ALL; otherwise use SET DEFAULT ROLE."
                        )]
                    },
                })
            }
            HypotheticalChange::RemoveRoleMember { member, role } => {
                let m = map_q(quote_backtick_ident(member.as_str()))?;
                let r = map_q(quote_backtick_ident(role.as_str()))?;
                Ok(ChangeScript {
                    dialect: "clickhouse".to_string(),
                    forward_sql: vec![format!("REVOKE {r} FROM {m};")],
                    rollback_guidance: vec![format!("GRANT {r} TO {m};")],
                    prerequisites: Vec::new(),
                    warnings: Vec::new(),
                })
            }
            _ => Err(UnsupportedChange {
                reason: sim_text!(
                    "services.security_simulator.clickhouse.unsupported.script_custom_clickhouse_access_changes_query",
                    "Script custom ClickHouse access changes in a query tab."
                ),
            }),
        }
    }
}

/// `CHECK GRANT` arrived in ClickHouse 24.11; an unknown version is given the benefit of the doubt.
fn supports_check_grant(version: &EngineVersion) -> bool {
    match (version.major, version.minor) {
        (Some(major), minor) => major > 24 || (major == 24 && minor.unwrap_or(0) >= 11),
        (None, _) => true,
    }
}

/// `apply_to_*` columns of `system.row_policies`, kept in the policy's provenance.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct RowPolicyTargets {
    apply_to_all: bool,
    apply_to_list: Vec<String>,
    apply_to_except: Vec<String>,
}

fn cell_string_array(cell: Option<&CellValue>) -> Vec<String> {
    let text = match cell {
        Some(CellValue::String(s)) => s.clone(),
        Some(CellValue::Bytes(b)) => String::from_utf8_lossy(b).into_owned(),
        _ => return Vec::new(),
    };
    serde_json::from_str::<Vec<String>>(&text)
        .or_else(|_| serde_json::from_str::<Vec<String>>(&text.replace('\'', "\"")))
        .unwrap_or_default()
}

/// ClickHouse `RolesOrUsersSet::match`: EXCEPT wins, then ALL, then the TO list,
/// each checked against the user and every enabled role.
fn row_policy_applies(policy: &PolicyRule, user: &NativeId, enabled_roles: &[&NativeId]) -> bool {
    let is_subject =
        |name: &str| user.as_str() == name || enabled_roles.iter().any(|r| r.as_str() == name);
    let targets = policy
        .provenance
        .as_ref()
        .and_then(|p| p.raw_detail.as_deref())
        .and_then(|raw| serde_json::from_str::<RowPolicyTargets>(raw).ok());
    match targets {
        Some(t) => {
            !t.apply_to_except.iter().any(|n| is_subject(n))
                && (t.apply_to_all || t.apply_to_list.iter().any(|n| is_subject(n)))
        }
        None => {
            policy.target_roles.is_empty()
                || policy.target_roles.iter().any(|r| is_subject(r.as_str()))
        }
    }
}

/// Maps SQL-style aliases to ClickHouse access types and normalizes case/spacing.
fn ch_canonical_action(action: &str) -> String {
    let a = action
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_uppercase();
    match a.as_str() {
        "UPDATE" => "ALTER UPDATE".to_string(),
        "DELETE" => "ALTER DELETE".to_string(),
        "ALL PRIVILEGES" => "ALL".to_string(),
        _ => a,
    }
}

/// Leading keyword of every ClickHouse access type (see `system.privileges`).
const CH_PRIVILEGE_HEADS: &[&str] = &[
    "ACCESS",
    "ALL",
    "ALLOW",
    "ALTER",
    "ARROW",
    "AZURE",
    "BACKUP",
    "BIGQUERY",
    "CHECK",
    "CLUSTER",
    "CREATE",
    "DICTGET",
    "DISK",
    "DROP",
    "FILE",
    "HDFS",
    "HIVE",
    "IMPERSONATE",
    "INSERT",
    "INTROSPECTION",
    "JDBC",
    "KAFKA",
    "KILL",
    "MONGO",
    "MOVE",
    "MYSQL",
    "NAMED",
    "NATS",
    "NONE",
    "ODBC",
    "OPTIMIZE",
    "POSTGRES",
    "RABBITMQ",
    "READ",
    "REDIS",
    "REMOTE",
    "ROLE",
    "S3",
    "SELECT",
    "SET",
    "SHOW",
    "SOURCES",
    "SQLITE",
    "SYSTEM",
    "TABLE",
    "TRUNCATE",
    "UNDROP",
    "URL",
    "WRITE",
    "YTSAURUS",
];

/// Returns the canonical access type when `action` is shaped like a ClickHouse
/// privilege (1-6 upper-case words led by a known keyword), else `None`.
fn ch_validated_action(action: &str) -> Option<String> {
    let a = ch_canonical_action(action);
    let words: Vec<&str> = a.split(' ').collect();
    let shaped = !words.is_empty()
        && words.len() <= 6
        && words
            .iter()
            .all(|w| !w.is_empty() && w.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'));
    (shaped && CH_PRIVILEGE_HEADS.contains(&words[0])).then_some(a)
}

/// `db.table` / `db.*` / `*.*` with each named part quoted.
fn ch_quote_resource(resource: &str) -> Result<String, ProbeError> {
    super::validate_no_nul(resource)?;
    let (db, table) = resource.split_once('.').unwrap_or((resource, "*"));
    let part = |p: &str| {
        if p == "*" {
            Ok("*".to_string())
        } else {
            quote_backtick_ident(p)
        }
    };
    Ok(format!("{}.{}", part(db)?, part(table)?))
}

/// Whether a granted access type covers the requested one (`ALL`, `ALTER` covers
/// `ALTER UPDATE`, `ALTER TABLE` covers table alters, `ALTER COLUMN` covers `ALTER ADD COLUMN`).
fn ch_action_covers(granted: &str, requested: &str) -> bool {
    let g = ch_canonical_action(granted);
    if g == requested || g == "ALL" {
        return true;
    }
    if requested.starts_with(&format!("{g} ")) {
        return true;
    }
    if let Some(rest) = requested.strip_prefix("ALTER ") {
        if g == "ALTER TABLE" {
            let not_table = [
                "VIEW", "DATABASE", "USER", "ROLE", "QUOTA", "ROW", "SETTINGS", "NAMED", "MASKING",
            ];
            return !not_table.iter().any(|n| rest.starts_with(n));
        }
        if let Some(noun) = g.strip_prefix("ALTER ")
            && !noun.contains(' ')
        {
            return rest.ends_with(&format!(" {noun}"));
        }
    }
    false
}

/// The database / table / column a request targets (`None` = every one).
#[derive(Debug, Clone, PartialEq, Eq)]
struct ChTarget {
    db: Option<String>,
    table: Option<String>,
    column: Option<String>,
}

impl ChTarget {
    fn parse(resource: &str, column: Option<&str>) -> Self {
        let (db, table) = resource.split_once('.').unwrap_or((resource, "*"));
        let opt = |s: &str| (s != "*" && !s.is_empty()).then(|| s.to_string());
        Self {
            db: opt(db),
            table: opt(table),
            column: column.map(str::to_string),
        }
    }
}

/// Specificity of a matching rule: 0 global, 1 database, 2 table, 3 column.
fn rule_level(g: &Grant, target: &ChTarget) -> Option<u8> {
    let wildcard = g.condition.as_deref() == Some(WILDCARD_CONDITION);
    let rule = ChTarget::parse(g.resource.as_str(), g.columns.first().map(String::as_str));
    let name_matches = |rule_name: &str, wanted: &Option<String>, wild: bool| match wanted {
        Some(w) => {
            if wild {
                w.starts_with(rule_name.trim_end_matches('*'))
            } else {
                w == rule_name
            }
        }
        None => false,
    };
    let Some(rdb) = &rule.db else {
        return Some(0);
    };
    let db_wild = wildcard && rule.table.is_none();
    if !name_matches(rdb, &target.db, db_wild) {
        return None;
    }
    let Some(rtable) = &rule.table else {
        return Some(1);
    };
    if !name_matches(rtable, &target.table, wildcard) {
        return None;
    }
    let Some(rcol) = &rule.column else {
        return Some(2);
    };
    match &target.column {
        Some(c) if c == rcol => Some(3),
        // A column rule under a whole-table request only narrows it.
        None => Some(4),
        Some(_) => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Access {
    Full,
    Partial,
    None,
}

struct AccessResult {
    level: Access,
    paths: Vec<GrantPath>,
    rejected: Vec<RejectedPath>,
}

/// ClickHouse merges the access of the user and every enabled role as a union;
/// within one grantee the most specific grant or partial revoke wins.
fn access_for(
    snapshot: &SecuritySnapshot,
    roles: &SessionRoles,
    active: bool,
    action: &str,
    target: &ChTarget,
) -> AccessResult {
    let subjects = if active {
        &roles.active
    } else {
        &roles.activatable
    };
    let mut out = AccessResult {
        level: Access::None,
        paths: Vec::new(),
        rejected: Vec::new(),
    };
    for (subject, chain) in subjects {
        let rules: Vec<(&Grant, u8)> = snapshot
            .grants
            .iter()
            .filter(|g| &g.subject == subject && ch_action_covers(g.action.as_str(), action))
            .filter_map(|g| rule_level(g, target).map(|lvl| (g, lvl)))
            .collect();
        if rules.is_empty() {
            continue;
        }
        let deciding = rules
            .iter()
            .filter(|(_, lvl)| *lvl <= 3)
            .max_by_key(|(g, lvl)| (*lvl, g.effect != Effect::Allow));
        let allowed = deciding.is_some_and(|(g, _)| g.effect == Effect::Allow);
        let narrower: Vec<&Grant> = rules
            .iter()
            .filter(|(_, lvl)| *lvl == 4)
            .map(|(g, _)| *g)
            .collect();
        let level = match (allowed, target.column.is_some()) {
            (true, true) => Access::Full,
            (true, false) if narrower.iter().any(|g| g.effect != Effect::Allow) => Access::Partial,
            (true, false) => Access::Full,
            (false, false) if narrower.iter().any(|g| g.effect == Effect::Allow) => Access::Partial,
            (false, _) => Access::None,
        };
        // `column_scoped`: the grant covers only some columns of a table-level request.
        let path_for = |g: &Grant, column_scoped: bool| GrantPath {
            chain: chain.clone(),
            grant_resource: g.resource.clone(),
            grant_action: g.action.clone(),
            effect: g.effect,
            delegable: g.delegable,
            explanation: {
                let columns = if g.columns.is_empty() {
                    String::new()
                } else {
                    format!("({})", g.columns.join(", "))
                };
                match (g.effect == Effect::Allow, column_scoped) {
                    (true, false) => sim_text!(
                        "services.security_simulator.clickhouse.explanation.grant",
                        "GRANT {action}{columns} on {resource}",
                        action = g.action,
                        columns = columns,
                        resource = g.resource
                    ),
                    (true, true) => sim_text!(
                        "services.security_simulator.clickhouse.explanation.grant_column_scoped",
                        "GRANT {action}{columns} on {resource} (column-scoped)",
                        action = g.action,
                        columns = columns,
                        resource = g.resource
                    ),
                    (false, false) => sim_text!(
                        "services.security_simulator.clickhouse.explanation.partial_revoke",
                        "Partial revoke of {action}{columns} on {resource}",
                        action = g.action,
                        columns = columns,
                        resource = g.resource
                    ),
                    (false, true) => sim_text!(
                        "services.security_simulator.clickhouse.explanation.partial_revoke_column_scoped",
                        "Partial revoke of {action}{columns} on {resource} (column-scoped)",
                        action = g.action,
                        columns = columns,
                        resource = g.resource
                    ),
                }
            },
        };
        match level {
            Access::Full | Access::Partial => {
                let g = match deciding {
                    Some((g, _)) if allowed => *g,
                    _ => narrower
                        .iter()
                        .find(|g| g.effect == Effect::Allow)
                        .copied()
                        .unwrap_or(rules[0].0),
                };
                out.paths.push(path_for(g, level == Access::Partial));
                if level == Access::Full || out.level == Access::None {
                    out.level = if out.level == Access::Full {
                        Access::Full
                    } else {
                        level
                    };
                }
            }
            Access::None => {
                if let Some((g, _)) = deciding
                    && g.effect != Effect::Allow
                {
                    out.rejected.push(RejectedPath {
                        chain: chain.clone(),
                        reason: sim_text!(
                            "services.security_simulator.clickhouse.reason.blocked_clickhouse_partial_revoke",
                            "{action} is blocked for '{subject}' by a ClickHouse partial revoke on {resource}.",
                            action = action,
                            subject = subject,
                            resource = g.resource
                        ),
                    });
                }
            }
        }
    }
    // Full access paths first.
    out.paths
        .sort_by_key(|p| p.explanation.ends_with("(column-scoped)"));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::security_simulator::core::{ScopeId, SessionContext};

    fn snap() -> SecuritySnapshot {
        let mut s = SecuritySnapshot::empty(
            "s",
            "c",
            "c",
            DatabaseType::ClickHouse,
            ScopeId::server("c", "ch"),
        );
        for cat in [
            EvidenceCategory::Principals,
            EvidenceCategory::RoleMemberships,
            EvidenceCategory::ObjectPermissions,
            EvidenceCategory::ColumnPermissions,
            EvidenceCategory::RowPolicies,
        ] {
            s.completeness.insert(cat, EvidenceCompleteness::Complete);
        }
        s
    }

    fn principal(s: &mut SecuritySnapshot, name: &str, role: bool) {
        s.principals.push(Principal {
            id: NativeId::new(name),
            display_name: name.into(),
            kind: if role {
                PrincipalKind::Role
            } else {
                PrincipalKind::Login
            },
            scope: s.scope.clone(),
            attributes: PrincipalAttributes::default(),
            provenance: None,
        });
    }

    fn rule(
        s: &mut SecuritySnapshot,
        subj: &str,
        res: &str,
        action: &str,
        col: Option<&str>,
        revoke: bool,
    ) {
        s.grants.push(Grant {
            subject: NativeId::new(subj),
            resource: NativeId::new(res),
            action: NativeAction::new(action),
            columns: col.into_iter().map(str::to_string).collect(),
            effect: if revoke {
                Effect::Revoke
            } else {
                Effect::Allow
            },
            grantor: None,
            delegable: false,
            is_default_acl: false,
            is_future_grant: false,
            host_scope: None,
            condition: None,
            provenance: None,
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

    fn eval(s: &SecuritySnapshot, p: &str, r: &str, a: &str, col: Option<&str>) -> Outcome {
        let mut req = AccessRequest::new(p, r, a);
        if let Some(c) = col {
            req = req.with_column(c);
        }
        ClickHouseSecurityAdapter.evaluate(s, &req).authorization
    }

    #[test]
    fn column_grants_and_column_revokes() {
        let mut s = snap();
        principal(&mut s, "u_col", false);
        principal(&mut s, "u_rev", false);
        rule(&mut s, "u_col", "sx.t", "SELECT", Some("a"), false);
        rule(&mut s, "u_rev", "sx.*", "SELECT", None, false);
        rule(&mut s, "u_rev", "sx.t", "SELECT", Some("ssn"), true);

        assert_eq!(
            eval(&s, "u_col", "sx.t", "SELECT", Some("a")),
            Outcome::Allowed
        );
        assert_eq!(
            eval(&s, "u_col", "sx.t", "SELECT", Some("ssn")),
            Outcome::Denied
        );
        assert_eq!(
            eval(&s, "u_col", "sx.t", "SELECT", None),
            Outcome::Conditional
        );
        assert_eq!(
            eval(&s, "u_rev", "sx.t", "SELECT", Some("a")),
            Outcome::Allowed
        );
        assert_eq!(
            eval(&s, "u_rev", "sx.t", "SELECT", Some("ssn")),
            Outcome::Denied
        );
        assert_eq!(
            eval(&s, "u_rev", "sx.t", "SELECT", None),
            Outcome::Conditional
        );
        assert_eq!(eval(&s, "u_rev", "sx.t2", "SELECT", None), Outcome::Allowed);
    }

    #[test]
    fn most_specific_rule_wins_and_grantees_union() {
        let mut s = snap();
        principal(&mut s, "u_glob", false);
        principal(&mut s, "u_mix", false);
        principal(&mut s, "r_all", true);
        rule(&mut s, "u_glob", "*.*", "SELECT", None, false);
        rule(&mut s, "u_glob", "sx.*", "SELECT", None, true);
        rule(&mut s, "u_glob", "sx.t2", "SELECT", None, false);
        rule(&mut s, "u_mix", "sx.*", "SELECT", None, false);
        rule(&mut s, "u_mix", "sx.t", "SELECT", None, true);
        rule(&mut s, "r_all", "sx.*", "SELECT", None, false);
        member(&mut s, "u_mix", "r_all", true);

        assert_eq!(eval(&s, "u_glob", "sx.t", "SELECT", None), Outcome::Denied);
        assert_eq!(
            eval(&s, "u_glob", "sx.t2", "SELECT", None),
            Outcome::Allowed
        );
        assert_eq!(
            eval(&s, "u_glob", "other.t", "SELECT", None),
            Outcome::Allowed
        );
        // The user's own partial revoke does not cancel the role's grant.
        assert_eq!(eval(&s, "u_mix", "sx.t", "SELECT", None), Outcome::Allowed);
    }

    #[test]
    fn non_default_and_nested_roles() {
        let mut s = snap();
        principal(&mut s, "u_role", false);
        principal(&mut s, "u_nodef", false);
        principal(&mut s, "r_read", true);
        principal(&mut s, "r_nested", true);
        rule(&mut s, "r_nested", "sx.t", "SELECT", None, false);
        member(&mut s, "r_read", "r_nested", true);
        member(&mut s, "u_role", "r_read", true);
        member(&mut s, "u_nodef", "r_read", false);
        assert_eq!(eval(&s, "u_role", "sx.t", "SELECT", None), Outcome::Allowed);
        assert_eq!(
            eval(&s, "u_nodef", "sx.t", "SELECT", None),
            Outcome::Conditional
        );
        let set_role = SessionContext {
            activated_roles: Some(vec![NativeId::new("r_read")]),
            ..Default::default()
        };
        let dec = ClickHouseSecurityAdapter.evaluate(
            &s,
            &AccessRequest::new("u_nodef", "sx.t", "SELECT").with_session(set_role),
        );
        assert_eq!(dec.authorization, Outcome::Allowed);
    }

    #[test]
    fn incomplete_discovery_is_unknown() {
        let mut s = snap();
        principal(&mut s, "u", false);
        s.completeness.insert(
            EvidenceCategory::RoleMemberships,
            EvidenceCompleteness::Unavailable { reason: "x".into() },
        );
        assert_eq!(eval(&s, "u", "sx.t", "SELECT", None), Outcome::Unknown);
    }

    #[test]
    fn action_hierarchy() {
        assert!(ch_action_covers("ALL", "SELECT"));
        assert!(ch_action_covers("ALTER", "ALTER UPDATE"));
        assert!(ch_action_covers("ALTER TABLE", "ALTER DELETE"));
        assert!(!ch_action_covers("ALTER TABLE", "ALTER VIEW MODIFY QUERY"));
        assert!(ch_action_covers("ALTER COLUMN", "ALTER ADD COLUMN"));
        assert!(!ch_action_covers("ALTER INDEX", "ALTER ADD COLUMN"));
        assert!(!ch_action_covers("SELECT", "INSERT"));
        assert_eq!(ch_canonical_action("update"), "ALTER UPDATE");
    }

    fn policy(name: &str, restrictive: bool, t: RowPolicyTargets) -> PolicyRule {
        PolicyRule {
            id: NativeId::new(format!("rp.a:{name}")),
            name: name.into(),
            resource: NativeId::new("rp.a"),
            enabled: t.apply_to_all || !t.apply_to_list.is_empty(),
            modality: if restrictive {
                PolicyModality::Restrictive
            } else {
                PolicyModality::Permissive
            },
            command: PolicyCommand::Select,
            sql_server_kind: None,
            target_roles: Vec::new(),
            using_predicate: Some("tenant = 1".into()),
            check_predicate: None,
            context_requirements: Vec::new(),
            provenance: Some(CatalogProvenance {
                source_object: "system.row_policies".into(),
                query_or_api: String::new(),
                observed_at_utc: String::new(),
                raw_detail: serde_json::to_string(&t).ok(),
            }),
        }
    }

    #[test]
    fn row_policy_targets() {
        let mut s = snap();
        for u in ["x1", "x2", "x3"] {
            principal(&mut s, u, false);
            rule(&mut s, u, "rp.*", "SELECT", None, false);
        }
        principal(&mut s, "rr", true);
        member(&mut s, "x2", "rr", true);
        s.policies.push(policy(
            "pa",
            false,
            RowPolicyTargets {
                apply_to_list: vec!["rr".into()],
                ..Default::default()
            },
        ));
        s.policies.push(policy(
            "pb",
            true,
            RowPolicyTargets {
                apply_to_all: true,
                apply_to_except: vec!["x3".into()],
                ..Default::default()
            },
        ));
        let rows = |u: &str| {
            ClickHouseSecurityAdapter
                .evaluate(&s, &AccessRequest::new(u, "rp.a", "SELECT"))
                .applied_policies
        };
        assert_eq!(rows("x1"), vec!["pb".to_string()]);
        assert_eq!(rows("x2"), vec!["pa".to_string(), "pb".to_string()]);
        assert!(rows("x3").is_empty());
        assert_eq!(
            cell_string_array(Some(&CellValue::String("['a','b']".into()))),
            vec!["a".to_string(), "b".to_string()]
        );
    }

    #[test]
    fn render_change_validates_actions() {
        let a = ClickHouseSecurityAdapter;
        let grant = |action: &str, cols: Vec<String>| HypotheticalChange::GrantPrivilege {
            subject: NativeId::new("u"),
            resource: NativeId::new("sx.t"),
            action: NativeAction::new(action),
            columns: cols,
            with_grant_option: false,
        };
        assert!(
            a.render_change(&grant("SELECT ON *.* TO evil; --", vec![]))
                .is_err()
        );
        assert!(a.render_change(&grant("FROB", vec![])).is_err());
        let ok = a.render_change(&grant("select", vec!["a".into()])).unwrap();
        assert_eq!(
            ok.forward_sql,
            vec!["GRANT SELECT(`a`) ON `sx`.`t` TO `u`;"]
        );
        let deny = a
            .render_change(&HypotheticalChange::DenyPrivilege {
                subject: NativeId::new("u"),
                resource: NativeId::new("sx.*"),
                action: NativeAction::new("SELECT"),
                columns: Vec::new(),
            })
            .unwrap();
        assert_eq!(deny.forward_sql, vec!["REVOKE SELECT ON `sx`.* FROM `u`;"]);
        let probe = a.plan_probe(
            &snap(),
            &AccessRequest::new("u", "sx.t", "SELECT; DROP TABLE x"),
            ProbeKind::NativePermissionCheck,
        );
        assert!(probe.is_err());
        let mut old = snap();
        old.engine_version = EngineVersion::parse("24.8.14.39", None, false);
        let probe = a.plan_probe(
            &old,
            &AccessRequest::new("u", "sx.t", "SELECT"),
            ProbeKind::NativePermissionCheck,
        );
        assert!(matches!(probe, Err(ProbeError::Unsupported { .. })));
    }
}
