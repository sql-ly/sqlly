use std::collections::{BTreeMap, BTreeSet, VecDeque};

use async_trait::async_trait;
use sqlly_core::{ConnectionProfile, DatabaseType, ResultColumn};
use uuid::Uuid;

use crate::query::QueryExecutor;

use super::{
    CancelToken, ChangeScript, CollectedResultSet, DiscoveryScope, MARIADB_LOCKS, ProbeError,
    ProbeKind, ProbePlan, SecurityAdapter, UnsupportedChange, cell_bool_flag, cell_str,
    quote_backtick_ident, quote_backtick_parts, run_discovery_query,
};
use crate::security_simulator::core::{
    AccessRequest, CapabilityId, CapabilitySet, CapabilityStatus, CatalogProvenance,
    CompletenessGap, DataOutcome, Decision, Effect, EngineVersion, Evidence, EvidenceCategory,
    EvidenceCompleteness, ExecutionSecurityMode, Grant, GrantPath, Membership, MembershipClosure,
    MembershipOptions, NativeAction, NativeId, Outcome, PrerequisiteStatus, Principal,
    PrincipalAttributes, PrincipalKind, RejectedPath, Resource, ResourceAttributes, ResourceKind,
    SecuritySnapshot, SessionContext, SimText, VerificationLevel,
};
use crate::security_simulator::scenarios::HypotheticalChange;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MySqlVariant {
    MySql,
    MariaDb,
}

pub struct MySqlFamilySecurityAdapter {
    database_type: DatabaseType,
    variant: MySqlVariant,
}

impl MySqlFamilySecurityAdapter {
    pub fn mysql(database_type: DatabaseType) -> Self {
        Self {
            database_type,
            variant: MySqlVariant::MySql,
        }
    }

    pub fn mariadb() -> Self {
        Self {
            database_type: DatabaseType::MariaDb,
            variant: MySqlVariant::MariaDb,
        }
    }
}

/// MariaDB's built-in pseudo-role whose grants apply to every account (10.11+).
const MARIADB_PUBLIC: &str = "PUBLIC";

#[async_trait]
impl SecurityAdapter for MySqlFamilySecurityAdapter {
    fn database_type(&self) -> DatabaseType {
        self.database_type
    }

    fn adapter_name(&self) -> &'static str {
        match self.variant {
            MySqlVariant::MySql => "mysql",
            MySqlVariant::MariaDb => "mariadb",
        }
    }

    fn capabilities(&self, version: &EngineVersion) -> CapabilitySet {
        let mut caps = CapabilitySet::new(self.database_type, self.adapter_name());
        let is_mysql8_plus = self.variant == MySqlVariant::MySql && version.major.unwrap_or(8) >= 8;

        if self.variant == MySqlVariant::MySql && version.major.is_some_and(|m| m < 8) {
            caps.warnings.push(sim_text!(
                "services.security_simulator.mysql.capability_warning.mysql_5_7_earlier_do_not",
                "MySQL 5.7 and earlier do not support SQL roles or partial_revokes."
            ));
        }

        caps.set(
            CapabilityId::PrincipalInventory,
            CapabilityStatus::Supported,
            sim_text!(
                "services.security_simulator.mysql.capability.discovers_user_host_accounts_including_anonymous",
                "Discovers user@host accounts (including anonymous ''@host accounts) and role principals."
            ),
            VerificationLevel::StaticInferred,
        )
        .set(
            CapabilityId::RoleGraph,
            if self.variant == MySqlVariant::MariaDb || is_mysql8_plus {
                CapabilityStatus::Supported
            } else {
                CapabilityStatus::Unsupported
            },
            match self.variant {
                MySqlVariant::MySql => {
                    sim_text!(
                        "services.security_simulator.mysql.capability.discovers_mysql_role_edges_mysql_default",
                        "Discovers mysql.role_edges, mysql.default_roles and mandatory_roles (multi-role activation)."
                    )
                }
                MySqlVariant::MariaDb => {
                    sim_text!(
                        "services.security_simulator.mysql.capability.discovers_mariadb_roles_mysql_roles_mapping",
                        "Discovers MariaDB roles from mysql.roles_mapping (role accounts lack host component; single active role per session; PUBLIC always applies)."
                    )
                }
            },
            VerificationLevel::StaticInferred,
        )
        .set(
            CapabilityId::ExplicitDenial,
            if is_mysql8_plus {
                CapabilityStatus::Partial
            } else {
                CapabilityStatus::Unsupported
            },
            match self.variant {
                MySqlVariant::MySql => {
                    sim_text!(
                        "services.security_simulator.mysql.capability.mysql_8_partial_revokes_mysql_user",
                        "MySQL 8+ partial revokes (mysql.user User_attributes Restrictions) remove database-level slices of a global grant when partial_revokes = ON."
                    )
                }
                MySqlVariant::MariaDb => {
                    sim_text!(
                        "services.security_simulator.mysql.capability.mariadb_does_not_support_sql_deny",
                        "MariaDB does not support SQL DENY or MySQL partial_revokes."
                    )
                }
            },
            VerificationLevel::StaticInferred,
        )
        .set(
            CapabilityId::ColumnGrants,
            CapabilityStatus::Supported,
            sim_text!(
                "services.security_simulator.mysql.capability.discovers_mysql_columns_priv_falling_back",
                "Discovers mysql.columns_priv (falling back to information_schema.COLUMN_PRIVILEGES)."
            ),
            VerificationLevel::StaticInferred,
        )
        .set(
            CapabilityId::RoleActivation,
            CapabilityStatus::Supported,
            match self.variant {
                MySqlVariant::MySql => {
                    sim_text!(
                        "services.security_simulator.mysql.capability.separates_default_mandatory_roles_activate_all",
                        "Separates default/mandatory roles (and activate_all_roles_on_login) from granted roles that need SET ROLE."
                    )
                }
                MySqlVariant::MariaDb => {
                    sim_text!(
                        "services.security_simulator.mysql.capability.mariadb_activates_most_one_role_time",
                        "MariaDB activates at most one role at a time via SET ROLE / SET DEFAULT ROLE."
                    )
                }
            },
            VerificationLevel::StaticInferred,
        )
        .set(
            CapabilityId::RowPolicyDiscovery,
            CapabilityStatus::Unsupported,
            sim_text!(
                "services.security_simulator.mysql.capability.mysql_mariadb_no_native_general_row",
                "MySQL and MariaDB have no native general row-level security; view CHECK OPTION is modeled separately."
            ),
            VerificationLevel::Unavailable,
        )
        .set(
            CapabilityId::RowEvaluation,
            CapabilityStatus::Unsupported,
            sim_text!(
                "services.security_simulator.mysql.capability.no_native_table_rls_engine_view",
                "No native table RLS engine; view filters require view-level grants."
            ),
            VerificationLevel::Unavailable,
        )
        .set(
            CapabilityId::WritePredicateEvaluation,
            CapabilityStatus::Partial,
            sim_text!(
                "services.security_simulator.mysql.capability.models_sql_security_definer_invoker_views",
                "Models SQL SECURITY DEFINER/INVOKER views with WITH CHECK OPTION."
            ),
            VerificationLevel::StaticInferred,
        )
        .set(
            CapabilityId::Masks,
            CapabilityStatus::Unsupported,
            sim_text!(
                "services.security_simulator.mysql.capability.core_mysql_mariadb_community_no_built",
                "Core MySQL/MariaDB Community has no built-in catalog dynamic data masking."
            ),
            VerificationLevel::Unavailable,
        )
        .set(
            CapabilityId::NativePermissionCheck,
            CapabilityStatus::Partial,
            sim_text!(
                "services.security_simulator.mysql.capability.show_grants_provides_evidence_current_authorized",
                "SHOW GRANTS provides evidence for the current or authorized account; no universal HAS_PERMS function."
            ),
            VerificationLevel::StaticInferred,
        )
        .set(
            CapabilityId::Impersonation,
            CapabilityStatus::Partial,
            sim_text!(
                "services.security_simulator.mysql.capability.supports_authorized_set_role_ephemeral_sessions",
                "Supports authorized SET ROLE on ephemeral sessions; no universal arbitrary user@host impersonation."
            ),
            VerificationLevel::ObservedBoundedRead,
        )
        .set(
            CapabilityId::DelegatedExecution,
            CapabilityStatus::Supported,
            sim_text!(
                "services.security_simulator.mysql.capability.models_sql_security_definer_vs_invoker",
                "Models SQL SECURITY DEFINER vs INVOKER views and routines (mysql.procs_priv routine grants)."
            ),
            VerificationLevel::StaticInferred,
        )
        .set(
            CapabilityId::FutureGrants,
            CapabilityStatus::Unsupported,
            sim_text!(
                "services.security_simulator.mysql.capability.schema_wildcard_grants_db_cover_future",
                "Schema-wildcard grants (db.*) cover future tables in that schema; no separate future-grant catalog."
            ),
            VerificationLevel::Unavailable,
        )
        .set(
            CapabilityId::ExternalIam,
            if matches!(
                self.database_type,
                DatabaseType::MySql | DatabaseType::MariaDb
            ) {
                CapabilityStatus::Unavailable
            } else {
                CapabilityStatus::Partial
            },
            sim_text!(
                "services.security_simulator.mysql.capability.managed_mysql_iam_authentication_plugins_verified",
                "Managed MySQL IAM authentication plugins are verified outside SQL grant tables."
            ),
            VerificationLevel::Unavailable,
        )
        .set(
            CapabilityId::EffectiveAccessExplanation,
            CapabilityStatus::Supported,
            sim_text!(
                "services.security_simulator.mysql.capability.explains_user_host_matching_global_schema",
                "Explains user@host matching, global/schema/table/column/routine grants, active roles, and partial revokes."
            ),
            VerificationLevel::StaticInferred,
        )
        .set(
            CapabilityId::WhatIfSimulation,
            CapabilityStatus::Supported,
            sim_text!(
                "services.security_simulator.mysql.capability.simulates_grants_revokes_role_activation_definer",
                "Simulates grants, revokes, role activation, and definer ownership."
            ),
            VerificationLevel::StaticInferred,
        )
        .set(
            CapabilityId::PolicyDiff,
            CapabilityStatus::Supported,
            sim_text!(
                "services.security_simulator.mysql.capability.compares_user_host_principals_snapshots",
                "Compares user@host principals and snapshots."
            ),
            VerificationLevel::StaticInferred,
        )
        .set(
            CapabilityId::Audit,
            CapabilityStatus::Supported,
            sim_text!(
                "services.security_simulator.mysql.capability.exports_redacted_snapshots_reviews",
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
            NativeAction::new("UPDATE"),
            NativeAction::new("DELETE"),
            NativeAction::new("EXECUTE"),
            NativeAction::new("SHOW VIEW"),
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
        snap.captured_at_utc = now.clone();
        let mut d = Discovery {
            adapter: self,
            executor,
            profile,
            cancel,
            observed_at: now,
            snap,
            ctx: DiscoveryContext::default(),
        };
        d.session_context().await;
        d.accounts().await;
        d.dynamic_global_privileges().await;
        d.mariadb_admin_privileges().await;
        d.role_edges().await;
        d.finish_principals();
        d.schema_privileges().await;
        d.table_privileges().await;
        d.column_privileges().await;
        d.routine_privileges().await;
        d.resources(scope).await;
        d.snap
    }

    fn evaluate(&self, snapshot: &SecuritySnapshot, request: &AccessRequest) -> Decision {
        let mut decision = Decision::unknown(request);

        // Which account does this request actually run as (AC20, user@host matching)?
        let account = match self.resolve_request_account(snapshot, request, &mut decision) {
            Ok(id) => id,
            Err(outcome) => {
                decision.authorization = outcome;
                if outcome == Outcome::Denied {
                    decision.row_access = DataOutcome::NoRows;
                    decision.column_access = DataOutcome::NotApplicable;
                    decision.write_check_access = DataOutcome::NoRows;
                }
                return decision;
            }
        };
        let Some(principal) = snapshot.principal(&account) else {
            decision.limitations.push(sim_text!(
                "services.security_simulator.mysql.limitation.account_not_found_snapshot_note_mysql_2",
                "Account '{account}' not found in snapshot (note: MySQL/MariaDB user@host accounts are distinct).",
                account = account
            ));
            return decision;
        };

        let mut roles = self.role_closure(snapshot, principal, &request.session);
        let siblings = host_siblings(snapshot, principal, request.session.client_host.as_deref());
        for id in siblings.always.iter().chain(siblings.maybe.iter()) {
            roles
                .paths
                .entry(id.clone())
                .or_insert_with(|| vec![account.clone(), id.clone()]);
        }
        decision.limitations.extend(roles.notes.iter().cloned());
        decision.cycle_detected = !roles.closure.cycles.is_empty();
        decision.active_roles = roles.closure.active_roles.clone();
        decision.activatable_roles = roles.closure.activatable_roles.clone();

        if principal.attributes.is_disabled && principal.kind != PrincipalKind::Role {
            decision.authorization = Outcome::Denied;
            decision.row_access = DataOutcome::NoRows;
            decision.column_access = DataOutcome::NotApplicable;
            decision.write_check_access = DataOutcome::NoRows;
            decision.rejected_paths.push(RejectedPath {
                chain: vec![account.clone()],
                reason: sim_text!(
                    "services.security_simulator.mysql.reason.account_locked_account_locked_y",
                    "Account is locked (account_locked = 'Y')."
                ),
            });
            return decision;
        }

        let action_up = normalize_privilege(request.action.as_str());
        let active: BTreeSet<NativeId> = roles.closure.active_roles.iter().cloned().collect();
        let eval = self.collect_paths(
            snapshot,
            request,
            &action_up,
            &active,
            &siblings.always,
            &roles.paths,
        );
        decision
            .rejected_paths
            .extend(eval.rejected.iter().cloned());
        if eval
            .allows
            .iter()
            .any(|g| g.chain.last().is_some_and(|l| siblings.always.contains(l)))
        {
            decision.evidence.push(Evidence {
                category: EvidenceCategory::ObjectPermissions,
                summary: sim_text!(
                    "services.security_simulator.mysql.evidence.database_table_column_routine_grants_matched",
                    "Database/table/column/routine grants are matched by user name and client host, so grants to another row of the same user whose host pattern covers this client also apply."
                ),
                source: "mysql.db / mysql.tables_priv host matching".to_string(),
                is_runtime_observed: false,
            });
        }

        let mut authorization;
        let mut column_only_note = None;
        if !eval.allows.is_empty() {
            let mut allows = eval.allows;
            // Prefer the most specific grant as the winning explanation.
            allows.sort_by_key(|g| g.grant_resource.as_str() == "*.*");
            decision.winning_paths.push(allows[0].clone());
            decision.alternate_paths.extend(allows.into_iter().skip(1));
            authorization = Outcome::Allowed;
            if !eval.revoke_evidence.is_empty() {
                decision.evidence.push(Evidence {
                    category: EvidenceCategory::ObjectPermissions,
                    summary: sim_text!(
                        "services.security_simulator.mysql.evidence.partial_revoke_present_but_another_grant",
                        "Partial revoke present ({revoke_evidence_list}) but another grant still allows the action.",
                        revoke_evidence_list = eval.revoke_evidence.join("; ")
                    ),
                    source: "mysql.user.User_attributes".to_string(),
                    is_runtime_observed: false,
                });
            }
        } else if !eval.column_only.is_empty() {
            let mut cols: BTreeSet<String> = BTreeSet::new();
            for (gp, c) in &eval.column_only {
                cols.extend(c.iter().cloned());
                decision.alternate_paths.push(gp.clone());
            }
            let list = cols.into_iter().collect::<Vec<_>>().join(", ");
            decision.limitations.push(sim_text!(
                "services.security_simulator.mysql.limitation.granted_columns_statements_touching_other_columns",
                "{action_up} is granted only on columns ({list}); statements touching other columns (or SELECT *) are refused.",
                action_up = action_up,
                list = list
            ));
            column_only_note = Some(list);
            authorization = Outcome::Conditional;
        } else {
            authorization = Outcome::Denied;
            if !eval.revoke_evidence.is_empty() {
                decision.evidence.push(Evidence {
                    category: EvidenceCategory::ObjectPermissions,
                    summary: sim_text!(
                        "services.security_simulator.mysql.evidence.mysql_partial_revoke_blocks_global_grant",
                        "MySQL partial revoke blocks the global grant: {revoke_evidence_list}",
                        revoke_evidence_list = eval.revoke_evidence.join("; ")
                    ),
                    source: "mysql.user.User_attributes".to_string(),
                    is_runtime_observed: false,
                });
            }
        }

        // Grants to same-user rows whose host may or may not cover the client.
        if authorization == Outcome::Denied && !siblings.maybe.is_empty() {
            let mut widened = siblings.always.clone();
            widened.extend(siblings.maybe.iter().cloned());
            let wide = self.collect_paths(
                snapshot,
                request,
                &action_up,
                &active,
                &widened,
                &roles.paths,
            );
            if let Some(gp) = wide.allows.first() {
                let via = gp.chain.last().map(NativeId::as_str).unwrap_or_default();
                decision.limitations.push(sim_text!(
                    "services.security_simulator.mysql.limitation.allowed_client_host_also_matches_host",
                    "Allowed only when the client host also matches the host pattern of {via}, whose grants then apply to this login.",
                    via = via
                ));
                decision.alternate_paths.push(gp.clone());
                authorization = Outcome::Conditional;
            }
        }

        // Grants reachable only through granted-but-inactive roles need SET ROLE first.
        if authorization != Outcome::Allowed {
            if let Some((role, path)) = self.first_activation_that_allows(
                snapshot,
                request,
                &action_up,
                principal,
                &roles,
                &siblings.always,
            ) {
                let explicit_session = request.session.activated_roles.is_some();
                let detail: SimText = match self.variant {
                    MySqlVariant::MySql => sim_text!(
                        "services.security_simulator.mysql.prerequisite.granted_role_not_active_default_run",
                        "Granted role '{role}' is not active by default; run SET ROLE (or SET ROLE ALL) to activate it.",
                        role = role
                    ),
                    MySqlVariant::MariaDb => sim_text!(
                        "services.security_simulator.mysql.prerequisite.granted_role_not_active_role_mariadb",
                        "Granted role '{role}' is not the active role; MariaDB activates one role at a time, so SET ROLE {role} replaces the current role.",
                        role = role
                    ),
                };
                if explicit_session {
                    decision.rejected_paths.push(RejectedPath {
                        chain: path,
                        reason: detail.clone(),
                    });
                    decision.prerequisites.push(PrerequisiteStatus {
                        resource: role,
                        action: NativeAction::new("SET ROLE"),
                        outcome: Outcome::Denied,
                        detail,
                    });
                } else if authorization == Outcome::Denied {
                    decision.alternate_paths.push(GrantPath {
                        chain: path,
                        grant_resource: request.resource.clone(),
                        grant_action: request.action.clone(),
                        effect: Effect::Allow,
                        delegable: false,
                        explanation: detail.clone(),
                    });
                    decision.prerequisites.push(PrerequisiteStatus {
                        resource: role,
                        action: NativeAction::new("SET ROLE"),
                        outcome: Outcome::Conditional,
                        detail,
                    });
                    authorization = Outcome::Conditional;
                }
            } else {
                for inactive in &roles.closure.activatable_roles {
                    decision.rejected_paths.push(RejectedPath {
                        chain: vec![account.clone(), inactive.clone()],
                        reason: sim_text!(
                            "services.security_simulator.mysql.reason.granted_role_not_active_current_session",
                            "Granted role '{inactive}' is not active in the current session (requires SET ROLE) and would not grant {action_up} here either.",
                            inactive = inactive,
                            action_up = action_up
                        ),
                    });
                }
            }
        }

        // A denial is only trustworthy when every catalog feeding it was readable.
        if authorization == Outcome::Denied {
            let mut missing = Vec::new();
            if !snapshot.category_complete(EvidenceCategory::ObjectPermissions) {
                missing.push("object/global privileges");
            }
            for (cat, label) in [
                (EvidenceCategory::RoleMemberships, "role memberships"),
                (EvidenceCategory::ColumnPermissions, "column privileges"),
            ] {
                if snapshot
                    .completeness
                    .get(&cat)
                    .is_some_and(|c| !c.is_complete())
                {
                    missing.push(label);
                }
            }
            if !missing.is_empty() {
                decision.limitations.push(sim_text!(
                    "services.security_simulator.mysql.limitation.no_allowing_grant_found_but_discovery",
                    "No allowing grant was found, but discovery of {missing_list} was incomplete, so access cannot be ruled out.",
                    missing_list = missing.join(", ")
                ));
                authorization = Outcome::Unknown;
            }
        }

        decision.authorization = authorization;
        decision.delegable = decision.winning_paths.iter().any(|g| g.delegable);

        let res_meta = snapshot.resource(&request.resource);
        decision.effective_execution_principal =
            res_meta.and_then(|r| match &r.attributes.security_mode {
                Some(ExecutionSecurityMode::Definer { run_as, .. }) => Some(run_as.clone()),
                _ => None,
            });
        let allowed = authorization == Outcome::Allowed;
        decision.write_check_access = if allowed
            && res_meta.is_some_and(|r| r.attributes.check_option)
            && matches!(action_up.as_str(), "INSERT" | "UPDATE")
        {
            DataOutcome::FilteredRows
        } else {
            match authorization {
                Outcome::Allowed => DataOutcome::FullRows,
                Outcome::Denied => DataOutcome::NoRows,
                _ => DataOutcome::Unknown,
            }
        };
        decision.row_access = match authorization {
            Outcome::Allowed => DataOutcome::FullRows,
            Outcome::Denied => DataOutcome::NoRows,
            Outcome::Conditional if column_only_note.is_some() => DataOutcome::FullRows,
            _ => DataOutcome::Unknown,
        };
        decision.column_access = match authorization {
            Outcome::Allowed => DataOutcome::FullRows,
            Outcome::Denied => DataOutcome::NotApplicable,
            _ => DataOutcome::Unknown,
        };
        decision
    }

    fn plan_probe(
        &self,
        _snapshot: &SecuritySnapshot,
        request: &AccessRequest,
        kind: ProbeKind,
    ) -> Result<ProbePlan, ProbeError> {
        let acct = self.sql_account(request.principal.as_str())?;
        match kind {
            ProbeKind::NativePermissionCheck => {
                let mut stmt = format!("SHOW GRANTS FOR {acct}");
                if self.variant == MySqlVariant::MySql
                    && let Some(roles) = &request.session.activated_roles
                    && !roles.is_empty()
                {
                    let list = roles
                        .iter()
                        .map(|r| self.sql_account(r.as_str()))
                        .collect::<Result<Vec<_>, _>>()?;
                    stmt.push_str(&format!(" USING {}", list.join(", ")));
                }
                Ok(ProbePlan {
                    kind,
                    verification_level: VerificationLevel::StaticInferred,
                    target_principal: request.principal.clone(),
                    target_resource: request.resource.clone(),
                    requires_ephemeral_connection: true,
                    requires_impersonation: false,
                    statements: vec![stmt],
                    cleanup_statements: Vec::new(),
                    row_limit: 200,
                    timeout_ms: 5_000,
                    notes: vec![
                        "SHOW GRANTS inspects stored grants for the target user@host account; it is catalog evidence, not a live query execution proof."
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
                        reason: "Bounded read probes support SELECT only.".to_string(),
                    });
                }
                let tbl = sql_table(request.resource.as_str())?;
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
                    statements: vec![format!("SELECT {proj} FROM {tbl} LIMIT 1")],
                    cleanup_statements: Vec::new(),
                    row_limit: 1,
                    timeout_ms: 5_000,
                    notes: vec![
                        "MySQL/MariaDB have no universal arbitrary user impersonation; bounded read runs as the connected credential."
                            .to_string(),
                    ],
                })
            }
            ProbeKind::SandboxWrite => Err(ProbeError::Unsupported {
                reason: "Write probes require disposable test databases.".to_string(),
            }),
        }
    }

    fn render_change(
        &self,
        change: &HypotheticalChange,
    ) -> Result<ChangeScript, UnsupportedChange> {
        let unsupported = |reason: SimText| UnsupportedChange { reason };
        let acct = |id: &NativeId| {
            self.sql_account(id.as_str())
                .map_err(|e| unsupported(SimText::raw(e.to_string())))
        };
        let dialect = self.adapter_name().to_string();
        match change {
            HypotheticalChange::GrantPrivilege {
                subject,
                resource,
                action,
                columns,
                with_grant_option,
            } => {
                let subj = acct(subject)?;
                let (priv_sql, obj, mut warnings) =
                    self.privilege_target(action, resource, columns)?;
                let wgo = if *with_grant_option {
                    " WITH GRANT OPTION"
                } else {
                    ""
                };
                warnings.push(
                    sim_text!(
                        "services.security_simulator.mysql.warning.privileges_granted_role_take_effect_once",
                        "Privileges granted to a role only take effect once the role is active (SET ROLE / SET DEFAULT ROLE)."
                    ),
                );
                Ok(ChangeScript {
                    dialect,
                    forward_sql: vec![format!("GRANT {priv_sql} ON {obj} TO {subj}{wgo};")],
                    rollback_guidance: vec![format!("REVOKE {priv_sql} ON {obj} FROM {subj};")],
                    prerequisites: Vec::new(),
                    warnings,
                })
            }
            HypotheticalChange::RevokePrivilege {
                subject,
                resource,
                action,
                columns,
            } => {
                let subj = acct(subject)?;
                let (priv_sql, obj, mut warnings) =
                    self.privilege_target(action, resource, columns)?;
                if self.variant == MySqlVariant::MySql && is_schema_level(resource.as_str()) {
                    warnings.push(
                        sim_text!(
                            "services.security_simulator.mysql.warning.partial_revokes_revoking_database_level_slice",
                            "With partial_revokes = ON, revoking a database-level slice of a global grant records a restriction instead of failing."
                        ),
                    );
                }
                Ok(ChangeScript {
                    dialect,
                    forward_sql: vec![format!("REVOKE {priv_sql} ON {obj} FROM {subj};")],
                    rollback_guidance: vec![format!("GRANT {priv_sql} ON {obj} TO {subj};")],
                    prerequisites: Vec::new(),
                    warnings,
                })
            }
            HypotheticalChange::DenyPrivilege {
                subject,
                resource,
                action,
                columns,
            } => {
                if self.variant == MySqlVariant::MariaDb {
                    return Err(unsupported(sim_text!(
                        "services.security_simulator.mysql.unsupported.mariadb_no_deny_partial_revokes_remove",
                        "MariaDB has no DENY or partial revokes; remove the allowing grant instead."
                    )));
                }
                if !columns.is_empty() || !is_schema_level(resource.as_str()) {
                    return Err(unsupported(sim_text!(
                        "services.security_simulator.mysql.unsupported.mysql_can_express_denial_database_level",
                        "MySQL can only express a denial as a database-level partial revoke (REVOKE ... ON db.* with partial_revokes = ON)."
                    )));
                }
                let subj = acct(subject)?;
                let (priv_sql, obj, warnings) = self.privilege_target(action, resource, &[])?;
                Ok(ChangeScript {
                    dialect,
                    forward_sql: vec![format!("REVOKE {priv_sql} ON {obj} FROM {subj};")],
                    rollback_guidance: vec![format!("GRANT {priv_sql} ON {obj} TO {subj};")],
                    prerequisites: vec![sim_text!(
                        "services.security_simulator.mysql.script_prerequisite.partial_revokes_account_holds_privilege_globally",
                        "partial_revokes = ON and the account holds the privilege globally (ON *.*)."
                    )],
                    warnings,
                })
            }
            HypotheticalChange::AddRoleMember {
                member,
                role,
                options,
            } => {
                let m = acct(member)?;
                let r = acct(role)?;
                let admin = if options.admin_option {
                    " WITH ADMIN OPTION"
                } else {
                    ""
                };
                let mut forward = vec![format!("GRANT {r} TO {m}{admin};")];
                let mut warnings: Vec<SimText> = Vec::new();
                if options.default_active {
                    forward.push(match self.variant {
                        MySqlVariant::MySql => format!("SET DEFAULT ROLE {r} TO {m};"),
                        MySqlVariant::MariaDb => format!("SET DEFAULT ROLE {r} FOR {m};"),
                    });
                    warnings.push(
                        sim_text!(
                            "services.security_simulator.mysql.warning.set_default_role_replaces_account_s",
                            "SET DEFAULT ROLE replaces the account's whole default-role list; include any existing default roles."
                        ),
                    );
                } else {
                    warnings.push(
                        sim_text!(
                            "services.security_simulator.mysql.warning.role_stays_inactive_until_session_runs",
                            "The role stays inactive until the session runs SET ROLE or it becomes a default role."
                        ),
                    );
                }
                Ok(ChangeScript {
                    dialect,
                    forward_sql: forward,
                    rollback_guidance: vec![format!("REVOKE {r} FROM {m};")],
                    prerequisites: Vec::new(),
                    warnings,
                })
            }
            HypotheticalChange::RemoveRoleMember { member, role } => {
                let m = acct(member)?;
                let r = acct(role)?;
                Ok(ChangeScript {
                    dialect,
                    forward_sql: vec![format!("REVOKE {r} FROM {m};")],
                    rollback_guidance: vec![format!("GRANT {r} TO {m};")],
                    prerequisites: Vec::new(),
                    warnings: Vec::new(),
                })
            }
            HypotheticalChange::DropPrincipal { principal } => {
                let p = acct(principal)?;
                let is_maria_role = self.variant == MySqlVariant::MariaDb
                    && parse_mysql_account(principal.as_str()).is_some_and(|(_, h)| h.is_none());
                let stmt = if is_maria_role {
                    format!("DROP ROLE {p};")
                } else {
                    format!("DROP USER {p};")
                };
                Ok(ChangeScript {
                    dialect,
                    forward_sql: vec![stmt],
                    rollback_guidance: vec![format!(
                        "Capture SHOW CREATE USER {p} and SHOW GRANTS FOR {p} before dropping; replay them to restore."
                    )],
                    prerequisites: Vec::new(),
                    warnings: vec![sim_text!(
                        "services.security_simulator.mysql.warning.objects_whose_definer_account_stop_working",
                        "Objects whose DEFINER is this account stop working until the definer is recreated."
                    )],
                })
            }
            _ => Err(unsupported(sim_text!(
                "services.security_simulator.mysql.unsupported.change_kind_not_supported_mysql_mariadb",
                "Change kind is not supported as a MySQL/MariaDB GRANT/REVOKE statement."
            ))),
        }
    }
}

