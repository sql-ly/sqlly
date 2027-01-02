use std::collections::{BTreeMap, BTreeSet, VecDeque};

use async_trait::async_trait;
use sqlly_core::{ConnectionProfile, DatabaseType};
use uuid::Uuid;

use crate::query::QueryExecutor;

use super::{
    CancelToken, ChangeScript, DiscoveryScope, ProbeError, ProbeKind, ProbePlan, SecurityAdapter,
    UnsupportedChange, cell_bool_flag, cell_str, note_discovery_failure, quote_ansi_ident,
    quote_ansi_parts, quote_sql_string, resource_name_parts, run_discovery_query,
};
use crate::security_simulator::core::{
    AccessRequest, CapabilityId, CapabilitySet, CapabilityStatus, CatalogProvenance, DataOutcome,
    Decision, Effect, EngineVersion, Evidence, EvidenceCategory, EvidenceCompleteness,
    ExecutionSecurityMode, Grant, GrantPath, Membership, MembershipOptions, NativeAction, NativeId,
    Outcome, PolicyCommand, PolicyModality, PolicyRule, PrerequisiteStatus, Principal,
    PrincipalAttributes, PrincipalKind, RejectedPath, Resource, ResourceAttributes, ResourceKind,
    SecuritySnapshot, SessionContext, SimText, VerificationLevel,
};
use crate::security_simulator::probes::READ_ONLY_TRANSACTION;
use crate::security_simulator::scenarios::HypotheticalChange;

pub struct PostgresSecurityAdapter {
    database_type: DatabaseType,
}

impl PostgresSecurityAdapter {
    pub fn new(database_type: DatabaseType) -> Self {
        Self { database_type }
    }
}

#[async_trait]
impl SecurityAdapter for PostgresSecurityAdapter {
    fn database_type(&self) -> DatabaseType {
        self.database_type
    }