// ---------------------------------------------------------------------------
// Evaluation helpers
// ---------------------------------------------------------------------------

/// Role activation state for one account: what is active now, and what a SET ROLE could add.
struct RoleState {
    closure: MembershipClosure,
    /// Best-known chain from the account to every reachable role (active or not).
    paths: BTreeMap<NativeId, Vec<NativeId>>,
    /// Roles granted directly to the account that are not active in this session.
    inactive_direct: Vec<NativeId>,
    notes: Vec<SimText>,
}

#[derive(Default)]
struct PathEval {
    allows: Vec<GrantPath>,
    column_only: Vec<(GrantPath, Vec<String>)>,
    rejected: Vec<RejectedPath>,
    revoke_evidence: Vec<String>,
}

impl MySqlFamilySecurityAdapter {
    /// Principal id for a (user, host) pair as stored in the grant tables. MariaDB roles
    /// (and the PUBLIC pseudo-role) have an empty host and are addressed by bare name.
    fn grantee_id(&self, user: &str, host: &str) -> NativeId {
        if self.variant == MySqlVariant::MariaDb && host.is_empty() {
            mariadb_role_id(user)
        } else {
            NativeId::new(mysql_account_id(user, host))
        }
    }

    /// Normalizes a free-form account reference ("alice@%", "`alice`@`%`", "role") to the
    /// snapshot's principal id format.
    fn normalized_principal_id(&self, raw: &str) -> Option<NativeId> {
        let (user, host) = parse_mysql_account(raw)?;
        Some(match host {
            Some(h) => self.grantee_id(&user, &h),
            None if self.variant == MySqlVariant::MariaDb => NativeId::new(user),
            None => NativeId::new(mysql_account_id(&user, "%")),
        })
    }

    fn resolve_request_account(
        &self,
        snapshot: &SecuritySnapshot,
        request: &AccessRequest,
        decision: &mut Decision,
    ) -> Result<NativeId, Outcome> {
        let direct = snapshot
            .principal(&request.principal)
            .or_else(|| {
                self.normalized_principal_id(request.principal.as_str())
                    .and_then(|id| snapshot.principal(&id))
            })
            .map(|p| (p.id.clone(), p.kind));

        let principals_complete = snapshot.category_complete(EvidenceCategory::Principals);
        let no_account = |decision: &mut Decision, reason: SimText| {
            decision.limitations.push(reason);
            if principals_complete {
                Outcome::Denied
            } else {
                Outcome::Unknown
            }
        };

        let (user, host_for_matching) = match (&direct, &request.session.client_host) {
            (Some((id, kind)), Some(client)) if *kind != PrincipalKind::Role => {
                let user = parse_mysql_account(id.as_str())
                    .map(|(u, _)| u)
                    .unwrap_or_default();
                (user, client.trim().to_string())
            }
            (Some((id, _)), _) => return Ok(id.clone()),
            (None, _) => {
                // "alice@10.0.0.7": a login from a concrete host, resolved like the server does.
                let parsed = parse_mysql_account(request.principal.as_str());
                let client = request
                    .session
                    .client_host
                    .clone()
                    .or_else(|| parsed.as_ref().and_then(|(_, h)| h.clone()))
                    .filter(|h| is_concrete_host(h));
                match (parsed, client) {
                    (Some((u, _)), Some(h)) => (u, h),
                    _ => {
                        decision.limitations.push(sim_text!(
                            "services.security_simulator.mysql.limitation.account_not_found_snapshot_note_mysql",
                            "Account '{principal}' not found in snapshot (note: MySQL/MariaDB user@host accounts are distinct).",
                            principal = request.principal
                        ));
                        return Err(Outcome::Unknown);
                    }
                }
            }
        };

        match resolve_mysql_login(snapshot, &user, &host_for_matching) {
            MySqlLoginResolution::Matched(id) => {
                let requested_differs = direct.as_ref().is_some_and(|(d, _)| *d != id);
                decision.evidence.push(Evidence {
                    category: EvidenceCategory::Principals,
                    summary: sim_text!(
                        "services.security_simulator.mysql.evidence.login_host_authenticates_account_most_specific",
                        "A login as '{user}' from host '{host_for_matching}' authenticates as account {id} (most specific matching mysql.user row).",
                        user = user,
                        host_for_matching = host_for_matching,
                        id = id
                    ),
                    source: "mysql.user host matching".to_string(),
                    is_runtime_observed: false,
                });
                if requested_differs {
                    decision.limitations.push(sim_text!(
                        "services.security_simulator.mysql.limitation.connections_authenticate_not_evaluating",
                        "Connections as '{user}' from '{host_for_matching}' authenticate as {id}, not {principal}; evaluating {id}.",
                        user = user,
                        host_for_matching = host_for_matching,
                        id = id,
                        principal = request.principal
                    ));
                }
                if !principals_complete {
                    decision.limitations.push(sim_text!(
                        "services.security_simulator.mysql.limitation.mysql_user_partly_readable_more_specific",
                        "mysql.user was only partly readable; a more specific account might exist."
                    ));
                }
                Ok(id)
            }
            MySqlLoginResolution::Ambiguous { reason, .. } => {
                decision.limitations.push(reason);
                Err(Outcome::Unknown)
            }
            MySqlLoginResolution::NoMatch => Err(no_account(
                decision,
                sim_text!(
                    "services.security_simulator.mysql.limitation.no_account_matches_user_connecting_server",
                    "No account matches user '{user}' connecting from '{host_for_matching}'; the server would refuse the login.",
                    user = user,
                    host_for_matching = host_for_matching
                ),
            )),
        }
    }

    /// MySQL/MariaDB role activation. Directly granted roles are active when they are default
    /// roles (or activate_all_roles_on_login / an explicit SET ROLE says so); roles granted to an
    /// active role are always inherited. MariaDB has at most one directly active role, and the
    /// PUBLIC pseudo-role always applies.
    fn role_closure(
        &self,
        snapshot: &SecuritySnapshot,
        principal: &Principal,
        session: &SessionContext,
    ) -> RoleState {
        let account = &principal.id;
        let mut notes: Vec<SimText> = Vec::new();
        let mut outgoing: BTreeMap<&NativeId, Vec<&Membership>> = BTreeMap::new();
        for edge in &snapshot.memberships {
            outgoing.entry(&edge.member).or_default().push(edge);
        }
        let direct: Vec<&Membership> = outgoing.get(account).cloned().unwrap_or_default();

        let mut active_direct: Vec<NativeId> = Vec::new();
        match &session.activated_roles {
            Some(list) => {
                let list: Vec<NativeId> = if self.variant == MySqlVariant::MariaDb && list.len() > 1
                {
                    notes.push(
                        sim_text!(
                            "services.security_simulator.mysql.limitation.mariadb_supports_activating_single_role_per",
                            "MariaDB supports activating a single role per session (SET ROLE <role>); only the first requested role is evaluated as active."
                        ),
                    );
                    vec![list[0].clone()]
                } else {
                    list.clone()
                };
                for requested in list {
                    let resolved = direct
                        .iter()
                        .find(|e| {
                            e.role == requested
                                || self
                                    .normalized_principal_id(requested.as_str())
                                    .is_some_and(|n| n == e.role)
                        })
                        .map(|e| e.role.clone());
                    match resolved {
                        Some(r) => active_direct.push(r),
                        None => notes.push(sim_text!(
                            "services.security_simulator.mysql.limitation.set_role_would_fail_role_not",
                            "SET ROLE {requested} would fail: the role is not granted to {account}.",
                            requested = requested,
                            account = account
                        )),
                    }
                }
            }
            None => {
                let all = session.secondary_roles_all && self.variant == MySqlVariant::MySql;
                for e in &direct {
                    if all
                        || e.options.default_active
                        || principal.attributes.default_role_all
                        || principal.attributes.default_roles.contains(&e.role)
                    {
                        active_direct.push(e.role.clone());
                    }
                }
                if self.variant == MySqlVariant::MariaDb && active_direct.len() > 1 {
                    active_direct.truncate(1);
                }
            }
        }

        let mut paths: BTreeMap<NativeId, Vec<NativeId>> = BTreeMap::new();
        let mut cycles = Vec::new();
        let mut active: BTreeSet<NativeId> = BTreeSet::new();
        active.insert(account.clone());
        paths.insert(account.clone(), vec![account.clone()]);
        let mut active_paths: BTreeMap<NativeId, Vec<Vec<NativeId>>> = BTreeMap::new();
        active_paths.insert(account.clone(), vec![vec![account.clone()]]);

        let walk = |start: &NativeId,
                    prefix: Vec<NativeId>,
                    reached: &mut BTreeSet<NativeId>,
                    paths: &mut BTreeMap<NativeId, Vec<NativeId>>,
                    cycles: &mut Vec<Vec<NativeId>>| {
            let mut queue = VecDeque::new();
            queue.push_back((start.clone(), prefix));
            while let Some((node, path)) = queue.pop_front() {
                if !reached.insert(node.clone()) {
                    continue;
                }
                paths.entry(node.clone()).or_insert_with(|| path.clone());
                for e in outgoing.get(&node).into_iter().flatten() {
                    if path.contains(&e.role) {
                        let mut cyc = path.clone();
                        cyc.push(e.role.clone());
                        if !cycles.contains(&cyc) {
                            cycles.push(cyc);
                        }
                        continue;
                    }
                    if path.len() > 32 {
                        continue;
                    }
                    let mut next = path.clone();
                    next.push(e.role.clone());
                    queue.push_back((e.role.clone(), next));
                }
            }
        };

        let mut reached_active = BTreeSet::new();
        for r in &active_direct {
            walk(
                r,
                vec![account.clone(), r.clone()],
                &mut reached_active,
                &mut paths,
                &mut cycles,
            );
        }
        for r in &reached_active {
            active.insert(r.clone());
            if let Some(p) = paths.get(r) {
                active_paths.insert(r.clone(), vec![p.clone()]);
            }
        }

        let mut activatable = BTreeSet::new();
        let mut inactive_direct = Vec::new();
        for e in &direct {
            if active_direct.contains(&e.role) {
                continue;
            }
            inactive_direct.push(e.role.clone());
            let mut reached = BTreeSet::new();
            let mut sub_paths = BTreeMap::new();
            walk(
                &e.role,
                vec![account.clone(), e.role.clone()],
                &mut reached,
                &mut sub_paths,
                &mut cycles,
            );
            for (k, v) in sub_paths {
                paths.entry(k).or_insert(v);
            }
            activatable.extend(reached);
        }

        if self.variant == MySqlVariant::MariaDb {
            let public = NativeId::new(MARIADB_PUBLIC);
            if snapshot.principal(&public).is_some()
                || snapshot.grants.iter().any(|g| g.subject == public)
            {
                active.insert(public.clone());
                paths.insert(public.clone(), vec![account.clone(), public.clone()]);
                active_paths.insert(public.clone(), vec![vec![account.clone(), public]]);
            }
        }
        for r in &active {
            activatable.remove(r);
        }

        let admin_roles = direct
            .iter()
            .filter(|e| e.options.admin_option)
            .map(|e| e.role.clone())
            .collect();

        RoleState {
            closure: MembershipClosure {
                active_roles: active.into_iter().collect(),
                activatable_roles: activatable.into_iter().collect(),
                admin_roles,
                active_paths,
                cycles,
            },
            paths,
            inactive_direct,
            notes,
        }
    }

    /// Wildcards (% and _) in database-level grants are patterns, except on MySQL with
    /// partial_revokes = ON where they are literal characters.
    fn db_wildcards_active(&self, snapshot: &SecuritySnapshot) -> bool {
        !(self.variant == MySqlVariant::MySql && snapshot.config.mysql_partial_revokes)
    }

    fn collect_paths(
        &self,
        snapshot: &SecuritySnapshot,
        request: &AccessRequest,
        action_up: &str,
        grantees: &BTreeSet<NativeId>,
        object_only: &BTreeSet<NativeId>,
        paths: &BTreeMap<NativeId, Vec<NativeId>>,
    ) -> PathEval {
        let mut out = PathEval::default();
        let candidates = mysql_scope_candidates(&request.resource);
        let request_db = schema_of(request.resource.as_str());
        let wildcards = self.db_wildcards_active(snapshot);
        let chain_for = |subject: &NativeId| {
            paths
                .get(subject)
                .cloned()
                .unwrap_or_else(|| vec![request.principal.clone(), subject.clone()])
        };

        // Partial revokes are per grantee: they only cut that grantee's own global grant.
        let mut restricted: BTreeMap<&NativeId, Vec<&Grant>> = BTreeMap::new();
        for g in &snapshot.grants {
            if !grantees.contains(&g.subject) || g.effect == Effect::Allow {
                continue;
            }
            if !privilege_matches(g.action.as_str(), action_up) {
                continue;
            }
            let Some(db) =
                schema_of(g.resource.as_str()).filter(|_| is_schema_level(g.resource.as_str()))
            else {
                out.rejected.push(RejectedPath {
                    chain: chain_for(&g.subject),
                    reason: sim_text!(
                        "services.security_simulator.mysql.reason.not_representable_mysql_mariadb_database_level",
                        "{effect} {action} on {resource} is not representable in MySQL/MariaDB (only database-level partial revokes exist).",
                        effect = format!("{:?}", g.effect),
                        action = g.action,
                        resource = g.resource
                    ),
                });
                continue;
            };
            if request_db.is_some_and(|r| r.eq_ignore_ascii_case(db)) {
                let applies = self.variant == MySqlVariant::MySql
                    && (g.effect == Effect::Revoke || snapshot.config.mysql_partial_revokes);
                if applies {
                    restricted.entry(&g.subject).or_default().push(g);
                } else {
                    out.rejected.push(RejectedPath {
                        chain: chain_for(&g.subject),
                        reason: sim_text!(
                            "services.security_simulator.mysql.reason.partial_revokes_unsupported_mariadb_disabled_mysql",
                            "Partial revokes are unsupported on MariaDB or disabled on this MySQL server (partial_revokes = OFF)."
                        ),
                    });
                }
            }
        }

        for g in &snapshot.grants {
            if g.effect != Effect::Allow {
                continue;
            }
            // Global privileges and roles belong to the authenticated row only; object-level
            // grants of same-user rows whose host covers the client apply too.
            let direct_grantee = grantees.contains(&g.subject);
            if !direct_grantee
                && !(object_only.contains(&g.subject) && g.resource.as_str() != "*.*")
            {
                continue;
            }
            if !privilege_matches(g.action.as_str(), action_up) {
                continue;
            }
            if !candidates
                .iter()
                .any(|cand| grant_covers(g.resource.as_str(), cand, wildcards))
            {
                continue;
            }
            let gp = GrantPath {
                chain: chain_for(&g.subject),
                grant_resource: g.resource.clone(),
                grant_action: g.action.clone(),
                effect: g.effect,
                delegable: g.delegable,
                explanation: if g.columns.is_empty() {
                    sim_text!(
                        "services.security_simulator.mysql.explanation.table_grant",
                        "{action} on {resource} granted to {subject}",
                        action = g.action,
                        resource = g.resource,
                        subject = g.subject
                    )
                } else {
                    sim_text!(
                        "services.security_simulator.mysql.explanation.column_grant",
                        "{action} ({columns_list}) on {resource} granted to {subject}",
                        action = g.action,
                        columns_list = g.columns.join(", "),
                        resource = g.resource,
                        subject = g.subject
                    )
                },
            };
            if !g.columns.is_empty() {
                match &request.column {
                    Some(col) if g.columns.iter().any(|c| c.eq_ignore_ascii_case(col)) => {
                        out.allows.push(gp)
                    }
                    Some(_) => {}
                    None => out.column_only.push((gp, g.columns.clone())),
                }
                continue;
            }
            if g.resource.as_str() == "*.*"
                && let Some(revs) = restricted.get(&g.subject)
            {
                let what = revs
                    .iter()
                    .map(|r| format!("REVOKE {} ON {} FROM {}", r.action, r.resource, r.subject))
                    .collect::<Vec<_>>()
                    .join("; ");
                out.rejected.push(RejectedPath {
                    chain: gp.chain,
                    reason: sim_text!(
                        "services.security_simulator.mysql.reason.blocked_mysql_partial_revoke",
                        "Blocked by MySQL partial revoke ({what}).",
                        what = what
                    ),
                });
                out.revoke_evidence.push(what);
                continue;
            }
            out.allows.push(gp);
        }
        out
    }

    /// The first inactive granted role whose activation would allow the request, with its chain.
    fn first_activation_that_allows(
        &self,
        snapshot: &SecuritySnapshot,
        request: &AccessRequest,
        action_up: &str,
        principal: &Principal,
        roles: &RoleState,
        object_only: &BTreeSet<NativeId>,
    ) -> Option<(NativeId, Vec<NativeId>)> {
        for role in &roles.inactive_direct {
            let session = SessionContext {
                activated_roles: Some(match self.variant {
                    MySqlVariant::MariaDb => vec![role.clone()],
                    // SET ROLE ALL keeps everything that is active now and adds this role.
                    MySqlVariant::MySql => {
                        let mut v: Vec<NativeId> = roles
                            .closure
                            .active_roles
                            .iter()
                            .filter(|r| *r != &principal.id)
                            .cloned()
                            .collect();
                        v.push(role.clone());
                        v
                    }
                }),
                ..Default::default()
            };
            let with_role = self.role_closure(snapshot, principal, &session);
            let grantees: BTreeSet<NativeId> =
                with_role.closure.active_roles.iter().cloned().collect();
            let mut paths = with_role.paths.clone();
            for (k, v) in &roles.paths {
                paths.entry(k.clone()).or_insert_with(|| v.clone());
            }
            let eval =
                self.collect_paths(snapshot, request, action_up, &grantees, object_only, &paths);
            if let Some(gp) = eval.allows.first() {
                return Some((role.clone(), gp.chain.clone()));
            }
        }
        None
    }

    /// Account reference rendered for SQL with backtick-quoted parts (no string-literal
    /// escaping pitfalls such as backslashes under the default sql_mode).
    fn sql_account(&self, raw: &str) -> Result<String, ProbeError> {
        let (user, host) =
            parse_mysql_account(raw).ok_or_else(|| ProbeError::InvalidIdentifier {
                reason: format!("'{raw}' is not a valid MySQL account name"),
            })?;
        if user.contains('\0') || host.as_deref().is_some_and(|h| h.contains('\0')) {
            return Err(ProbeError::InvalidIdentifier {
                reason: "Identifier contains NUL byte".to_string(),
            });
        }
        if self.variant == MySqlVariant::MariaDb && host.is_none() && user == "PUBLIC" {
            // Every account's rights, which quotes would turn into a role of that name.
            return Ok(user);
        }
        Ok(sql_account_parts(
            &user,
            match (&host, self.variant) {
                (Some(h), _) => Some(h),
                (None, MySqlVariant::MariaDb) => None,
                (None, MySqlVariant::MySql) => Some("%"),
            },
        ))
    }

    /// Validates the privilege keyword against an allowlist and renders the GRANT target.
    fn privilege_target(
        &self,
        action: &NativeAction,
        resource: &NativeId,
        columns: &[String],
    ) -> Result<(String, String, Vec<SimText>), UnsupportedChange> {
        let unsupported = |reason: SimText| UnsupportedChange { reason };
        let priv_up = normalize_privilege(action.as_str());
        if !self.is_known_privilege(&priv_up) {
            return Err(unsupported(sim_text!(
                "services.security_simulator.mysql.unsupported.not_recognized_privilege",
                "'{action}' is not a recognized {adapter_name} privilege.",
                action = action,
                adapter_name = self.adapter_name()
            )));
        }
        let mut warnings: Vec<SimText> = Vec::new();
        let cols = if columns.is_empty() {
            String::new()
        } else {
            if !matches!(
                priv_up.as_str(),
                "SELECT" | "INSERT" | "UPDATE" | "REFERENCES"
            ) {
                return Err(unsupported(sim_text!(
                    "services.security_simulator.mysql.unsupported.cannot_granted_individual_columns",
                    "{privilege} cannot be granted on individual columns.",
                    privilege = priv_up
                )));
            }
            let cs = columns
                .iter()
                .map(|c| quote_backtick_ident(c))
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| unsupported(SimText::raw(e.to_string())))?;
            format!(" ({})", cs.join(", "))
        };
        let res = resource.as_str().trim();
        let routine = matches!(
            priv_up.as_str(),
            "EXECUTE" | "ALTER ROUTINE" | "GRANT OPTION"
        )
        .then(|| typed_routine(res))
        .flatten();
        let obj = if let Some((kind, name)) = routine {
            let name = sql_table(name).map_err(|e| unsupported(SimText::raw(e.to_string())))?;
            format!("{kind} {name}")
        } else if res == "*.*" {
            if !columns.is_empty() {
                return Err(unsupported(sim_text!(
                    "services.security_simulator.mysql.unsupported.column_privileges_need_table_target",
                    "Column privileges need a table target."
                )));
            }
            "*.*".to_string()
        } else if let Some(db) = schema_of(res).filter(|_| is_schema_level(res)) {
            if !columns.is_empty() {
                return Err(unsupported(sim_text!(
                    "services.security_simulator.mysql.unsupported.column_privileges_need_table_target",
                    "Column privileges need a table target."
                )));
            }
            format!(
                "{}.*",
                quote_backtick_ident(db).map_err(|e| unsupported(SimText::raw(e.to_string())))?
            )
        } else {
            let table = sql_table(res).map_err(|e| unsupported(SimText::raw(e.to_string())))?;
            if matches!(priv_up.as_str(), "EXECUTE" | "ALTER ROUTINE") {
                warnings.push(
                    sim_text!(
                        "services.security_simulator.mysql.warning.rendered_procedure_use_function_instead_routine",
                        "Rendered as PROCEDURE; use FUNCTION instead when the routine is a stored function."
                    ),
                );
                format!("PROCEDURE {table}")
            } else {
                table
            }
        };
        Ok((format!("{priv_up}{cols}"), obj, warnings))
    }

    fn is_known_privilege(&self, priv_up: &str) -> bool {
        const COMMON: &[&str] = &[
            "ALL",
            "ALL PRIVILEGES",
            "ALTER",
            "ALTER ROUTINE",
            "CREATE",
            "CREATE ROUTINE",
            "CREATE TABLESPACE",
            "CREATE TEMPORARY TABLES",
            "CREATE USER",
            "CREATE VIEW",
            "DELETE",
            "DROP",
            "EVENT",
            "EXECUTE",
            "FILE",
            "GRANT OPTION",
            "INDEX",
            "INSERT",
            "LOCK TABLES",
            "PROCESS",
            "REFERENCES",
            "RELOAD",
            "REPLICATION CLIENT",
            "REPLICATION SLAVE",
            "SELECT",
            "SHOW DATABASES",
            "SHOW VIEW",
            "SHUTDOWN",
            "SUPER",
            "TRIGGER",
            "UPDATE",
            "USAGE",
        ];
        const MYSQL_ONLY: &[&str] = &["CREATE ROLE", "DROP ROLE", "PROXY"];
        if COMMON.contains(&priv_up) {
            return true;
        }
        match self.variant {
            MySqlVariant::MySql => {
                // Dynamic privileges are single upper-case tokens such as BACKUP_ADMIN.
                MYSQL_ONLY.contains(&priv_up)
                    || (priv_up.contains('_')
                        && priv_up
                            .chars()
                            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
                        && priv_up.starts_with(|c: char| c.is_ascii_uppercase()))
            }
            MySqlVariant::MariaDb => MARIADB_ONLY.contains(&priv_up),
        }
    }
}