    fn adapter_name(&self) -> &'static str {
        "postgres"
    }

    fn capabilities(&self, version: &EngineVersion) -> CapabilitySet {
        let mut caps = CapabilitySet::new(self.database_type, self.adapter_name());
        let is_managed = !matches!(self.database_type, DatabaseType::Postgres);
        caps.set(
            CapabilityId::PrincipalInventory,
            CapabilityStatus::Supported,
            sim_text!(
                "services.security_simulator.postgres.capability.discovers_pg_roles_including_superuser_bypassrls",
                "Discovers pg_roles including SUPERUSER, BYPASSRLS, INHERIT, LOGIN, and VALID UNTIL."
            ),
            VerificationLevel::StaticInferred,
        )
        .set(
            CapabilityId::RoleGraph,
            CapabilityStatus::Supported,
            sim_text!(
                "services.security_simulator.postgres.capability.discovers_pg_auth_members_including_inherit",
                "Discovers pg_auth_members including INHERIT, SET, and ADMIN options."
            ),
            VerificationLevel::StaticInferred,
        )
        .set(
            CapabilityId::ExplicitDenial,
            CapabilityStatus::Unsupported,
            sim_text!(
                "services.security_simulator.postgres.capability.postgresql_acls_additive_plus_restrictive_rls",
                "PostgreSQL ACLs are additive (plus restrictive RLS policies); revoking PUBLIC or owner defaults removes grants rather than storing DENY entries."
            ),
            VerificationLevel::StaticInferred,
        )
        .set(
            CapabilityId::ColumnGrants,
            CapabilityStatus::Supported,
            sim_text!(
                "services.security_simulator.postgres.capability.discovers_pg_attribute_attacl_column_level",
                "Discovers pg_attribute.attacl column-level SELECT, INSERT, UPDATE, and REFERENCES grants."
            ),
            VerificationLevel::StaticInferred,
        )
        .set(
            CapabilityId::RoleActivation,
            CapabilityStatus::Supported,
            sim_text!(
                "services.security_simulator.postgres.capability.separates_automatically_inherited_roles_noinherit_set",
                "Separates automatically inherited roles from NOINHERIT / SET FALSE roles requiring SET ROLE."
            ),
            VerificationLevel::StaticInferred,
        )
        .set(
            CapabilityId::RowPolicyDiscovery,
            CapabilityStatus::Supported,
            sim_text!(
                "services.security_simulator.postgres.capability.discovers_pg_class_relrowsecurity_relforcerowsecurity_pg",
                "Discovers pg_class.relrowsecurity, relforcerowsecurity, and pg_policies."
            ),
            VerificationLevel::StaticInferred,
        )
        .set(
            CapabilityId::RowEvaluation,
            CapabilityStatus::Supported,
            sim_text!(
                "services.security_simulator.postgres.capability.evaluates_permissive_restrictive_using_policies_default",
                "Evaluates permissive OR and restrictive AND USING policies, default-deny empty RLS, and owner/BYPASSRLS bypasses."
            ),
            VerificationLevel::StaticInferred,
        )
        .set(
            CapabilityId::WritePredicateEvaluation,
            CapabilityStatus::Supported,
            sim_text!(
                "services.security_simulator.postgres.capability.differentiates_using_existing_row_visibility_check",
                "Differentiates USING (existing row visibility) from WITH CHECK (proposed row acceptance)."
            ),
            VerificationLevel::StaticInferred,
        )
        .set(
            CapabilityId::Masks,
            CapabilityStatus::Partial,
            sim_text!(
                "services.security_simulator.postgres.capability.core_postgresql_no_built_dynamic_masking",
                "Core PostgreSQL has no built-in dynamic masking catalog; view projections and extension masks are reported when visible."
            ),
            VerificationLevel::StaticInferred,
        )
        .set(
            CapabilityId::NativePermissionCheck,
            CapabilityStatus::Supported,
            sim_text!(
                "services.security_simulator.postgres.capability.supports_schema_privilege_table_privilege_column",
                "Supports has_schema_privilege, has_table_privilege, has_column_privilege, and pg_has_role."
            ),
            VerificationLevel::NativePermissionFunction,
        )
        .set(
            CapabilityId::Impersonation,
            if is_managed {
                CapabilityStatus::Partial
            } else {
                CapabilityStatus::Supported
            },
            sim_text!(
                "services.security_simulator.postgres.capability.supports_authorized_set_role_isolated_ephemeral",
                "Supports authorized SET ROLE on isolated ephemeral connections with ROLLBACK and socket disposal."
            ),
            VerificationLevel::ObservedBoundedRead,
        )
        .set(
            CapabilityId::DelegatedExecution,
            CapabilityStatus::Supported,
            sim_text!(
                "services.security_simulator.postgres.capability.models_security_definer_routines_default_owner",
                "Models SECURITY DEFINER routines, default owner-context views vs security_invoker views (PG 15+), and FDW user mappings."
            ),
            VerificationLevel::StaticInferred,
        )
        .set(
            CapabilityId::FutureGrants,
            CapabilityStatus::Supported,
            sim_text!(
                "services.security_simulator.postgres.capability.discovers_pg_default_acl_models_future",
                "Discovers pg_default_acl and models future-object scope separately from existing objects."
            ),
            VerificationLevel::StaticInferred,
        )
        .set(
            CapabilityId::ExternalIam,
            if is_managed {
                CapabilityStatus::Partial
            } else {
                CapabilityStatus::Unavailable
            },
            sim_text!(
                "services.security_simulator.postgres.capability.cloud_iam_oauth_rds_iam_authentication",
                "Cloud IAM / OAuth / RDS IAM authentication is external to pg_roles ACLs."
            ),
            VerificationLevel::Unavailable,
        )
        .set(
            CapabilityId::EffectiveAccessExplanation,
            CapabilityStatus::Supported,
            sim_text!(
                "services.security_simulator.postgres.capability.explains_schema_usage_prerequisites_acls_null",
                "Explains schema USAGE prerequisites, ACLs, NULL default ACLs, role activation, and RLS combination."
            ),
            VerificationLevel::StaticInferred,
        )
        .set(
            CapabilityId::WhatIfSimulation,
            CapabilityStatus::Supported,
            sim_text!(
                "services.security_simulator.postgres.capability.simulates_grants_revokes_memberships_ownership_rls",
                "Simulates grants, revokes, memberships, ownership, RLS flags, and policies."
            ),
            VerificationLevel::StaticInferred,
        )
        .set(
            CapabilityId::PolicyDiff,
            CapabilityStatus::Supported,
            sim_text!(
                "services.security_simulator.postgres.capability.diffs_principals_snapshots_what_if_scenarios",
                "Diffs principals, snapshots, and What-If scenarios."
            ),
            VerificationLevel::StaticInferred,
        )
        .set(
            CapabilityId::Audit,
            CapabilityStatus::Supported,
            sim_text!(
                "services.security_simulator.postgres.capability.exports_redacted_snapshots_signed_manifests_probe",
                "Exports redacted snapshots, signed manifests, and probe audit records."
            ),
            VerificationLevel::StaticInferred,
        );

        if let Some(major) = version.major
            && major < 15
        {
            caps.warnings.push(sim_text!(
                "services.security_simulator.postgres.capability_warning.postgresql_predates_security_invoker_views_pg",
                "PostgreSQL {major} predates security_invoker views (PG 15) and per-membership INHERIT/SET options (PG 16).",
                major = major
            ));
        }
        caps
    }

    fn default_matrix_actions(&self) -> Vec<NativeAction> {
        vec![
            NativeAction::new("USAGE"),
            NativeAction::new("SELECT"),
            NativeAction::new("INSERT"),
            NativeAction::new("UPDATE"),
            NativeAction::new("DELETE"),
            NativeAction::new("TRUNCATE"),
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
        let now = chrono::Utc::now().to_rfc3339();
        let mut snap = SecuritySnapshot::empty(
            format!("pg-{}", Uuid::new_v4()),
            profile.id.0.to_string(),
            profile.name.clone(),
            self.database_type,
            scope.scope.clone(),
        );
        snap.captured_at_utc = now.clone();

        // Session and version.
        match run_discovery_query(
            executor,
            profile,
            "SELECT session_user::text, current_user::text, current_setting('server_version'), current_setting('server_version_num')",
            cancel,
        )
        .await
        {
            Ok(rs) => {
                if let Some(row) = rs.rows.first() {
                    let s_user = cell_str(row, 0).unwrap_or_default();
                    let c_user = cell_str(row, 1).unwrap_or_default();
                    let ver = cell_str(row, 2).unwrap_or_default();
                    snap.collector_identity = if s_user == c_user {
                        c_user
                    } else {
                        format!("{s_user} (current_user: {c_user})")
                    };
                    snap.engine_version = EngineVersion::parse(
                        ver,
                        None,
                        !matches!(self.database_type, DatabaseType::Postgres),
                    );
                }
                snap.completeness
                    .insert(EvidenceCategory::SessionContext, EvidenceCompleteness::Complete);
            }
            Err(e) => {
                snap.partial_errors.push(format!("Session context failed: {e}"));
                snap.completeness.insert(
                    EvidenceCategory::SessionContext,
                    EvidenceCompleteness::Unavailable { reason: e },
                );
            }
        }

        // Always include PUBLIC pseudo-role.
        snap.principals.push(Principal {
            id: NativeId::new("PUBLIC"),
            display_name: "PUBLIC".to_string(),
            kind: PrincipalKind::PublicPseudoRole,
            scope: snap.scope.clone(),
            attributes: PrincipalAttributes {
                inherit_privileges: true,
                default_role_all: true,
                ..Default::default()
            },
            provenance: None,
        });

        // Roles (`pg_roles`).
        let roles_sql = "SELECT rolname, rolsuper, rolinherit, rolcanlogin, rolbypassrls, rolvaliduntil::text FROM pg_catalog.pg_roles ORDER BY rolname";
        match run_discovery_query(executor, profile, roles_sql, cancel).await {
            Ok(rs) => {
                for row in &rs.rows {
                    let Some(name) = cell_str(row, 0) else {
                        continue;
                    };
                    let rolsuper = cell_bool_flag(row, 1);
                    let rolinherit = cell_bool_flag(row, 2);
                    let rolcanlogin = cell_bool_flag(row, 3);
                    let rolbypassrls = cell_bool_flag(row, 4);
                    let valid_until = cell_str(row, 5);
                    let predefined = name.starts_with("pg_");
                    snap.principals.push(Principal {
                        id: NativeId::new(&name),
                        display_name: name,
                        kind: if rolcanlogin {
                            PrincipalKind::Login
                        } else {
                            PrincipalKind::Role
                        },
                        scope: snap.scope.clone(),
                        attributes: PrincipalAttributes {
                            is_superuser: rolsuper,
                            bypass_rls: rolbypassrls,
                            can_login: rolcanlogin,
                            inherit_privileges: rolinherit,
                            default_role_all: rolinherit,
                            is_fixed_role: predefined,
                            expires_at_utc: valid_until,
                            ..Default::default()
                        },
                        provenance: Some(CatalogProvenance {
                            source_object: "pg_catalog.pg_roles".to_string(),
                            query_or_api: "pg_roles".to_string(),
                            observed_at_utc: now.clone(),
                            raw_detail: None,
                        }),
                    });
                }
                snap.completeness
                    .insert(EvidenceCategory::Principals, EvidenceCompleteness::Complete);
            }
            Err(e) => {
                snap.partial_errors
                    .push(format!("pg_roles read failed: {e}"));
                snap.completeness.insert(
                    EvidenceCategory::Principals,
                    EvidenceCompleteness::Unavailable { reason: e },
                );
            }
        }

        // Memberships (`pg_auth_members`, supporting PG 16+ inherit_option/set_option with fallback).
        let pg16_plus = snap.engine_version.major.is_some_and(|m| m >= 16);
        snap.config.membership_inherit_per_grant = pg16_plus;
        let mem_sql = if pg16_plus {
            "SELECT r.rolname AS role_name, m.rolname AS member_name, am.admin_option, am.inherit_option, am.set_option, pg_catalog.pg_get_userbyid(am.grantor) FROM pg_catalog.pg_auth_members am JOIN pg_catalog.pg_roles r ON r.oid = am.roleid JOIN pg_catalog.pg_roles m ON m.oid = am.member"
        } else {
            "SELECT r.rolname AS role_name, m.rolname AS member_name, am.admin_option, m.rolinherit AS inherit_option, true AS set_option, pg_catalog.pg_get_userbyid(am.grantor) FROM pg_catalog.pg_auth_members am JOIN pg_catalog.pg_roles r ON r.oid = am.roleid JOIN pg_catalog.pg_roles m ON m.oid = am.member"
        };
        match run_discovery_query(executor, profile, mem_sql, cancel).await {
            Ok(rs) => {
                for row in &rs.rows {
                    let (Some(role), Some(member)) = (cell_str(row, 0), cell_str(row, 1)) else {
                        continue;
                    };
                    let admin_opt = cell_bool_flag(row, 2);
                    let inherit_opt = cell_bool_flag(row, 3);
                    let set_opt = cell_bool_flag(row, 4);
                    snap.memberships.push(Membership {
                        grantor: cell_str(row, 5).map(NativeId::new),
                        member: NativeId::new(member),
                        role: NativeId::new(role),
                        options: MembershipOptions {
                            inherit: inherit_opt,
                            can_set_role: set_opt,
                            admin_option: admin_opt,
                            default_active: inherit_opt,
                        },
                        provenance: Some(CatalogProvenance {
                            source_object: "pg_catalog.pg_auth_members".to_string(),
                            query_or_api: "pg_auth_members".to_string(),
                            observed_at_utc: now.clone(),
                            raw_detail: None,
                        }),
                    });
                }
                snap.completeness.insert(
                    EvidenceCategory::RoleMemberships,
                    EvidenceCompleteness::Complete,
                );
            }
            Err(e) => {
                snap.partial_errors
                    .push(format!("pg_auth_members read failed: {e}"));
                snap.completeness.insert(
                    EvidenceCategory::RoleMemberships,
                    EvidenceCompleteness::Unavailable { reason: e },
                );
            }
        }

        // The database owner is an implicit member of pg_database_owner (PG 14+), which
        // owns the public schema on PG 15+.
        // Applied at the end: a later successful read marks its category complete.
        let mut unread: Vec<(EvidenceCategory, &str, String)> = Vec::new();
        let owner = run_discovery_query(
            executor,
            profile,
            "SELECT pg_catalog.pg_get_userbyid(datdba) FROM pg_catalog.pg_database WHERE datname = current_database()",
            cancel,
        )
        .await;
        if let Err(e) = &owner {
            unread.push((
                EvidenceCategory::RoleMemberships,
                "pg_catalog.pg_database",
                e.clone(),
            ));
        }
        if let Ok(rs) = owner
            && let Some(owner) = rs.rows.first().and_then(|r| cell_str(r, 0))
            && snap
                .principal(&NativeId::new("pg_database_owner"))
                .is_some()
        {
            snap.memberships.push(Membership {
                grantor: None,
                member: NativeId::new(owner),
                role: NativeId::new("pg_database_owner"),
                options: MembershipOptions {
                    inherit: true,
                    can_set_role: false,
                    admin_option: false,
                    default_active: true,
                },
                provenance: Some(CatalogProvenance {
                    source_object: "pg_catalog.pg_database.datdba".to_string(),
                    query_or_api: "implicit pg_database_owner membership".to_string(),
                    observed_at_utc: now.clone(),
                    raw_detail: None,
                }),
            });
        }

        // Schemas (including empty ones) with their owners.
        let mut seen_schemas = BTreeSet::new();
        let schemas = run_discovery_query(
            executor,
            profile,
            "SELECT n.nspname, pg_catalog.pg_get_userbyid(n.nspowner), n.nspacl IS NULL FROM pg_catalog.pg_namespace n WHERE n.nspname NOT IN ('pg_catalog', 'information_schema', 'pg_toast') AND n.nspname NOT LIKE 'pg_temp_%' AND n.nspname NOT LIKE 'pg_toast_temp_%'",
            cancel,
        )
        .await;
        if let Err(e) = &schemas {
            unread.push((
                EvidenceCategory::Ownership,
                "pg_catalog.pg_namespace",
                e.clone(),
            ));
        }
        if let Ok(rs) = schemas {
            for row in &rs.rows {
                let Some(nsp) = cell_str(row, 0) else {
                    continue;
                };
                if seen_schemas.insert(nsp.clone()) {
                    snap.resources.push(Resource {
                        id: NativeId::new(format!("schema:{nsp}")),
                        display_name: nsp,
                        kind: ResourceKind::Schema,
                        scope: snap.scope.clone(),
                        parent: None,
                        attributes: ResourceAttributes {
                            owner: cell_str(row, 1).map(NativeId::new),
                            has_null_default_acl: cell_bool_flag(row, 2),
                            ..Default::default()
                        },
                        provenance: None,
                    });
                }
            }
        }

        // Schemas & relations (`pg_namespace` + `pg_class`).
        let rel_sql = format!(
            "SELECT n.nspname, c.relname, c.relkind::text, pg_catalog.pg_get_userbyid(c.relowner), c.relrowsecurity, c.relforcerowsecurity, c.relacl IS NULL AS acl_is_null, COALESCE(array_length(c.relacl, 1), 0) = 0 AND c.relacl IS NOT NULL AS acl_is_empty, COALESCE(c.reloptions::text, '') FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE n.nspname NOT IN ('pg_catalog', 'information_schema', 'pg_toast') AND n.nspname NOT LIKE 'pg_temp_%' AND c.relkind IN ('r','p','v','m','f','S') LIMIT {}",
            scope.max_objects.max(1)
        );
        match run_discovery_query(executor, profile, &rel_sql, cancel).await {
            Ok(rs) => {
                for row in &rs.rows {
                    let (Some(nsp), Some(rel), Some(rkind)) =
                        (cell_str(row, 0), cell_str(row, 1), cell_str(row, 2))
                    else {
                        continue;
                    };
                    let owner = cell_str(row, 3).map(NativeId::new);
                    let rls = cell_bool_flag(row, 4);
                    let force_rls = cell_bool_flag(row, 5);
                    let acl_null = cell_bool_flag(row, 6);
                    let acl_empty = cell_bool_flag(row, 7);
                    let relopts = cell_str(row, 8).unwrap_or_default();

                    let schema_id = NativeId::new(format!("schema:{nsp}"));
                    if seen_schemas.insert(nsp.clone()) {
                        snap.resources.push(Resource {
                            id: schema_id.clone(),
                            display_name: nsp.clone(),
                            kind: ResourceKind::Schema,
                            scope: snap.scope.clone(),
                            parent: None,
                            attributes: ResourceAttributes {
                                has_null_default_acl: nsp == "public",
                                ..Default::default()
                            },
                            provenance: None,
                        });
                    }

                    let kind = match rkind.as_str() {
                        "v" => ResourceKind::View,
                        "m" => ResourceKind::MaterializedView,
                        "S" => ResourceKind::Sequence,
                        _ => ResourceKind::Table,
                    };
                    let sec_mode = if kind == ResourceKind::View {
                        if is_security_invoker(&relopts) {
                            Some(ExecutionSecurityMode::Invoker)
                        } else {
                            owner.as_ref().map(|own| ExecutionSecurityMode::Definer {
                                run_as: own.clone(),
                                roles_disabled: false,
                            })
                        }
                    } else {
                        None
                    };

                    snap.resources.push(Resource {
                        id: NativeId::new(format!("{nsp}.{rel}")),
                        display_name: format!("{nsp}.{rel}"),
                        kind,
                        scope: snap.scope.clone(),
                        parent: Some(schema_id),
                        attributes: ResourceAttributes {
                            owner,
                            rls_enabled: rls,
                            force_rls,
                            has_null_default_acl: acl_null,
                            has_explicit_empty_acl: acl_empty,
                            security_mode: sec_mode,
                            ..Default::default()
                        },
                        provenance: None,
                    });
                }
                snap.completeness
                    .insert(EvidenceCategory::Ownership, EvidenceCompleteness::Complete);
                snap.completeness.insert(
                    EvidenceCategory::RoutinesAndViews,
                    EvidenceCompleteness::Complete,
                );
            }
            Err(e) => {
                snap.partial_errors
                    .push(format!("Relation discovery failed: {e}"));
                snap.completeness.insert(
                    EvidenceCategory::Ownership,
                    EvidenceCompleteness::Unavailable { reason: e },
                );
            }
        }

        // View dependencies (`pg_rewrite` rule -> `pg_depend` -> referenced relation). A view
        // reads its base relations with its owner's privileges unless it is security_invoker
        // (PG 15+), so evaluation checks them against the owner or the caller.
        let dep_sql = format!(
            "SELECT DISTINCT vn.nspname, v.relname, tn.nspname, t.relname FROM pg_catalog.pg_rewrite rw JOIN pg_catalog.pg_class v ON v.oid = rw.ev_class JOIN pg_catalog.pg_namespace vn ON vn.oid = v.relnamespace JOIN pg_catalog.pg_depend d ON d.classid = 'pg_catalog.pg_rewrite'::regclass AND d.objid = rw.oid AND d.refclassid = 'pg_catalog.pg_class'::regclass AND d.deptype = 'n' JOIN pg_catalog.pg_class t ON t.oid = d.refobjid JOIN pg_catalog.pg_namespace tn ON tn.oid = t.relnamespace WHERE v.relkind IN ('v', 'm') AND t.oid <> v.oid AND t.relkind IN ('r', 'p', 'v', 'm', 'f') AND vn.nspname NOT IN ('pg_catalog', 'information_schema', 'pg_toast') AND vn.nspname NOT LIKE 'pg_temp_%' LIMIT {}",
            scope.max_objects.max(1).saturating_mul(8)
        );
        match run_discovery_query(executor, profile, &dep_sql, cancel).await {
            Ok(rs) => {
                for row in &rs.rows {
                    let (Some(vs), Some(vn), Some(ts), Some(tn)) = (
                        cell_str(row, 0),
                        cell_str(row, 1),
                        cell_str(row, 2),
                        cell_str(row, 3),
                    ) else {
                        continue;
                    };
                    let view_id = NativeId::new(format!("{vs}.{vn}"));
                    let dep_id = NativeId::new(format!("{ts}.{tn}"));
                    if let Some(view) = snap.resources.iter_mut().find(|r| r.id == view_id)
                        && !view.attributes.dependencies.contains(&dep_id)
                    {
                        view.attributes.dependencies.push(dep_id);
                    }
                }
            }
            Err(e) => {
                note_discovery_failure(
                    &mut snap,
                    EvidenceCategory::RoutinesAndViews,
                    "View dependency discovery (pg_rewrite/pg_depend)",
                    &e,
                );
            }
        }

        // Functions and procedures: EXECUTE defaults to PUBLIC, SECURITY DEFINER runs as owner.
        let fn_sql = format!(
            "SELECT n.nspname, p.proname || '(' || pg_catalog.pg_get_function_identity_arguments(p.oid) || ')', p.prokind::text, pg_catalog.pg_get_userbyid(p.proowner), p.prosecdef FROM pg_catalog.pg_proc p JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace WHERE n.nspname NOT IN ('pg_catalog', 'information_schema') AND n.nspname NOT LIKE 'pg_temp_%' AND p.prokind IN ('f', 'p') AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_depend d WHERE d.classid = 'pg_catalog.pg_proc'::regclass AND d.objid = p.oid AND d.deptype = 'e') LIMIT {}",
            scope.max_objects.max(1)
        );
        match run_discovery_query(executor, profile, &fn_sql, cancel).await {
            Ok(rs) => {
                for row in &rs.rows {
                    let (Some(nsp), Some(sig), Some(kind)) =
                        (cell_str(row, 0), cell_str(row, 1), cell_str(row, 2))
                    else {
                        continue;
                    };
                    let owner = cell_str(row, 3).map(NativeId::new);
                    let definer = cell_bool_flag(row, 4);
                    snap.resources.push(Resource {
                        id: NativeId::new(format!("{nsp}.{sig}")),
                        display_name: format!("{nsp}.{sig}"),
                        kind: if kind == "p" {
                            ResourceKind::Procedure
                        } else {
                            ResourceKind::Function
                        },
                        scope: snap.scope.clone(),
                        parent: Some(NativeId::new(format!("schema:{nsp}"))),
                        attributes: ResourceAttributes {
                            security_mode: Some(match (&owner, definer) {
                                (Some(o), true) => ExecutionSecurityMode::Definer {
                                    run_as: o.clone(),
                                    roles_disabled: false,
                                },
                                _ => ExecutionSecurityMode::Invoker,
                            }),
                            owner,
                            ..Default::default()
                        },
                        provenance: None,
                    });
                }
            }
            Err(e) => unread.push((EvidenceCategory::Ownership, "pg_catalog.pg_proc", e)),
        }

        // Exploded schema + relation ACLs (`aclexplode`).
        let acl_sql = "SELECT 'schema:' || n.nspname AS res_id, CASE x.grantee WHEN 0 THEN 'PUBLIC' ELSE pg_catalog.pg_get_userbyid(x.grantee) END AS grantee, x.privilege_type, x.is_grantable, pg_catalog.pg_get_userbyid(x.grantor) FROM pg_catalog.pg_namespace n CROSS JOIN LATERAL pg_catalog.aclexplode(COALESCE(n.nspacl, pg_catalog.acldefault('n', n.nspowner))) x WHERE n.nspname NOT IN ('pg_catalog', 'information_schema', 'pg_toast') AND n.nspname NOT LIKE 'pg_temp_%' UNION ALL SELECT n.nspname || '.' || c.relname AS res_id, CASE x.grantee WHEN 0 THEN 'PUBLIC' ELSE pg_catalog.pg_get_userbyid(x.grantee) END AS grantee, x.privilege_type, x.is_grantable, pg_catalog.pg_get_userbyid(x.grantor) FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace CROSS JOIN LATERAL pg_catalog.aclexplode(COALESCE(c.relacl, pg_catalog.acldefault(CASE c.relkind WHEN 'S' THEN 's'::\"char\" ELSE 'r'::\"char\" END, c.relowner))) x WHERE n.nspname NOT IN ('pg_catalog', 'information_schema', 'pg_toast') AND n.nspname NOT LIKE 'pg_temp_%' AND c.relkind IN ('r','p','v','m','f','S') UNION ALL SELECT n.nspname || '.' || p.proname || '(' || pg_catalog.pg_get_function_identity_arguments(p.oid) || ')' AS res_id, CASE x.grantee WHEN 0 THEN 'PUBLIC' ELSE pg_catalog.pg_get_userbyid(x.grantee) END AS grantee, x.privilege_type, x.is_grantable, pg_catalog.pg_get_userbyid(x.grantor) FROM pg_catalog.pg_proc p JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace CROSS JOIN LATERAL pg_catalog.aclexplode(COALESCE(p.proacl, pg_catalog.acldefault('f', p.proowner))) x WHERE n.nspname NOT IN ('pg_catalog', 'information_schema') AND n.nspname NOT LIKE 'pg_temp_%' AND p.prokind IN ('f', 'p')";
        match run_discovery_query(executor, profile, acl_sql, cancel).await {
            Ok(rs) => {
                for row in &rs.rows {
                    let (Some(res_id), Some(grantee), Some(priv_type)) =
                        (cell_str(row, 0), cell_str(row, 1), cell_str(row, 2))
                    else {
                        continue;
                    };
                    let grantable = cell_bool_flag(row, 3);
                    let grantor = cell_str(row, 4).map(NativeId::new);
                    snap.grants.push(Grant {
                        subject: NativeId::new(grantee),
                        resource: NativeId::new(res_id),
                        action: NativeAction::new(priv_type),
                        columns: Vec::new(),
                        effect: Effect::Allow,
                        grantor,
                        delegable: grantable,
                        is_default_acl: false,
                        is_future_grant: false,
                        host_scope: None,
                        condition: None,
                        provenance: Some(CatalogProvenance {
                            source_object: "aclexplode(nspacl / relacl / proacl)".to_string(),
                            query_or_api: "pg_namespace + pg_class + pg_proc".to_string(),
                            observed_at_utc: now.clone(),
                            raw_detail: None,
                        }),
                    });
                }
                snap.completeness.insert(
                    EvidenceCategory::ObjectPermissions,
                    EvidenceCompleteness::Complete,
                );
            }
            Err(e) => {
                snap.partial_errors
                    .push(format!("ACL explosion failed: {e}"));
                snap.completeness.insert(
                    EvidenceCategory::ObjectPermissions,
                    EvidenceCompleteness::Unavailable { reason: e },
                );
            }
        }

        // Column ACLs (`pg_attribute.attacl`).
        let col_acl_sql = "SELECT n.nspname || '.' || c.relname, a.attname, CASE x.grantee WHEN 0 THEN 'PUBLIC' ELSE pg_catalog.pg_get_userbyid(x.grantee) END, x.privilege_type, x.is_grantable, pg_catalog.pg_get_userbyid(x.grantor) FROM pg_catalog.pg_attribute a JOIN pg_catalog.pg_class c ON c.oid = a.attrelid JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace CROSS JOIN LATERAL pg_catalog.aclexplode(a.attacl) x WHERE a.attnum > 0 AND NOT a.attisdropped AND a.attacl IS NOT NULL AND n.nspname NOT IN ('pg_catalog', 'information_schema', 'pg_toast')";
        let col_acl = run_discovery_query(executor, profile, col_acl_sql, cancel).await;
        if let Err(e) = &col_acl {
            snap.partial_errors
                .push(format!("Column ACL read failed: {e}"));
            snap.completeness.insert(
                EvidenceCategory::ColumnPermissions,
                EvidenceCompleteness::Unavailable { reason: e.clone() },
            );
        }
        if let Ok(rs) = col_acl {
            for row in &rs.rows {
                if let (Some(res_id), Some(col), Some(grantee), Some(priv_type)) = (
                    cell_str(row, 0),
                    cell_str(row, 1),
                    cell_str(row, 2),
                    cell_str(row, 3),
                ) {
                    snap.grants.push(Grant {
                        subject: NativeId::new(grantee),
                        resource: NativeId::new(res_id),
                        action: NativeAction::new(priv_type),
                        columns: vec![col],
                        effect: Effect::Allow,
                        grantor: cell_str(row, 5).map(NativeId::new),
                        delegable: cell_bool_flag(row, 4),
                        is_default_acl: false,
                        is_future_grant: false,
                        host_scope: None,
                        condition: None,
                        provenance: None,
                    });
                }
            }
            snap.completeness.insert(
                EvidenceCategory::ColumnPermissions,
                EvidenceCompleteness::Complete,
            );
        }

        // Row-level security policies (`pg_policies`).
        let pol_sql = "SELECT schemaname, tablename, policyname, permissive, pg_catalog.array_to_json(roles)::text, cmd, qual, with_check FROM pg_catalog.pg_policies";
        match run_discovery_query(executor, profile, pol_sql, cancel).await {
            Ok(rs) => {
                for row in &rs.rows {
                    let (Some(sc), Some(tb), Some(pname)) =
                        (cell_str(row, 0), cell_str(row, 1), cell_str(row, 2))
                    else {
                        continue;
                    };
                    let perm_str = cell_str(row, 3).unwrap_or_else(|| "PERMISSIVE".to_string());
                    let roles_raw = cell_str(row, 4).unwrap_or_default();
                    let cmd_raw = cell_str(row, 5).unwrap_or_else(|| "ALL".to_string());
                    let qual = cell_str(row, 6);
                    let wcheck = cell_str(row, 7);

                    // `TO public` means every role, which the evaluator models as no targets.
                    let roles: Vec<NativeId> = serde_json::from_str::<Vec<String>>(&roles_raw)
                        .unwrap_or_default()
                        .into_iter()
                        .filter(|s| s != "public")
                        .map(NativeId::new)
                        .collect();

                    let cmd = match cmd_raw.to_ascii_uppercase().as_str() {
                        "SELECT" => PolicyCommand::Select,
                        "INSERT" => PolicyCommand::Insert,
                        "UPDATE" => PolicyCommand::Update,
                        "DELETE" => PolicyCommand::Delete,
                        _ => PolicyCommand::All,
                    };

                    snap.policies.push(PolicyRule {
                        id: NativeId::new(format!("{sc}.{tb}:{pname}")),
                        name: pname,
                        resource: NativeId::new(format!("{sc}.{tb}")),
                        enabled: true,
                        modality: if perm_str.eq_ignore_ascii_case("RESTRICTIVE") {
                            PolicyModality::Restrictive
                        } else {
                            PolicyModality::Permissive
                        },
                        command: cmd,
                        sql_server_kind: None,
                        target_roles: roles,
                        using_predicate: qual,
                        check_predicate: wcheck,
                        context_requirements: Vec::new(),
                        provenance: None,
                    });
                }
                snap.completeness.insert(
                    EvidenceCategory::RowPolicies,
                    EvidenceCompleteness::Complete,
                );
            }
            Err(e) => {
                snap.completeness.insert(
                    EvidenceCategory::RowPolicies,
                    EvidenceCompleteness::Partial { reason: e },
                );
            }
        }

        for (category, source, error) in unread {
            snap.note_unread(category, source, &error);
        }

        snap
    }

    fn evaluate(&self, snapshot: &SecuritySnapshot, request: &AccessRequest) -> Decision {
        evaluate_with_view_bases(snapshot, request, request, 0, true)
    }

    fn plan_probe(
        &self,
        snapshot: &SecuritySnapshot,
        request: &AccessRequest,
        kind: ProbeKind,
    ) -> Result<ProbePlan, ProbeError> {
        let role_lit = quote_sql_string(request.principal.as_str())?;
        let act_lit = quote_sql_string(request.action.as_str())?;

        match kind {
            ProbeKind::NativePermissionCheck => {
                let stmt = if let Some(schema_name) =
                    request.resource.as_str().strip_prefix("schema:")
                {
                    let sc_lit = quote_sql_string(schema_name)?;
                    format!(
                        "SELECT pg_catalog.has_schema_privilege({role_lit}, {sc_lit}, {act_lit})"
                    )
                } else if let Some(col) = &request.column {
                    let obj_lit = quote_sql_string(&pg_object_path(request.resource.as_str())?)?;
                    let col_lit = quote_sql_string(col)?;
                    format!(
                        "SELECT pg_catalog.has_column_privilege({role_lit}, {obj_lit}, {col_lit}, {act_lit})"
                    )
                } else if request.resource.as_str().contains('(') {
                    let fn_lit = quote_sql_string(&pg_object_path(request.resource.as_str())?)?;
                    format!(
                        "SELECT pg_catalog.has_function_privilege({role_lit}, {fn_lit}, {act_lit})"
                    )
                } else {
                    // has_table_privilege parses the text as a qualified name, so quote each
                    // part to keep mixed-case and dotted identifiers intact.
                    let obj_lit = quote_sql_string(&pg_object_path(request.resource.as_str())?)?;
                    format!(
                        "SELECT pg_catalog.has_table_privilege({role_lit}, {obj_lit}, {act_lit})"
                    )
                };
                Ok(ProbePlan {
                    kind,
                    verification_level: VerificationLevel::NativePermissionFunction,
                    target_principal: request.principal.clone(),
                    target_resource: request.resource.clone(),
                    requires_ephemeral_connection: true,
                    requires_impersonation: false,
                    statements: vec![stmt],
                    cleanup_statements: Vec::new(),
                    row_limit: 1,
                    timeout_ms: 5_000,
                    notes: vec![
                        "Evaluates PostgreSQL catalog privilege functions without switching session role."
                            .to_string(),
                    ],
                })
            }
            ProbeKind::BoundedRead => {
                if !request
                    .action
                    .as_str()
                    .trim()
                    .eq_ignore_ascii_case("SELECT")
                {
                    return Err(ProbeError::Unsupported {
                        reason: "Bounded read probes apply only to SELECT.".to_string(),
                    });
                }
                let role_ident = quote_ansi_ident(request.principal.as_str())?;
                let obj_ident = quote_ansi_parts(&resource_name_parts(
                    Some(snapshot),
                    request.resource.as_str(),
                ))?;
                let proj = if let Some(col) = &request.column {
                    quote_ansi_ident(col)?
                } else {
                    "1 AS probe_marker".to_string()
                };
                // Also when the session user is the principal but the
                // connection runs as another role.
                let needs_set_role = snapshot.collector_identity != request.principal.as_str();
                // Role and settings end with the transaction.
                let mut stmts = vec![READ_ONLY_TRANSACTION.to_string()];
                if needs_set_role {
                    stmts.push(format!("SET LOCAL ROLE {role_ident}"));
                }
                for (k, v) in &request.session.attributes {
                    let k_lit = quote_sql_string(k)?;
                    let v_lit = quote_sql_string(v)?;
                    stmts.push(format!(
                        "SELECT pg_catalog.set_config({k_lit}, {v_lit}, true)"
                    ));
                }
                stmts.push(format!("SELECT {proj} FROM {obj_ident} LIMIT 1"));
                stmts.push("ROLLBACK".to_string());
                Ok(ProbePlan {
                    kind,
                    verification_level: VerificationLevel::ObservedBoundedRead,
                    target_principal: request.principal.clone(),
                    target_resource: request.resource.clone(),
                    requires_ephemeral_connection: true,
                    requires_impersonation: needs_set_role,
                    statements: stmts,
                    cleanup_statements: vec!["ROLLBACK".to_string()],
                    row_limit: 1,
                    timeout_ms: 5_000,
                    notes: vec![
                        "Runs in a read-only transaction on an ephemeral session, with LIMIT 1, and is rolled back."
                            .to_string(),
                    ],
                })
            }
            ProbeKind::SandboxWrite => Err(ProbeError::Unsupported {
                reason: "Live write probes require disposable sandbox fixtures.".to_string(),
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
        let fmt_grantee = |id: &NativeId| -> Result<String, UnsupportedChange> {
            if id.as_str().eq_ignore_ascii_case("PUBLIC") {
                Ok("PUBLIC".to_string())
            } else {
                map_q(quote_ansi_ident(id.as_str()))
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
                let subj = fmt_grantee(subject)?;
                let action = pg_privilege(action)?;
                let target = pg_grant_target(resource, &action)?;
                let cols = if columns.is_empty() {
                    String::new()
                } else {
                    let cs = columns
                        .iter()
                        .map(|c| map_q(quote_ansi_ident(c)))
                        .collect::<Result<Vec<_>, _>>()?;
                    format!(" ({})", cs.join(", "))
                };
                let wgo = if *with_grant_option {
                    " WITH GRANT OPTION"
                } else {
                    ""
                };
                Ok(ChangeScript {
                    dialect: "postgres".to_string(),
                    forward_sql: vec![format!("GRANT {action}{cols} ON {target} TO {subj}{wgo};")],
                    rollback_guidance: vec![format!(
                        "REVOKE {action}{cols} ON {target} FROM {subj};"
                    )],
                    prerequisites: vec![sim_text!(
                        "services.security_simulator.postgres.script_prerequisite.ensure_grantee_also_holds_usage_containing",
                        "Ensure grantee also holds USAGE on the containing schema."
                    )],
                    warnings: Vec::new(),
                })
            }
            HypotheticalChange::RevokePrivilege {
                subject,
                resource,
                action,
                columns,
            } => {
                let subj = fmt_grantee(subject)?;
                let action = pg_privilege(action)?;
                let target = pg_grant_target(resource, &action)?;
                let cols = if columns.is_empty() {
                    String::new()
                } else {
                    let cs = columns
                        .iter()
                        .map(|c| map_q(quote_ansi_ident(c)))
                        .collect::<Result<Vec<_>, _>>()?;
                    format!(" ({})", cs.join(", "))
                };
                Ok(ChangeScript {
                    dialect: "postgres".to_string(),
                    forward_sql: vec![format!(
                        "REVOKE {action}{cols} ON {target} FROM {subj} CASCADE;"
                    )],
                    rollback_guidance: vec![format!("GRANT {action}{cols} ON {target} TO {subj};")],
                    prerequisites: Vec::new(),
                    warnings: vec![sim_text!(
                        "services.security_simulator.postgres.warning.cascade_revokes_dependent_privileges_granted_role",
                        "CASCADE revokes dependent privileges granted by this role; rollback does not automatically recreate dependent grants."
                    )],
                })
            }
            HypotheticalChange::AddRoleMember {
                member,
                role,
                options,
            } => {
                let r = map_q(quote_ansi_ident(role.as_str()))?;
                let m = map_q(quote_ansi_ident(member.as_str()))?;
                let mut opts = Vec::new();
                if options.admin_option {
                    opts.push("ADMIN TRUE");
                }
                opts.push(if options.inherit {
                    "INHERIT TRUE"
                } else {
                    "INHERIT FALSE"
                });
                opts.push(if options.can_set_role {
                    "SET TRUE"
                } else {
                    "SET FALSE"
                });
                Ok(ChangeScript {
                    dialect: "postgres".to_string(),
                    forward_sql: vec![format!("GRANT {r} TO {m} WITH {};", opts.join(", "))],
                    rollback_guidance: vec![format!("REVOKE {r} FROM {m};")],
                    prerequisites: Vec::new(),
                    warnings: vec![sim_text!(
                        "services.security_simulator.postgres.warning.per_membership_inherit_set_options_require",
                        "Per-membership INHERIT/SET options require PostgreSQL 16 or newer."
                    )],
                })
            }
            HypotheticalChange::RemoveRoleMember { member, role } => {
                let r = map_q(quote_ansi_ident(role.as_str()))?;
                let m = map_q(quote_ansi_ident(member.as_str()))?;
                Ok(ChangeScript {
                    dialect: "postgres".to_string(),
                    forward_sql: vec![format!("REVOKE {r} FROM {m};")],
                    rollback_guidance: vec![format!("GRANT {r} TO {m};")],
                    prerequisites: Vec::new(),
                    warnings: Vec::new(),
                })
            }
            HypotheticalChange::SetRlsEnabled {
                resource,
                enabled,
                force_rls,
            } => {
                let tbl = map_q(quote_ansi_parts(&resource_name_parts(
                    None,
                    resource.as_str(),
                )))?;
                let en = if *enabled { "ENABLE" } else { "DISABLE" };
                let fr = if *force_rls { "FORCE" } else { "NO FORCE" };
                Ok(ChangeScript {
                    dialect: "postgres".to_string(),
                    forward_sql: vec![
                        format!("ALTER TABLE {tbl} {en} ROW LEVEL SECURITY;"),
                        format!("ALTER TABLE {tbl} {fr} ROW LEVEL SECURITY;"),
                    ],
                    rollback_guidance: vec![format!(
                        "ALTER TABLE {tbl} DISABLE ROW LEVEL SECURITY;"
                    )],
                    prerequisites: vec![sim_text!(
                        "services.security_simulator.postgres.script_prerequisite.requires_ownership_target_table",
                        "Requires ownership of the target table."
                    )],
                    warnings: vec![sim_text!(
                        "services.security_simulator.postgres.warning.enabling_rls_without_least_one_permissive",
                        "Enabling RLS without at least one permissive policy denies all row access to non-bypass roles."
                    )],
                })
            }
            HypotheticalChange::ChangeOwner {
                resource,
                new_owner,
            } => {
                let target = if let Some(sc) = resource.as_str().strip_prefix("schema:") {
                    format!("SCHEMA {}", map_q(quote_ansi_ident(sc))?)
                } else if resource.as_str().contains('(') {
                    format!("ROUTINE {}", map_q(pg_object_path(resource.as_str()))?)
                } else {
                    format!(
                        "TABLE {}",
                        map_q(quote_ansi_parts(&resource_name_parts(
                            None,
                            resource.as_str()
                        )))?
                    )
                };
                let own = map_q(quote_ansi_ident(new_owner.as_str()))?;
                Ok(ChangeScript {
                    dialect: "postgres".to_string(),
                    forward_sql: vec![format!("ALTER {target} OWNER TO {own};")],
                    rollback_guidance: vec![
                        "-- Restore previous owner with ALTER TABLE ... OWNER TO <prior_owner>;"
                            .to_string(),
                    ],
                    prerequisites: vec![sim_text!(
                        "services.security_simulator.postgres.script_prerequisite.caller_must_member_both_current_new",
                        "Caller must be member of both current and new owner roles and hold CREATE on the schema."
                    )],
                    warnings: Vec::new(),
                })
            }
            HypotheticalChange::DenyPrivilege { .. } => Err(UnsupportedChange {
                reason: sim_text!(
                    "services.security_simulator.postgres.unsupported.postgresql_no_explicit_deny_privilege_statement",
                    "PostgreSQL has no explicit DENY privilege statement; use REVOKE or a RESTRICTIVE row security policy."
                ),
            }),
            _ => Err(UnsupportedChange {
                reason: sim_text!(
                    "services.security_simulator.postgres.unsupported.review_custom_policy_role_ddl_directly",
                    "Review custom policy or role DDL directly in a query tab."
                ),
            }),
        }
    }
}

/// Roles reachable from `root` through inheriting memberships, with one path to each.
/// From PostgreSQL 16 the per-grant INHERIT option decides; before that the member's
/// role-level INHERIT attribute does (discovery copies it onto each edge).
fn inherited_roles(
    snapshot: &SecuritySnapshot,
    root: &NativeId,
) -> (BTreeSet<NativeId>, BTreeMap<NativeId, Vec<NativeId>>) {
    let per_grant = snapshot.membership_inherit_per_grant();
    let member_inherits = |id: &NativeId| {
        per_grant
            || snapshot
                .principal(id)
                .map(|p| p.attributes.inherit_privileges)
                .unwrap_or(true)
    };
    walk_memberships(snapshot, root, |edge| {
        edge.options.inherit && member_inherits(&edge.member)
    })
}

/// Roles `root` may `SET ROLE` to: every grant on the chain must carry the SET option
/// (always true before PostgreSQL 16).
fn settable_roles(
    snapshot: &SecuritySnapshot,
    root: &NativeId,
) -> BTreeMap<NativeId, Vec<NativeId>> {
    let (mut set, paths) = walk_memberships(snapshot, root, |edge| edge.options.can_set_role);
    set.remove(root);
    paths.into_iter().filter(|(r, _)| set.contains(r)).collect()
}

fn walk_memberships(
    snapshot: &SecuritySnapshot,
    root: &NativeId,
    follow: impl Fn(&Membership) -> bool,
) -> (BTreeSet<NativeId>, BTreeMap<NativeId, Vec<NativeId>>) {
    let mut seen = BTreeSet::from([root.clone()]);
    let mut paths = BTreeMap::from([(root.clone(), vec![root.clone()])]);
    let mut queue = VecDeque::from([root.clone()]);
    while let Some(curr) = queue.pop_front() {
        let path = paths.get(&curr).cloned().unwrap_or_default();
        for edge in snapshot.memberships.iter().filter(|m| m.member == curr) {
            if !follow(edge) || !seen.insert(edge.role.clone()) {
                continue;
            }
            let mut next = path.clone();
            next.push(edge.role.clone());
            paths.insert(edge.role.clone(), next);
            queue.push_back(edge.role.clone());
        }
    }
    (seen, paths)
}

/// `may_set_role` is false where no session of that role exists, as when a view
/// checks its owner: what SET ROLE would add does not count there. A view keeps
/// its relations by OID, so `through_view` needs no USAGE on their schema.
fn evaluate_direct(
    snapshot: &SecuritySnapshot,
    request: &AccessRequest,
    may_set_role: bool,
    through_view: bool,
) -> Decision {
    let mut evidence = Vec::new();
    let mut limitations: Vec<SimText> = Vec::new();
    let mut winning_paths = Vec::new();
    let mut alternate_paths = Vec::new();
    let mut rejected_paths = Vec::new();
    let mut prerequisites = Vec::new();

    let cycle_detected = !snapshot
        .membership_closure(&request.principal, &SessionContext::default())
        .cycles
        .is_empty();
    if cycle_detected {
        limitations.push(sim_text!(
            "services.security_simulator.postgres.limitation.role_membership_cycle_detected_bounded",
            "Role membership cycle detected and bounded."
        ));
    }

    let blank = |authorization: Outcome| Decision {
        authorization,
        cycle_detected,
        ..Decision::unknown(request)
    };

    let Some(principal) = snapshot.principal(&request.principal) else {
        let mut d = blank(Outcome::Unknown);
        d.limitations = vec![sim_text!(
            "services.security_simulator.postgres.limitation.principal_missing_discovered_pg_roles_metadata",
            "Principal '{principal}' is missing from discovered pg_roles metadata.",
            principal = request.principal
        )];
        return d;
    };

    // The role whose privileges and attributes apply: the session user, or the
    // SET ROLE target. Attributes (SUPERUSER, BYPASSRLS) are never inherited.
    let settable = if may_set_role {
        settable_roles(snapshot, &principal.id)
    } else {
        BTreeMap::new()
    };
    let set_role_target = request
        .session
        .activated_roles
        .as_ref()
        .and_then(|roles| roles.last())
        .filter(|r| **r != principal.id)
        .cloned();
    let current = match &set_role_target {
        Some(target) if settable.contains_key(target) || principal.attributes.is_superuser => {
            evidence.push(Evidence {
                category: EvidenceCategory::SessionContext,
                summary: sim_text!(
                    "services.security_simulator.postgres.evidence.session_runs_set_role_privileges_attributes",
                    "Session runs SET ROLE {target}; privileges and attributes are those of '{target}', not '{principal}'.",
                    target = target,
                    principal = principal.id
                ),
                source: "pg_auth_members.set_option".to_string(),
                is_runtime_observed: false,
            });
            target.clone()
        }
        Some(target) => {
            let mut d = blank(Outcome::Denied);
            d.row_access = DataOutcome::NoRows;
            d.column_access = DataOutcome::NotApplicable;
            d.write_check_access = DataOutcome::NoRows;
            d.rejected_paths.push(RejectedPath {
                chain: vec![principal.id.clone(), target.clone()],
                reason: sim_text!(
                    "services.security_simulator.postgres.reason.permission_denied_set_role_no_membership",
                    "permission denied to set role \"{target}\": no membership chain with the SET option.",
                    target = target
                ),
            });
            d.limitations = limitations;
            return d;
        }
        None => principal.id.clone(),
    };
    let current_attrs = snapshot
        .principal(&current)
        .map(|p| p.attributes.clone())
        .unwrap_or_default();

    let (mut active_set, mut active_paths) = inherited_roles(snapshot, &current);
    if request.session.secondary_roles_all {
        limitations.push(
            sim_text!(
                "services.security_simulator.postgres.limitation.postgresql_no_secondary_roles_treating_every",
                "PostgreSQL has no secondary roles; treating every role reachable with SET ROLE as active."
            ),
        );
        for (role, path) in &settable {
            let (extra, extra_paths) = inherited_roles(snapshot, role);
            for r in extra {
                if active_set.insert(r.clone()) {
                    let mut chain = path.clone();
                    if let Some(tail) = extra_paths.get(&r) {
                        chain.extend(tail.iter().skip(1).cloned());
                    }
                    active_paths.insert(r, chain);
                }
            }
        }
    }
    let active_roles: Vec<NativeId> = active_set.iter().cloned().collect();
    let activatable_roles: Vec<NativeId> = settable
        .keys()
        .filter(|r| !active_set.contains(*r))
        .cloned()
        .collect();
    let mut active_subjects = active_roles.clone();
    if !active_subjects
        .iter()
        .any(|r| r.as_str().eq_ignore_ascii_case("PUBLIC"))
    {
        active_subjects.push(NativeId::new("PUBLIC"));
    }
    let holds = |role: &str| active_subjects.iter().any(|s| s.as_str() == role);
    let chain_for = |role: &NativeId| {
        active_paths
            .get(role)
            .cloned()
            .unwrap_or_else(|| vec![request.principal.clone(), role.clone()])
    };

    let Some(resource) = snapshot.resource(&request.resource) else {
        let mut d = blank(Outcome::Unknown);
        d.active_roles = active_roles;
        d.activatable_roles = activatable_roles;
        d.limitations = vec![sim_text!(
            "services.security_simulator.postgres.limitation.resource_not_found_snapshot",
            "Resource '{resource}' not found in snapshot.",
            resource = request.resource
        )];
        return d;
    };

    // Superuser bypasses all privilege and RLS checks, but only for the current role.
    if current_attrs.is_superuser {
        let mut d = blank(Outcome::Allowed);
        d.row_access = DataOutcome::FullRows;
        d.column_access = DataOutcome::FullRows;
        d.write_check_access = DataOutcome::FullRows;
        d.active_roles = active_roles;
        d.activatable_roles = activatable_roles;
        d.winning_paths.push(GrantPath {
            chain: if current == principal.id {
                vec![request.principal.clone()]
            } else {
                vec![request.principal.clone(), current.clone()]
            },
            grant_resource: request.resource.clone(),
            grant_action: request.action.clone(),
            effect: Effect::Allow,
            delegable: true,
            explanation: sim_text!(
                "services.security_simulator.postgres.explanation.postgresql_superuser_bypasses_acl_row_level",
                "PostgreSQL SUPERUSER bypasses ACL and row-level security checks."
            ),
        });
        d.delegable = true;
        evidence.push(Evidence {
            category: EvidenceCategory::Principals,
            summary: sim_text!(
                "services.security_simulator.postgres.evidence.current_role_holds_rolsuper_true",
                "Current role '{role}' holds rolsuper = true.",
                role = current
            ),
            source: "pg_roles".to_string(),
            is_runtime_observed: false,
        });
        d.evidence = evidence;
        d.limitations = limitations;
        return d;
    }
    // Membership in a superuser role grants nothing until SET ROLE.
    let settable_superuser = settable
        .iter()
        .filter(|(r, _)| {
            snapshot
                .principal(r)
                .is_some_and(|p| p.attributes.is_superuser)
        })
        .map(|(r, path)| (r.clone(), path.clone()))
        .next();

    // Record non-inherited activatable roles as rejected for current context (AC14).
    for act_role in &activatable_roles {
        for g in &snapshot.grants {
            if !g.is_default_acl
                && !g.is_future_grant
                && g.subject == *act_role
                && g.resource == request.resource
                && g.action
                    .as_str()
                    .eq_ignore_ascii_case(request.action.as_str())
            {
                rejected_paths.push(RejectedPath {
                    chain: vec![request.principal.clone(), act_role.clone()],
                    reason: sim_text!(
                        "services.security_simulator.postgres.reason.role_not_automatically_inherited_requires_explicit",
                        "Role '{role}' is not automatically inherited; requires explicit SET ROLE.",
                        role = act_role
                    ),
                });
            }
        }
    }

    let action_up = request.action.as_str().trim().to_ascii_uppercase();
    let reads_all = holds("pg_read_all_data");
    let writes_all = holds("pg_write_all_data");

    // Check schema USAGE prerequisite for schema-contained objects (AC13).
    if !through_view
        && let Some(parent_id) = &resource.parent
        && let Some(parent_res) = snapshot.resource(parent_id)
        && parent_res.kind == ResourceKind::Schema
    {
        let schema_owner_ok = parent_res
            .attributes
            .owner
            .as_ref()
            .is_some_and(|o| active_subjects.contains(o));
        let predefined_ok = reads_all || writes_all;
        let schema_grant_ok = snapshot.grants.iter().any(|g| {
            !g.is_default_acl
                && !g.is_future_grant
                && g.effect == Effect::Allow
                && g.resource == *parent_id
                && g.action.as_str().eq_ignore_ascii_case("USAGE")
                && active_subjects
                    .iter()
                    .any(|s| s.as_str().eq_ignore_ascii_case(g.subject.as_str()))
        }) || (parent_res.attributes.has_null_default_acl
            && parent_res.display_name == "public"
            && snapshot.engine_version.major.is_some_and(|m| m < 15));

        let schema_outcome = if schema_owner_ok || schema_grant_ok || predefined_ok {
            Outcome::Allowed
        } else if !snapshot.category_complete(EvidenceCategory::ObjectPermissions) {
            Outcome::Unknown
        } else {
            Outcome::Denied
        };

        prerequisites.push(PrerequisiteStatus {
            resource: parent_id.clone(),
            action: NativeAction::new("USAGE"),
            outcome: schema_outcome,
            detail: if predefined_ok && !schema_owner_ok && !schema_grant_ok {
                sim_text!(
                    "services.security_simulator.postgres.prerequisite.schema_usage_satisfied_by_predefined_role",
                    "PostgreSQL requires USAGE on schema '{schema}' to resolve and access '{resource}' (table grants alone are insufficient). Satisfied by pg_read_all_data / pg_write_all_data.",
                    schema = parent_res.display_name,
                    resource = resource.display_name
                )
            } else {
                sim_text!(
                    "services.security_simulator.postgres.prerequisite.schema_usage_required",
                    "PostgreSQL requires USAGE on schema '{schema}' to resolve and access '{resource}' (table grants alone are insufficient).",
                    schema = parent_res.display_name,
                    resource = resource.display_name
                )
            },
        });

        if schema_outcome == Outcome::Denied {
            rejected_paths.push(RejectedPath {
                chain: vec![request.principal.clone(), parent_id.clone()],
                reason: sim_text!(
                    "services.security_simulator.postgres.reason.missing_usage_privilege_parent_schema",
                    "Missing USAGE privilege on parent schema '{parent_res_name}'.",
                    parent_res_name = parent_res.display_name
                ),
            });
            let mut d = blank(Outcome::Denied);
            d.row_access = DataOutcome::NoRows;
            d.column_access = DataOutcome::NotApplicable;
            d.write_check_access = DataOutcome::NoRows;
            d.active_roles = active_roles;
            d.activatable_roles = activatable_roles;
            d.rejected_paths = rejected_paths;
            d.prerequisites = prerequisites;
            d.evidence = vec![Evidence {
                category: EvidenceCategory::ObjectPermissions,
                summary: sim_text!(
                    "services.security_simulator.postgres.evidence.denied_because_active_roles_lack_usage",
                    "Denied because active roles lack USAGE on schema '{parent_res_name}'.",
                    parent_res_name = parent_res.display_name
                ),
                source: "pg_namespace.nspacl".to_string(),
                is_runtime_observed: false,
            }];
            d.limitations = limitations;
            return conditional_superuser(d, settable_superuser);
        }
    }

    let is_owner = resource
        .attributes
        .owner
        .as_ref()
        .is_some_and(|o| active_subjects.contains(o));

    let mut matching_grants: Vec<GrantPath> = Vec::new();
    // Owners hold every privilege through the ACL. Discovered ACLs list the owner's
    // entries explicitly (and drop the ones the owner revoked), so only fall back to the
    // implicit owner grant when the snapshot carries no owner ACL rows at all.
    let owner_has_acl_rows = resource.attributes.owner.as_ref().is_some_and(|o| {
        snapshot
            .grants
            .iter()
            .any(|g| g.resource == resource.id && g.subject == *o && g.columns.is_empty())
    });
    if let Some(owner_id) = resource.attributes.owner.clone()
        && is_owner
        && !resource.attributes.has_explicit_empty_acl
        && !owner_has_acl_rows
    {
        matching_grants.push(GrantPath {
            chain: chain_for(&owner_id),
            grant_resource: request.resource.clone(),
            grant_action: request.action.clone(),
            effect: Effect::Allow,
            delegable: true,
            explanation: sim_text!(
                "services.security_simulator.postgres.explanation.object_owner_holds_default_privileges",
                "Object owner holds default privileges."
            ),
        });
    }

    // Predefined roles that read or write every table, view, and sequence.
    let predefined = if reads_all
        && resource.kind != ResourceKind::Schema
        && (matches!(action_up.as_str(), "SELECT")
            || (resource.kind == ResourceKind::Sequence && action_up == "USAGE"))
        && !matches!(
            resource.kind,
            ResourceKind::Function | ResourceKind::Procedure
        ) {
        Some("pg_read_all_data")
    } else if writes_all
        && matches!(action_up.as_str(), "INSERT" | "UPDATE" | "DELETE")
        && !matches!(
            resource.kind,
            ResourceKind::Function | ResourceKind::Procedure | ResourceKind::Schema
        )
    {
        Some("pg_write_all_data")
    } else if (reads_all || writes_all)
        && resource.kind == ResourceKind::Schema
        && action_up == "USAGE"
    {
        Some(if reads_all {
            "pg_read_all_data"
        } else {
            "pg_write_all_data"
        })
    } else {
        None
    };
    if let Some(role) = predefined {
        let role_id = NativeId::new(role);
        matching_grants.push(GrantPath {
            chain: chain_for(&role_id),
            grant_resource: request.resource.clone(),
            grant_action: request.action.clone(),
            effect: Effect::Allow,
            delegable: false,
            explanation: sim_text!(
                "services.security_simulator.postgres.explanation.predefined_role_grants_every_relation_row",
                "Predefined role '{role}' grants {action_up} on every relation (row-level security still applies).",
                role = role,
                action_up = action_up
            ),
        });
    }

    // Grants on some columns only, for a request that names none.
    let mut column_only: Vec<GrantPath> = Vec::new();
    let mut granted_columns: BTreeSet<&str> = BTreeSet::new();
    for g in &snapshot.grants {
        // Default ACL (`pg_default_acl`) applies only to future objects, never existing ones (AC19).
        if g.is_default_acl || g.is_future_grant {
            if g.resource == request.resource || resource.parent.as_ref() == Some(&g.resource) {
                rejected_paths.push(RejectedPath {
                    chain: vec![g.subject.clone()],
                    reason: sim_text!(
                        "services.security_simulator.postgres.reason.pg_default_acl_applies_newly_created",
                        "pg_default_acl applies only to newly created future objects and does not alter existing object ACLs."
                    ),
                });
            }
            continue;
        }
        if g.effect != Effect::Allow || g.resource != request.resource {
            continue;
        }
        let granted_up = g.action.as_str().trim().to_ascii_uppercase();
        if granted_up != action_up && granted_up != "ALL" && granted_up != "ALL PRIVILEGES" {
            continue;
        }
        if !g.columns.is_empty()
            && let Some(req_col) = &request.column
            && !g.columns.iter().any(|c| c == req_col)
        {
            continue;
        }
        if !active_subjects
            .iter()
            .any(|s| s.as_str().eq_ignore_ascii_case(g.subject.as_str()))
        {
            continue;
        }
        let path = GrantPath {
            chain: chain_for(&g.subject),
            grant_resource: g.resource.clone(),
            grant_action: g.action.clone(),
            effect: Effect::Allow,
            delegable: g.delegable,
            explanation: if g.columns.is_empty() {
                sim_text!(
                    "services.security_simulator.postgres.explanation.acl_grant",
                    "ACL grant {action} on {resource}",
                    action = g.action,
                    resource = g.resource
                )
            } else {
                sim_text!(
                    "services.security_simulator.postgres.explanation.column_acl_grant",
                    "Column ACL grant {action}({columns_list}) on {resource}",
                    action = g.action,
                    columns_list = g.columns.join(", "),
                    resource = g.resource
                )
            },
        };
        if g.columns.is_empty() || request.column.is_some() {
            matching_grants.push(path);
        } else {
            granted_columns.extend(g.columns.iter().map(String::as_str));
            column_only.push(path);
        }
    }

    let mut authorization = if !matching_grants.is_empty() {
        Outcome::Allowed
    } else if !column_only.is_empty() {
        let list = granted_columns.into_iter().collect::<Vec<_>>().join(", ");
        limitations.push(sim_text!(
                "services.security_simulator.mysql.limitation.granted_columns_statements_touching_other_columns",
                "{action_up} is granted only on columns ({list}); statements touching other columns (or SELECT *) are refused.",
                action_up = action_up,
                list = list
            ));
        alternate_paths.append(&mut column_only);
        Outcome::Conditional
    } else if !snapshot.category_complete(EvidenceCategory::ObjectPermissions) {
        limitations.push(sim_text!(
            "services.security_simulator.postgres.limitation.relation_acl_catalog_incomplete_reporting_unknown",
            "Relation ACL catalog is incomplete; reporting UNKNOWN instead of DENIED."
        ));
        Outcome::Unknown
    } else {
        Outcome::Denied
    };

    let delegable = matching_grants.iter().any(|g| g.delegable);
    if let Some(first) = matching_grants.first().cloned() {
        winning_paths.push(first);
        alternate_paths.extend(matching_grants.into_iter().skip(1));
    }

    // Execution context transition for views and SECURITY DEFINER routines.
    let effective_execution_principal = match &resource.attributes.security_mode {
        Some(ExecutionSecurityMode::Definer { run_as, .. }) => Some(run_as.clone()),
        _ => None,
    };

    // Row-level security evaluation (AC15, AC16, AC17, AC18; TRUNCATE excluded per §7.2).
    let mut applied_policies = Vec::new();
    let granted = matches!(authorization, Outcome::Allowed | Outcome::Conditional);
    let (row_access, write_check_access) = if !granted {
        (DataOutcome::NoRows, DataOutcome::NoRows)
    } else if action_up == "TRUNCATE" || !resource.attributes.rls_enabled {
        (DataOutcome::FullRows, DataOutcome::FullRows)
    } else if current_attrs.bypass_rls {
        evidence.push(Evidence {
            category: EvidenceCategory::RowPolicies,
            summary: sim_text!(
                "services.security_simulator.postgres.evidence.bypassrls_current_role_bypasses_postgresql_row",
                "BYPASSRLS on current role '{role}' bypasses PostgreSQL row-level security.",
                role = current
            ),
            source: "pg_roles.rolbypassrls".to_string(),
            is_runtime_observed: false,
        });
        (DataOutcome::FullRows, DataOutcome::FullRows)
    } else if is_owner && !resource.attributes.force_rls {
        evidence.push(Evidence {
            category: EvidenceCategory::RowPolicies,
            summary: sim_text!(
                "services.security_simulator.postgres.evidence.table_owner_bypasses_rls_because_force",
                "Table owner bypasses RLS because FORCE ROW LEVEL SECURITY is false."
            ),
            source: "pg_class.relforcerowsecurity".to_string(),
            is_runtime_observed: false,
        });
        (DataOutcome::FullRows, DataOutcome::FullRows)
    } else {
        let matching_pols: Vec<_> = snapshot
            .policies
            .iter()
            .filter(|p| {
                p.enabled
                    && p.resource == resource.id
                    && p.command.applies_to(&request.action)
                    && (p.target_roles.is_empty()
                        || p.target_roles.iter().any(|tr| active_subjects.contains(tr)))
            })
            .collect();

        let has_permissive = matching_pols
            .iter()
            .any(|p| p.modality == PolicyModality::Permissive);

        let outcome = if matching_pols.is_empty() || !has_permissive {
            // AC15 & AC16: RLS enabled with no applicable permissive policy denies all rows!
            evidence.push(Evidence {
                category: EvidenceCategory::RowPolicies,
                summary: sim_text!(
                    "services.security_simulator.postgres.evidence.rls_enabled_relation_no_applicable_permissive",
                    "RLS is enabled on relation with no applicable permissive policy; PostgreSQL defaults to zero visible/writable rows."
                ),
                source: "pg_policies".to_string(),
                is_runtime_observed: false,
            });
            (DataOutcome::NoRows, DataOutcome::NoRows)
        } else {
            for p in &matching_pols {
                applied_policies.push(format!("{} ({:?})", p.name, p.modality));
            }
            // A restrictive policy only takes rows away. An INSERT reads none.
            let has_using = matching_pols.iter().any(|p| {
                p.using_predicate.is_some()
                    && (p.modality == PolicyModality::Permissive || action_up == "INSERT")
            });
            // Without a condition a permissive policy lets nothing be written.
            let has_check = matching_pols.iter().any(|p| {
                p.modality == PolicyModality::Permissive
                    && (p.check_predicate.is_some() || p.using_predicate.is_some())
            });
            let all_read = nothing_filters(&matching_pols, |p| p.using_predicate.as_deref());
            let all_written = nothing_filters(&matching_pols, |p| {
                p.check_predicate
                    .as_deref()
                    .or(p.using_predicate.as_deref())
            });
            (
                if all_read {
                    DataOutcome::FullRows
                } else if has_using {
                    DataOutcome::FilteredRows
                } else if action_up == "INSERT" {
                    DataOutcome::FullRows
                } else {
                    DataOutcome::NoRows
                },
                if all_written || !matches!(action_up.as_str(), "INSERT" | "UPDATE") {
                    DataOutcome::FullRows
                } else if has_check {
                    DataOutcome::FilteredRows
                } else {
                    DataOutcome::NoRows
                },
            )
        };
        if let Some(bypass) = settable.keys().find(|r| {
            snapshot
                .principal(r)
                .is_some_and(|p| p.attributes.bypass_rls || p.attributes.is_superuser)
        }) {
            limitations.push(sim_text!(
                "services.security_simulator.postgres.limitation.role_bypasses_row_level_security_but",
                "Role '{bypass}' bypasses row-level security but is not inherited; rows are unrestricted only after SET ROLE {bypass}.",
                bypass = bypass
            ));
        }
        outcome
    };

    let column_access = match authorization {
        Outcome::Allowed => DataOutcome::FullRows,
        Outcome::Conditional => DataOutcome::Unknown,
        _ => DataOutcome::NotApplicable,
    };

    if authorization != Outcome::Allowed && settable_superuser.is_some() {
        authorization = Outcome::Conditional;
    }
    let d = Decision {
        principal: request.principal.clone(),
        resource: request.resource.clone(),
        action: request.action.clone(),
        column: request.column.clone(),
        authorization,
        row_access,
        column_access,
        write_check_access,
        active_roles,
        activatable_roles,
        effective_execution_principal,
        winning_paths,
        alternate_paths,
        rejected_paths,
        prerequisites,
        applied_policies,
        applied_masks: Vec::new(),
        delegable,
        cycle_detected,
        evidence,
        limitations,
        verification: VerificationLevel::StaticInferred,
    };
    if d.authorization == Outcome::Conditional {
        conditional_superuser(d, settable_superuser)
    } else {
        d
    }
}

/// Whether a view's options turn `security_invoker` on. They hold the value as
/// it was written, and PostgreSQL takes every spelling of a boolean.
fn is_security_invoker(reloptions: &str) -> bool {
    reloptions
        .split(|c: char| matches!(c, ',' | '{' | '}' | '"') || c.is_whitespace())
        .filter_map(|option| option.split_once('='))
        .any(|(name, value)| {
            let value = value.to_ascii_lowercase();
            name.eq_ignore_ascii_case("security_invoker")
                && (matches!(value.as_str(), "1" | "on")
                    || !value.is_empty()
                        && ["true", "yes"].iter().any(|word| word.starts_with(&value)))
        })
}

/// Views nested deeper than this are not followed; the decision notes the gap.
const MAX_VIEW_DEPTH: usize = 16;

/// [`evaluate_direct`] plus the base relations of a plain view. PostgreSQL checks a view's base
/// relations against the view owner (or, for `security_invoker` views on PG 15+, against the
/// caller), and row-level security on those relations applies to that same role. The caller is
/// the one who runs the query, also for an invoker view inside a view that checks its owner.
fn evaluate_with_view_bases(
    snapshot: &SecuritySnapshot,
    request: &AccessRequest,
    caller: &AccessRequest,
    depth: usize,
    may_set_role: bool,
) -> Decision {
    let mut d = evaluate_direct(snapshot, request, may_set_role, depth > 0);
    let Some(view) = snapshot.resource(&request.resource) else {
        return d;
    };
    let action_up = request.action.as_str().trim().to_ascii_uppercase();
    if view.kind != ResourceKind::View
        || view.attributes.dependencies.is_empty()
        || !matches!(d.authorization, Outcome::Allowed | Outcome::Conditional)
        || !matches!(
            action_up.as_str(),
            "SELECT" | "INSERT" | "UPDATE" | "DELETE"
        )
    {
        return d;
    }
    if depth >= MAX_VIEW_DEPTH {
        d.authorization = Outcome::Unknown;
        d.limitations.push(sim_text!(
            "services.security_simulator.postgres.limitation.view_nested_more_levels_deep_base",
            "View '{view_name}' is nested more than {max_view_depth} levels deep; its base relations were not checked.",
            view_name = view.display_name,
            max_view_depth = MAX_VIEW_DEPTH
        ));
        return d;
    }
    let (checker, session, owner_rights) = match &view.attributes.security_mode {
        Some(ExecutionSecurityMode::Invoker) => {
            (caller.principal.clone(), caller.session.clone(), false)
        }
        Some(ExecutionSecurityMode::Definer { run_as, .. }) => {
            (run_as.clone(), SessionContext::default(), true)
        }
        _ => match &view.attributes.owner {
            Some(owner) => (owner.clone(), SessionContext::default(), true),
            None => return d,
        },
    };
    d.evidence.push(Evidence {
        category: EvidenceCategory::RoutinesAndViews,
        summary: if owner_rights {
            sim_text!(
                "services.security_simulator.postgres.evidence.view_reads_base_relations_privileges_owner",
                "View '{view_name}' reads its base relations with the privileges of its owner '{checker}'.",
                view_name = view.display_name,
                checker = checker
            )
        } else {
            sim_text!(
                "services.security_simulator.postgres.evidence.view_security_invoker_base_relations_checked",
                "View '{view_name}' is security_invoker; its base relations are checked against the caller '{checker}'.",
                view_name = view.display_name,
                checker = checker
            )
        },
        source: "pg_rewrite / pg_depend".to_string(),
        is_runtime_observed: false,
    });
    for dep in &view.attributes.dependencies {
        if snapshot.resource(dep).is_none() {
            d.limitations.push(sim_text!(
                "services.security_simulator.postgres.limitation.base_relation_view_outside_discovered_scope",
                "Base relation '{dep}' of view '{view_name}' is outside the discovered scope; its privileges were not checked.",
                dep = dep,
                view_name = view.display_name
            ));
            continue;
        }
        let base_request = AccessRequest {
            principal: checker.clone(),
            resource: dep.clone(),
            action: request.action.clone(),
            column: None,
            session: session.clone(),
        };
        let base =
            evaluate_with_view_bases(snapshot, &base_request, caller, depth + 1, !owner_rights);
        match base.authorization {
            Outcome::Allowed | Outcome::Conditional => {
                d.row_access = narrower_rows(d.row_access, base.row_access);
                d.write_check_access = narrower_rows(d.write_check_access, base.write_check_access);
                d.applied_policies.extend(base.applied_policies);
                if base.authorization == Outcome::Conditional {
                    d.limitations.extend(base.limitations);
                    d.prerequisites.extend(base.prerequisites);
                    d.column_access = DataOutcome::Unknown;
                    if d.authorization == Outcome::Allowed {
                        d.authorization = Outcome::Conditional;
                    }
                }
            }
            Outcome::Denied => {
                d.authorization = Outcome::Denied;
                d.winning_paths.clear();
                d.alternate_paths.clear();
                d.delegable = false;
                d.row_access = DataOutcome::NoRows;
                d.column_access = DataOutcome::NotApplicable;
                d.write_check_access = DataOutcome::NoRows;
                d.rejected_paths.push(RejectedPath {
                    chain: vec![request.principal.clone(), view.id.clone(), dep.clone()],
                    reason: sim_text!(
                        "services.security_simulator.postgres.reason.permission_denied_view_checks_against_who",
                        "permission denied for '{dep}': view '{view_name}' checks it against '{checker}', who lacks {action_up} on it.",
                        dep = dep,
                        view_name = view.display_name,
                        checker = checker,
                        action_up = action_up
                    ),
                });
                return d;
            }
            _ => {
                d.authorization = Outcome::Unknown;
                d.limitations.push(sim_text!(
                    "services.security_simulator.postgres.limitation.could_not_confirm_holds_base_relation",
                    "Could not confirm that '{checker}' holds {action_up} on base relation '{dep}' of view '{view_name}'.",
                    checker = checker,
                    action_up = action_up,
                    dep = dep,
                    view_name = view.display_name
                ));
            }
        }
    }
    d
}

/// Whether the policies let every row through: one permissive condition that is
/// `true` is enough, and a restrictive one must not take rows away.
fn nothing_filters<'a>(
    policies: &[&'a PolicyRule],
    condition: impl Fn(&'a PolicyRule) -> Option<&'a str>,
) -> bool {
    let holds = |policy: &&'a PolicyRule| {
        condition(policy).is_some_and(|text| {
            text.trim_matches(|c: char| c.is_whitespace() || matches!(c, '(' | ')'))
                .eq_ignore_ascii_case("true")
        })
    };
    let permissive = |policy: &&&'a PolicyRule| policy.modality == PolicyModality::Permissive;
    policies.iter().filter(permissive).any(holds)
        && policies
            .iter()
            .filter(|policy| !permissive(policy))
            .all(|policy| condition(policy).is_none() || holds(policy))
}

/// The more restrictive of two row outcomes (no rows < filtered < full).
fn narrower_rows(a: DataOutcome, b: DataOutcome) -> DataOutcome {
    let rank = |o: DataOutcome| match o {
        DataOutcome::NoRows => 0,
        DataOutcome::FilteredRows => 1,
        DataOutcome::Unknown => 2,
        _ => 3,
    };
    if rank(b) < rank(a) { b } else { a }
}

/// A non-allowed verdict becomes CONDITIONAL when the principal can SET ROLE to a superuser.
fn conditional_superuser(
    mut d: Decision,
    superuser: Option<(NativeId, Vec<NativeId>)>,
) -> Decision {
    let Some((role, chain)) = superuser else {
        return d;
    };
    if d.authorization == Outcome::Allowed {
        return d;
    }
    d.authorization = Outcome::Conditional;
    d.limitations.push(sim_text!(
        "services.security_simulator.postgres.limitation.membership_superuser_role_not_inherited_access",
        "Membership in superuser role '{role}' is not inherited; access requires SET ROLE {role} first.",
        role = role
    ));
    d.rejected_paths.push(RejectedPath {
        chain,
        reason: sim_text!(
            "services.security_simulator.postgres.reason.superuser_applies_after_set_role",
            "SUPERUSER on '{role}' applies only after SET ROLE.",
            role = role
        ),
    });
    d
}

/// Privilege keywords accepted in generated GRANT/REVOKE scripts.
fn pg_privilege(action: &NativeAction) -> Result<String, UnsupportedChange> {
    const KNOWN: &[&str] = &[
        "SELECT",
        "INSERT",
        "UPDATE",
        "DELETE",
        "TRUNCATE",
        "REFERENCES",
        "TRIGGER",
        "USAGE",
        "CREATE",
        "CONNECT",
        "TEMPORARY",
        "TEMP",
        "EXECUTE",
        "MAINTAIN",
        "SET",
        "ALTER SYSTEM",
        "ALL",
        "ALL PRIVILEGES",
    ];
    let up = action.as_str().trim().to_ascii_uppercase();
    if KNOWN.contains(&up.as_str()) {
        Ok(up)
    } else {
        Err(UnsupportedChange {
            reason: sim_text!(
                "services.security_simulator.postgres.unsupported.not_postgresql_privilege_keyword",
                "'{action}' is not a PostgreSQL privilege keyword.",
                action = action.as_str()
            ),
        })
    }
}

/// `SCHEMA "s"`, `ROUTINE "s"."f"(args)`, `SEQUENCE ...` (for USAGE), or `TABLE "s"."t"`.
fn pg_grant_target(resource: &NativeId, privilege: &str) -> Result<String, UnsupportedChange> {
    let map_q = |r: Result<String, ProbeError>| {
        r.map_err(|e| UnsupportedChange {
            reason: SimText::raw(e.to_string()),
        })
    };
    let id = resource.as_str();
    Ok(if let Some(sc) = id.strip_prefix("schema:") {
        format!("SCHEMA {}", map_q(quote_ansi_ident(sc))?)
    } else if id.contains('(') {
        format!("ROUTINE {}", map_q(pg_object_path(id))?)
    } else if privilege == "USAGE" {
        format!(
            "SEQUENCE {}",
            map_q(quote_ansi_parts(&resource_name_parts(None, id)))?
        )
    } else {
        format!(
            "TABLE {}",
            map_q(quote_ansi_parts(&resource_name_parts(None, id)))?
        )
    })
}

/// Quotes `schema.name` or `schema.name(arg types)` for use as a PostgreSQL object path.
fn pg_object_path(id: &str) -> Result<String, ProbeError> {
    let Some((name, args)) = id.split_once('(') else {
        return quote_ansi_parts(&resource_name_parts(None, id));
    };
    let args = args
        .strip_suffix(')')
        .ok_or_else(|| ProbeError::InvalidIdentifier {
            reason: format!("Unbalanced routine signature '{id}'"),
        })?;
    if !args
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || " _,.[]\"".contains(c))
    {
        return Err(ProbeError::InvalidIdentifier {
            reason: format!("Unsupported characters in routine signature '{id}'"),
        });
    }
    Ok(format!(
        "{}({args})",
        quote_ansi_parts(&resource_name_parts(None, name))?
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::security_simulator::core::ScopeId;

    fn snapshot(major: &str) -> SecuritySnapshot {
        let mut snap = SecuritySnapshot::empty(
            "t",
            "c",
            "c",
            DatabaseType::Postgres,
            ScopeId::database("c", "db"),
        );
        snap.engine_version = EngineVersion::parse(major, None, false);
        for cat in [
            EvidenceCategory::Principals,
            EvidenceCategory::RoleMemberships,
            EvidenceCategory::ObjectPermissions,
            EvidenceCategory::ColumnPermissions,
        ] {
            snap.completeness
                .insert(cat, EvidenceCompleteness::Complete);
        }
        for (id, kind, parent) in [
            ("schema:app", ResourceKind::Schema, None),
            ("app.t", ResourceKind::Table, Some("schema:app")),
        ] {
            snap.resources.push(Resource {
                id: NativeId::new(id),
                display_name: id.into(),
                kind,
                scope: snap.scope.clone(),
                parent: parent.map(NativeId::new),
                attributes: ResourceAttributes {
                    owner: Some(NativeId::new("postgres")),
                    rls_enabled: id == "app.t",
                    ..Default::default()
                },
                provenance: None,
            });
        }
        snap.policies.push(PolicyRule {
            id: NativeId::new("p"),
            name: "p".into(),
            resource: NativeId::new("app.t"),
            enabled: true,
            modality: PolicyModality::Permissive,
            command: PolicyCommand::Select,
            sql_server_kind: None,
            target_roles: Vec::new(),
            using_predicate: Some("tenant = 'a'".into()),
            check_predicate: None,
            context_requirements: Vec::new(),
            provenance: None,
        });
        snap
    }

    fn role(snap: &mut SecuritySnapshot, name: &str, f: impl FnOnce(&mut PrincipalAttributes)) {
        let mut attributes = PrincipalAttributes {
            inherit_privileges: true,
            can_login: true,
            ..Default::default()
        };
        f(&mut attributes);
        snap.principals.push(Principal {
            id: NativeId::new(name),
            display_name: name.into(),
            kind: PrincipalKind::Login,
            scope: snap.scope.clone(),
            attributes,
            provenance: None,
        });
    }

    fn member(snap: &mut SecuritySnapshot, member: &str, role: &str, inherit: bool, set: bool) {
        snap.memberships.push(Membership {
            grantor: None,
            member: NativeId::new(member),
            role: NativeId::new(role),
            options: MembershipOptions {
                inherit,
                can_set_role: set,
                admin_option: false,
                default_active: inherit,
            },
            provenance: None,
        });
    }

    fn grant(
        snap: &mut SecuritySnapshot,
        subject: &str,
        resource: &str,
        action: &str,
        cols: &[&str],
    ) {
        snap.grants.push(Grant {
            subject: NativeId::new(subject),
            resource: NativeId::new(resource),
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

    fn eval(snap: &SecuritySnapshot, req: AccessRequest) -> Decision {
        PostgresSecurityAdapter::new(DatabaseType::Postgres).evaluate(snap, &req)
    }

    #[test]
    fn superuser_and_bypassrls_are_not_inherited_through_membership() {
        let mut snap = snapshot("18.1");
        role(&mut snap, "su_role", |a| a.is_superuser = true);
        role(&mut snap, "byp_role", |a| a.bypass_rls = true);
        role(&mut snap, "su_member", |_| {});
        role(&mut snap, "su_noset", |_| {});
        role(&mut snap, "byp_member", |_| {});
        member(&mut snap, "su_member", "su_role", true, true);
        member(&mut snap, "su_noset", "su_role", true, false);
        member(&mut snap, "byp_member", "byp_role", true, true);
        grant(&mut snap, "byp_member", "schema:app", "USAGE", &[]);
        grant(&mut snap, "byp_member", "app.t", "SELECT", &[]);

        let su = eval(&snap, AccessRequest::new("su_member", "app.t", "SELECT"));
        assert_eq!(su.authorization, Outcome::Conditional);
        assert!(
            su.limitations
                .iter()
                .any(|l| l.contains("SET ROLE su_role"))
        );
        let noset = eval(&snap, AccessRequest::new("su_noset", "app.t", "SELECT"));
        assert_eq!(noset.authorization, Outcome::Denied);

        let byp = eval(&snap, AccessRequest::new("byp_member", "app.t", "SELECT"));
        assert_eq!(byp.authorization, Outcome::Allowed);
        assert_eq!(byp.row_access, DataOutcome::FilteredRows);

        let set_su = SessionContext {
            activated_roles: Some(vec![NativeId::new("su_role")]),
            ..Default::default()
        };
        let after = eval(
            &snap,
            AccessRequest::new("su_member", "app.t", "SELECT").with_session(set_su.clone()),
        );
        assert_eq!(after.authorization, Outcome::Allowed);
        assert_eq!(after.row_access, DataOutcome::FullRows);
        let refused = eval(
            &snap,
            AccessRequest::new("su_noset", "app.t", "SELECT").with_session(set_su),
        );
        assert_eq!(refused.authorization, Outcome::Denied);
        assert!(
            refused.rejected_paths[0]
                .reason
                .contains("permission denied to set role")
        );
    }

    #[test]
    fn views_check_base_relations_against_owner_or_invoker() {
        let mut snap = snapshot("16.4");
        role(&mut snap, "viewer", |_| {});
        role(&mut snap, "vowner", |_| {});
        role(&mut snap, "postgres", |a| a.is_superuser = true);
        for (id, mode) in [
            (
                "app.v_owner",
                Some(ExecutionSecurityMode::Definer {
                    run_as: NativeId::new("vowner"),
                    roles_disabled: false,
                }),
            ),
            ("app.v_inv", Some(ExecutionSecurityMode::Invoker)),
        ] {
            snap.resources.push(Resource {
                id: NativeId::new(id),
                display_name: id.into(),
                kind: ResourceKind::View,
                scope: snap.scope.clone(),
                parent: Some(NativeId::new("schema:app")),
                attributes: ResourceAttributes {
                    owner: Some(NativeId::new("vowner")),
                    security_mode: mode,
                    dependencies: vec![NativeId::new("app.t")],
                    ..Default::default()
                },
                provenance: None,
            });
            grant(&mut snap, "viewer", id, "SELECT", &[]);
        }
        grant(&mut snap, "viewer", "schema:app", "USAGE", &[]);
        let r = |snap: &SecuritySnapshot, view: &str| {
            eval(snap, AccessRequest::new("viewer", view, "SELECT"))
        };
        // The owner holds nothing on app.t: the engine refuses the view read.
        let denied = r(&snap, "app.v_owner");
        assert_eq!(denied.authorization, Outcome::Denied);
        assert!(denied.rejected_paths.iter().any(|p| p.chain.len() == 3));
        assert_eq!(r(&snap, "app.v_inv").authorization, Outcome::Denied);
        // Nobody runs SET ROLE for the owner of a view.
        let mut switchable = snap.clone();
        member(&mut switchable, "vowner", "postgres", false, true);
        assert_eq!(r(&switchable, "app.v_owner").authorization, Outcome::Denied);

        grant(&mut snap, "vowner", "schema:app", "USAGE", &[]);
        grant(&mut snap, "vowner", "app.t", "SELECT", &[]);
        let allowed = r(&snap, "app.v_owner");
        assert_eq!(allowed.authorization, Outcome::Allowed);
        assert_eq!(
            allowed.row_access,
            DataOutcome::FilteredRows,
            "RLS on the base table applies to the view owner"
        );
        // security_invoker: the caller still lacks SELECT on app.t.
        assert_eq!(r(&snap, "app.v_inv").authorization, Outcome::Denied);

        // With some columns of app.t it depends on what the view reads.
        grant(&mut snap, "viewer", "app.t", "SELECT", &["id"]);
        let some = r(&snap, "app.v_inv");
        assert_eq!(some.authorization, Outcome::Conditional);
        assert_eq!(some.column_access, DataOutcome::Unknown);
        assert!(!some.limitations.is_empty());
    }

    #[test]
    fn security_invoker_is_read_in_every_spelling() {
        for on in ["true", "TRUE", "t", "on", "1", "yes", "y"] {
            assert!(is_security_invoker(&format!("security_invoker={on}")));
            assert!(is_security_invoker(&format!(
                "{{security_barrier=false,security_invoker={on}}}"
            )));
        }
        for off in [
            "",
            "security_invoker=false",
            "security_invoker=0",
            "security_invoker=off",
        ] {
            assert!(!is_security_invoker(off), "{off}");
        }
        assert!(!is_security_invoker(
            "security_barrier=true,security_invoker=no"
        ));
    }

    /// As PostgreSQL 17 answers: the inner view reads its table as the caller,
    /// and neither view needs USAGE on the table's schema.
    #[test]
    fn an_invoker_view_inside_an_owner_view_checks_the_caller() {
        let mut snap = snapshot("17.2");
        role(&mut snap, "viewer", |_| {});
        role(&mut snap, "vowner", |_| {});
        snap.resources.push(Resource {
            id: NativeId::new("schema:pub"),
            display_name: "pub".into(),
            kind: ResourceKind::Schema,
            scope: snap.scope.clone(),
            parent: None,
            attributes: ResourceAttributes::default(),
            provenance: None,
        });
        let owner_rights = ExecutionSecurityMode::Definer {
            run_as: NativeId::new("vowner"),
            roles_disabled: false,
        };
        for (id, mode, base) in [
            ("pub.inner", ExecutionSecurityMode::Invoker, "app.t"),
            ("pub.outer", owner_rights.clone(), "pub.inner"),
            ("pub.plain", owner_rights, "app.t"),
        ] {
            snap.resources.push(Resource {
                id: NativeId::new(id),
                display_name: id.into(),
                kind: ResourceKind::View,
                scope: snap.scope.clone(),
                parent: Some(NativeId::new("schema:pub")),
                attributes: ResourceAttributes {
                    owner: Some(NativeId::new("vowner")),
                    security_mode: Some(mode),
                    dependencies: vec![NativeId::new(base)],
                    ..Default::default()
                },
                provenance: None,
            });
        }
        grant(&mut snap, "viewer", "schema:pub", "USAGE", &[]);
        grant(&mut snap, "viewer", "pub.outer", "SELECT", &[]);
        grant(&mut snap, "viewer", "pub.plain", "SELECT", &[]);
        grant(&mut snap, "vowner", "pub.inner", "SELECT", &[]);
        let r = |snap: &SecuritySnapshot, view: &str| {
            eval(snap, AccessRequest::new("viewer", view, "SELECT")).authorization
        };
        let mut only_owner = snap.clone();
        grant(&mut only_owner, "vowner", "app.t", "SELECT", &[]);
        assert_eq!(r(&only_owner, "pub.outer"), Outcome::Denied);
        assert_eq!(r(&only_owner, "pub.plain"), Outcome::Allowed);
        let mut only_caller = snap;
        grant(&mut only_caller, "viewer", "app.t", "SELECT", &[]);
        assert_eq!(r(&only_caller, "pub.outer"), Outcome::Allowed);
        assert_eq!(r(&only_caller, "pub.plain"), Outcome::Denied);
        // Naming the table itself still needs the schema.
        assert_eq!(r(&only_caller, "app.t"), Outcome::Denied);
    }

    #[test]
    fn per_grant_inherit_option_overrides_role_noinherit_on_pg16() {
        let mut snap = snapshot("16.4");
        role(&mut snap, "r_data", |_| {});
        role(&mut snap, "noinh", |a| a.inherit_privileges = false);
        role(&mut snap, "inh_false", |_| {});
        member(&mut snap, "noinh", "r_data", true, true);
        member(&mut snap, "inh_false", "r_data", false, true);
        grant(&mut snap, "r_data", "schema:app", "USAGE", &[]);
        grant(&mut snap, "r_data", "app.t", "SELECT", &[]);
        let r = |who| eval(&snap, AccessRequest::new(who, "app.t", "SELECT")).authorization;
        assert_eq!(r("noinh"), Outcome::Allowed);
        assert_eq!(r("inh_false"), Outcome::Denied);

        // Before PG 16 the member's role-level NOINHERIT wins.
        snap.engine_version = EngineVersion::parse("15.8", None, false);
        assert_eq!(
            eval(&snap, AccessRequest::new("noinh", "app.t", "SELECT")).authorization,
            Outcome::Denied
        );
    }

    #[test]
    fn predefined_read_all_data_covers_usage_but_not_rls() {
        let mut snap = snapshot("18.1");
        role(&mut snap, "pg_read_all_data", |a| a.can_login = false);
        role(&mut snap, "reader", |_| {});
        member(&mut snap, "reader", "pg_read_all_data", true, true);
        let dec = eval(&snap, AccessRequest::new("reader", "app.t", "SELECT"));
        assert_eq!(dec.authorization, Outcome::Allowed);
        assert_eq!(dec.row_access, DataOutcome::FilteredRows);
        assert_eq!(
            eval(&snap, AccessRequest::new("reader", "app.t", "INSERT")).authorization,
            Outcome::Denied
        );
    }

    #[test]
    fn owner_that_revoked_its_own_privilege_is_denied_and_columns_are_case_sensitive() {
        let mut snap = snapshot("18.1");
        role(&mut snap, "owner", |_| {});
        role(&mut snap, "plain", |_| {});
        snap.resources[1].attributes.owner = Some(NativeId::new("owner"));
        snap.resources[1].attributes.rls_enabled = false;
        grant(&mut snap, "owner", "schema:app", "USAGE", &[]);
        grant(&mut snap, "owner", "app.t", "INSERT", &[]);
        grant(&mut snap, "plain", "schema:app", "USAGE", &[]);
        grant(&mut snap, "plain", "app.t", "SELECT", &["id"]);
        let owner = |a| eval(&snap, AccessRequest::new("owner", "app.t", a)).authorization;
        assert_eq!(owner("INSERT"), Outcome::Allowed);
        assert_eq!(owner("SELECT"), Outcome::Denied);
        let col = |c: Option<&str>| {
            let mut req = AccessRequest::new("plain", "app.t", "SELECT");
            if let Some(c) = c {
                req = req.with_column(c);
            }
            eval(&snap, req).authorization
        };
        assert_eq!(col(Some("id")), Outcome::Allowed);
        assert_eq!(col(Some("ID")), Outcome::Denied);
        assert_eq!(col(None), Outcome::Conditional);
        grant(&mut snap, "plain", "app.t", "SELECT", &[]);
        let whole = eval(&snap, AccessRequest::new("plain", "app.t", "SELECT"));
        assert_eq!(whole.authorization, Outcome::Allowed, "the whole table too");
        assert_eq!(whole.limitations.len(), 0);
    }

    /// A right on some columns lets the role read rows, and the policies still
    /// decide which. That must not read as no access.
    #[test]
    fn a_grant_on_columns_names_them_and_keeps_the_row_rules() {
        for holder in ["reader", "team", "PUBLIC"] {
            let mut snap = snapshot("17");
            snap.grants.retain(|g| g.resource.as_str() != "app.t");
            role(&mut snap, "reader", |_| {});
            grant(&mut snap, "reader", "schema:app", "USAGE", &[]);
            if holder == "team" {
                role(&mut snap, "team", |_| {});
                member(&mut snap, "reader", "team", true, true);
            }
            grant(&mut snap, holder, "app.t", "SELECT", &["id"]);
            grant(&mut snap, holder, "app.t", "SELECT", &["city", "id"]);
            let request = || AccessRequest::new("reader", "app.t", "SELECT");
            let filtered = eval(&snap, request());
            assert_eq!(filtered.authorization, Outcome::Conditional, "{holder}");
            assert_eq!(filtered.row_access, DataOutcome::FilteredRows, "{holder}");
            let named = |d: &Decision| {
                let texts = d.limitations.iter().map(ToString::to_string);
                texts.filter(|text| text.contains("(city, id)")).count()
            };
            assert_eq!(named(&filtered), 1, "{:?}", filtered.limitations);

            snap.policies.clear();
            assert_eq!(eval(&snap, request()).row_access, DataOutcome::NoRows);
            snap.resources[1].attributes.rls_enabled = false;
            let all = eval(&snap, request());
            assert_eq!(all.row_access, DataOutcome::FullRows, "{holder}");
            assert_eq!(named(&all), 1);
            let other = eval(&snap, request().with_column("salary"));
            assert_eq!(other.authorization, Outcome::Denied, "{holder}");
        }
    }

    #[test]
    fn change_scripts_allowlist_privileges_and_quote_targets() {
        let adapter = PostgresSecurityAdapter::new(DatabaseType::Postgres);
        let bad = HypotheticalChange::GrantPrivilege {
            subject: NativeId::new("u"),
            resource: NativeId::new("app.t"),
            action: NativeAction::new("SELECT ON app.t TO u; DROP TABLE x; --"),
            columns: Vec::new(),
            with_grant_option: false,
        };
        assert!(adapter.render_change(&bad).is_err());
        let ok = HypotheticalChange::GrantPrivilege {
            subject: NativeId::new("We\"ird"),
            resource: NativeId::new("app.f(integer, text)"),
            action: NativeAction::new("execute"),
            columns: Vec::new(),
            with_grant_option: false,
        };
        assert_eq!(
            adapter.render_change(&ok).unwrap().forward_sql[0],
            "GRANT EXECUTE ON ROUTINE \"app\".\"f\"(integer, text) TO \"We\"\"ird\";"
        );
        assert!(pg_object_path("app.f(int); DROP TABLE x; --)").is_err());
        assert_eq!(pg_object_path("App.T").unwrap(), "\"App\".\"T\"");
    }

    #[test]
    fn a_bounded_read_runs_in_a_transaction_of_its_own() {
        let snap = snapshot("17");
        let mut req = AccessRequest::new("reader", "app.t", "SELECT");
        req.session
            .attributes
            .insert("app.tenant_id".into(), "42".into());
        let plan = PostgresSecurityAdapter::new(DatabaseType::Postgres)
            .plan_probe(&snap, &req, ProbeKind::BoundedRead)
            .expect("plan");
        assert_eq!(
            plan.statements,
            [
                "BEGIN READ ONLY",
                "SET LOCAL ROLE \"reader\"",
                "SELECT pg_catalog.set_config('app.tenant_id', '42', true)",
                "SELECT 1 AS probe_marker FROM \"app\".\"t\" LIMIT 1",
                "ROLLBACK",
            ]
        );
        assert_eq!(plan.cleanup_statements, ["ROLLBACK"]);
        assert!(plan.requires_impersonation);
        let approval = crate::security_simulator::probes::ProbeApproval {
            approved_by_user: true,
            allow_impersonation: true,
            isolated_sandbox_confirmed_for_writes: false,
            is_production_connection: true,
        };
        crate::security_simulator::probes::validate_probe_safety(&snap, &plan, &approval, None)
            .expect("the plan passes its own check");
    }

    /// PostgreSQL 17 shows no row when no permissive policy has USING.
    #[test]
    fn a_policy_with_only_a_check_shows_no_rows() {
        let mut snap = snapshot("17");
        snap.policies[0].command = PolicyCommand::All;
        snap.policies[0].using_predicate = None;
        snap.policies[0].check_predicate = Some("tenant = 'a'".into());
        role(&mut snap, "reader", |_| {});
        grant(&mut snap, "reader", "schema:app", "USAGE", &[]);
        for action in ["SELECT", "UPDATE", "DELETE"] {
            grant(&mut snap, "reader", "app.t", action, &[]);
        }
        let rows = |snap: &SecuritySnapshot, action: &str| {
            let decision = eval(snap, AccessRequest::new("reader", "app.t", action));
            assert_eq!(decision.authorization, Outcome::Allowed, "{action}");
            decision.row_access
        };
        for action in ["SELECT", "UPDATE", "DELETE"] {
            assert_eq!(rows(&snap, action), DataOutcome::NoRows, "{action}");
        }
        // A restrictive policy only takes rows away.
        let mut restrictive = snap.policies[0].clone();
        restrictive.id = NativeId::new("r");
        restrictive.modality = PolicyModality::Restrictive;
        restrictive.using_predicate = Some("id > 0".into());
        snap.policies.push(restrictive);
        assert_eq!(rows(&snap, "SELECT"), DataOutcome::NoRows);
        snap.policies[0].using_predicate = Some("tenant = 'a'".into());
        assert_eq!(rows(&snap, "SELECT"), DataOutcome::FilteredRows);
    }

    /// PostgreSQL 17 refuses every new row when no permissive policy has a
    /// condition for it.
    #[test]
    fn a_policy_without_a_condition_lets_nothing_be_written() {
        let mut snap = snapshot("17");
        snap.policies[0].command = PolicyCommand::Insert;
        snap.policies[0].using_predicate = None;
        snap.policies[0].check_predicate = None;
        role(&mut snap, "writer", |_| {});
        grant(&mut snap, "writer", "schema:app", "USAGE", &[]);
        grant(&mut snap, "writer", "app.t", "INSERT", &[]);
        let written = |snap: &SecuritySnapshot| {
            eval(snap, AccessRequest::new("writer", "app.t", "INSERT")).write_check_access
        };
        assert_eq!(written(&snap), DataOutcome::NoRows);
        // A restrictive policy only takes rows away.
        let mut restrictive = snap.policies[0].clone();
        restrictive.id = NativeId::new("r");
        restrictive.modality = PolicyModality::Restrictive;
        restrictive.check_predicate = Some("id > 0".into());
        snap.policies.push(restrictive);
        assert_eq!(written(&snap), DataOutcome::NoRows);
        snap.policies[0].check_predicate = Some("true".into());
        assert_eq!(written(&snap), DataOutcome::FilteredRows);
        snap.policies.pop();
        assert_eq!(written(&snap), DataOutcome::FullRows);
    }

    #[test]
    fn a_policy_that_is_true_shows_every_row() {
        let mut snap = snapshot("17");
        snap.policies[0].command = PolicyCommand::All;
        snap.policies[0].using_predicate = Some("tenant = 'a'".into());
        snap.policies[0].check_predicate = None;
        role(&mut snap, "reader", |_| {});
        grant(&mut snap, "reader", "schema:app", "USAGE", &[]);
        for action in ["SELECT", "UPDATE"] {
            grant(&mut snap, "reader", "app.t", action, &[]);
        }
        let rows = |snap: &SecuritySnapshot| {
            let decision = eval(snap, AccessRequest::new("reader", "app.t", "UPDATE"));
            (decision.row_access, decision.write_check_access)
        };
        const ALL: DataOutcome = DataOutcome::FullRows;
        const SOME: DataOutcome = DataOutcome::FilteredRows;
        assert_eq!(rows(&snap), (SOME, SOME));
        let mut open = snap.policies[0].clone();
        open.id = NativeId::new("open");
        open.using_predicate = Some("(true)".into());
        snap.policies.push(open);
        assert_eq!(rows(&snap), (ALL, ALL), "one of them is enough");
        snap.policies[1].check_predicate = Some("tenant = 'a'".into());
        assert_eq!(rows(&snap), (ALL, SOME), "new rows go by the check");
        let mut restrictive = snap.policies[0].clone();
        restrictive.id = NativeId::new("r");
        restrictive.modality = PolicyModality::Restrictive;
        snap.policies.push(restrictive);
        assert_eq!(
            rows(&snap),
            (SOME, SOME),
            "a restrictive one takes rows away"
        );
    }
}