// ---------------------------------------------------------------------------
// Discovery
// ---------------------------------------------------------------------------

#[derive(Default)]
struct DiscoveryContext {
    activate_all_roles_on_login: bool,
    mandatory_roles: Vec<NativeId>,
    accounts: Vec<AccountRow>,
    accounts_readable: bool,
    current_user: Option<(String, String)>,
    role_ids: BTreeSet<NativeId>,
    default_roles: BTreeMap<NativeId, Vec<NativeId>>,
}

/// Privileges only MariaDB has.
const MARIADB_ONLY: &[&str] = &[
    "BINLOG ADMIN",
    "BINLOG MONITOR",
    "BINLOG REPLAY",
    "CONNECTION ADMIN",
    "DELETE HISTORY",
    "FEDERATED ADMIN",
    "READ_ONLY ADMIN",
    "REPLICA MONITOR",
    "REPLICATION MASTER ADMIN",
    "REPLICATION SLAVE ADMIN",
    "SET USER",
    "SHOW CREATE ROUTINE",
    "SLAVE MONITOR",
];

const NO_PASSWORD: &str = "no_password";

struct AccountRow {
    user: String,
    host: String,
    locked: bool,
    is_super: bool,
    /// CREATE ROLE makes a locked account whose password has expired. `None` when not read.
    password_expired: Option<bool>,
    no_password: bool,
    is_maria_role: bool,
    maria_default_role: Option<String>,
}

impl AccountRow {
    fn is_only_a_role(&self) -> bool {
        self.locked && self.password_expired != Some(false)
    }

    /// Exactly what CREATE ROLE leaves behind. Granted to nobody, a role is in no other table.
    fn looks_like_a_role(&self) -> bool {
        self.locked && self.password_expired == Some(true) && self.no_password
    }
}

struct Discovery<'a> {
    adapter: &'a MySqlFamilySecurityAdapter,
    executor: &'a dyn QueryExecutor,
    profile: &'a ConnectionProfile,
    cancel: &'a CancelToken,
    observed_at: String,
    snap: SecuritySnapshot,
    ctx: DiscoveryContext,
}

fn unread(source: &str, error: &str) -> CompletenessGap {
    CompletenessGap::Unread {
        source: source.to_string(),
        error: error.to_string(),
    }
}

fn partly_visible(source: &str, error: &str) -> CompletenessGap {
    CompletenessGap::PartlyVisible {
        source: source.to_string(),
        error: error.to_string(),
    }
}

impl Discovery<'_> {
    async fn query(&self, sql: &str) -> Result<CollectedResultSet, String> {
        run_discovery_query(self.executor, self.profile, sql, self.cancel).await
    }

    fn provenance(&self, source: &str, sql: &str) -> Option<CatalogProvenance> {
        Some(CatalogProvenance {
            source_object: source.to_string(),
            query_or_api: sql.to_string(),
            observed_at_utc: self.observed_at.clone(),
            raw_detail: None,
        })
    }

    /// Records a category's completeness; once a query degraded it, later successes keep it degraded.
    fn mark(&mut self, cat: EvidenceCategory, state: EvidenceCompleteness) {
        if self
            .snap
            .completeness
            .get(&cat)
            .is_none_or(EvidenceCompleteness::is_complete)
        {
            self.snap.completeness.insert(cat, state);
        }
    }

    fn degrade(&mut self, cat: EvidenceCategory, gap: CompletenessGap, reason: String) {
        self.snap.partial_errors.push(reason.clone());
        if self
            .snap
            .completeness
            .get(&cat)
            .is_none_or(EvidenceCompleteness::is_complete)
        {
            self.snap.gaps.insert(cat, gap);
        }
        self.mark(cat, EvidenceCompleteness::Partial { reason });
    }

    async fn session_context(&mut self) {
        let mysql_sql = "SELECT USER(), CURRENT_USER(), VERSION(), @@GLOBAL.partial_revokes, @@GLOBAL.activate_all_roles_on_login, @@GLOBAL.mandatory_roles";
        let basic_sql = "SELECT USER(), CURRENT_USER(), VERSION()";
        let mut result = if self.adapter.variant == MySqlVariant::MySql {
            self.query(mysql_sql).await
        } else {
            self.query(basic_sql).await
        };
        if result.is_err() && self.adapter.variant == MySqlVariant::MySql {
            // MySQL 5.7 (or a MariaDB server behind a MySQL profile) lacks the role variables.
            let error = result.err().unwrap_or_default();
            result = self.query(basic_sql).await;
            if let Ok(rs) = &result {
                // Version 8 has mandatory roles, which every account holds.
                let version = rs.rows.first().and_then(|row| cell_str(row, 2));
                if version.is_some_and(|v| {
                    !v.to_ascii_lowercase().contains("mariadb")
                        && EngineVersion::parse(v, None, false)
                            .major
                            .is_some_and(|m| m >= 8)
                }) {
                    self.degrade(
                        EvidenceCategory::RoleMemberships,
                        unread("@@GLOBAL.mandatory_roles", &error),
                        format!("Role settings unreadable ({error}); mandatory roles unknown."),
                    );
                }
                self.snap.partial_errors.push(
                    "Server has no partial_revokes / role-activation variables; treating them as OFF."
                        .to_string(),
                );
            }
        }
        match result {
            Ok(rs) => {
                if let Some(row) = rs.rows.first() {
                    let supplied = cell_str(row, 0).unwrap_or_default();
                    let auth = cell_str(row, 1).unwrap_or_default();
                    let ver = cell_str(row, 2).unwrap_or_default();
                    self.snap.collector_identity = format!("{auth} (supplied: {supplied})");
                    self.ctx.current_user = auth
                        .rsplit_once('@')
                        .map(|(u, h)| (u.to_string(), h.to_string()));
                    self.snap.engine_version = EngineVersion::parse(
                        ver,
                        None,
                        !matches!(
                            self.adapter.database_type,
                            DatabaseType::MySql | DatabaseType::MariaDb
                        ),
                    );
                    if row.len() >= 6 {
                        self.snap.config.mysql_partial_revokes = cell_bool_flag(row, 3);
                        self.ctx.activate_all_roles_on_login = cell_bool_flag(row, 4);
                        self.ctx.mandatory_roles = cell_str(row, 5)
                            .map(|s| parse_mandatory_roles(&s))
                            .unwrap_or_default();
                    }
                }
                self.mark(
                    EvidenceCategory::SessionContext,
                    EvidenceCompleteness::Complete,
                );
            }
            Err(e) => {
                self.snap
                    .partial_errors
                    .push(format!("Session context failed: {e}"));
                self.mark(
                    EvidenceCategory::SessionContext,
                    EvidenceCompleteness::Unavailable { reason: e },
                );
            }
        }
    }

    /// mysql.user rows plus the global static privileges and partial-revoke restrictions they carry.
    async fn accounts(&mut self) {
        let mysql = self.adapter.variant == MySqlVariant::MySql;
        let cols_sql = "SELECT COLUMN_NAME FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = 'mysql' AND TABLE_NAME = 'user'";
        let (available, columns_error): (BTreeSet<String>, Option<String>) =
            match self.query(cols_sql).await {
                Ok(rs) => (
                    rs.rows.iter().filter_map(|r| cell_str(r, 0)).collect(),
                    None,
                ),
                Err(e) => (BTreeSet::new(), Some(e)),
            };
        let priv_cols: Vec<String> = available
            .iter()
            .filter(|c| {
                c.ends_with("_priv") && c.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
            })
            .cloned()
            .collect();
        // Without its columns, mysql.user would read as accounts that hold no global privilege.
        if let Some(e) = columns_error {
            self.degrade(
                EvidenceCategory::ObjectPermissions,
                unread("information_schema.COLUMNS", &e),
                format!("Columns of mysql.user unreadable ({e}); global privileges unknown."),
            );
        } else if priv_cols.is_empty() {
            self.degrade(
                EvidenceCategory::ObjectPermissions,
                CompletenessGap::UnexpectedShape {
                    source: "mysql.user".to_string(),
                },
                "mysql.user shows no privilege columns; global privileges unknown.".to_string(),
            );
        }
        let extras: &[&str] = if mysql {
            &["account_locked", "User_attributes", "password_expired"]
        } else {
            &["is_role", "default_role"]
        };
        let mut select = vec!["User".to_string(), "Host".to_string()];
        for x in extras {
            if available.iter().any(|c| c.eq_ignore_ascii_case(x)) {
                select.push((*x).to_string());
            }
        }
        select.extend(priv_cols.iter().cloned());
        let mut select: Vec<String> = select.iter().map(|c| format!("`{c}`")).collect();
        // Whether there is a password, never the hash itself.
        if mysql && available.contains("authentication_string") {
            select.push(format!("`authentication_string` = '' AS `{NO_PASSWORD}`"));
        }
        let users_sql = format!("SELECT {} FROM mysql.user", select.join(", "));

        match self.query(&users_sql).await {
            Ok(rs) => {
                self.ctx.accounts_readable = true;
                let has_attrs = col_index(&rs.columns, "User_attributes").is_some();
                if mysql && self.snap.config.mysql_partial_revokes && !has_attrs {
                    self.degrade(
                        EvidenceCategory::ObjectPermissions,
                        CompletenessGap::PartialRevokesUnread,
                        "partial_revokes = ON but mysql.user.User_attributes is unavailable; restrictions are unknown."
                            .to_string(),
                    );
                }
                for row in &rs.rows {
                    let Some(user) = cell_str(row, 0) else {
                        continue;
                    };
                    let host = cell_str(row, 1).unwrap_or_default();
                    let yes = |name: &str| {
                        col_index(&rs.columns, name)
                            .and_then(|i| cell_str(row, i))
                            .is_some_and(|v| v.eq_ignore_ascii_case("Y"))
                    };
                    let is_maria_role = !mysql && (yes("is_role") || host.is_empty());
                    let grantee = self.adapter.grantee_id(&user, &host);
                    let delegable = yes("Grant_priv");
                    // Normally shown as "can pass on" beside each right; alone it still lets the
                    // account pass on what it holds elsewhere, so it is a right of its own.
                    let only_grant = delegable && priv_cols.iter().filter(|c| yes(c)).count() == 1;
                    for col in &priv_cols {
                        if !yes(col) || (col.eq_ignore_ascii_case("Grant_priv") && !only_grant) {
                            continue;
                        }
                        self.snap.grants.push(Grant {
                            subject: grantee.clone(),
                            resource: NativeId::new("*.*"),
                            action: NativeAction::new(priv_column_to_name(col)),
                            columns: Vec::new(),
                            effect: Effect::Allow,
                            grantor: None,
                            delegable,
                            is_default_acl: false,
                            is_future_grant: false,
                            host_scope: None,
                            condition: None,
                            provenance: self.provenance("mysql.user", &users_sql),
                        });
                    }
                    if let Some(i) = col_index(&rs.columns, "User_attributes")
                        && let Some(json) = cell_str(row, i)
                    {
                        for (db, privilege) in parse_restrictions(&json) {
                            self.snap.grants.push(Grant {
                                subject: grantee.clone(),
                                resource: NativeId::new(format!("{db}.*")),
                                action: NativeAction::new(privilege),
                                columns: Vec::new(),
                                effect: Effect::Revoke,
                                grantor: None,
                                delegable: false,
                                is_default_acl: false,
                                is_future_grant: false,
                                host_scope: None,
                                condition: Some("partial revoke".to_string()),
                                provenance: self
                                    .provenance("mysql.user.User_attributes", &users_sql),
                            });
                        }
                    }
                    self.ctx.accounts.push(AccountRow {
                        locked: yes("account_locked"),
                        is_super: yes("Super_priv"),
                        password_expired: col_index(&rs.columns, "password_expired")
                            .map(|_| yes("password_expired")),
                        no_password: col_index(&rs.columns, NO_PASSWORD)
                            .is_some_and(|i| cell_bool_flag(row, i)),
                        is_maria_role,
                        maria_default_role: col_index(&rs.columns, "default_role")
                            .and_then(|i| cell_str(row, i))
                            .filter(|s| !s.is_empty()),
                        user,
                        host,
                    });
                }
                self.mark(EvidenceCategory::Principals, EvidenceCompleteness::Complete);
            }
            Err(e) => {
                self.degrade(
                    EvidenceCategory::Principals,
                    unread("mysql.user", &e),
                    format!(
                        "mysql.user inaccessible ({e}); only the current session account is known."
                    ),
                );
                self.degrade(
                    EvidenceCategory::ObjectPermissions,
                    unread("mysql.user", &e),
                    format!(
                        "Global privileges and partial revokes unreadable from mysql.user ({e})."
                    ),
                );
                if let Some((u, h)) = self.ctx.current_user.clone() {
                    self.ctx.accounts.push(AccountRow {
                        user: u,
                        host: h,
                        locked: false,
                        is_super: false,
                        password_expired: None,
                        no_password: false,
                        is_maria_role: false,
                        maria_default_role: None,
                    });
                }
                self.fallback_information_schema("USER_PRIVILEGES").await;
            }
        }

        if !mysql && self.ctx.accounts_readable {
            // MariaDB keeps the lock flag in mysql.global_priv JSON.
            let lock_sql = "SELECT User, Host FROM mysql.global_priv WHERE JSON_VALUE(Priv, '$.account_locked') = 'true'";
            match self.query(lock_sql).await {
                Ok(rs) => {
                    for row in &rs.rows {
                        let (Some(u), Some(h)) = (cell_str(row, 0), cell_str(row, 1)) else {
                            continue;
                        };
                        for a in self
                            .ctx
                            .accounts
                            .iter_mut()
                            .filter(|a| a.user == u && a.host == h)
                        {
                            a.locked = true;
                        }
                    }
                }
                Err(e) => self.degrade(
                    EvidenceCategory::Principals,
                    unread(MARIADB_LOCKS, &e),
                    format!("mysql.global_priv lock flags unreadable ({e})."),
                ),
            }
        }
    }

    /// MariaDB 10.5 split SUPER into rights that mysql.user has no column for.
    async fn mariadb_admin_privileges(&mut self) {
        if self.adapter.variant != MySqlVariant::MariaDb || !self.ctx.accounts_readable {
            return;
        }
        let sql =
            "SELECT GRANTEE, PRIVILEGE_TYPE, IS_GRANTABLE FROM information_schema.USER_PRIVILEGES";
        let rs = match self.query(sql).await {
            Ok(rs) => rs,
            Err(e) => {
                self.degrade(
                    EvidenceCategory::ObjectPermissions,
                    unread("information_schema.USER_PRIVILEGES", &e),
                    format!("information_schema.USER_PRIVILEGES unreadable ({e}); newer global privileges unknown."),
                );
                return;
            }
        };
        // Everything mysql.user has a column for, under either of its names.
        let has_column = |p: &str| {
            matches!(
                p,
                "USAGE" | "BINLOG MONITOR" | "DELETE HISTORY" | "DELETE VERSIONING ROWS"
            ) || !MARIADB_ONLY.contains(&p) && self.adapter.is_known_privilege(p)
        };
        for row in &rs.rows {
            let (Some(grantee), Some(p)) = (cell_str(row, 0), cell_str(row, 1)) else {
                continue;
            };
            let p = p.to_ascii_uppercase();
            let Some((u, h)) = split_grantee(&grantee) else {
                continue;
            };
            if has_column(&p) {
                continue;
            }
            let grant = Grant {
                subject: self.adapter.grantee_id(u, h),
                resource: NativeId::new("*.*"),
                action: NativeAction::new(p),
                columns: Vec::new(),
                effect: Effect::Allow,
                grantor: None,
                delegable: cell_str(row, 2).is_some_and(|v| v.eq_ignore_ascii_case("YES")),
                is_default_acl: false,
                is_future_grant: false,
                host_scope: None,
                condition: None,
                provenance: self.provenance("information_schema.USER_PRIVILEGES", sql),
            };
            self.snap.grants.push(grant);
        }
    }

    async fn dynamic_global_privileges(&mut self) {
        if self.adapter.variant != MySqlVariant::MySql || !self.ctx.accounts_readable {
            return;
        }
        let sql = "SELECT USER, HOST, PRIV, WITH_GRANT_OPTION FROM mysql.global_grants";
        match self.query(sql).await {
            Ok(rs) => {
                for row in &rs.rows {
                    let (Some(u), Some(h), Some(p)) =
                        (cell_str(row, 0), cell_str(row, 1), cell_str(row, 2))
                    else {
                        continue;
                    };
                    self.snap.grants.push(Grant {
                        subject: self.adapter.grantee_id(&u, &h),
                        resource: NativeId::new("*.*"),
                        action: NativeAction::new(p.to_ascii_uppercase()),
                        columns: Vec::new(),
                        effect: Effect::Allow,
                        grantor: None,
                        delegable: cell_str(row, 3).is_some_and(|v| v.eq_ignore_ascii_case("Y")),
                        is_default_acl: false,
                        is_future_grant: false,
                        host_scope: None,
                        condition: None,
                        provenance: self.provenance("mysql.global_grants", sql),
                    });
                }
            }
            Err(e) => {
                // Pre-8.0 servers have no dynamic privileges; anything else is a visibility gap.
                if self.snap.engine_version.major.is_some_and(|m| m >= 8) {
                    self.degrade(
                        EvidenceCategory::ObjectPermissions,
                        unread("mysql.global_grants", &e),
                        format!(
                            "mysql.global_grants unreadable ({e}); dynamic privileges unknown."
                        ),
                    );
                }
            }
        }
    }

    async fn role_edges(&mut self) {
        let mut edges: Vec<(NativeId, NativeId, bool)> = Vec::new();
        match self.adapter.variant {
            MySqlVariant::MySql => {
                if self.snap.engine_version.major.is_some_and(|m| m < 8) {
                    self.mark(
                        EvidenceCategory::RoleMemberships,
                        EvidenceCompleteness::Complete,
                    );
                    return;
                }
                let sql = "SELECT FROM_USER, FROM_HOST, TO_USER, TO_HOST, WITH_ADMIN_OPTION FROM mysql.role_edges";
                match self.query(sql).await {
                    Ok(rs) => {
                        for row in &rs.rows {
                            let (Some(fu), Some(fh), Some(tu), Some(th)) = (
                                cell_str(row, 0),
                                cell_str(row, 1),
                                cell_str(row, 2),
                                cell_str(row, 3),
                            ) else {
                                continue;
                            };
                            let admin =
                                cell_str(row, 4).is_some_and(|v| v.eq_ignore_ascii_case("Y"));
                            edges.push((
                                NativeId::new(mysql_account_id(&tu, &th)),
                                NativeId::new(mysql_account_id(&fu, &fh)),
                                admin,
                            ));
                        }
                        self.mark(
                            EvidenceCategory::RoleMemberships,
                            EvidenceCompleteness::Complete,
                        );
                    }
                    Err(e) => self.degrade(
                        EvidenceCategory::RoleMemberships,
                        unread("mysql.role_edges", &e),
                        format!("mysql.role_edges unreadable ({e}); role grants unknown."),
                    ),
                }
                let dsql = "SELECT USER, HOST, DEFAULT_ROLE_USER, DEFAULT_ROLE_HOST FROM mysql.default_roles";
                match self.query(dsql).await {
                    Ok(rs) => {
                        for row in &rs.rows {
                            if let (Some(u), Some(h), Some(ru), Some(rh)) = (
                                cell_str(row, 0),
                                cell_str(row, 1),
                                cell_str(row, 2),
                                cell_str(row, 3),
                            ) {
                                self.ctx
                                    .default_roles
                                    .entry(NativeId::new(mysql_account_id(&u, &h)))
                                    .or_default()
                                    .push(NativeId::new(mysql_account_id(&ru, &rh)));
                            }
                        }
                    }
                    Err(e) => self.degrade(
                        EvidenceCategory::RoleMemberships,
                        unread("mysql.default_roles", &e),
                        format!(
                            "mysql.default_roles unreadable ({e}); default-role activation unknown."
                        ),
                    ),
                }
            }
            MySqlVariant::MariaDb => {
                let sql = "SELECT User, Host, Role, Admin_option FROM mysql.roles_mapping";
                match self.query(sql).await {
                    Ok(rs) => {
                        for row in &rs.rows {
                            let (Some(u), Some(h), Some(r)) =
                                (cell_str(row, 0), cell_str(row, 1), cell_str(row, 2))
                            else {
                                continue;
                            };
                            let admin =
                                cell_str(row, 3).is_some_and(|v| v.eq_ignore_ascii_case("Y"));
                            edges.push((
                                self.adapter.grantee_id(&u, &h),
                                mariadb_role_id(&r),
                                admin,
                            ));
                        }
                        self.mark(
                            EvidenceCategory::RoleMemberships,
                            EvidenceCompleteness::Complete,
                        );
                    }
                    Err(e) => self.degrade(
                        EvidenceCategory::RoleMemberships,
                        unread("mysql.roles_mapping", &e),
                        format!("mysql.roles_mapping unreadable ({e}); role grants unknown."),
                    ),
                }
                for a in &self.ctx.accounts {
                    if let Some(def) = &a.maria_default_role {
                        self.ctx
                            .default_roles
                            .entry(self.adapter.grantee_id(&a.user, &a.host))
                            .or_default()
                            .push(mariadb_role_id(def));
                    }
                }
            }
        }

        for (_, role, _) in &edges {
            self.ctx.role_ids.insert(role.clone());
        }
        for roles in self.ctx.default_roles.values() {
            self.ctx.role_ids.extend(roles.iter().cloned());
        }
        self.ctx
            .role_ids
            .extend(self.ctx.mandatory_roles.iter().cloned());
        for a in &self.ctx.accounts {
            if a.is_maria_role {
                self.ctx
                    .role_ids
                    .insert(self.adapter.grantee_id(&a.user, &a.host));
            }
        }

        let activate_all = self.ctx.activate_all_roles_on_login;
        let mut seen = BTreeSet::new();
        for (member, role, admin) in edges {
            let member_is_role = self.ctx.role_ids.contains(&member);
            let is_default = self
                .ctx
                .default_roles
                .get(&member)
                .is_some_and(|d| d.contains(&role));
            seen.insert((member.clone(), role.clone()));
            self.snap.memberships.push(Membership {
                grantor: None,
                member,
                role,
                options: MembershipOptions {
                    inherit: true,
                    can_set_role: true,
                    admin_option: admin,
                    // Roles granted to roles are always inherited; account-level grants need activation.
                    default_active: member_is_role || is_default || activate_all,
                },
                provenance: None,
            });
        }

        // mandatory_roles are implicitly granted to every account (MySQL 8.0.2+).
        if !self.ctx.mandatory_roles.is_empty() {
            let logins: Vec<NativeId> = self
                .ctx
                .accounts
                .iter()
                .map(|a| (a, self.adapter.grantee_id(&a.user, &a.host)))
                .filter(|(a, id)| {
                    !a.looks_like_a_role()
                        && (!self.ctx.role_ids.contains(id) || !a.is_only_a_role())
                })
                .map(|(_, id)| id)
                .collect();
            for member in logins {
                for role in self.ctx.mandatory_roles.clone() {
                    if member == role || seen.contains(&(member.clone(), role.clone())) {
                        continue;
                    }
                    let is_default = self
                        .ctx
                        .default_roles
                        .get(&member)
                        .is_some_and(|d| d.contains(&role));
                    self.snap.memberships.push(Membership {
                        grantor: None,
                        member: member.clone(),
                        role,
                        options: MembershipOptions {
                            inherit: true,
                            can_set_role: true,
                            admin_option: false,
                            default_active: is_default || activate_all,
                        },
                        provenance: Some(CatalogProvenance {
                            source_object: "@@GLOBAL.mandatory_roles".to_string(),
                            query_or_api: "SELECT @@GLOBAL.mandatory_roles".to_string(),
                            observed_at_utc: self.observed_at.clone(),
                            raw_detail: Some("Mandatory role granted to every account".to_string()),
                        }),
                    });
                }
            }
        }
    }

    fn finish_principals(&mut self) {
        let scope = self.snap.scope.clone();
        for a in std::mem::take(&mut self.ctx.accounts) {
            let id = self.adapter.grantee_id(&a.user, &a.host);
            // MySQL lets any account be granted to another. One that can still sign in, or was
            // locked by hand, is a person's account as well as a role.
            let is_role = a.is_maria_role
                || a.looks_like_a_role()
                || (self.ctx.role_ids.contains(&id)
                    && (self.adapter.variant == MySqlVariant::MariaDb || a.is_only_a_role()));
            let maria_role_id = self.adapter.variant == MySqlVariant::MariaDb && a.host.is_empty();
            let display = if a.user.is_empty() {
                format!("{} (anonymous)", id.0)
            } else {
                id.0.clone()
            };
            self.snap.principals.push(Principal {
                id: id.clone(),
                display_name: display,
                kind: if is_role {
                    PrincipalKind::Role
                } else {
                    PrincipalKind::Login
                },
                scope: scope.clone(),
                attributes: PrincipalAttributes {
                    is_disabled: a.locked,
                    is_superuser: a.is_super,
                    can_login: !maria_role_id && !a.locked,
                    inherit_privileges: true,
                    host_pattern: if maria_role_id {
                        None
                    } else {
                        Some(a.host.clone())
                    },
                    default_roles: self.ctx.default_roles.get(&id).cloned().unwrap_or_default(),
                    default_role_all: self.adapter.variant == MySqlVariant::MySql
                        && self.ctx.activate_all_roles_on_login,
                    ..Default::default()
                },
                provenance: None,
            });
        }
    }

    async fn schema_privileges(&mut self) {
        let sql = "SELECT * FROM mysql.db";
        match self.query(sql).await {
            Ok(rs) => {
                let (Some(hi), Some(di), Some(ui)) = (
                    col_index(&rs.columns, "Host"),
                    col_index(&rs.columns, "Db"),
                    col_index(&rs.columns, "User"),
                ) else {
                    self.degrade(
                        EvidenceCategory::ObjectPermissions,
                        CompletenessGap::UnexpectedShape {
                            source: "mysql.db".to_string(),
                        },
                        "mysql.db has an unexpected shape; database-level grants unknown."
                            .to_string(),
                    );
                    return;
                };
                for row in &rs.rows {
                    let (Some(db), Some(user)) = (cell_str(row, di), cell_str(row, ui)) else {
                        continue;
                    };
                    let host = cell_str(row, hi).unwrap_or_default();
                    let yes =
                        |i: usize| cell_str(row, i).is_some_and(|v| v.eq_ignore_ascii_case("Y"));
                    let delegable = col_index(&rs.columns, "Grant_priv").is_some_and(yes);
                    let held = |(i, c): (usize, &ResultColumn)| c.name.ends_with("_priv") && yes(i);
                    let only_grant = delegable
                        && rs.columns.iter().enumerate().filter(|x| held(*x)).count() == 1;
                    for (i, c) in rs.columns.iter().enumerate() {
                        if !held((i, c))
                            || (c.name.eq_ignore_ascii_case("Grant_priv") && !only_grant)
                        {
                            continue;
                        }
                        self.snap.grants.push(Grant {
                            subject: self.adapter.grantee_id(&user, &host),
                            resource: NativeId::new(format!("{db}.*")),
                            action: NativeAction::new(priv_column_to_name(&c.name)),
                            columns: Vec::new(),
                            effect: Effect::Allow,
                            grantor: None,
                            delegable,
                            is_default_acl: false,
                            is_future_grant: false,
                            host_scope: None,
                            condition: None,
                            provenance: self.provenance("mysql.db", sql),
                        });
                    }
                }
                self.mark(
                    EvidenceCategory::ObjectPermissions,
                    EvidenceCompleteness::Complete,
                );
            }
            Err(e) => {
                self.degrade(
                    EvidenceCategory::ObjectPermissions,
                    partly_visible("mysql.db", &e),
                    format!(
                        "mysql.db unreadable ({e}); database-level grants only partly visible."
                    ),
                );
                self.fallback_information_schema("SCHEMA_PRIVILEGES").await;
            }
        }
    }

    async fn table_privileges(&mut self) {
        let sql = "SELECT Host, Db, User, Table_name, Grantor, Table_priv FROM mysql.tables_priv";
        match self.query(sql).await {
            Ok(rs) => {
                for row in &rs.rows {
                    let (Some(db), Some(user), Some(table)) =
                        (cell_str(row, 1), cell_str(row, 2), cell_str(row, 3))
                    else {
                        continue;
                    };
                    let host = cell_str(row, 0).unwrap_or_default();
                    let privs = split_set(cell_str(row, 5).as_deref().unwrap_or_default());
                    let delegable = privs.iter().any(|p| p == "GRANT");
                    for p in split_grants(privs) {
                        self.snap.grants.push(Grant {
                            subject: self.adapter.grantee_id(&user, &host),
                            resource: NativeId::new(format!("{db}.{table}")),
                            action: NativeAction::new(p),
                            columns: Vec::new(),
                            effect: Effect::Allow,
                            grantor: cell_str(row, 4).map(NativeId::new),
                            delegable,
                            is_default_acl: false,
                            is_future_grant: false,
                            host_scope: None,
                            condition: None,
                            provenance: self.provenance("mysql.tables_priv", sql),
                        });
                    }
                }
                self.mark(
                    EvidenceCategory::ObjectPermissions,
                    EvidenceCompleteness::Complete,
                );
            }
            Err(e) => {
                self.degrade(
                    EvidenceCategory::ObjectPermissions,
                    partly_visible("mysql.tables_priv", &e),
                    format!(
                        "mysql.tables_priv unreadable ({e}); table grants only partly visible."
                    ),
                );
                self.fallback_information_schema("TABLE_PRIVILEGES").await;
            }
        }
    }

    async fn column_privileges(&mut self) {
        let sql =
            "SELECT Host, Db, User, Table_name, Column_name, Column_priv FROM mysql.columns_priv";
        match self.query(sql).await {
            Ok(rs) => {
                let mut grouped: BTreeMap<(NativeId, String, String), Vec<String>> =
                    BTreeMap::new();
                for row in &rs.rows {
                    let (Some(db), Some(user), Some(table), Some(col)) = (
                        cell_str(row, 1),
                        cell_str(row, 2),
                        cell_str(row, 3),
                        cell_str(row, 4),
                    ) else {
                        continue;
                    };
                    let host = cell_str(row, 0).unwrap_or_default();
                    for p in split_set(cell_str(row, 5).as_deref().unwrap_or_default()) {
                        grouped
                            .entry((
                                self.adapter.grantee_id(&user, &host),
                                format!("{db}.{table}"),
                                p,
                            ))
                            .or_default()
                            .push(col.clone());
                    }
                }
                for ((subject, resource, action), columns) in grouped {
                    self.push_column_grant(
                        subject,
                        resource,
                        action,
                        columns,
                        "mysql.columns_priv",
                        sql,
                    );
                }
                self.mark(
                    EvidenceCategory::ColumnPermissions,
                    EvidenceCompleteness::Complete,
                );
            }
            Err(e) => {
                self.degrade(
                    EvidenceCategory::ColumnPermissions,
                    partly_visible("mysql.columns_priv", &e),
                    format!(
                        "mysql.columns_priv unreadable ({e}); column grants only partly visible."
                    ),
                );
                self.fallback_information_schema("COLUMN_PRIVILEGES").await;
            }
        }
    }

    fn push_column_grant(
        &mut self,
        subject: NativeId,
        resource: String,
        action: String,
        columns: Vec<String>,
        source: &str,
        sql: &str,
    ) {
        self.snap.grants.push(Grant {
            subject,
            resource: NativeId::new(resource),
            action: NativeAction::new(action),
            columns,
            effect: Effect::Allow,
            grantor: None,
            delegable: false,
            is_default_acl: false,
            is_future_grant: false,
            host_scope: None,
            condition: None,
            provenance: self.provenance(source, sql),
        });
    }

    async fn routine_privileges(&mut self) {
        let sql = "SELECT Host, Db, User, Routine_name, Routine_type, Grantor, Proc_priv FROM mysql.procs_priv";
        match self.query(sql).await {
            Ok(rs) => {
                for row in &rs.rows {
                    let (Some(db), Some(user), Some(name)) =
                        (cell_str(row, 1), cell_str(row, 2), cell_str(row, 3))
                    else {
                        continue;
                    };
                    let host = cell_str(row, 0).unwrap_or_default();
                    let privs = split_set(cell_str(row, 6).as_deref().unwrap_or_default());
                    let delegable = privs.iter().any(|p| p == "GRANT");
                    for p in split_grants(privs) {
                        self.snap.grants.push(Grant {
                            subject: self.adapter.grantee_id(&user, &host),
                            resource: NativeId::new(format!("{db}.{name}")),
                            action: NativeAction::new(p),
                            columns: Vec::new(),
                            effect: Effect::Allow,
                            grantor: cell_str(row, 5).map(NativeId::new),
                            delegable,
                            is_default_acl: false,
                            is_future_grant: false,
                            host_scope: None,
                            condition: cell_str(row, 4),
                            provenance: self.provenance("mysql.procs_priv", sql),
                        });
                    }
                }
                self.mark(
                    EvidenceCategory::ObjectPermissions,
                    EvidenceCompleteness::Complete,
                );
            }
            Err(e) => self.degrade(
                EvidenceCategory::ObjectPermissions,
                unread("mysql.procs_priv", &e),
                format!("mysql.procs_priv unreadable ({e}); routine EXECUTE grants unknown."),
            ),
        }
    }

    /// information_schema privilege views only list the collector's own grants unless it can
    /// read the matching mysql.* table, so anything collected here stays Partial.
    async fn fallback_information_schema(&mut self, view: &str) {
        let sql = match view {
            "USER_PRIVILEGES" => {
                "SELECT GRANTEE, '*.*', PRIVILEGE_TYPE, IS_GRANTABLE, NULL FROM information_schema.USER_PRIVILEGES".to_string()
            }
            "SCHEMA_PRIVILEGES" => {
                "SELECT GRANTEE, CONCAT(TABLE_SCHEMA, '.*'), PRIVILEGE_TYPE, IS_GRANTABLE, NULL FROM information_schema.SCHEMA_PRIVILEGES".to_string()
            }
            "TABLE_PRIVILEGES" => {
                "SELECT GRANTEE, CONCAT(TABLE_SCHEMA, '.', TABLE_NAME), PRIVILEGE_TYPE, IS_GRANTABLE, NULL FROM information_schema.TABLE_PRIVILEGES".to_string()
            }
            _ => {
                "SELECT GRANTEE, CONCAT(TABLE_SCHEMA, '.', TABLE_NAME), PRIVILEGE_TYPE, IS_GRANTABLE, COLUMN_NAME FROM information_schema.COLUMN_PRIVILEGES".to_string()
            }
        };
        let Ok(rs) = self.query(&sql).await else {
            return;
        };
        let source = format!("information_schema.{view}");
        let mut grouped: BTreeMap<(NativeId, String, String), Vec<String>> = BTreeMap::new();
        for row in &rs.rows {
            let (Some(grantee), Some(res), Some(p)) =
                (cell_str(row, 0), cell_str(row, 1), cell_str(row, 2))
            else {
                continue;
            };
            let Some((u, h)) = split_grantee(&grantee) else {
                continue;
            };
            let subject = self.adapter.grantee_id(u, h);
            if let Some(col) = cell_str(row, 4) {
                grouped
                    .entry((subject, res, p.to_ascii_uppercase()))
                    .or_default()
                    .push(col);
                continue;
            }
            self.snap.grants.push(Grant {
                subject,
                resource: NativeId::new(res),
                action: NativeAction::new(p.to_ascii_uppercase()),
                columns: Vec::new(),
                effect: Effect::Allow,
                grantor: None,
                delegable: cell_str(row, 3).is_some_and(|v| v.eq_ignore_ascii_case("YES")),
                is_default_acl: false,
                is_future_grant: false,
                host_scope: None,
                condition: None,
                provenance: self.provenance(&source, &sql),
            });
        }
        for ((subject, resource, action), columns) in grouped {
            self.push_column_grant(subject, resource, action, columns, &source, &sql);
        }
    }

    async fn resources(&mut self, scope: &DiscoveryScope) {
        let tbl_sql = format!(
            "SELECT TABLE_SCHEMA, TABLE_NAME, TABLE_TYPE FROM information_schema.TABLES WHERE TABLE_SCHEMA NOT IN ('mysql','information_schema','performance_schema','sys') LIMIT {}",
            scope.max_objects.max(1)
        );
        let mut schemas = BTreeSet::new();
        let scope_id = self.snap.scope.clone();
        let mut push_schema = |snap: &mut SecuritySnapshot, sc: &str| {
            let sc_id = NativeId::new(format!("{sc}.*"));
            if schemas.insert(sc.to_string()) {
                snap.resources.push(Resource {
                    id: sc_id.clone(),
                    display_name: sc.to_string(),
                    kind: ResourceKind::Schema,
                    scope: scope_id.clone(),
                    parent: Some(NativeId::new("*.*")),
                    attributes: ResourceAttributes::default(),
                    provenance: None,
                });
            }
            sc_id
        };
        self.snap.resources.push(Resource {
            id: NativeId::new("*.*"),
            display_name: "*.* (Global)".to_string(),
            kind: ResourceKind::Server,
            scope: self.snap.scope.clone(),
            parent: None,
            attributes: ResourceAttributes::default(),
            provenance: None,
        });
        match self.query(&tbl_sql).await {
            Ok(rs) => {
                for row in &rs.rows {
                    let (Some(sc), Some(tb), Some(tt)) =
                        (cell_str(row, 0), cell_str(row, 1), cell_str(row, 2))
                    else {
                        continue;
                    };
                    let parent = push_schema(&mut self.snap, &sc);
                    self.snap.resources.push(Resource {
                        id: NativeId::new(format!("{sc}.{tb}")),
                        display_name: format!("{sc}.{tb}"),
                        kind: if tt.contains("VIEW") {
                            ResourceKind::View
                        } else {
                            ResourceKind::Table
                        },
                        scope: self.snap.scope.clone(),
                        parent: Some(parent),
                        attributes: ResourceAttributes::default(),
                        provenance: None,
                    });
                }
                self.mark(EvidenceCategory::Ownership, EvidenceCompleteness::Complete);
            }
            Err(e) => self.degrade(
                EvidenceCategory::Ownership,
                unread("information_schema.TABLES", &e),
                format!("information_schema.TABLES unreadable ({e})."),
            ),
        }

        let mut routines_ok = true;
        let view_sql = "SELECT TABLE_SCHEMA, TABLE_NAME, SECURITY_TYPE, DEFINER, CHECK_OPTION FROM information_schema.VIEWS WHERE TABLE_SCHEMA NOT IN ('mysql','information_schema','performance_schema','sys')";
        match self.query(view_sql).await {
            Ok(rs) => {
                for row in &rs.rows {
                    let (Some(sc), Some(name)) = (cell_str(row, 0), cell_str(row, 1)) else {
                        continue;
                    };
                    let id = NativeId::new(format!("{sc}.{name}"));
                    let mode = security_mode(cell_str(row, 2), cell_str(row, 3));
                    let check = cell_str(row, 4).is_some_and(|c| !c.eq_ignore_ascii_case("NONE"));
                    if let Some(r) = self.snap.resources.iter_mut().find(|r| r.id == id) {
                        r.attributes.security_mode = mode;
                        r.attributes.check_option = check;
                    }
                }
            }
            Err(e) => {
                routines_ok = false;
                self.snap
                    .partial_errors
                    .push(format!("information_schema.VIEWS unreadable ({e})."));
            }
        }

        let routine_sql = "SELECT ROUTINE_SCHEMA, ROUTINE_NAME, ROUTINE_TYPE, SECURITY_TYPE, DEFINER FROM information_schema.ROUTINES WHERE ROUTINE_SCHEMA NOT IN ('mysql','information_schema','performance_schema','sys')";
        match self.query(routine_sql).await {
            Ok(rs) => {
                for row in &rs.rows {
                    let (Some(sc), Some(name)) = (cell_str(row, 0), cell_str(row, 1)) else {
                        continue;
                    };
                    let parent = push_schema(&mut self.snap, &sc);
                    let kind =
                        if cell_str(row, 2).is_some_and(|t| t.eq_ignore_ascii_case("FUNCTION")) {
                            ResourceKind::Function
                        } else {
                            ResourceKind::Procedure
                        };
                    let id = NativeId::new(format!("{sc}.{name}"));
                    if self.snap.resource(&id).is_some() {
                        continue;
                    }
                    self.snap.resources.push(Resource {
                        id: id.clone(),
                        display_name: id.0.clone(),
                        kind,
                        scope: self.snap.scope.clone(),
                        parent: Some(parent),
                        attributes: ResourceAttributes {
                            security_mode: security_mode(cell_str(row, 3), cell_str(row, 4)),
                            ..Default::default()
                        },
                        provenance: None,
                    });
                }
            }
            Err(e) => {
                routines_ok = false;
                self.snap
                    .partial_errors
                    .push(format!("information_schema.ROUTINES unreadable ({e})."));
            }
        }
        self.mark(
            EvidenceCategory::RoutinesAndViews,
            if routines_ok {
                EvidenceCompleteness::Complete
            } else {
                EvidenceCompleteness::Partial {
                    reason: "View or routine metadata unreadable.".to_string(),
                }
            },
        );
    }
}

fn security_mode(
    security_type: Option<String>,
    definer: Option<String>,
) -> Option<ExecutionSecurityMode> {
    match security_type?.to_ascii_uppercase().as_str() {
        "DEFINER" => {
            let def = definer?;
            let (u, h) = def.rsplit_once('@')?;
            Some(ExecutionSecurityMode::Definer {
                run_as: NativeId::new(mysql_account_id(u, h)),
                roles_disabled: false,
            })
        }
        "INVOKER" => Some(ExecutionSecurityMode::Invoker),
        _ => None,
    }
}

fn col_index(columns: &[ResultColumn], name: &str) -> Option<usize> {
    columns
        .iter()
        .position(|c| c.name.eq_ignore_ascii_case(name))
}

/// Maps a mysql.user / mysql.db `*_priv` column to the privilege name used in GRANT.
fn priv_column_to_name(col: &str) -> String {
    let base = col.strip_suffix("_priv").unwrap_or(col);
    match base.to_ascii_lowercase().as_str() {
        "show_db" => "SHOW DATABASES".to_string(),
        "create_tmp_table" => "CREATE TEMPORARY TABLES".to_string(),
        "lock_tables" => "LOCK TABLES".to_string(),
        "repl_slave" => "REPLICATION SLAVE".to_string(),
        "repl_client" => "REPLICATION CLIENT".to_string(),
        "grant" => "GRANT OPTION".to_string(),
        other => other.replace('_', " ").to_ascii_uppercase(),
    }
}

/// Splits a grant-table SET value ("Select,Insert,Show view") into privilege names.
/// The rights of a `Table_priv` or `Proc_priv` set. The right to pass them on is carried by each
/// of them, and stands for itself when it is the only one.
fn split_grants(privs: Vec<String>) -> Vec<String> {
    if privs == ["GRANT"] {
        return vec!["GRANT OPTION".to_string()];
    }
    privs.into_iter().filter(|p| p != "GRANT").collect()
}

fn split_set(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| match s.to_ascii_lowercase().as_str() {
            "delete versioning rows" => "DELETE HISTORY".to_string(),
            _ => s.to_ascii_uppercase(),
        })
        .collect()
}

/// `{"Restrictions": [{"Database": "db1", "Privileges": ["SELECT"]}]}` → [("db1", "SELECT")].
fn parse_restrictions(json: &str) -> Vec<(String, String)> {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(json) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for r in value
        .get("Restrictions")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
    {
        let Some(db) = r.get("Database").and_then(|d| d.as_str()) else {
            continue;
        };
        for p in r
            .get("Privileges")
            .and_then(|p| p.as_array())
            .into_iter()
            .flatten()
            .filter_map(|p| p.as_str())
        {
            out.push((db.to_string(), p.to_ascii_uppercase()));
        }
    }
    out
}

/// `@@mandatory_roles` is a comma list of `role`, `role@host`, `'role'@'host'` or backtick forms.
fn parse_mandatory_roles(raw: &str) -> Vec<NativeId> {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .filter_map(parse_mysql_account)
        .map(|(u, h)| NativeId::new(mysql_account_id(&u, h.as_deref().unwrap_or("%"))))
        .collect()
}

fn normalize_privilege(action: &str) -> String {
    action
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_uppercase()
}

fn privilege_matches(granted: &str, requested_up: &str) -> bool {
    let g = normalize_privilege(granted);
    g == requested_up || g == "ALL" || g == "ALL PRIVILEGES"
}

fn is_schema_level(resource: &str) -> bool {
    resource.starts_with("schema:") || (resource.ends_with(".*") && resource != "*.*")
}

/// Database part of a resource id ("db.t", "db.*", "schema:db").
fn schema_of(resource: &str) -> Option<&str> {
    if let Some(db) = resource.strip_prefix("schema:") {
        return Some(db);
    }
    let (db, _) = resource.split_once('.')?;
    (db != "*").then_some(db)
}

fn grant_covers(granted: &str, candidate: &str, wildcard_dbs: bool) -> bool {
    if granted.eq_ignore_ascii_case(candidate) {
        return true;
    }
    if wildcard_dbs
        && is_schema_level(granted)
        && is_schema_level(candidate)
        && let (Some(g), Some(c)) = (schema_of(granted), schema_of(candidate))
    {
        return mysql_like(g, c);
    }
    false
}

fn mysql_scope_candidates(resource: &NativeId) -> Vec<String> {
    let s = resource.as_str();
    let mut out = vec![s.to_string()];
    if let Some(db) = schema_of(s) {
        for schema_ref in [format!("{db}.*"), format!("schema:{db}")] {
            if !out.contains(&schema_ref) {
                out.push(schema_ref);
            }
        }
    }
    if !out.iter().any(|x| x == "*.*") {
        out.push("*.*".to_string());
    }
    out
}

/// Case-insensitive SQL LIKE with `%`, `_` and backslash escapes, as used for grant-table
/// host and database patterns.
fn mysql_like(pattern: &str, text: &str) -> bool {
    #[derive(Clone, Copy)]
    enum Tok {
        Lit(char),
        One,
        Many,
    }
    let mut toks = Vec::new();
    let mut chars = pattern.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => toks.push(Tok::Lit(chars.next().unwrap_or('\\'))),
            '%' => toks.push(Tok::Many),
            '_' => toks.push(Tok::One),
            c => toks.push(Tok::Lit(c)),
        }
    }
    let text: Vec<char> = text.chars().collect();
    // dp[j]: pattern prefix of length i matches text prefix of length j.
    let mut dp = vec![false; text.len() + 1];
    dp[0] = true;
    for tok in toks {
        let mut next = vec![false; text.len() + 1];
        match tok {
            Tok::Many => {
                let mut any = false;
                for j in 0..=text.len() {
                    any |= dp[j];
                    next[j] = any;
                }
            }
            Tok::One => {
                next[1..].copy_from_slice(&dp[..text.len()]);
            }
            Tok::Lit(c) => {
                for j in 1..=text.len() {
                    next[j] = dp[j - 1] && text[j - 1].eq_ignore_ascii_case(&c);
                }
            }
        }
        dp = next;
    }
    dp[text.len()]
}

// ---------------------------------------------------------------------------
// Accounts and host matching
// ---------------------------------------------------------------------------

/// `information_schema` writes `'user'@'host'` without escaping quotes inside the names.
fn split_grantee(grantee: &str) -> Option<(&str, &str)> {
    grantee
        .strip_prefix('\'')?
        .strip_suffix('\'')?
        .rsplit_once("'@'")
}

/// `` `user`@`host` ``. Backticks, because a backslash inside single quotes escapes the closing
/// one unless the server runs with NO_BACKSLASH_ESCAPES.
fn sql_account_parts(user: &str, host: Option<&str>) -> String {
    let quote = |part: &str| format!("`{}`", part.replace('`', "``"));
    match host {
        Some(host) => format!("{}@{}", quote(user), quote(host)),
        None => quote(user),
    }
}

/// Canonical principal id for a MySQL account. A quote inside a name is doubled, so
/// [`parse_mysql_account`] always gives back the same user and host.
pub fn mysql_account_id(user: &str, host: &str) -> String {
    format!(
        "'{}'@'{}'",
        user.replace('\'', "''"),
        host.replace('\'', "''")
    )
}

/// An account id as a statement needs it; [`mysql_account_id`] made the id.
pub fn sql_account(engine: DatabaseType, id: &str) -> Result<String, ProbeError> {
    let adapter = match engine {
        DatabaseType::MariaDb => MySqlFamilySecurityAdapter::mariadb(),
        other => MySqlFamilySecurityAdapter::mysql(other),
    };
    adapter.sql_account(id)
}

/// MariaDB roles have no host. A name that would read as an account or as quoted text is quoted.
fn mariadb_role_id(name: &str) -> NativeId {
    if name.contains(['@', '\'', '"', '`']) || name.trim() != name {
        NativeId::new(format!("'{}'", name.replace('\'', "''")))
    } else {
        NativeId::new(name)
    }
}

/// Parses `'user'@'host'`, `` `user`@`host` ``, `"user"@"host"`, `user@host` or a bare `user`
/// (host `None`). Doubled quote characters inside a quoted part are unescaped.
pub fn parse_mysql_account(raw: &str) -> Option<(String, Option<String>)> {
    fn take_part(s: &str) -> Option<(String, &str)> {
        let mut it = s.char_indices().peekable();
        match it.peek().map(|(_, c)| *c) {
            Some(q @ ('\'' | '`' | '"')) => {
                it.next();
                let mut out = String::new();
                while let Some((i, c)) = it.next() {
                    if c == q {
                        if it.peek().is_some_and(|(_, n)| *n == q) {
                            it.next();
                            out.push(q);
                        } else {
                            return Some((out, &s[i + c.len_utf8()..]));
                        }
                    } else {
                        out.push(c);
                    }
                }
                None
            }
            _ => {
                let end = s.find('@').unwrap_or(s.len());
                Some((s[..end].trim().to_string(), &s[end..]))
            }
        }
    }
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    let (user, rest) = take_part(raw)?;
    let rest = rest.trim();
    if rest.is_empty() {
        return Some((user, None));
    }
    let host_part = rest.strip_prefix('@')?.trim();
    let (host, tail) = take_part(host_part)?;
    if !tail.trim().is_empty() {
        return None;
    }
    Some((user, Some(host)))
}

fn is_concrete_host(host: &str) -> bool {
    !host.is_empty() && !host.contains(['%', '_', '/'])
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HostMatch {
    Yes,
    No,
    /// Depends on DNS / name resolution that a static snapshot cannot see.
    Unknown,
}

fn parse_ipv4(s: &str) -> Option<u32> {
    s.parse::<std::net::Ipv4Addr>().ok().map(u32::from)
}

fn looks_like_ip_pattern(p: &str) -> bool {
    !p.is_empty()
        && p.chars()
            .all(|c| c.is_ascii_digit() || matches!(c, '.' | '%' | '_' | '/' | ':'))
}

/// Whether a mysql.user Host pattern accepts a client host (IP address or host name).
fn mysql_host_matches(pattern: &str, client: &str) -> HostMatch {
    if pattern.is_empty() || pattern == "%" {
        return HostMatch::Yes;
    }
    let client_is_ip = client.parse::<std::net::IpAddr>().is_ok();
    if let Some((base, mask)) = pattern.split_once('/') {
        let (Some(base), Some(ip)) = (parse_ipv4(base), parse_ipv4(client)) else {
            return if client_is_ip {
                HostMatch::No
            } else {
                HostMatch::Unknown
            };
        };
        let mask = match mask.parse::<u32>() {
            Ok(bits) if bits <= 32 && !mask.contains('.') => {
                if bits == 0 {
                    0
                } else {
                    u32::MAX << (32 - bits)
                }
            }
            _ => match parse_ipv4(mask) {
                Some(m) => m,
                None => return HostMatch::No,
            },
        };
        return if ip & mask == base {
            HostMatch::Yes
        } else {
            HostMatch::No
        };
    }
    let pattern_is_ip = looks_like_ip_pattern(pattern);
    match (pattern_is_ip, client_is_ip) {
        (true, true) | (false, false) => {
            if mysql_like(pattern, client) {
                HostMatch::Yes
            } else {
                HostMatch::No
            }
        }
        // A host-name pattern against an IP (or vice versa) depends on reverse DNS / skip_name_resolve.
        _ => HostMatch::Unknown,
    }
}

/// MySQL's ACL sort value (sql_acl get_sort): literal hosts first, then patterns with more
/// characters before the first wildcard, then `%`, then the empty host; named users before
/// anonymous ones. Higher sorts first.
fn account_sort_key(user: &str, host: &str) -> u32 {
    fn part(s: &str) -> u32 {
        if s.is_empty() {
            return 0;
        }
        let mut prev_escape = false;
        for (i, c) in s.chars().enumerate() {
            if prev_escape {
                prev_escape = false;
                continue;
            }
            match c {
                '\\' => prev_escape = true,
                '%' | '_' => {
                    let mut pos = i as u32 + 1;
                    if !(pos == 1 && c == '%' && s.len() == 1) {
                        pos += 1;
                    }
                    return pos.min(127);
                }
                _ => {}
            }
        }
        128
    }
    (part(host) << 8) + if user.is_empty() { 0 } else { 128 }
}

/// Other mysql.user rows with the same user name. The server matches database, table, column
/// and routine grants by (user name, client host) against each row's own host pattern, so a
/// login that authenticated as one row also receives those grants of sibling rows whose host
/// covers the client.
#[derive(Default)]
struct HostSiblings {
    always: BTreeSet<NativeId>,
    /// Applies only for some of the clients that land on this account.
    maybe: BTreeSet<NativeId>,
}

fn host_siblings(
    snapshot: &SecuritySnapshot,
    account: &Principal,
    client_host: Option<&str>,
) -> HostSiblings {
    let mut out = HostSiblings::default();
    if account.kind == PrincipalKind::Role {
        return out;
    }
    let Some((user, parsed_host)) = parse_mysql_account(account.id.as_str()) else {
        return out;
    };
    let Some(host) = account.attributes.host_pattern.clone().or(parsed_host) else {
        return out;
    };
    let own_key = account_sort_key(&user, &host);
    for p in &snapshot.principals {
        if p.id == account.id || p.kind == PrincipalKind::Role {
            continue;
        }
        let Some((u2, h2)) = parse_mysql_account(p.id.as_str()) else {
            continue;
        };
        let Some(h2) = p.attributes.host_pattern.clone().or(h2) else {
            continue;
        };
        if u2 != user {
            continue;
        }
        let class = if let Some(client) = client_host {
            mysql_host_matches(&h2, client)
        } else if account_sort_key(&u2, &h2) > own_key {
            // A more specific matching row would have captured the login instead.
            HostMatch::No
        } else if h2 == "%" || h2.is_empty() {
            HostMatch::Yes
        } else if is_concrete_host(&host) {
            mysql_host_matches(&h2, &host)
        } else {
            HostMatch::Unknown
        };
        match class {
            HostMatch::Yes => {
                out.always.insert(p.id.clone());
            }
            HostMatch::Unknown => {
                out.maybe.insert(p.id.clone());
            }
            HostMatch::No => {}
        }
    }
    out
}

/// Which account a login as `user` from `client_host` authenticates as.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MySqlLoginResolution {
    Matched(NativeId),
    Ambiguous {
        candidates: Vec<NativeId>,
        reason: SimText,
    },
    NoMatch,
}

/// Resolves a login the way the server does: mysql.user rows sorted most-specific host first
/// (named users before anonymous ''@host rows), first row whose user and host both match wins.
pub fn resolve_mysql_login(
    snapshot: &SecuritySnapshot,
    user: &str,
    client_host: &str,
) -> MySqlLoginResolution {
    let mut rows: Vec<(u32, NativeId, String)> = snapshot
        .principals
        .iter()
        .filter(|p| p.kind != PrincipalKind::Role)
        .filter_map(|p| {
            let (u, parsed_host) = parse_mysql_account(p.id.as_str())?;
            let host = p.attributes.host_pattern.clone().or(parsed_host)?;
            (u == user || u.is_empty()).then(|| (account_sort_key(&u, &host), p.id.clone(), host))
        })
        .collect();
    rows.sort_by_key(|r| std::cmp::Reverse(r.0));

    let mut i = 0;
    while i < rows.len() {
        let key = rows[i].0;
        let group: Vec<&(u32, NativeId, String)> =
            rows[i..].iter().take_while(|r| r.0 == key).collect();
        i += group.len();
        let mut yes = Vec::new();
        let mut unknown = Vec::new();
        for (_, id, host) in &group {
            match mysql_host_matches(host, client_host) {
                HostMatch::Yes => yes.push(id.clone()),
                HostMatch::Unknown => unknown.push(id.clone()),
                HostMatch::No => {}
            }
        }
        if !unknown.is_empty() {
            let mut candidates = unknown.clone();
            candidates.extend(yes);
            return MySqlLoginResolution::Ambiguous {
                reason: sim_text!(
                    "services.security_simulator.mysql.reason.whether_authenticates_depends_host_name_resolution",
                    "Whether '{user}' from '{client_host}' authenticates as {items_list} depends on host-name resolution (skip_name_resolve / reverse DNS), which the snapshot cannot see.",
                    user = user,
                    client_host = client_host,
                    items_list = unknown
                        .iter()
                        .map(NativeId::as_str)
                        .collect::<Vec<_>>()
                        .join(" or ")
                ),
                candidates,
            };
        }
        match yes.len() {
            0 => continue,
            1 => return MySqlLoginResolution::Matched(yes.remove(0)),
            _ => {
                return MySqlLoginResolution::Ambiguous {
                    reason: sim_text!(
                        "services.security_simulator.mysql.reason.accounts_match_equal_specificity_server_s",
                        "Accounts {items_list} match '{user}' from '{client_host}' with equal specificity; the server's choice between them is not deterministic.",
                        items_list = yes
                            .iter()
                            .map(NativeId::as_str)
                            .collect::<Vec<_>>()
                            .join(", "),
                        user = user,
                        client_host = client_host
                    ),
                    candidates: yes,
                };
            }
        }
    }
    MySqlLoginResolution::NoMatch
}

// ---------------------------------------------------------------------------
// SQL rendering
// ---------------------------------------------------------------------------

/// `db.table` → `` `db`.`table` ``: MySQL database names cannot contain a dot, so the first dot
/// separates the database from the object (whose name may contain dots).
/// Routine types as `mysql.procs_priv` names them; MariaDB adds packages.
const ROUTINE_TYPES: [&str; 4] = ["FUNCTION", "PROCEDURE", "PACKAGE BODY", "PACKAGE"];

/// The id of a routine that says what it is: a function and a procedure may share a name.
pub fn typed_routine_id(kind: &str, name: &str) -> Option<String> {
    let kind = kind.trim().to_ascii_uppercase();
    ROUTINE_TYPES
        .contains(&kind.as_str())
        .then(|| format!("{}:{name}", kind.to_ascii_lowercase()))
}

fn typed_routine(id: &str) -> Option<(&'static str, &str)> {
    let (kind, name) = id.split_once(':')?;
    let kind = ROUTINE_TYPES
        .into_iter()
        .find(|k| k.eq_ignore_ascii_case(kind))?;
    Some((kind, name))
}

fn sql_table(resource: &str) -> Result<String, ProbeError> {
    match resource.split_once('.') {
        Some((db, obj)) => quote_backtick_parts(&[db, obj]),
        None => quote_backtick_ident(resource),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::security_simulator::core::ScopeId;

    fn snapshot(variant: MySqlVariant) -> SecuritySnapshot {
        let db = match variant {
            MySqlVariant::MySql => DatabaseType::MySql,
            MySqlVariant::MariaDb => DatabaseType::MariaDb,
        };
        let mut s = SecuritySnapshot::empty("s", "c", "n", db, ScopeId::server("c", "srv"));
        for cat in [
            EvidenceCategory::Principals,
            EvidenceCategory::RoleMemberships,
            EvidenceCategory::ObjectPermissions,
            EvidenceCategory::ColumnPermissions,
        ] {
            s.completeness.insert(cat, EvidenceCompleteness::Complete);
        }
        s
    }

    fn adapter(variant: MySqlVariant) -> MySqlFamilySecurityAdapter {
        match variant {
            MySqlVariant::MySql => MySqlFamilySecurityAdapter::mysql(DatabaseType::MySql),
            MySqlVariant::MariaDb => MySqlFamilySecurityAdapter::mariadb(),
        }
    }

    fn login(s: &mut SecuritySnapshot, user: &str, host: &str) -> NativeId {
        let id = NativeId::new(mysql_account_id(user, host));
        s.principals.push(Principal {
            id: id.clone(),
            display_name: id.0.clone(),
            kind: PrincipalKind::Login,
            scope: s.scope.clone(),
            attributes: PrincipalAttributes {
                can_login: true,
                inherit_privileges: true,
                host_pattern: Some(host.to_string()),
                ..Default::default()
            },
            provenance: None,
        });
        id
    }

    fn role(s: &mut SecuritySnapshot, id: &str) -> NativeId {
        s.principals.push(Principal {
            id: NativeId::new(id),
            display_name: id.to_string(),
            kind: PrincipalKind::Role,
            scope: s.scope.clone(),
            attributes: PrincipalAttributes::default(),
            provenance: None,
        });
        NativeId::new(id)
    }

    fn grant(
        s: &mut SecuritySnapshot,
        subject: &NativeId,
        res: &str,
        action: &str,
        effect: Effect,
    ) {
        s.grants.push(Grant {
            subject: subject.clone(),
            resource: NativeId::new(res),
            action: NativeAction::new(action),
            columns: Vec::new(),
            effect,
            grantor: None,
            delegable: false,
            is_default_acl: false,
            is_future_grant: false,
            host_scope: None,
            condition: None,
            provenance: None,
        });
    }

    fn member(s: &mut SecuritySnapshot, m: &NativeId, r: &NativeId, default_active: bool) {
        s.memberships.push(Membership {
            grantor: None,
            member: m.clone(),
            role: r.clone(),
            options: MembershipOptions {
                inherit: true,
                can_set_role: true,
                admin_option: false,
                default_active,
            },
            provenance: None,
        });
    }

    fn eval(
        a: &MySqlFamilySecurityAdapter,
        s: &SecuritySnapshot,
        who: &NativeId,
        res: &str,
        action: &str,
    ) -> Decision {
        a.evaluate(s, &AccessRequest::new(who.clone(), res, action))
    }

    #[test]
    fn partial_revoke_blocks_only_the_restricted_grantees_global_grant() {
        let a = adapter(MySqlVariant::MySql);
        let mut s = snapshot(MySqlVariant::MySql);
        s.config.mysql_partial_revokes = true;
        let pr = login(&mut s, "pr", "%");
        grant(&mut s, &pr, "*.*", "SELECT", Effect::Allow);
        grant(&mut s, &pr, "db1.*", "SELECT", Effect::Revoke);
        grant(&mut s, &pr, "db1.t", "SELECT", Effect::Allow);

        assert_eq!(
            eval(&a, &s, &pr, "db1.u", "SELECT").authorization,
            Outcome::Denied
        );
        assert_eq!(
            eval(&a, &s, &pr, "db1.t", "SELECT").authorization,
            Outcome::Allowed
        );
        assert_eq!(
            eval(&a, &s, &pr, "db2.t", "SELECT").authorization,
            Outcome::Allowed
        );
        // The restriction is for SELECT only.
        grant(&mut s, &pr, "*.*", "INSERT", Effect::Allow);
        assert_eq!(
            eval(&a, &s, &pr, "db1.u", "INSERT").authorization,
            Outcome::Allowed
        );

        // An unrestricted global grant on an active role still allows (per-grantee restrictions).
        let rg = role(&mut s, "'rg'@'%'");
        grant(&mut s, &rg, "*.*", "SELECT", Effect::Allow);
        member(&mut s, &pr, &rg, true);
        assert_eq!(
            eval(&a, &s, &pr, "db1.u", "SELECT").authorization,
            Outcome::Allowed
        );
    }

    #[test]
    fn partial_revoke_from_user_attributes_json() {
        assert_eq!(
            parse_restrictions(
                r#"{"Restrictions": [{"Database": "db1", "Privileges": ["SELECT", "INSERT"]}]}"#
            ),
            vec![
                ("db1".to_string(), "SELECT".to_string()),
                ("db1".to_string(), "INSERT".to_string())
            ]
        );
        assert!(parse_restrictions("null").is_empty());
        assert!(parse_restrictions("{}").is_empty());
    }

    #[test]
    fn column_grants_allow_listed_columns_and_make_table_level_conditional() {
        let a = adapter(MySqlVariant::MySql);
        let mut s = snapshot(MySqlVariant::MySql);
        let u = login(&mut s, "cu", "%");
        s.grants.push(Grant {
            columns: vec!["a".to_string()],
            ..Grant {
                subject: u.clone(),
                resource: NativeId::new("db.t"),
                action: NativeAction::new("SELECT"),
                columns: Vec::new(),
                effect: Effect::Allow,
                grantor: None,
                delegable: false,
                is_default_acl: false,
                is_future_grant: false,
                host_scope: None,
                condition: None,
                provenance: None,
            }
        });
        let col_a = a.evaluate(
            &s,
            &AccessRequest::new(u.clone(), "db.t", "SELECT").with_column("A"),
        );
        assert_eq!(col_a.authorization, Outcome::Allowed);
        let col_b = a.evaluate(
            &s,
            &AccessRequest::new(u.clone(), "db.t", "SELECT").with_column("b"),
        );
        assert_eq!(col_b.authorization, Outcome::Denied);
        let table = eval(&a, &s, &u, "db.t", "SELECT");
        assert_eq!(table.authorization, Outcome::Conditional);
        assert!(table.limitations.iter().any(|l| l.contains("(a)")));
    }

    #[test]
    fn routine_execute_grant_and_wildcard_schema_grants() {
        let a = adapter(MySqlVariant::MariaDb);
        let mut s = snapshot(MySqlVariant::MariaDb);
        let u = login(&mut s, "ru", "%");
        grant(&mut s, &u, "app.do_it", "EXECUTE", Effect::Allow);
        assert_eq!(
            eval(&a, &s, &u, "app.do_it", "EXECUTE").authorization,
            Outcome::Allowed
        );
        assert_eq!(
            eval(&a, &s, &u, "app.other", "EXECUTE").authorization,
            Outcome::Denied
        );

        grant(&mut s, &u, "tenant\\_%.*", "SELECT", Effect::Allow);
        assert_eq!(
            eval(&a, &s, &u, "tenant_42.t", "SELECT").authorization,
            Outcome::Allowed
        );
        assert_eq!(
            eval(&a, &s, &u, "tenantX42.t", "SELECT").authorization,
            Outcome::Denied
        );

        // With MySQL partial_revokes = ON, wildcard characters are literal.
        let m = adapter(MySqlVariant::MySql);
        let mut ms = snapshot(MySqlVariant::MySql);
        ms.config.mysql_partial_revokes = true;
        let mu = login(&mut ms, "ru", "%");
        grant(&mut ms, &mu, "tenant%.*", "SELECT", Effect::Allow);
        assert_eq!(
            eval(&m, &ms, &mu, "tenant_42.t", "SELECT").authorization,
            Outcome::Denied
        );
        ms.config.mysql_partial_revokes = false;
        assert_eq!(
            eval(&m, &ms, &mu, "tenant_42.t", "SELECT").authorization,
            Outcome::Allowed
        );
    }

    #[test]
    fn mysql_non_default_role_is_conditional_and_role_chains_inherit() {
        let a = adapter(MySqlVariant::MySql);
        let mut s = snapshot(MySqlVariant::MySql);
        let u = login(&mut s, "u", "%");
        let top = role(&mut s, "'r_top'@'%'");
        let base = role(&mut s, "'r_base'@'%'");
        let other = role(&mut s, "'r_other'@'%'");
        member(&mut s, &u, &top, true);
        member(&mut s, &top, &base, true);
        member(&mut s, &u, &other, false);
        grant(&mut s, &base, "db.t", "SELECT", Effect::Allow);
        grant(&mut s, &other, "db.t", "UPDATE", Effect::Allow);

        let sel = eval(&a, &s, &u, "db.t", "SELECT");
        assert_eq!(sel.authorization, Outcome::Allowed);
        assert_eq!(
            sel.winning_paths[0].chain,
            vec![u.clone(), top.clone(), base.clone()]
        );

        let upd = eval(&a, &s, &u, "db.t", "UPDATE");
        assert_eq!(upd.authorization, Outcome::Conditional);
        assert_eq!(upd.prerequisites[0].resource, other);
        assert_eq!(upd.prerequisites[0].action.as_str(), "SET ROLE");

        // Explicit session with only r_other active: UPDATE allowed, SELECT not (r_top inactive).
        let session = SessionContext {
            activated_roles: Some(vec![other.clone()]),
            ..Default::default()
        };
        let upd2 = a.evaluate(
            &s,
            &AccessRequest::new(u.clone(), "db.t", "UPDATE").with_session(session.clone()),
        );
        assert_eq!(upd2.authorization, Outcome::Allowed);
        let sel2 = a.evaluate(
            &s,
            &AccessRequest::new(u.clone(), "db.t", "SELECT").with_session(session),
        );
        assert_eq!(sel2.authorization, Outcome::Denied);

        // SET ROLE ALL (secondary_roles_all) activates everything granted.
        let all = SessionContext {
            secondary_roles_all: true,
            ..Default::default()
        };
        let upd3 = a.evaluate(
            &s,
            &AccessRequest::new(u.clone(), "db.t", "UPDATE").with_session(all),
        );
        assert_eq!(upd3.authorization, Outcome::Allowed);
    }

    #[test]
    fn mariadb_single_active_role_public_and_role_chain() {
        let a = adapter(MySqlVariant::MariaDb);
        let mut s = snapshot(MySqlVariant::MariaDb);
        let u = login(&mut s, "mu", "%");
        let top = role(&mut s, "r_top");
        let base = role(&mut s, "r_base");
        let other = role(&mut s, "r_other");
        let public = role(&mut s, "PUBLIC");
        member(&mut s, &u, &top, true);
        member(&mut s, &top, &base, true);
        member(&mut s, &u, &other, false);
        grant(&mut s, &base, "db1.t", "SELECT", Effect::Allow);
        grant(&mut s, &other, "db1.*", "UPDATE", Effect::Allow);
        grant(&mut s, &public, "db1.u", "SELECT", Effect::Allow);

        assert_eq!(
            eval(&a, &s, &u, "db1.t", "SELECT").authorization,
            Outcome::Allowed
        );
        assert_eq!(
            eval(&a, &s, &u, "db1.u", "SELECT").authorization,
            Outcome::Allowed
        );
        assert_eq!(
            eval(&a, &s, &u, "db1.u", "UPDATE").authorization,
            Outcome::Conditional
        );

        // Two roles requested: only the first is active on MariaDB.
        let session = SessionContext {
            activated_roles: Some(vec![other.clone(), top.clone()]),
            ..Default::default()
        };
        let sel = a.evaluate(
            &s,
            &AccessRequest::new(u.clone(), "db1.t", "SELECT").with_session(session.clone()),
        );
        assert_eq!(sel.authorization, Outcome::Denied);
        assert!(sel.limitations.iter().any(|l| l.contains("single role")));
        let upd = a.evaluate(
            &s,
            &AccessRequest::new(u.clone(), "db1.u", "UPDATE").with_session(session),
        );
        assert_eq!(upd.authorization, Outcome::Allowed);
    }

    #[test]
    fn incomplete_discovery_turns_denial_into_unknown() {
        let a = adapter(MySqlVariant::MySql);
        let mut s = snapshot(MySqlVariant::MySql);
        let u = login(&mut s, "u", "%");
        assert_eq!(
            eval(&a, &s, &u, "db.t", "SELECT").authorization,
            Outcome::Denied
        );
        s.completeness.insert(
            EvidenceCategory::ObjectPermissions,
            EvidenceCompleteness::Partial {
                reason: "mysql.tables_priv unreadable".to_string(),
            },
        );
        assert_eq!(
            eval(&a, &s, &u, "db.t", "SELECT").authorization,
            Outcome::Unknown
        );
        s.completeness.insert(
            EvidenceCategory::ObjectPermissions,
            EvidenceCompleteness::Complete,
        );
        s.completeness.insert(
            EvidenceCategory::RoleMemberships,
            EvidenceCompleteness::Partial {
                reason: "roles".to_string(),
            },
        );
        assert_eq!(
            eval(&a, &s, &u, "db.t", "SELECT").authorization,
            Outcome::Unknown
        );
    }

    #[test]
    fn locked_accounts_are_denied_but_locked_roles_are_not_logins() {
        let a = adapter(MySqlVariant::MySql);
        let mut s = snapshot(MySqlVariant::MySql);
        let u = login(&mut s, "u", "%");
        s.principals[0].attributes.is_disabled = true;
        grant(&mut s, &u, "*.*", "SELECT", Effect::Allow);
        assert_eq!(
            eval(&a, &s, &u, "db.t", "SELECT").authorization,
            Outcome::Denied
        );
        let r = role(&mut s, "'r'@'%'");
        s.principals[1].attributes.is_disabled = true;
        grant(&mut s, &r, "*.*", "SELECT", Effect::Allow);
        assert_eq!(
            eval(&a, &s, &r, "db.t", "SELECT").authorization,
            Outcome::Allowed
        );
    }

    #[test]
    fn host_patterns_match_like_the_server() {
        assert_eq!(mysql_host_matches("%", "10.0.0.5"), HostMatch::Yes);
        assert_eq!(mysql_host_matches("", "app.local"), HostMatch::Yes);
        assert_eq!(mysql_host_matches("10.0.%", "10.0.3.4"), HostMatch::Yes);
        assert_eq!(mysql_host_matches("10.0.%", "10.1.3.4"), HostMatch::No);
        assert_eq!(mysql_host_matches("10.0.0._", "10.0.0.7"), HostMatch::Yes);
        assert_eq!(
            mysql_host_matches("10.0.0.0/255.255.255.0", "10.0.0.77"),
            HostMatch::Yes
        );
        assert_eq!(
            mysql_host_matches("10.0.0.0/255.255.255.0", "10.0.1.77"),
            HostMatch::No
        );
        assert_eq!(
            mysql_host_matches("10.0.0.0/24", "10.0.0.77"),
            HostMatch::Yes
        );
        assert_eq!(
            mysql_host_matches("%.example.com", "DB.Example.com"),
            HostMatch::Yes
        );
        assert_eq!(
            mysql_host_matches("%.example.com", "10.0.0.5"),
            HostMatch::Unknown
        );
        assert_eq!(
            mysql_host_matches("10.0.%", "app.example.com"),
            HostMatch::Unknown
        );
        assert_eq!(mysql_host_matches("localhost", "localhost"), HostMatch::Yes);
    }

    #[test]
    fn account_sort_order_matches_mysql_docs() {
        let lit = account_sort_key("a", "10.0.0.5");
        let netmask = account_sort_key("a", "10.0.0.0/255.255.255.0");
        let prefix = account_sort_key("a", "10.0.%");
        let short_prefix = account_sort_key("a", "10.%");
        let any = account_sort_key("a", "%");
        let empty = account_sort_key("a", "");
        let anon_lit = account_sort_key("", "10.0.0.5");
        assert_eq!(lit, netmask);
        assert!(lit > prefix && prefix > short_prefix && short_prefix > any && any > empty);
        assert!(lit > anon_lit && anon_lit > prefix);
    }

    #[test]
    fn login_resolution_picks_most_specific_and_reports_ambiguity() {
        let a = adapter(MySqlVariant::MySql);
        let mut s = snapshot(MySqlVariant::MySql);
        let any = login(&mut s, "alice", "%");
        let lan = login(&mut s, "alice", "10.0.%");
        grant(&mut s, &any, "db.t", "SELECT", Effect::Allow);
        grant(&mut s, &lan, "db.t", "INSERT", Effect::Allow);

        assert_eq!(
            resolve_mysql_login(&s, "alice", "10.0.0.9"),
            MySqlLoginResolution::Matched(lan.clone())
        );
        assert_eq!(
            resolve_mysql_login(&s, "alice", "192.168.1.1"),
            MySqlLoginResolution::Matched(any.clone())
        );
        assert_eq!(
            resolve_mysql_login(&s, "bob", "10.0.0.9"),
            MySqlLoginResolution::NoMatch
        );

        // A request for an unknown concrete account resolves through matching.
        // The 10.0.% row authenticates the login; its own INSERT grant applies, and the '%'
        // row's table grant does too because '%' also covers the client host.
        let d = a.evaluate(&s, &AccessRequest::new("alice@10.0.0.9", "db.t", "INSERT"));
        assert_eq!(d.authorization, Outcome::Allowed);
        let d = a.evaluate(&s, &AccessRequest::new("alice@10.0.0.9", "db.t", "SELECT"));
        assert_eq!(d.authorization, Outcome::Allowed);
        assert_eq!(d.winning_paths[0].chain, vec![lan.clone(), any.clone()]);
        // From elsewhere the '%' row authenticates and the 10.0.% grant does not apply.
        let d = a.evaluate(
            &s,
            &AccessRequest::new("alice@192.168.1.1", "db.t", "INSERT"),
        );
        assert_eq!(d.authorization, Outcome::Denied);

        // A client host on the session re-routes an exact account that would not be chosen.
        let session = SessionContext {
            client_host: Some("10.0.0.9".to_string()),
            ..Default::default()
        };
        let d = a.evaluate(
            &s,
            &AccessRequest::new(any.clone(), "db.t", "INSERT").with_session(session),
        );
        assert_eq!(d.authorization, Outcome::Allowed);
        assert!(d.limitations.iter().any(|l| l.contains("authenticate as")));
        assert_eq!(
            eval(&a, &s, &any, "db.t", "INSERT").authorization,
            Outcome::Denied
        );

        // Anonymous ''@'10.0.0.9' beats 'alice'@'10.0.%' (more specific host).
        let anon = login(&mut s, "", "10.0.0.9");
        assert_eq!(
            resolve_mysql_login(&s, "alice", "10.0.0.9"),
            MySqlLoginResolution::Matched(anon)
        );

        // Hostname pattern vs IP client is DNS-dependent: UNKNOWN, never a guess.
        let mut s2 = snapshot(MySqlVariant::MySql);
        login(&mut s2, "carol", "app.example.com");
        login(&mut s2, "carol", "%");
        assert!(matches!(
            resolve_mysql_login(&s2, "carol", "10.0.0.9"),
            MySqlLoginResolution::Ambiguous { .. }
        ));
        let d = a.evaluate(&s2, &AccessRequest::new("carol@10.0.0.9", "db.t", "SELECT"));
        assert_eq!(d.authorization, Outcome::Unknown);

        // Equally specific literal + netmask rows: nondeterministic → ambiguous.
        let mut s3 = snapshot(MySqlVariant::MySql);
        login(&mut s3, "dan", "10.0.0.5");
        login(&mut s3, "dan", "10.0.0.0/255.255.255.0");
        assert!(matches!(
            resolve_mysql_login(&s3, "dan", "10.0.0.5"),
            MySqlLoginResolution::Ambiguous { .. }
        ));
    }

    #[test]
    fn object_grants_of_same_user_rows_covering_the_client_apply() {
        let a = adapter(MySqlVariant::MySql);
        let mut s = snapshot(MySqlVariant::MySql);
        let any = login(&mut s, "h", "%");
        let exact = login(&mut s, "h", "10.0.0.9");
        let lan = login(&mut s, "h", "10.0.%");
        let other_lan = login(&mut s, "h", "172.16.%");
        grant(&mut s, &any, "db.u", "SELECT", Effect::Allow);
        grant(&mut s, &any, "*.*", "INSERT", Effect::Allow);
        grant(&mut s, &lan, "db.w", "SELECT", Effect::Allow);
        grant(&mut s, &other_lan, "db.v", "SELECT", Effect::Allow);

        // '%' covers every client, so its table grant reaches the 10.0.0.9 login...
        let d = eval(&a, &s, &exact, "db.u", "SELECT");
        assert_eq!(d.authorization, Outcome::Allowed);
        assert_eq!(d.winning_paths[0].chain, vec![exact.clone(), any.clone()]);
        // ...but global privileges stay with the authenticated row.
        assert_eq!(
            eval(&a, &s, &exact, "db.u", "INSERT").authorization,
            Outcome::Denied
        );
        // 10.0.% covers 10.0.0.9; 172.16.% does not.
        assert_eq!(
            eval(&a, &s, &exact, "db.w", "SELECT").authorization,
            Outcome::Allowed
        );
        assert_eq!(
            eval(&a, &s, &exact, "db.v", "SELECT").authorization,
            Outcome::Denied
        );
        // Logins landing on '%' never match the more specific 10.0.% row.
        assert_eq!(
            eval(&a, &s, &any, "db.w", "SELECT").authorization,
            Outcome::Denied
        );
        // A pattern account vs an overlapping pattern of lower specificity: depends on the client.
        let mut s2 = snapshot(MySqlVariant::MySql);
        let wide = login(&mut s2, "k", "10.%");
        let host_named = login(&mut s2, "k", "%.example.com");
        grant(&mut s2, &host_named, "db.t", "SELECT", Effect::Allow);
        let d = eval(&a, &s2, &wide, "db.t", "SELECT");
        assert_eq!(d.authorization, Outcome::Conditional, "{:?}", d.limitations);
    }

    #[test]
    fn account_parsing_handles_quote_styles() {
        assert_eq!(
            parse_mysql_account("'a'@'%'"),
            Some(("a".into(), Some("%".into())))
        );
        assert_eq!(
            parse_mysql_account("`a`@`10.0.%`"),
            Some(("a".into(), Some("10.0.%".into())))
        );
        assert_eq!(
            parse_mysql_account("alice@localhost"),
            Some(("alice".into(), Some("localhost".into())))
        );
        assert_eq!(
            parse_mysql_account("'o''neil'@'%'"),
            Some(("o'neil".into(), Some("%".into())))
        );
        assert_eq!(
            parse_mysql_account("'a@b'@'h'"),
            Some(("a@b".into(), Some("h".into())))
        );
        assert_eq!(
            parse_mysql_account("''@'h'"),
            Some(("".into(), Some("h".into())))
        );
        assert_eq!(parse_mysql_account("role"), Some(("role".into(), None)));
        assert_eq!(parse_mysql_account("'a'@'h' junk"), None);
        assert_eq!(
            parse_mandatory_roles("`r1`@`%`,r2, 'r3'@'h'"),
            vec![
                NativeId::new("'r1'@'%'"),
                NativeId::new("'r2'@'%'"),
                NativeId::new("'r3'@'h'")
            ]
        );
    }

    #[test]
    fn grant_table_value_mapping() {
        assert_eq!(
            priv_column_to_name("Create_tmp_table_priv"),
            "CREATE TEMPORARY TABLES"
        );
        assert_eq!(priv_column_to_name("Show_view_priv"), "SHOW VIEW");
        assert_eq!(priv_column_to_name("Delete_history_priv"), "DELETE HISTORY");
        assert_eq!(
            split_set("Select,Insert,Show view,Grant,Delete versioning rows"),
            vec!["SELECT", "INSERT", "SHOW VIEW", "GRANT", "DELETE HISTORY"]
        );
        assert!(split_set("").is_empty());
    }

    #[test]
    fn render_change_quotes_and_allowlists() {
        let m = adapter(MySqlVariant::MySql);
        let script = m
            .render_change(&HypotheticalChange::GrantPrivilege {
                subject: NativeId::new("'we`ird\\'@'%'"),
                resource: NativeId::new("d`b.t"),
                action: NativeAction::new("select"),
                columns: vec!["c`1".to_string()],
                with_grant_option: false,
            })
            .unwrap();
        assert_eq!(
            script.forward_sql[0],
            "GRANT SELECT (`c``1`) ON `d``b`.`t` TO `we``ird\\`@`%`;"
        );

        let injected = m.render_change(&HypotheticalChange::GrantPrivilege {
            subject: NativeId::new("'a'@'%'"),
            resource: NativeId::new("db.t"),
            action: NativeAction::new("SELECT ON *.* TO x; DROP USER root; --"),
            columns: Vec::new(),
            with_grant_option: false,
        });
        assert!(injected.is_err());

        let revoke = m
            .render_change(&HypotheticalChange::RevokePrivilege {
                subject: NativeId::new("'a'@'%'"),
                resource: NativeId::new("*.*"),
                action: NativeAction::new("SELECT"),
                columns: Vec::new(),
            })
            .unwrap();
        assert_eq!(revoke.forward_sql[0], "REVOKE SELECT ON *.* FROM `a`@`%`;");

        let exec = m
            .render_change(&HypotheticalChange::GrantPrivilege {
                subject: NativeId::new("'a'@'%'"),
                resource: NativeId::new("db.proc"),
                action: NativeAction::new("EXECUTE"),
                columns: Vec::new(),
                with_grant_option: false,
            })
            .unwrap();
        assert_eq!(
            exec.forward_sql[0],
            "GRANT EXECUTE ON PROCEDURE `db`.`proc` TO `a`@`%`;"
        );

        assert!(
            m.render_change(&HypotheticalChange::GrantPrivilege {
                subject: NativeId::new("'a'@'%'"),
                resource: NativeId::new("*.*"),
                action: NativeAction::new("BACKUP_ADMIN"),
                columns: Vec::new(),
                with_grant_option: false,
            })
            .is_ok()
        );

        let maria = adapter(MySqlVariant::MariaDb);
        let add = maria
            .render_change(&HypotheticalChange::AddRoleMember {
                member: NativeId::new("'mu'@'%'"),
                role: NativeId::new("r_top"),
                options: MembershipOptions {
                    default_active: true,
                    ..Default::default()
                },
            })
            .unwrap();
        assert_eq!(
            add.forward_sql,
            vec![
                "GRANT `r_top` TO `mu`@`%`;",
                "SET DEFAULT ROLE `r_top` FOR `mu`@`%`;"
            ]
        );
        assert!(
            maria
                .render_change(&HypotheticalChange::DenyPrivilege {
                    subject: NativeId::new("'a'@'%'"),
                    resource: NativeId::new("db.*"),
                    action: NativeAction::new("SELECT"),
                    columns: Vec::new(),
                })
                .is_err()
        );
        let deny = m
            .render_change(&HypotheticalChange::DenyPrivilege {
                subject: NativeId::new("'a'@'%'"),
                resource: NativeId::new("db.*"),
                action: NativeAction::new("SELECT"),
                columns: Vec::new(),
            })
            .unwrap();
        assert_eq!(deny.forward_sql[0], "REVOKE SELECT ON `db`.* FROM `a`@`%`;");
    }

    #[test]
    fn probe_plans_quote_accounts_with_backticks() {
        let m = adapter(MySqlVariant::MySql);
        let s = snapshot(MySqlVariant::MySql);
        let mut req = AccessRequest::new("'a\\'@'%'", "db.t", "SELECT");
        req.session.activated_roles = Some(vec![NativeId::new("'r'@'%'")]);
        let plan = m
            .plan_probe(&s, &req, ProbeKind::NativePermissionCheck)
            .unwrap();
        assert_eq!(
            plan.statements[0],
            "SHOW GRANTS FOR `a\\`@`%` USING `r`@`%`"
        );
        let read = m
            .plan_probe(&s, &req.clone().with_column("c"), ProbeKind::BoundedRead)
            .unwrap();
        assert_eq!(read.statements[0], "SELECT `c` FROM `db`.`t` LIMIT 1");
    }

    #[test]
    fn like_matching() {
        assert!(mysql_like("my_db", "my_db"));
        assert!(mysql_like("my_db", "myXdb"));
        assert!(!mysql_like("my\\_db", "myXdb"));
        assert!(mysql_like("%", ""));
        assert!(mysql_like("a%c", "abbbc"));
        assert!(!mysql_like("a%c", "abbb"));
    }
}
