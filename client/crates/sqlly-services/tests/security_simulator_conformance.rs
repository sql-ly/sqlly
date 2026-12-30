//! Cross-engine conformance regression suite for the SQLLY Security Simulator.
//!
//! Tests assert the canonical outcome (`Outcome`, `DataOutcome`, `VerificationLevel`) and,
//! where the engine exposes one, the explanation or evidence trace, using deterministic
//! snapshots and mock executors with zero external database mutation.
//!
//! Not covered here, on purpose:
//! - AC26-AC29 (Snowflake, BigQuery), AC30 (Databricks USE SCHEMA prerequisite), AC31 (Redshift
//!   RLS and masking), AC32 (Neo4j traversal vs property read) and AC34 (MongoDB collection vs
//!   cluster action): those engines have no simulator adapter yet (they fall back to the
//!   Unknown-only adapter, see AC47). The warehouse test below checks the same semantics on the
//!   PostgreSQL and SQL Server adapters and is labelled as an analog, not as engine coverage.
//! - AC55 (keyboard navigation, zoom, high DPI): UI behaviour, covered by the GPUI app's tests.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use sqlly_core::{
    CellValue, ConnectionProfile, DatabaseType, ResultColumn, SecretProvider, SecretRef,
    StudioResult,
};
use sqlly_services::WarmPool;
use sqlly_services::query::{QueryEvent, QueryExecutor, QueryHandle};
use sqlly_services::security_simulator::*;

fn complete_snapshot(db: DatabaseType) -> SecuritySnapshot {
    let scope = ScopeId::database("conn-1", "appdb");
    let mut snap = SecuritySnapshot::empty("snap-1", "conn-1", "TestConn", db, scope.clone());
    snap.captured_at_utc = "2026-12-03T12:00:00Z".to_string();
    snap.collector_identity = "auditor".to_string();
    for cat in [
        EvidenceCategory::Principals,
        EvidenceCategory::RoleMemberships,
        EvidenceCategory::ObjectPermissions,
        EvidenceCategory::ColumnPermissions,
        EvidenceCategory::Ownership,
        EvidenceCategory::RowPolicies,
        EvidenceCategory::ColumnMasks,
        EvidenceCategory::RoutinesAndViews,
    ] {
        snap.completeness
            .insert(cat, EvidenceCompleteness::Complete);
    }
    snap
}

fn add_user(snap: &mut SecuritySnapshot, name: &str) {
    snap.principals.push(Principal {
        id: NativeId::new(name),
        display_name: name.to_string(),
        kind: PrincipalKind::DatabaseUser,
        scope: snap.scope.clone(),
        attributes: PrincipalAttributes {
            can_login: true,
            inherit_privileges: true,
            default_role_all: true,
            ..Default::default()
        },
        provenance: Some(CatalogProvenance {
            source_object: "catalog.principals".to_string(),
            query_or_api: "SELECT principals".to_string(),
            observed_at_utc: snap.captured_at_utc.clone(),
            raw_detail: None,
        }),
    });
}

fn add_role(snap: &mut SecuritySnapshot, name: &str, fixed: bool) {
    snap.principals.push(Principal {
        id: NativeId::new(name),
        display_name: name.to_string(),
        kind: PrincipalKind::Role,
        scope: snap.scope.clone(),
        attributes: PrincipalAttributes {
            inherit_privileges: true,
            is_fixed_role: fixed,
            ..Default::default()
        },
        provenance: None,
    });
}

fn add_schema_and_table(snap: &mut SecuritySnapshot, schema: &str, table: &str, owner: &str) {
    let schema_id = NativeId::new(format!("schema:{schema}"));
    if snap.resource(&schema_id).is_none() {
        snap.resources.push(Resource {
            id: schema_id.clone(),
            display_name: schema.to_string(),
            kind: ResourceKind::Schema,
            scope: snap.scope.clone(),
            parent: None,
            attributes: ResourceAttributes {
                owner: Some(NativeId::new(owner)),
                ..Default::default()
            },
            provenance: None,
        });
    }
    snap.resources.push(Resource {
        id: NativeId::new(format!("{schema}.{table}")),
        display_name: format!("{schema}.{table}"),
        kind: ResourceKind::Table,
        scope: snap.scope.clone(),
        parent: Some(schema_id),
        attributes: ResourceAttributes {
            owner: Some(NativeId::new(owner)),
            columns: vec![
                "Id".to_string(),
                "Salary".to_string(),
                "TenantId".to_string(),
            ],
            is_tenant_scoped: true,
            tenant_column: Some("TenantId".to_string()),
            ..Default::default()
        },
        provenance: None,
    });
}

fn make_grant(subject: &str, resource: &str, action: &str, effect: Effect) -> Grant {
    Grant {
        subject: NativeId::new(subject),
        resource: NativeId::new(resource),
        action: NativeAction::new(action),
        columns: Vec::new(),
        effect,
        grantor: Some(NativeId::new("dbo")),
        delegable: false,
        is_default_acl: false,
        is_future_grant: false,
        host_scope: None,
        condition: None,
        provenance: Some(CatalogProvenance {
            source_object: "sys.database_permissions".to_string(),
            query_or_api: "SELECT * FROM sys.database_permissions".to_string(),
            observed_at_utc: "2026-12-03T12:00:00Z".to_string(),
            raw_detail: None,
        }),
    }
}

struct MockProbeExecutor {
    lanes_seen: Arc<Mutex<Vec<Option<String>>>>,
    sql_seen: Arc<Mutex<Vec<String>>>,
    cancelled_tasks: Arc<AtomicUsize>,
    behavior: MockBehavior,
}

impl MockProbeExecutor {
    fn new(behavior: MockBehavior) -> Self {
        Self {
            lanes_seen: Arc::new(Mutex::new(Vec::new())),
            sql_seen: Arc::new(Mutex::new(Vec::new())),
            cancelled_tasks: Arc::new(AtomicUsize::new(0)),
            behavior,
        }
    }
}

#[derive(Clone)]
enum MockBehavior {
    Rows(Vec<Vec<CellValue>>),
    /// The probe batch fails with this message; later calls (cleanup) succeed.
    FailFirst(String),
}

#[async_trait]
impl QueryExecutor for MockProbeExecutor {
    async fn execute(
        &self,
        profile: &ConnectionProfile,
        sql: &str,
        batch_size: usize,
    ) -> StudioResult<QueryHandle> {
        self.execute_in_session(profile, None, sql, batch_size)
            .await
    }

    async fn execute_in_session(
        &self,
        _profile: &ConnectionProfile,
        lane: Option<&str>,
        sql: &str,
        _batch_size: usize,
    ) -> StudioResult<QueryHandle> {
        self.lanes_seen
            .lock()
            .unwrap()
            .push(lane.map(ToString::to_string));
        let first_call = {
            let mut seen = self.sql_seen.lock().unwrap();
            seen.push(sql.to_string());
            seen.len() == 1
        };
        let (tx, rx) = tokio::sync::mpsc::channel(8);
        let behavior = match &self.behavior {
            MockBehavior::FailFirst(_) if !first_call => MockBehavior::Rows(Vec::new()),
            other => other.clone(),
        };
        tokio::spawn(async move {
            match behavior {
                MockBehavior::Rows(rows) => {
                    let _ = tx
                        .send(QueryEvent::ResultSet {
                            index: 0,
                            columns: vec![ResultColumn {
                                name: "probe".to_string(),
                                data_type: "int".to_string(),
                                nullable: false,
                            }],
                        })
                        .await;
                    if !rows.is_empty() {
                        let _ = tx.send(QueryEvent::Rows { index: 0, rows }).await;
                    }
                    let _ = tx.send(QueryEvent::Completed { elapsed_ms: 1 }).await;
                }
                MockBehavior::FailFirst(msg) => {
                    let _ = tx.send(QueryEvent::Error { message: msg }).await;
                }
            }
        });
        Ok(QueryHandle {
            task_id: "mock-task-1".to_string(),
            events: rx,
        })
    }

    async fn cancel(&self, _task_id: &str) -> StudioResult<()> {
        self.cancelled_tasks.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

fn dummy_profile(db: DatabaseType) -> ConnectionProfile {
    let mut p = ConnectionProfile::sql_login(
        "test-conn",
        "127.0.0.1",
        "auditor",
        SecretRef {
            provider: SecretProvider::InMemory,
            key: "k".to_string(),
        },
    );
    p.database_type = db;
    p.database = Some("appdb".to_string());
    p
}

// AC01: Direct grant -> Allowed with grant provenance.
#[test]
fn ac01_direct_grant_allowed_with_provenance() {
    let mut snap = complete_snapshot(DatabaseType::SqlServer);
    add_user(&mut snap, "alice");
    add_schema_and_table(&mut snap, "HR", "Payroll", "dbo");
    snap.grants
        .push(make_grant("alice", "HR.Payroll", "SELECT", Effect::Allow));

    let adapter = adapter_for(DatabaseType::SqlServer);
    let dec = adapter.evaluate(&snap, &AccessRequest::new("alice", "HR.Payroll", "SELECT"));
    assert_eq!(dec.authorization, Outcome::Allowed);
    assert!(!dec.winning_paths.is_empty());
    assert!(
        dec.evidence
            .iter()
            .any(|e| e.source.contains("database_permissions") || !e.summary.is_empty())
    );
}

// AC02 & AC03: Transitive role grant + multiple alternate grant paths.
#[test]
fn ac02_ac03_transitive_and_alternate_grant_paths() {
    let mut snap = complete_snapshot(DatabaseType::SqlServer);
    add_user(&mut snap, "alice");
    add_role(&mut snap, "hr_analyst", false);
    add_role(&mut snap, "hr_reader", false);
    add_role(&mut snap, "audit_reader", false);
    add_schema_and_table(&mut snap, "HR", "Payroll", "dbo");

    snap.memberships.push(Membership {
        grantor: None,
        member: NativeId::new("alice"),
        role: NativeId::new("hr_analyst"),
        options: MembershipOptions::default(),
        provenance: None,
    });
    snap.memberships.push(Membership {
        grantor: None,
        member: NativeId::new("hr_analyst"),
        role: NativeId::new("hr_reader"),
        options: MembershipOptions::default(),
        provenance: None,
    });
    snap.memberships.push(Membership {
        grantor: None,
        member: NativeId::new("alice"),
        role: NativeId::new("audit_reader"),
        options: MembershipOptions::default(),
        provenance: None,
    });
    snap.grants.push(make_grant(
        "hr_reader",
        "HR.Payroll",
        "SELECT",
        Effect::Allow,
    ));
    snap.grants.push(make_grant(
        "audit_reader",
        "HR.Payroll",
        "SELECT",
        Effect::Allow,
    ));

    let adapter = adapter_for(DatabaseType::SqlServer);
    let dec = adapter.evaluate(&snap, &AccessRequest::new("alice", "HR.Payroll", "SELECT"));
    assert_eq!(dec.authorization, Outcome::Allowed);
    assert!(
        dec.winning_paths.len() + dec.alternate_paths.len() >= 2,
        "expected both transitive and alternate grant paths"
    );
    assert!(
        dec.winning_paths
            .iter()
            .chain(dec.alternate_paths.iter())
            .any(|p| p.chain.len() == 3)
    );

    // AC03: Revoking one path preserves access via the remaining role path.
    let overlay = apply_hypothetical_overlay(
        &snap,
        &[HypotheticalChange::RevokePrivilege {
            subject: NativeId::new("audit_reader"),
            resource: NativeId::new("HR.Payroll"),
            action: NativeAction::new("SELECT"),
            columns: Vec::new(),
        }],
    );
    let after = adapter.evaluate(
        &overlay,
        &AccessRequest::new("alice", "HR.Payroll", "SELECT"),
    );
    assert_eq!(after.authorization, Outcome::Allowed);
}

// AC04: Membership cycle in imported facts -> Terminates and flags cycle.
#[test]
fn ac04_membership_cycle_terminates_and_flags_cycle() {
    let mut snap = complete_snapshot(DatabaseType::Postgres);
    add_role(&mut snap, "role_a", false);
    add_role(&mut snap, "role_b", false);
    add_role(&mut snap, "role_c", false);
    add_schema_and_table(&mut snap, "public", "accounts", "postgres");

    for (m, r) in [
        ("role_a", "role_b"),
        ("role_b", "role_c"),
        ("role_c", "role_a"),
    ] {
        snap.memberships.push(Membership {
            grantor: None,
            member: NativeId::new(m),
            role: NativeId::new(r),
            options: MembershipOptions::default(),
            provenance: None,
        });
    }
    let closure = snap.membership_closure(&NativeId::new("role_a"), &SessionContext::default());
    assert!(!closure.cycles.is_empty(), "cycle must be detected");

    let adapter = adapter_for(DatabaseType::Postgres);
    let dec = adapter.evaluate(
        &snap,
        &AccessRequest::new("role_a", "public.accounts", "SELECT"),
    );
    assert!(dec.cycle_detected);
}

// AC05: Missing permission metadata -> Unknown, not automatically denied.
#[test]
fn ac05_missing_permission_metadata_yields_unknown() {
    let mut snap = complete_snapshot(DatabaseType::SqlServer);
    add_user(&mut snap, "alice");
    add_schema_and_table(&mut snap, "HR", "Payroll", "dbo");
    snap.completeness.insert(
        EvidenceCategory::ObjectPermissions,
        EvidenceCompleteness::Unavailable {
            reason: "Collector lacks VIEW DATABASE STATE / catalog access".to_string(),
        },
    );

    let adapter = adapter_for(DatabaseType::SqlServer);
    let dec = adapter.evaluate(&snap, &AccessRequest::new("alice", "HR.Payroll", "SELECT"));
    assert_eq!(dec.authorization, Outcome::Unknown);
}

// AC06 & AC07: SQL Server role DENY overrides direct GRANT, while documented column GRANT vs table DENY / table GRANT vs column DENY precedence is honored.
#[test]
fn ac06_ac07_sqlserver_deny_precedence_and_column_exception() {
    let mut snap = complete_snapshot(DatabaseType::SqlServer);
    add_user(&mut snap, "alice");
    add_role(&mut snap, "blocked_role", false);
    add_schema_and_table(&mut snap, "HR", "Payroll", "dbo");
    snap.memberships.push(Membership {
        grantor: None,
        member: NativeId::new("alice"),
        role: NativeId::new("blocked_role"),
        options: MembershipOptions::default(),
        provenance: None,
    });
    snap.grants
        .push(make_grant("alice", "HR.Payroll", "SELECT", Effect::Allow));
    snap.grants.push(make_grant(
        "blocked_role",
        "HR.Payroll",
        "SELECT",
        Effect::Deny,
    ));

    let adapter = adapter_for(DatabaseType::SqlServer);
    // AC06: Role DENY overrides direct table GRANT on SQL Server.
    let dec_table = adapter.evaluate(&snap, &AccessRequest::new("alice", "HR.Payroll", "SELECT"));
    assert_eq!(dec_table.authorization, Outcome::Denied);
    assert!(!dec_table.rejected_paths.is_empty());

    // AC07: A column-level GRANT overrides a table-level DENY only when both are held by
    // the same principal (verified live on SQL Server 2022); a role's DENY still wins.
    let mut col_grant = make_grant("alice", "HR.Payroll", "SELECT", Effect::Allow);
    col_grant.columns = vec!["Id".to_string()];
    snap.grants.push(col_grant);
    let dec_col = adapter.evaluate(
        &snap,
        &AccessRequest::new("alice", "HR.Payroll", "SELECT").with_column("Id"),
    );
    assert_eq!(dec_col.authorization, Outcome::Denied);
    add_user(&mut snap, "carol");
    snap.grants
        .push(make_grant("carol", "HR.Payroll", "SELECT", Effect::Deny));
    let mut carol_col = make_grant("carol", "HR.Payroll", "SELECT", Effect::Allow);
    carol_col.columns = vec!["Id".to_string()];
    snap.grants.push(carol_col);
    let dec_same = adapter.evaluate(
        &snap,
        &AccessRequest::new("carol", "HR.Payroll", "SELECT").with_column("Id"),
    );
    assert_eq!(dec_same.authorization, Outcome::Allowed);
}

// AC08: SQL Server fixed role privilege -> Implicit authority explained.
#[test]
fn ac08_sqlserver_fixed_role_implicit_authority() {
    let mut snap = complete_snapshot(DatabaseType::SqlServer);
    add_user(&mut snap, "reader_user");
    add_role(&mut snap, "db_datareader", true);
    add_schema_and_table(&mut snap, "HR", "Payroll", "dbo");
    snap.memberships.push(Membership {
        grantor: None,
        member: NativeId::new("reader_user"),
        role: NativeId::new("db_datareader"),
        options: MembershipOptions::default(),
        provenance: None,
    });

    let adapter = adapter_for(DatabaseType::SqlServer);
    let dec = adapter.evaluate(
        &snap,
        &AccessRequest::new("reader_user", "HR.Payroll", "SELECT"),
    );
    assert_eq!(dec.authorization, Outcome::Allowed);
    assert!(
        dec.winning_paths
            .iter()
            .any(|p| p.explanation.contains("db_datareader")
                || p.chain.contains(&NativeId::new("db_datareader")))
    );
}

// AC09: SQL Server ownership chain vs dynamic SQL -> Distinct outcomes / uncertainty.
#[test]
fn ac09_sqlserver_ownership_chaining_vs_dynamic_sql() {
    let mut snap = complete_snapshot(DatabaseType::SqlServer);
    add_user(&mut snap, "caller");
    add_schema_and_table(&mut snap, "HR", "Payroll", "dbo");

    snap.resources.push(Resource {
        id: NativeId::new("HR.GetPayrollChained"),
        display_name: "HR.GetPayrollChained".to_string(),
        kind: ResourceKind::Procedure,
        scope: snap.scope.clone(),
        parent: Some(NativeId::new("schema:HR")),
        attributes: ResourceAttributes {
            owner: Some(NativeId::new("dbo")),
            security_mode: Some(ExecutionSecurityMode::OwnerChained),
            dependencies: vec![NativeId::new("HR.Payroll")],
            has_dynamic_sql: false,
            ..Default::default()
        },
        provenance: None,
    });
    snap.resources.push(Resource {
        id: NativeId::new("HR.GetPayrollDynamic"),
        display_name: "HR.GetPayrollDynamic".to_string(),
        kind: ResourceKind::Procedure,
        scope: snap.scope.clone(),
        parent: Some(NativeId::new("schema:HR")),
        attributes: ResourceAttributes {
            owner: Some(NativeId::new("dbo")),
            security_mode: Some(ExecutionSecurityMode::OwnerChained),
            dependencies: vec![NativeId::new("HR.Payroll")],
            has_dynamic_sql: true,
            ..Default::default()
        },
        provenance: None,
    });
    snap.grants.push(make_grant(
        "caller",
        "HR.GetPayrollChained",
        "EXECUTE",
        Effect::Allow,
    ));
    snap.grants.push(make_grant(
        "caller",
        "HR.GetPayrollDynamic",
        "EXECUTE",
        Effect::Allow,
    ));

    let adapter = adapter_for(DatabaseType::SqlServer);
    let dec_chained = adapter.evaluate(
        &snap,
        &AccessRequest::new("caller", "HR.GetPayrollChained", "EXECUTE"),
    );
    let dec_dyn = adapter.evaluate(
        &snap,
        &AccessRequest::new("caller", "HR.GetPayrollDynamic", "EXECUTE"),
    );
    assert_eq!(dec_chained.authorization, Outcome::Allowed);
    assert!(
        dec_dyn
            .limitations
            .iter()
            .any(|l| l.to_ascii_lowercase().contains("dynamic sql")),
        "dynamic SQL must emit explicit ownership-chain break warning"
    );
}

// AC10 & AC12: SQL Server RLS filter vs block + masked/Always Encrypted column outcomes.
#[test]
fn ac10_ac12_sqlserver_rls_filter_vs_block_and_column_masks() {
    let mut snap = demo_sqlserver_snapshot();
    snap.grants
        .push(make_grant("alice", "HR.Payroll", "INSERT", Effect::Allow));
    let adapter = adapter_for(DatabaseType::SqlServer);

    let mut session = SessionContext::default();
    session
        .attributes
        .insert("TenantId".to_string(), "t1".to_string());
    let read_dec = adapter.evaluate(
        &snap,
        &AccessRequest::new("alice", "HR.Payroll", "SELECT")
            .with_column("TaxId")
            .with_session(session.clone()),
    );
    assert_eq!(read_dec.authorization, Outcome::Allowed);
    assert_eq!(read_dec.row_access, DataOutcome::FilteredRows);
    assert!(
        matches!(
            read_dec.column_access,
            DataOutcome::Masked | DataOutcome::Encrypted
        ),
        "TaxId column should carry mask or encryption transformation"
    );

    let write_dec = adapter.evaluate(
        &snap,
        &AccessRequest::new("alice", "HR.Payroll", "INSERT").with_session(session),
    );
    assert!(
        !write_dec.applied_policies.is_empty(),
        "RLS filter/block predicates must be reported on write paths"
    );
}

// AC11, AC41, AC51: Ephemeral probe failure/timeout/0-row behavior without pool contamination.
#[tokio::test]
async fn ac11_ac41_ac51_ephemeral_probe_isolation_timeout_and_zero_rows() {
    let snap = demo_sqlserver_snapshot();
    let adapter = adapter_for(DatabaseType::SqlServer);
    let profile = dummy_profile(DatabaseType::SqlServer);
    let approval = ProbeApproval {
        approved_by_user: true,
        allow_impersonation: true,
        isolated_sandbox_confirmed_for_writes: false,
        is_production_connection: false,
    };

    // AC51: Probe succeeds with 0 rows -> Allowed authorization + NoRows visibility, session disposed.
    let exec_zero = MockProbeExecutor::new(MockBehavior::Rows(Vec::new()));
    let lanes = exec_zero.lanes_seen.clone();
    let res_zero = execute_authorized_probe(
        adapter.as_ref(),
        &exec_zero,
        &profile,
        &snap,
        &AccessRequest::new("alice", "HR.Payroll", "SELECT"),
        ProbeKind::BoundedRead,
        &approval,
        None,
        &CancelToken::new(),
    )
    .await
    .expect("zero-row bounded read succeeds");
    assert_eq!(res_zero.authorization_outcome, Outcome::Allowed);
    assert_eq!(res_zero.row_outcome, DataOutcome::NoRows);
    assert_eq!(res_zero.observed_row_count, 0);
    assert!(res_zero.session_disposed);
    assert!(
        lanes.lock().unwrap().iter().all(|l| l
            .as_deref()
            .is_some_and(|l| l.starts_with(PROBE_LANE_PREFIX))),
        "every probe call must use the isolated ephemeral lane"
    );

    // AC11: The impersonation statement fails mid-batch. The probe must surface the error, still
    // run REVERT as its own step on the same ephemeral lane, and never hand the lane to a pool.
    let exec_fail = MockProbeExecutor::new(MockBehavior::FailFirst(
        "Cannot execute as the database principal 'alice'.".to_string(),
    ));
    let res_failed = execute_authorized_probe(
        adapter.as_ref(),
        &exec_fail,
        &profile,
        &snap,
        &AccessRequest::new("alice", "HR.Payroll", "SELECT"),
        ProbeKind::BoundedRead,
        &approval,
        None,
        &CancelToken::new(),
    )
    .await;
    match &res_failed {
        Err(ProbeError::ExecutionFailed { detail }) => {
            assert!(detail.contains("Cannot execute as"), "{detail}")
        }
        other => panic!("impersonation failure must surface as ExecutionFailed, got {other:?}"),
    }
    let fail_sql = exec_fail.sql_seen.lock().unwrap().clone();
    let fail_lanes = exec_fail.lanes_seen.lock().unwrap().clone();
    assert_eq!(
        fail_sql.len(),
        2,
        "probe batch then a separate cleanup step: {fail_sql:?}"
    );
    assert!(fail_sql[0].contains("EXECUTE AS USER"));
    assert!(
        !fail_sql[0].contains("REVERT"),
        "cleanup must not ride in the failing batch"
    );
    assert_eq!(fail_sql[1].trim(), "REVERT");
    assert_eq!(
        fail_lanes[0], fail_lanes[1],
        "cleanup runs on the probe's own lane"
    );
    let lane = fail_lanes[0].clone().expect("probe lane");
    assert!(lane.starts_with(PROBE_LANE_PREFIX));
    // Physical disposal: a warm pool never keeps a client checked in under that lane.
    let pool: WarmPool<u32> = WarmPool::new();
    let key = WarmPool::<u32>::pool_key(Some(&lane), &profile);
    pool.checkin(key.clone(), 7);
    assert_eq!(
        pool.idle_len(),
        0,
        "ephemeral probe lane must never be pooled"
    );
    assert!(pool.checkout(&key).is_none());

    // AC41: Cancel during probe -> task cancelled immediately, no pool contamination.
    let cancel_tok = CancelToken::new();
    cancel_tok.cancel();
    let exec_hang = MockProbeExecutor::new(MockBehavior::Rows(vec![vec![CellValue::I64(1)]]));
    let cancelled = execute_authorized_probe(
        adapter.as_ref(),
        &exec_hang,
        &profile,
        &snap,
        &AccessRequest::new("alice", "HR.Payroll", "SELECT"),
        ProbeKind::BoundedRead,
        &approval,
        None,
        &cancel_tok,
    )
    .await;
    assert!(matches!(cancelled, Err(ProbeError::Cancelled)));
    assert!(exec_hang.cancelled_tasks.load(Ordering::SeqCst) >= 1);
}

// AC13..AC19: PostgreSQL schema USAGE, role activation vs INHERIT, empty RLS default deny,
// permissive/restrictive combination, owner/FORCE RLS/BYPASSRLS, USING vs WITH CHECK, default ACLs.
#[test]
fn ac13_to_ac19_postgresql_authorization_and_rls_semantics() {
    let mut snap = complete_snapshot(DatabaseType::Postgres);
    add_user(&mut snap, "alice");
    add_user(&mut snap, "table_owner");
    add_user(&mut snap, "bypasser");
    snap.principals
        .iter_mut()
        .find(|p| p.id == NativeId::new("bypasser"))
        .unwrap()
        .attributes
        .bypass_rls = true;

    add_role(&mut snap, "activatable_admin", false);
    add_schema_and_table(&mut snap, "app", "invoices", "table_owner");

    // Non-inherited role membership requiring SET ROLE (AC14).
    snap.memberships.push(Membership {
        grantor: None,
        member: NativeId::new("alice"),
        role: NativeId::new("activatable_admin"),
        options: MembershipOptions {
            inherit: false,
            can_set_role: true,
            admin_option: false,
            default_active: false,
        },
        provenance: None,
    });
    snap.grants
        .push(make_grant("alice", "app.invoices", "SELECT", Effect::Allow));
    snap.grants
        .push(make_grant("alice", "app.invoices", "INSERT", Effect::Allow));
    snap.grants.push(make_grant(
        "activatable_admin",
        "schema:app",
        "USAGE",
        Effect::Allow,
    ));
    // After SET ROLE only the target role's privileges apply, so it needs its own SELECT.
    snap.grants.push(make_grant(
        "activatable_admin",
        "app.invoices",
        "SELECT",
        Effect::Allow,
    ));

    let adapter = adapter_for(DatabaseType::Postgres);

    // AC13 & AC14: Table grant without schema USAGE (since activatable_admin is not inherited) -> Denied!
    let no_usage = adapter.evaluate(
        &snap,
        &AccessRequest::new("alice", "app.invoices", "SELECT"),
    );
    assert_eq!(no_usage.authorization, Outcome::Denied);
    assert!(!no_usage.activatable_roles.is_empty());

    // Activating the role via session SET ROLE satisfies schema USAGE (AC14).
    let active_sess = SessionContext {
        activated_roles: Some(vec![NativeId::new("activatable_admin")]),
        ..Default::default()
    };
    let with_role = adapter.evaluate(
        &snap,
        &AccessRequest::new("alice", "app.invoices", "SELECT").with_session(active_sess),
    );
    assert_eq!(with_role.authorization, Outcome::Allowed);

    // Grant direct schema USAGE to alice and bypasser for RLS tests.
    snap.grants
        .push(make_grant("alice", "schema:app", "USAGE", Effect::Allow));
    snap.grants
        .push(make_grant("bypasser", "schema:app", "USAGE", Effect::Allow));
    snap.grants.push(make_grant(
        "bypasser",
        "app.invoices",
        "SELECT",
        Effect::Allow,
    ));

    // AC15: Enable RLS with zero policies -> default row denial (`NoRows`).
    snap.resources
        .iter_mut()
        .find(|r| r.id == NativeId::new("app.invoices"))
        .unwrap()
        .attributes
        .rls_enabled = true;
    let empty_rls = adapter.evaluate(
        &snap,
        &AccessRequest::new("alice", "app.invoices", "SELECT"),
    );
    assert_eq!(empty_rls.authorization, Outcome::Allowed);
    assert_eq!(empty_rls.row_access, DataOutcome::NoRows);

    // AC17: Owner bypasses RLS when FORCE RLS is false; BYPASSRLS bypasses even when FORCE RLS is true.
    let owner_dec = adapter.evaluate(
        &snap,
        &AccessRequest::new("table_owner", "app.invoices", "SELECT"),
    );
    assert_eq!(owner_dec.row_access, DataOutcome::FullRows);

    snap.resources
        .iter_mut()
        .find(|r| r.id == NativeId::new("app.invoices"))
        .unwrap()
        .attributes
        .force_rls = true;
    let forced_owner = adapter.evaluate(
        &snap,
        &AccessRequest::new("table_owner", "app.invoices", "SELECT"),
    );
    assert_eq!(forced_owner.row_access, DataOutcome::NoRows);
    let bypass_dec = adapter.evaluate(
        &snap,
        &AccessRequest::new("bypasser", "app.invoices", "SELECT"),
    );
    assert_eq!(bypass_dec.row_access, DataOutcome::FullRows);

    // AC16 & AC18: Permissive OR + Restrictive AND + USING vs WITH CHECK differentiation.
    snap.policies.push(PolicyRule {
        id: NativeId::new("pol_perm"),
        name: "pol_perm".to_string(),
        resource: NativeId::new("app.invoices"),
        enabled: true,
        modality: PolicyModality::Permissive,
        command: PolicyCommand::All,
        sql_server_kind: None,
        target_roles: Vec::new(),
        using_predicate: Some("TenantId = current_setting('app.tenant_id', true)".to_string()),
        check_predicate: Some("TenantId = 't1'".to_string()),
        context_requirements: vec!["app.tenant_id".to_string()],
        provenance: None,
    });
    snap.policies.push(PolicyRule {
        id: NativeId::new("pol_restr"),
        name: "pol_restr".to_string(),
        resource: NativeId::new("app.invoices"),
        enabled: true,
        modality: PolicyModality::Restrictive,
        command: PolicyCommand::All,
        sql_server_kind: None,
        target_roles: Vec::new(),
        using_predicate: Some("Salary < 500000".to_string()),
        check_predicate: Some("Salary < 200000".to_string()),
        context_requirements: Vec::new(),
        provenance: None,
    });

    let mut t1_sess = SessionContext::default();
    t1_sess
        .attributes
        .insert("app.tenant_id".to_string(), "t1".to_string());
    let base = adapter.evaluate(
        &snap,
        &AccessRequest::new("alice", "app.invoices", "INSERT").with_session(t1_sess.clone()),
    );
    let mut existing = BTreeMap::new();
    existing.insert(
        "TenantId".to_string(),
        PredicateValue::Text("t1".to_string()),
    );
    existing.insert("Salary".to_string(), PredicateValue::Int(150_000));
    let mut proposed = existing.clone();
    proposed.insert("Salary".to_string(), PredicateValue::Int(250_000));
    let sc = PolicyLabScenario {
        id: "pg-using-vs-check".to_string(),
        name: "USING passes, WITH CHECK rejects".to_string(),
        description: "Differentiates USING from WITH CHECK".to_string(),
        principal: NativeId::new("alice"),
        resource: NativeId::new("app.invoices"),
        action: NativeAction::new("UPDATE"),
        session: t1_sess,
        synthetic_existing_row: existing,
        synthetic_proposed_row: Some(proposed),
        expected_visibility: Some(PredicateEval::True),
        expected_write_acceptance: Some(PredicateEval::False),
    };
    let lab = run_policy_lab_scenario(&snap, &base, &sc);
    assert_eq!(lab.row_visibility, PredicateEval::True);
    assert_eq!(lab.write_acceptance, Some(PredicateEval::False));
    assert!(lab.matched_expectations);

    // AC19: Default ACL grant (`is_default_acl = true`) applies only to future objects, not existing tables.
    add_user(&mut snap, "bob");
    snap.grants
        .push(make_grant("bob", "schema:app", "USAGE", Effect::Allow));
    let mut def_acl = make_grant("bob", "app.invoices", "SELECT", Effect::Allow);
    def_acl.is_default_acl = true;
    snap.grants.push(def_acl);
    let bob_dec = adapter.evaluate(&snap, &AccessRequest::new("bob", "app.invoices", "SELECT"));
    assert_eq!(bob_dec.authorization, Outcome::Denied);
}

// AC20, AC21: MySQL distinct user@host, active/inactive roles + partial revoke.
#[test]
fn ac20_ac21_mysql_distinct_accounts_active_roles_and_partial_revoke() {
    let mut snap = complete_snapshot(DatabaseType::MySql);
    snap.engine_version = EngineVersion {
        raw: "8.0.36".to_string(),
        major: Some(8),
        minor: Some(0),
        edition: None,
        is_managed_cloud: false,
    };
    snap.config.mysql_partial_revokes = true;

    for (acct, host, def_roles) in [
        (
            "'app'@'10.0.0.5'",
            "10.0.0.5",
            vec![NativeId::new("'r_read'@'%'")],
        ),
        ("'app'@'%'", "%", Vec::new()),
    ] {
        snap.principals.push(Principal {
            id: NativeId::new(acct),
            display_name: acct.to_string(),
            kind: PrincipalKind::DatabaseUser,
            scope: snap.scope.clone(),
            attributes: PrincipalAttributes {
                can_login: true,
                inherit_privileges: true,
                host_pattern: Some(host.to_string()),
                default_roles: def_roles,
                default_role_all: false,
                ..Default::default()
            },
            provenance: None,
        });
    }
    add_role(&mut snap, "'r_read'@'%'", false);
    add_role(&mut snap, "'r_write'@'%'", false);
    add_schema_and_table(&mut snap, "sales", "orders", "root");

    for r in ["'r_read'@'%'", "'r_write'@'%'"] {
        snap.memberships.push(Membership {
            grantor: None,
            member: NativeId::new("'app'@'10.0.0.5'"),
            role: NativeId::new(r),
            options: MembershipOptions {
                inherit: r == "'r_read'@'%'",
                can_set_role: true,
                admin_option: false,
                default_active: r == "'r_read'@'%'",
            },
            provenance: None,
        });
    }
    snap.grants.push(make_grant(
        "'r_read'@'%'",
        "sales.orders",
        "SELECT",
        Effect::Allow,
    ));
    snap.grants.push(make_grant(
        "'r_write'@'%'",
        "sales.orders",
        "INSERT",
        Effect::Allow,
    ));

    let mysql = adapter_for(DatabaseType::MySql);
    // AC20: Same username with different host ('app'@'%' vs 'app'@'10.0.0.5') are distinct principals.
    assert_eq!(
        mysql
            .evaluate(
                &snap,
                &AccessRequest::new("'app'@'10.0.0.5'", "sales.orders", "SELECT")
            )
            .authorization,
        Outcome::Allowed
    );
    assert_eq!(
        mysql
            .evaluate(
                &snap,
                &AccessRequest::new("'app'@'%'", "sales.orders", "SELECT")
            )
            .authorization,
        Outcome::Denied
    );

    // AC21: Inactive role ('r_write'@'%') is not active until activated (CONDITIONAL on SET ROLE);
    // partial_revoke blocks global grant.
    assert_eq!(
        mysql
            .evaluate(
                &snap,
                &AccessRequest::new("'app'@'10.0.0.5'", "sales.orders", "INSERT")
            )
            .authorization,
        Outcome::Conditional
    );
    snap.resources.push(Resource {
        id: NativeId::new("*.*"),
        display_name: "*.*".to_string(),
        kind: ResourceKind::Server,
        scope: snap.scope.clone(),
        parent: None,
        attributes: Default::default(),
        provenance: None,
    });
    snap.grants
        .push(make_grant("'app'@'%'", "*.*", "SELECT", Effect::Allow));
    snap.grants.push(make_grant(
        "'app'@'%'",
        "schema:sales",
        "SELECT",
        Effect::Revoke,
    ));
    assert_eq!(
        mysql
            .evaluate(
                &snap,
                &AccessRequest::new("'app'@'%'", "sales.orders", "SELECT")
            )
            .authorization,
        Outcome::Denied
    );

    // AC22: covered by `ac22_mariadb_single_active_role_differs_from_mysql_multi_role`.
}

/// Same account, roles and grants loaded as a MySQL or a MariaDB snapshot.
fn role_activation_fixture(db: DatabaseType, version: &str) -> SecuritySnapshot {
    let mut snap = complete_snapshot(db);
    snap.engine_version = EngineVersion::parse(version, None, false);
    snap.principals.push(Principal {
        id: NativeId::new("'app'@'%'"),
        display_name: "'app'@'%'".to_string(),
        kind: PrincipalKind::DatabaseUser,
        scope: snap.scope.clone(),
        attributes: PrincipalAttributes {
            can_login: true,
            inherit_privileges: true,
            host_pattern: Some("%".to_string()),
            ..Default::default()
        },
        provenance: None,
    });
    add_role(&mut snap, "r_read", false);
    add_role(&mut snap, "r_write", false);
    add_schema_and_table(&mut snap, "sales", "orders", "root");
    for r in ["r_read", "r_write"] {
        snap.memberships.push(Membership {
            grantor: None,
            member: NativeId::new("'app'@'%'"),
            role: NativeId::new(r),
            options: MembershipOptions {
                inherit: true,
                can_set_role: true,
                admin_option: false,
                default_active: false,
            },
            provenance: None,
        });
    }
    snap.grants.push(make_grant(
        "r_read",
        "sales.orders",
        "SELECT",
        Effect::Allow,
    ));
    snap.grants.push(make_grant(
        "r_write",
        "sales.orders",
        "INSERT",
        Effect::Allow,
    ));
    snap
}

// AC22: MariaDB role behavior differs from MySQL. With the same facts and `SET ROLE r_read,
// r_write` requested, MySQL 8 activates both roles while MariaDB activates only one.
#[test]
fn ac22_mariadb_single_active_role_differs_from_mysql_multi_role() {
    let session = SessionContext {
        activated_roles: Some(vec![NativeId::new("r_read"), NativeId::new("r_write")]),
        ..Default::default()
    };
    let insert = AccessRequest::new("'app'@'%'", "sales.orders", "INSERT").with_session(session);

    let mysql_snap = role_activation_fixture(DatabaseType::MySql, "8.4.3");
    let mysql = adapter_for(DatabaseType::MySql);
    let mysql_dec = mysql.evaluate(&mysql_snap, &insert);
    assert_eq!(mysql_dec.authorization, Outcome::Allowed);
    assert!(mysql_dec.active_roles.contains(&NativeId::new("r_write")));

    let maria_snap = role_activation_fixture(DatabaseType::MariaDb, "11.4.2-MariaDB");
    let mariadb = adapter_for(DatabaseType::MariaDb);
    assert_eq!(mariadb.adapter_name(), "mariadb");
    let maria_dec = mariadb.evaluate(&maria_snap, &insert);
    assert_eq!(maria_dec.authorization, Outcome::Denied);
    assert!(maria_dec.active_roles.contains(&NativeId::new("r_read")));
    assert!(!maria_dec.active_roles.contains(&NativeId::new("r_write")));
    assert!(
        maria_dec
            .limitations
            .iter()
            .any(|l| l.contains("single role")),
        "{:?}",
        maria_dec.limitations
    );
}

// AC23, AC24, AC25: Oracle CURRENT_SCHEMA no elevation, definer vs invoker roles-disabled, VPD context unavailable -> Conditional.
#[test]
fn ac23_ac24_ac25_oracle_current_schema_definer_roles_and_vpd() {
    let mut snap = complete_snapshot(DatabaseType::Oracle);
    add_user(&mut snap, "APP_USER");
    add_user(&mut snap, "HR");
    add_role(&mut snap, "HR_SELECT_ROLE", false);
    add_schema_and_table(&mut snap, "HR", "EMPLOYEES", "HR");

    // HR holds SELECT on another schema's table ONLY via a role, not a direct grant.
    add_schema_and_table(&mut snap, "FIN", "LEDGER", "FIN");
    snap.memberships.push(Membership {
        grantor: None,
        member: NativeId::new("HR"),
        role: NativeId::new("HR_SELECT_ROLE"),
        options: MembershipOptions::default(),
        provenance: None,
    });
    snap.grants.push(make_grant(
        "HR_SELECT_ROLE",
        "FIN.LEDGER",
        "SELECT",
        Effect::Allow,
    ));

    let oracle = adapter_for(DatabaseType::Oracle);
    // AC23: Changing CURRENT_SCHEMA to HR never elevates APP_USER's identity.
    let sess = SessionContext {
        current_schema: Some("HR".to_string()),
        ..Default::default()
    };
    let dec_cs = oracle.evaluate(
        &snap,
        &AccessRequest::new("APP_USER", "HR.EMPLOYEES", "SELECT").with_session(sess),
    );
    assert_eq!(dec_cs.authorization, Outcome::Denied);

    // AC24: Definer-rights PL/SQL unit (`roles_disabled = true`) cannot rely on HR's role-based grant on FIN.LEDGER.
    snap.resources.push(Resource {
        id: NativeId::new("HR.READ_LEDGER_PROC"),
        display_name: "HR.READ_LEDGER_PROC".to_string(),
        kind: ResourceKind::Procedure,
        scope: snap.scope.clone(),
        parent: Some(NativeId::new("schema:HR")),
        attributes: ResourceAttributes {
            owner: Some(NativeId::new("HR")),
            security_mode: Some(ExecutionSecurityMode::Definer {
                run_as: NativeId::new("HR"),
                roles_disabled: true,
            }),
            dependencies: vec![NativeId::new("FIN.LEDGER")],
            ..Default::default()
        },
        provenance: None,
    });
    snap.grants.push(make_grant(
        "APP_USER",
        "HR.READ_LEDGER_PROC",
        "EXECUTE",
        Effect::Allow,
    ));
    let definer_dec = oracle.evaluate(
        &snap,
        &AccessRequest::new("APP_USER", "HR.READ_LEDGER_PROC", "EXECUTE"),
    );
    assert_eq!(definer_dec.authorization, Outcome::Denied);
    assert!(
        definer_dec
            .prerequisites
            .iter()
            .any(|p| p.resource == NativeId::new("FIN.LEDGER") && p.outcome == Outcome::Denied),
        "definer prerequisite on FIN.LEDGER must be shown as denied: {:?}",
        definer_dec.prerequisites
    );
    // The same unit becomes executable once the definer holds a direct (non-role) grant.
    let mut direct = snap.clone();
    direct
        .grants
        .push(make_grant("HR", "FIN.LEDGER", "SELECT", Effect::Allow));
    assert_eq!(
        oracle
            .evaluate(
                &direct,
                &AccessRequest::new("APP_USER", "HR.READ_LEDGER_PROC", "EXECUTE"),
            )
            .authorization,
        Outcome::Allowed
    );

    // AC25: Oracle VPD policy with unavailable SYS_CONTEXT -> Unknown row visibility. The SELECT
    // privilege itself is held, so authorization stays Allowed; only the rows depend on context.
    snap.grants.push(make_grant(
        "APP_USER",
        "HR.EMPLOYEES",
        "SELECT",
        Effect::Allow,
    ));
    snap.policies.push(PolicyRule {
        id: NativeId::new("HR.VPD_TENANT"),
        name: "VPD_TENANT".to_string(),
        resource: NativeId::new("HR.EMPLOYEES"),
        enabled: true,
        modality: PolicyModality::Restrictive,
        command: PolicyCommand::Select,
        sql_server_kind: None,
        target_roles: Vec::new(),
        using_predicate: Some("SYS_CONTEXT('APP_CTX', 'TENANT_ID') = TenantId".to_string()),
        check_predicate: None,
        context_requirements: vec!["APP_CTX.TENANT_ID".to_string()],
        provenance: None,
    });
    let vpd_dec = oracle.evaluate(
        &snap,
        &AccessRequest::new("APP_USER", "HR.EMPLOYEES", "SELECT"),
    );
    assert_eq!(vpd_dec.authorization, Outcome::Allowed);
    assert_eq!(vpd_dec.row_access, DataOutcome::Unknown);
    assert!(
        vpd_dec
            .limitations
            .iter()
            .any(|l| l.contains("APP_CTX.TENANT_ID")),
        "missing application context must be named: {:?}",
        vpd_dec.limitations
    );
}

// AC47 and AC48: unsupported engines fall back to Unknown with a warning, and partial external IAM
// evidence is flagged. The rest checks the AC26-AC29 semantics (secondary roles and future grants,
// separate row/mask outcomes, indirect read through an owner-rights view) on the PostgreSQL and
// SQL Server adapters as analogs; the warehouse engines themselves have no adapter yet.
#[test]
fn ac47_ac48_fallback_and_iam_with_warehouse_semantics_on_pg_and_sqlserver_analogs() {
    // AC47: Unsupported/unverified dialect (Snowflake, Databricks, CockroachDB) returns Unknown with explicit warning.
    for db in [
        DatabaseType::Snowflake,
        DatabaseType::Databricks,
        DatabaseType::CockroachDb,
    ] {
        let snap = complete_snapshot(db);
        let adapter = adapter_for(db);
        let caps = adapter.capabilities(&EngineVersion::default());
        assert!(!caps.warnings.is_empty(), "fallback adapter must warn");
        let dec = adapter.evaluate(
            &snap,
            &AccessRequest::new("analyst", "analytics.sales", "SELECT"),
        );
        assert_eq!(dec.authorization, Outcome::Unknown);
    }

    // AC26 analog (PostgreSQL): secondary roles (`secondary_roles_all`) & future grants (`is_future_grant`) separated from current grants.
    let mut snap = complete_snapshot(DatabaseType::Postgres);
    add_user(&mut snap, "analyst");
    add_role(&mut snap, "sec_role", false);
    add_schema_and_table(&mut snap, "mart", "revenue", "postgres");
    snap.memberships.push(Membership {
        grantor: None,
        member: NativeId::new("analyst"),
        role: NativeId::new("sec_role"),
        options: MembershipOptions {
            inherit: false,
            can_set_role: true,
            admin_option: false,
            default_active: false,
        },
        provenance: None,
    });
    snap.grants.push(make_grant(
        "sec_role",
        "schema:mart",
        "USAGE",
        Effect::Allow,
    ));
    let mut fut = make_grant("analyst", "mart.revenue", "SELECT", Effect::Allow);
    fut.is_future_grant = true;
    snap.grants.push(fut);
    let pg = adapter_for(DatabaseType::Postgres);
    assert_eq!(
        pg.evaluate(
            &snap,
            &AccessRequest::new("analyst", "mart.revenue", "SELECT")
        )
        .authorization,
        Outcome::Denied,
        "future grant must not grant access to existing object"
    );
    snap.grants.push(make_grant(
        "sec_role",
        "mart.revenue",
        "SELECT",
        Effect::Allow,
    ));
    let sec_sess = SessionContext {
        secondary_roles_all: true,
        ..Default::default()
    };
    assert_eq!(
        pg.evaluate(
            &snap,
            &AccessRequest::new("analyst", "mart.revenue", "SELECT").with_session(sec_sess)
        )
        .authorization,
        Outcome::Allowed
    );

    // AC27 analog (SQL Server): separate row access policy and column masking outcomes.
    let ss_snap = demo_sqlserver_snapshot();
    let ss = adapter_for(DatabaseType::SqlServer);
    let mut t1 = SessionContext::default();
    t1.attributes
        .insert("TenantId".to_string(), "t1".to_string());
    let combined = ss.evaluate(
        &ss_snap,
        &AccessRequest::new("alice", "HR.Payroll", "SELECT")
            .with_column("TaxId")
            .with_session(t1),
    );
    assert_eq!(combined.row_access, DataOutcome::FilteredRows);
    assert_ne!(combined.column_access, DataOutcome::FullRows);

    // AC28 analog (PostgreSQL): owner-rights view grants indirect read without a base-table grant.
    let mut av_snap = complete_snapshot(DatabaseType::Postgres);
    add_user(&mut av_snap, "viewer");
    add_user(&mut av_snap, "owner_u");
    add_schema_and_table(&mut av_snap, "raw", "events", "owner_u");
    av_snap.resources.push(Resource {
        id: NativeId::new("raw.events_summary"),
        display_name: "raw.events_summary".to_string(),
        kind: ResourceKind::View,
        scope: av_snap.scope.clone(),
        parent: Some(NativeId::new("schema:raw")),
        attributes: ResourceAttributes {
            owner: Some(NativeId::new("owner_u")),
            security_mode: Some(ExecutionSecurityMode::Definer {
                run_as: NativeId::new("owner_u"),
                roles_disabled: false,
            }),
            authorized_view_grants_base: true,
            dependencies: vec![NativeId::new("raw.events")],
            ..Default::default()
        },
        provenance: None,
    });
    av_snap
        .grants
        .push(make_grant("viewer", "schema:raw", "USAGE", Effect::Allow));
    av_snap.grants.push(make_grant(
        "viewer",
        "raw.events_summary",
        "SELECT",
        Effect::Allow,
    ));
    assert_eq!(
        pg.evaluate(
            &av_snap,
            &AccessRequest::new("viewer", "raw.events", "SELECT")
        )
        .authorization,
        Outcome::Denied
    );
    assert_eq!(
        pg.evaluate(
            &av_snap,
            &AccessRequest::new("viewer", "raw.events_summary", "SELECT")
        )
        .authorization,
        Outcome::Allowed
    );

    // AC48 (and AC29 analog on SQL Server): an unresolved external group yields partial evidence
    // that is flagged, never a false clean result.
    let mut ext_snap = complete_snapshot(DatabaseType::SqlServer);
    ext_snap.principals.push(Principal {
        id: NativeId::new("CONTOSO\\Developers"),
        display_name: "CONTOSO\\Developers".to_string(),
        kind: PrincipalKind::ExternalIdentity,
        scope: ext_snap.scope.clone(),
        attributes: PrincipalAttributes {
            external_membership_uncertain: true,
            ..Default::default()
        },
        provenance: None,
    });
    ext_snap.completeness.insert(
        EvidenceCategory::ExternalIam,
        EvidenceCompleteness::Partial {
            reason: "Microsoft Entra / AD group members are not visible from SQL catalogs"
                .to_string(),
        },
    );
    add_schema_and_table(&mut ext_snap, "dbo", "Projects", "dbo");
    let findings = evaluate_risk_findings(&ext_snap, &[], "2026-12-03T12:05:00Z", false);
    assert!(
        ext_snap.has_incomplete_discovery() && !findings.is_empty(),
        "partial external IAM visibility must be flagged"
    );

    // Type invariant only (not AC30/AC32/AC34 engine coverage): distinct native action names and
    // scopes never compare equal.
    assert_ne!(NativeAction::new("TRAVERSE"), NativeAction::new("READ"));
    assert_ne!(NativeAction::new("USE SCHEMA"), NativeAction::new("SELECT"));
    assert_ne!(
        ScopeId::server("c1", "cluster0"),
        ScopeId::database("c1", "analytics")
    );
}

// AC33: Redis permitted command (`GET`) on disallowed key (`~tenant_b:*`) -> Denied with pattern evidence.
#[test]
fn ac33_redis_permitted_command_on_disallowed_key_denied_with_pattern_evidence() {
    let snap = demo_redis_snapshot();
    let redis = adapter_for(DatabaseType::Redis);

    let allowed = redis.evaluate(
        &snap,
        &AccessRequest::new("cache_reader", "key:tenant_a:profile:1", "GET"),
    );
    assert_eq!(allowed.authorization, Outcome::Allowed);

    let denied = redis.evaluate(
        &snap,
        &AccessRequest::new("cache_reader", "key:tenant_b:profile:1", "GET"),
    );
    assert_eq!(denied.authorization, Outcome::Denied);
    assert!(
        denied
            .rejected_paths
            .iter()
            .any(|p| p.reason.contains("key") || p.reason.contains("pattern"))
            || denied
                .evidence
                .iter()
                .any(|e| e.summary.contains("tenant_a"))
    );
}

// AC35: SQLite / DuckDB native GRANT unsupported -> NotApplicable, not insecure by default.
#[test]
fn ac35_embedded_engines_return_not_applicable_not_false_risk() {
    for db in [
        DatabaseType::Sqlite,
        DatabaseType::DuckDb,
        DatabaseType::LibSql,
    ] {
        let snap = demo_snapshot_for(db);
        let adapter = adapter_for(db);
        let dec = adapter.evaluate(&snap, &AccessRequest::new("local", "main.items", "SELECT"));
        assert_eq!(dec.authorization, Outcome::NotApplicable);
    }
}

// AC36, AC37, AC38: Multi-tenant Policy Lab (Tenant A vs B, null/missing context, definer view cross-tenant warning).
#[test]
fn ac36_ac37_ac38_policy_lab_tenant_isolation_null_context_and_definer_bypass() {
    let mut snap = demo_postgres_snapshot();
    let pg = adapter_for(DatabaseType::Postgres);

    let suite = build_standard_tenant_scenarios(
        &NativeId::new("app.invoices"),
        "tenant_id",
        "app.tenant_id",
        &NativeId::new("api_worker"),
        Some(&NativeId::new("app_owner")),
        Some(&NativeId::new("postgres")),
    );
    assert!(suite.len() >= 6);

    let results: Vec<_> = suite
        .iter()
        .map(|sc| {
            let req =
                AccessRequest::new(sc.principal.clone(), sc.resource.clone(), sc.action.clone())
                    .with_session(sc.session.clone());
            let base = pg.evaluate(&snap, &req);
            run_policy_lab_scenario(&snap, &base, sc)
        })
        .collect();

    // AC36: Tenant A reading Tenant B row evaluates to False visibility.
    let cross = results
        .iter()
        .find(|r| r.scenario_id == "tenant_a_reads_tenant_b")
        .expect("cross-tenant scenario");
    assert_eq!(cross.row_visibility, PredicateEval::False);

    // AC37: a NULL tenant value and an absent tenant context both hide the row (never True), and
    // the standard suite's own expectations hold for every scenario that states one.
    for id in ["null_tenant_row", "absent_tenant_context"] {
        let r = results
            .iter()
            .find(|r| r.scenario_id == id)
            .unwrap_or_else(|| panic!("{id} scenario"));
        assert_eq!(
            r.row_visibility.is_truthy(),
            Some(false),
            "{id}: {:?}",
            r.row_visibility
        );
    }
    let null_row = results
        .iter()
        .find(|r| r.scenario_id == "null_tenant_row")
        .unwrap();
    assert_eq!(null_row.row_visibility, PredicateEval::Null);
    for (sc, r) in suite.iter().zip(&results) {
        if sc.expected_visibility.is_some() || sc.expected_write_acceptance.is_some() {
            assert!(r.matched_expectations, "{}: {:?}", sc.id, r);
        }
    }

    // AC38: Definer view over tenant table where FORCE RLS is off emits cross-tenant bypass warning.
    snap.resources
        .iter_mut()
        .find(|r| r.id == NativeId::new("app.invoices"))
        .unwrap()
        .attributes
        .force_rls = false;
    snap.resources.push(Resource {
        id: NativeId::new("app.all_invoices_definer_v"),
        display_name: "app.all_invoices_definer_v".to_string(),
        kind: ResourceKind::View,
        scope: snap.scope.clone(),
        parent: Some(NativeId::new("schema:app")),
        attributes: ResourceAttributes {
            owner: Some(NativeId::new("app_owner")),
            security_mode: Some(ExecutionSecurityMode::Definer {
                run_as: NativeId::new("app_owner"),
                roles_disabled: false,
            }),
            dependencies: vec![NativeId::new("app.invoices")],
            ..Default::default()
        },
        provenance: None,
    });
    snap.grants.push(make_grant(
        "api_worker",
        "app.all_invoices_definer_v",
        "SELECT",
        Effect::Allow,
    ));
    let view_sc = PolicyLabScenario {
        id: "definer-view".to_string(),
        name: "Definer view bypass check".to_string(),
        description: "Detects owner-context view over non-FORCE RLS table".to_string(),
        principal: NativeId::new("api_worker"),
        resource: NativeId::new("app.all_invoices_definer_v"),
        action: NativeAction::new("SELECT"),
        session: SessionContext::default(),
        synthetic_existing_row: BTreeMap::new(),
        synthetic_proposed_row: None,
        expected_visibility: None,
        expected_write_acceptance: None,
    };
    let view_base = pg.evaluate(
        &snap,
        &AccessRequest::new("api_worker", "app.all_invoices_definer_v", "SELECT"),
    );
    let view_res = run_policy_lab_scenario(&snap, &view_base, &view_sc);
    assert!(
        !view_res.cross_tenant_bypass_warnings.is_empty(),
        "expected cross-tenant definer bypass warning"
    );
}

// AC39, AC50, AC53: Hypothetical role deletion (no DB mutation), What-If role grant recompute, ADMIN OPTION separation.
#[test]
fn ac39_ac50_ac53_what_if_overlays_and_admin_option_separation() {
    let snap = demo_sqlserver_snapshot();
    let baseline_grants_len = snap.grants.len();
    let baseline_principals_len = snap.principals.len();
    let ss = adapter_for(DatabaseType::SqlServer);

    // AC39: Hypothetical role drop mutates only the copy-on-write overlay, leaving baseline untouched.
    let dropped = apply_hypothetical_overlay(
        &snap,
        &[HypotheticalChange::DropPrincipal {
            principal: NativeId::new("PayrollReaders"),
        }],
    );
    assert_eq!(snap.principals.len(), baseline_principals_len);
    assert_eq!(snap.grants.len(), baseline_grants_len);
    assert!(
        dropped
            .principal(&NativeId::new("PayrollReaders"))
            .is_none()
    );

    // AC50: Adding charlie to PayrollReaders recomputes charlie's effective SELECT decision and shows diff transition.
    let mut snap2 = snap.clone();
    add_user(&mut snap2, "charlie");
    let promoted = apply_hypothetical_overlay(
        &snap2,
        &[HypotheticalChange::AddRoleMember {
            member: NativeId::new("charlie"),
            role: NativeId::new("PayrollReaders"),
            options: MembershipOptions::default(),
        }],
    );
    let diff = compare_snapshots(
        &snap2,
        &promoted,
        &[NativeAction::new("SELECT")],
        |s, req| ss.evaluate(s, req),
    );
    assert!(
        diff.entries.iter().any(|e| {
            e.principal == NativeId::new("charlie")
                && e.resource == NativeId::new("HR.Payroll")
                && e.transition == DiffTransition::NewlyAllowed
        }),
        "What-If overlay must surface NewlyAllowed transition for charlie"
    );
    // The explanation names the path that now grants access; outcomes and rows are
    // separate fields, never raw codes like `(rows: none -> full_rows)` in the text.
    let charlie = diff
        .entries
        .iter()
        .find(|e| {
            e.principal == NativeId::new("charlie") && e.resource == NativeId::new("HR.Payroll")
        })
        .expect("charlie entry");
    let note = charlie.explanation.to_string();
    assert!(note.starts_with("via charlie -> PayrollReaders"), "{note}");
    assert!(
        !note.contains("full_rows") && !note.contains("rows:"),
        "{note}"
    );

    // A login that reaches the database through its mapped user is not listed again
    // with the same change: each change appears once, under the user.
    let mut mapped = snap2.clone();
    mapped.principals.push(Principal {
        id: NativeId::new("server:charlie_sql"),
        display_name: "charlie_sql".to_string(),
        kind: PrincipalKind::Login,
        scope: mapped.scope.clone(),
        attributes: PrincipalAttributes {
            can_login: true,
            inherit_privileges: true,
            ..Default::default()
        },
        provenance: None,
    });
    mapped.identity_mappings.push(IdentityMapping {
        from_principal: NativeId::new("server:charlie_sql"),
        to_principal: NativeId::new("charlie"),
        kind: IdentityMappingKind::LoginToDatabaseUserSid,
        target_scope: None,
        verified: true,
        provenance: None,
    });
    if let Some(c) = mapped
        .principals
        .iter_mut()
        .find(|p| p.id.as_str() == "charlie")
    {
        c.attributes.mapped_login = Some(NativeId::new("server:charlie_sql"));
    }
    let promoted = apply_hypothetical_overlay(
        &mapped,
        &[HypotheticalChange::AddRoleMember {
            member: NativeId::new("charlie"),
            role: NativeId::new("PayrollReaders"),
            options: MembershipOptions::default(),
        }],
    );
    let diff = compare_snapshots(
        &mapped,
        &promoted,
        &[NativeAction::new("SELECT")],
        |s, req| ss.evaluate(s, req),
    );
    let payroll: Vec<&str> = diff
        .entries
        .iter()
        .filter(|e| {
            e.resource == NativeId::new("HR.Payroll")
                && e.transition == DiffTransition::NewlyAllowed
        })
        .map(|e| e.principal.as_str())
        .collect();
    assert_eq!(payroll, vec!["charlie"]);
    assert!(
        !diff
            .affected_principals
            .contains(&NativeId::new("server:charlie_sql"))
    );

    // AC53: Role membership WITH ADMIN OPTION changes delegation without fabricating unrelated table DML grants.
    let delegated = apply_hypothetical_overlay(
        &snap2,
        &[HypotheticalChange::AddRoleMember {
            member: NativeId::new("charlie"),
            role: NativeId::new("PayrollReaders"),
            options: MembershipOptions {
                admin_option: true,
                ..Default::default()
            },
        }],
    );
    let closure =
        delegated.membership_closure(&NativeId::new("charlie"), &SessionContext::default());
    assert!(
        closure
            .admin_roles
            .contains(&NativeId::new("PayrollReaders"))
    );
    let charlie_del = ss.evaluate(
        &delegated,
        &AccessRequest::new("charlie", "HR.Payroll", "DELETE"),
    );
    assert_eq!(charlie_del.authorization, Outcome::Denied);
}

// AC40: Snapshot comparison with hidden objects in incomplete snapshot -> ScopeHidden, no false revocation.
#[test]
fn ac40_snapshot_comparison_marks_missing_objects_scope_hidden_when_incomplete() {
    let before = demo_sqlserver_snapshot();
    let mut after = before.clone();
    after
        .resources
        .retain(|r| r.id != NativeId::new("HR.Payroll"));
    after.completeness.insert(
        EvidenceCategory::ObjectPermissions,
        EvidenceCompleteness::Partial {
            reason: "Limited collector visibility".to_string(),
        },
    );
    let ss = adapter_for(DatabaseType::SqlServer);
    let diff = compare_snapshots(&before, &after, &[NativeAction::new("SELECT")], |s, req| {
        ss.evaluate(s, req)
    });
    let payroll_entries: Vec<_> = diff
        .entries
        .iter()
        .filter(|e| e.resource == NativeId::new("HR.Payroll"))
        .collect();
    assert!(!payroll_entries.is_empty());
    assert!(
        payroll_entries
            .iter()
            .all(|e| e.transition == DiffTransition::ScopeHidden),
        "missing object in incomplete snapshot must be ScopeHidden, never NewlyDenied"
    );
}

// AC42: Identifier with quotes/brackets/special characters -> Safely quoted, no SQL injection.
#[test]
fn ac42_special_character_identifiers_safely_quoted_in_probes_and_scripts() {
    let mut snap = complete_snapshot(DatabaseType::SqlServer);
    let tricky_user = "bob']; DROP TABLE Pay--";
    let tricky_table = "HR.Pay]roll";
    add_user(&mut snap, tricky_user);
    snap.resources.push(Resource {
        id: NativeId::new(tricky_table),
        display_name: tricky_table.to_string(),
        kind: ResourceKind::Table,
        scope: snap.scope.clone(),
        parent: None,
        attributes: Default::default(),
        provenance: None,
    });
    let ss = adapter_for(DatabaseType::SqlServer);
    let plan = ss
        .plan_probe(
            &snap,
            &AccessRequest::new(tricky_user, tricky_table, "SELECT"),
            ProbeKind::BoundedRead,
        )
        .expect("probe plan escapes special characters safely");
    let joined = plan.statements.join("\n").replace("\r\n", "\n");
    assert!(
        joined.contains("bob'']; DROP TABLE Pay--") && joined.contains("[Pay]]roll]"),
        "expected doubled quotes and doubled closing brackets: {joined}"
    );

    let script = ss
        .render_change(&HypotheticalChange::GrantPrivilege {
            subject: NativeId::new(tricky_user),
            resource: NativeId::new(tricky_table),
            action: NativeAction::new("SELECT"),
            columns: Vec::new(),
            with_grant_option: false,
        })
        .expect("change script");
    assert!(script.forward_sql[0].contains("]]"));
}

// AC43: Policy contains unsupported arbitrary function -> Unknown, never executed.
#[test]
fn ac43_policy_with_unsupported_function_returns_unknown_without_execution() {
    let row = BTreeMap::new();
    let session = SessionContext::default();
    let env = EvalEnvironment {
        principal: "alice",
        login: None,
        active_roles: &[],
        session: &session,
        row: &row,
    };
    let eval = evaluate_predicate_static("custom_external_UDF(TenantId) = 1", &env);
    assert!(
        matches!(eval, PredicateEval::Unknown { .. }),
        "arbitrary UDF must yield Unknown rather than executing"
    );
}

// AC44 & AC54: Side-effecting probe rejected + production write probe blocked even inside rollback tx.
#[test]
fn ac44_ac54_unsafe_side_effect_probes_and_production_writes_blocked() {
    let snap = demo_sqlserver_snapshot();
    let unsafe_plan = ProbePlan {
        kind: ProbeKind::BoundedRead,
        verification_level: VerificationLevel::ObservedBoundedRead,
        target_principal: NativeId::new("alice"),
        target_resource: NativeId::new("HR.Payroll"),
        requires_ephemeral_connection: true,
        requires_impersonation: false,
        statements: vec!["EXEC xp_cmdshell 'whoami'".to_string()],
        cleanup_statements: Vec::new(),
        row_limit: 1,
        timeout_ms: 1000,
        notes: Vec::new(),
    };
    let approval = ProbeApproval {
        approved_by_user: true,
        allow_impersonation: true,
        isolated_sandbox_confirmed_for_writes: true,
        is_production_connection: false,
    };
    // AC44
    assert!(matches!(
        validate_probe_safety(&snap, &unsafe_plan, &approval, None),
        Err(ProbeError::UnsafeRoutineOrSideEffect { .. })
    ));

    // AC54: Production connection blocks SandboxWrite even when user clicked approve.
    let write_plan = ProbePlan {
        kind: ProbeKind::SandboxWrite,
        verification_level: VerificationLevel::ObservedSandboxWrite,
        target_principal: NativeId::new("alice"),
        target_resource: NativeId::new("HR.Payroll"),
        requires_ephemeral_connection: true,
        requires_impersonation: false,
        statements: vec![
            "BEGIN TRAN".to_string(),
            "INSERT INTO [HR].[Payroll] VALUES (1)".to_string(),
            "ROLLBACK TRAN".to_string(),
        ],
        cleanup_statements: Vec::new(),
        row_limit: 1,
        timeout_ms: 1000,
        notes: Vec::new(),
    };
    let prod_approval = ProbeApproval {
        approved_by_user: true,
        allow_impersonation: true,
        isolated_sandbox_confirmed_for_writes: true,
        is_production_connection: true,
    };
    assert!(matches!(
        validate_probe_safety(&snap, &write_plan, &prod_approval, None),
        Err(ProbeError::ProductionWriteBlocked { .. })
    ));
}

// AC45: Export redacts secrets, Redis hashes, and sensitive policy literals while preserving scope metadata.
#[test]
fn ac45_export_redacts_secrets_and_hashes_and_preserves_scope() {
    let mut snap = demo_sqlserver_snapshot();
    snap.policies.push(PolicyRule {
        id: NativeId::new("pol_secret"),
        name: "pol_secret".to_string(),
        resource: NativeId::new("HR.Payroll"),
        enabled: true,
        modality: PolicyModality::Restrictive,
        command: PolicyCommand::Select,
        sql_server_kind: None,
        target_roles: Vec::new(),
        using_predicate: Some("ApiToken = 'sk-1234567890abcdefghijklmnop'".to_string()),
        check_predicate: None,
        context_requirements: Vec::new(),
        provenance: None,
    });
    snap.partial_errors.push(
        "ACL raw user admin #8c6976e5b5410415bde908bd4dee15dfb167a9c873fc4bb8a81f6f2ab448a918"
            .to_string(),
    );

    let exported = export_security_review(
        &snap,
        &[],
        &[],
        None,
        &ExportOptions {
            format: ReportFormat::Markdown,
            redact_secrets: true,
            redact_policy_literals: true,
        },
    );
    let body = exported.body.replace("\r\n", "\n");
    assert!(!body.contains("sk-1234567890abcdefghijklmnop"));
    assert!(!body.contains("#8c6976e5b5410415bde908bd4dee15dfb167a9c873fc4bb8a81f6f2ab448a918"));
    assert!(exported.redacted_items_count >= 1);
    assert!(body.contains(&snap.scope.display_path()));
}

// AC46: Large matrix scale (10,000 principals x 100,000 resources) evaluates lazy slice fast without Cartesian product.
#[test]
fn ac46_large_inventory_lazy_evaluation_avoids_cartesian_explosion() {
    let mut snap = complete_snapshot(DatabaseType::Postgres);
    for i in 0..10_000 {
        snap.principals.push(Principal {
            id: NativeId::new(format!("u_{i}")),
            display_name: format!("u_{i}"),
            kind: PrincipalKind::DatabaseUser,
            scope: snap.scope.clone(),
            attributes: PrincipalAttributes {
                can_login: true,
                inherit_privileges: true,
                ..Default::default()
            },
            provenance: None,
        });
    }
    snap.resources.push(Resource {
        id: NativeId::new("schema:public"),
        display_name: "public".to_string(),
        kind: ResourceKind::Schema,
        scope: snap.scope.clone(),
        parent: None,
        attributes: Default::default(),
        provenance: None,
    });
    for j in 0..100_000 {
        snap.resources.push(Resource {
            id: NativeId::new(format!("public.tbl_{j}")),
            display_name: format!("public.tbl_{j}"),
            kind: ResourceKind::Table,
            scope: snap.scope.clone(),
            parent: Some(NativeId::new("schema:public")),
            attributes: Default::default(),
            provenance: None,
        });
    }
    let pg = adapter_for(DatabaseType::Postgres);
    let cache = DecisionCache::new();
    let start = std::time::Instant::now();
    // Compute a 50-row x 4-action virtualized viewport window.
    for i in 0..50 {
        let p = format!("u_{i}");
        for act in ["SELECT", "INSERT", "UPDATE", "DELETE"] {
            let req = AccessRequest::new(p.as_str(), "public.tbl_0", act);
            let _ = cache.get_or_compute(&snap, &req, || pg.evaluate(&snap, &req));
        }
    }
    assert!(
        start.elapsed() < std::time::Duration::from_secs(2),
        "lazy viewport evaluation took {:?}",
        start.elapsed()
    );
}

// AC49: Bridge denies requested impersonation with zero direct elevation fallback.
#[test]
fn ac49_bridge_denies_impersonation_without_elevation_fallback() {
    let snap = demo_sqlserver_snapshot();
    let ss = adapter_for(DatabaseType::SqlServer);
    let plan = ss
        .plan_probe(
            &snap,
            &AccessRequest::new("alice", "HR.Payroll", "SELECT"),
            ProbeKind::BoundedRead,
        )
        .expect("plan");
    assert!(plan.requires_impersonation);

    let bridge_policy = BridgeProbePolicy {
        allow_native_checks: true,
        allow_bounded_reads: true,
        allow_impersonation: false,
        allow_sandbox_writes: false,
        allowed_target_principals: None,
    };
    let approval = ProbeApproval {
        approved_by_user: true,
        allow_impersonation: true,
        isolated_sandbox_confirmed_for_writes: false,
        is_production_connection: false,
    };
    let res = validate_probe_safety(&snap, &plan, &approval, Some(&bridge_policy));
    assert!(matches!(res, Err(ProbeError::BridgePolicyDenied { .. })));
}

// AC52: Query Inspector resolves unqualified names through search_path and synonyms, plus implicit reads.
#[test]
fn ac52_query_inspector_resolves_search_path_synonyms_and_implicit_reads() {
    let mut snap = complete_snapshot(DatabaseType::SqlServer);
    add_user(&mut snap, "alice");
    add_schema_and_table(&mut snap, "HR", "Payroll", "dbo");
    snap.resources.push(Resource {
        id: NativeId::new("dbo.PaySyn"),
        display_name: "dbo.PaySyn".to_string(),
        kind: ResourceKind::Synonym,
        scope: snap.scope.clone(),
        parent: None,
        attributes: ResourceAttributes {
            target_resource: Some(NativeId::new("HR.Payroll")),
            ..Default::default()
        },
        provenance: None,
    });
    snap.grants
        .push(make_grant("alice", "HR.Payroll", "UPDATE", Effect::Allow));

    let ss = adapter_for(DatabaseType::SqlServer);
    // UPDATE with WHERE clause requires UPDATE + implicit SELECT read on target resolved via synonym!
    let report = inspect_query_authorization(
        &snap,
        &NativeId::new("alice"),
        &SessionContext::default(),
        &["dbo".to_string(), "HR".to_string()],
        "UPDATE PaySyn SET Salary = 100 WHERE TenantId = 't1'",
        |s, req| ss.evaluate(s, req),
    );
    assert!(
        report
            .required_privileges
            .iter()
            .any(|r| r.resource == Some(NativeId::new("HR.Payroll"))
                && r.action == NativeAction::new("UPDATE"))
    );
    assert!(
        report
            .required_privileges
            .iter()
            .any(|r| r.is_implicit_read && r.action == NativeAction::new("SELECT")),
        "WHERE clause on UPDATE must flag implicit read privilege check"
    );
    assert_eq!(report.overall_outcome, Outcome::Denied);
}

// Encrypted snapshot store: round-trip, no cleartext on disk, and tampering is detected.
#[test]
fn encrypted_snapshot_store_roundtrip_and_tamper_detection() {
    let dir = tempfile::tempdir().expect("tempdir");
    let key = Arc::new(MemorySnapshotKey::default());
    let store = EncryptedSnapshotStore::new(dir.path(), key);
    let snap = demo_postgres_snapshot();
    let (saved_path, manifest) = store.save(&snap).expect("save encrypted snapshot");
    assert!(saved_path.exists());

    // Ciphertext on disk must not expose cleartext collector or policy strings.
    let raw_bytes = std::fs::read(&saved_path).expect("read ciphertext");
    let lossy = String::from_utf8_lossy(&raw_bytes);
    assert!(!lossy.contains("current_setting('app.tenant_id'"));

    let loaded = store.load(&snap.id).expect("decrypt and verify HMAC");
    assert_eq!(loaded.id, snap.id);
    assert_eq!(loaded.principals.len(), snap.principals.len());
    assert!(!manifest.hmac_sha256_hex.is_empty());

    let mut tampered = raw_bytes.clone();
    let mid = tampered.len() / 2;
    tampered[mid] ^= 0x01;
    std::fs::write(&saved_path, &tampered).expect("write tampered ciphertext");
    assert!(
        store.load(&snap.id).is_err(),
        "a flipped ciphertext byte must fail authentication"
    );
}

// AC56: Policy/schema changed after snapshot -> Staleness warning and finding emitted.
#[test]
fn ac56_policy_changed_after_snapshot_triggers_staleness_warning() {
    let mut snap = demo_postgres_snapshot();
    snap.captured_at_utc = "2026-12-03T10:00:00Z".to_string();
    assert!(
        is_snapshot_stale(&snap, "2026-12-03T10:05:00Z", Some("2026-12-03T10:02:00Z")),
        "policy modified after snapshot capture must mark snapshot stale"
    );
    let findings = evaluate_risk_findings(&snap, &[], "2026-12-03T10:05:00Z", true);
    assert!(
        findings
            .iter()
            .any(|f| f.rule_id.contains("stale") || f.title.to_ascii_lowercase().contains("stale")),
        "stale snapshot must surface explicit staleness finding"
    );
}

// ---------------------------------------------------------------------------------------------
// Regression tests for review findings (not acceptance criteria).
// ---------------------------------------------------------------------------------------------

fn grant_change(subject: &str, action: &str) -> HypotheticalChange {
    HypotheticalChange::GrantPrivilege {
        subject: NativeId::new(subject),
        resource: NativeId::new("HR.Payroll"),
        action: NativeAction::new(action),
        columns: Vec::new(),
        with_grant_option: false,
    }
}

// Two different What-If overlays with the same number of changes must not share a snapshot id,
// or the decision cache would serve one overlay's verdicts for the other.
#[test]
fn what_if_overlay_ids_hash_change_contents() {
    let mut snap = complete_snapshot(DatabaseType::SqlServer);
    add_user(&mut snap, "alice");
    add_user(&mut snap, "bob");
    add_schema_and_table(&mut snap, "HR", "Payroll", "dbo");

    let to_alice = apply_hypothetical_overlay(&snap, &[grant_change("alice", "SELECT")]);
    let to_bob = apply_hypothetical_overlay(&snap, &[grant_change("bob", "SELECT")]);
    let to_alice_again = apply_hypothetical_overlay(&snap, &[grant_change("alice", "SELECT")]);
    assert_ne!(to_alice.id, to_bob.id);
    assert_eq!(to_alice.id, to_alice_again.id, "same changes, same id");
    assert!(to_alice.id.starts_with(&format!("{}:whatif:", snap.id)));

    let ss = adapter_for(DatabaseType::SqlServer);
    let cache = DecisionCache::new();
    let req = AccessRequest::new("alice", "HR.Payroll", "SELECT");
    let first = cache.get_or_compute(&to_alice, &req, || ss.evaluate(&to_alice, &req));
    let second = cache.get_or_compute(&to_bob, &req, || ss.evaluate(&to_bob, &req));
    assert_eq!(first.authorization, Outcome::Allowed);
    assert_eq!(second.authorization, Outcome::Denied);
}

// GRANT replaces only the same-principal, same-scope DENY. A DENY held through a role (or on a
// column the GRANT does not name) survives and still wins. Verified against SQL Server 2022.
#[test]
fn what_if_grant_replaces_only_the_same_scope_deny() {
    let mut snap = complete_snapshot(DatabaseType::SqlServer);
    add_user(&mut snap, "alice");
    add_role(&mut snap, "blocked_role", false);
    add_schema_and_table(&mut snap, "HR", "Payroll", "dbo");
    let ss = adapter_for(DatabaseType::SqlServer);
    let select = AccessRequest::new("alice", "HR.Payroll", "SELECT");

    // Same principal, same scope: GRANT replaces the DENY (sys.database_permissions keeps one row).
    let mut direct = snap.clone();
    direct
        .grants
        .push(make_grant("alice", "HR.Payroll", "SELECT", Effect::Deny));
    let regranted = apply_hypothetical_overlay(&direct, &[grant_change("alice", "select")]);
    assert_eq!(
        regranted
            .grants
            .iter()
            .filter(|g| g.subject == NativeId::new("alice"))
            .count(),
        1
    );
    assert_eq!(
        ss.evaluate(&regranted, &select).authorization,
        Outcome::Allowed
    );

    // DENY through a role survives a direct GRANT.
    let mut via_role = snap.clone();
    via_role.memberships.push(Membership {
        grantor: None,
        member: NativeId::new("alice"),
        role: NativeId::new("blocked_role"),
        options: MembershipOptions::default(),
        provenance: None,
    });
    via_role.grants.push(make_grant(
        "blocked_role",
        "HR.Payroll",
        "SELECT",
        Effect::Deny,
    ));
    let granted = apply_hypothetical_overlay(&via_role, &[grant_change("alice", "SELECT")]);
    assert!(
        granted
            .grants
            .iter()
            .any(|g| g.subject == NativeId::new("blocked_role") && g.effect == Effect::Deny)
    );
    assert_eq!(
        ss.evaluate(&granted, &select).authorization,
        Outcome::Denied
    );

    // Column scope, as SQL Server 2022 stores it in sys.database_permissions: a table-level GRANT
    // replaces the principal's column DENY for that permission, a GRANT on another column does
    // not, and a column GRANT leaves a table-level DENY in place.
    let mut col = snap.clone();
    let mut col_deny = make_grant("alice", "HR.Payroll", "SELECT", Effect::Deny);
    col_deny.columns = vec!["TaxId".to_string()];
    col.grants.push(col_deny);
    let table_grant = apply_hypothetical_overlay(&col, &[grant_change("alice", "SELECT")]);
    assert!(!table_grant.grants.iter().any(|g| g.effect == Effect::Deny));
    let other_col = apply_hypothetical_overlay(
        &col,
        &[HypotheticalChange::GrantPrivilege {
            subject: NativeId::new("alice"),
            resource: NativeId::new("HR.Payroll"),
            action: NativeAction::new("SELECT"),
            columns: vec!["Id".to_string()],
            with_grant_option: false,
        }],
    );
    assert!(
        other_col
            .grants
            .iter()
            .any(|g| g.effect == Effect::Deny && g.columns == vec!["TaxId".to_string()])
    );
    assert_eq!(
        ss.evaluate(&other_col, &select.clone().with_column("TaxId"))
            .authorization,
        Outcome::Denied
    );
    let same_col = apply_hypothetical_overlay(
        &col,
        &[HypotheticalChange::GrantPrivilege {
            subject: NativeId::new("alice"),
            resource: NativeId::new("HR.Payroll"),
            action: NativeAction::new("SELECT"),
            columns: vec!["taxid".to_string(), "Id".to_string()],
            with_grant_option: false,
        }],
    );
    assert!(!same_col.grants.iter().any(|g| g.effect == Effect::Deny));
    let col_over_table_deny = apply_hypothetical_overlay(
        &direct,
        &[HypotheticalChange::GrantPrivilege {
            subject: NativeId::new("alice"),
            resource: NativeId::new("HR.Payroll"),
            action: NativeAction::new("SELECT"),
            columns: vec!["Id".to_string()],
            with_grant_option: false,
        }],
    );
    assert!(
        col_over_table_deny
            .grants
            .iter()
            .any(|g| g.effect == Effect::Deny && g.columns.is_empty())
    );

    // PostgreSQL keeps column privileges when a table-level GRANT is added.
    let mut pg_snap = complete_snapshot(DatabaseType::Postgres);
    let mut pg_col = make_grant("alice", "HR.Payroll", "SELECT", Effect::Allow);
    pg_col.columns = vec!["TaxId".to_string()];
    pg_snap.grants.push(pg_col);
    let pg_granted = apply_hypothetical_overlay(&pg_snap, &[grant_change("alice", "SELECT")]);
    assert_eq!(pg_granted.grants.len(), 2);

    // REVOKE matches actions case-insensitively, like GRANT.
    let revoked = apply_hypothetical_overlay(
        &regranted,
        &[HypotheticalChange::RevokePrivilege {
            subject: NativeId::new("alice"),
            resource: NativeId::new("HR.Payroll"),
            action: NativeAction::new("Select"),
            columns: Vec::new(),
        }],
    );
    assert!(
        !revoked
            .grants
            .iter()
            .any(|g| g.subject == NativeId::new("alice"))
    );
}

fn lab_scenario(principal: &str, resource: &str) -> PolicyLabScenario {
    PolicyLabScenario {
        id: "base-auth".to_string(),
        name: "base authorization propagation".to_string(),
        description: String::new(),
        principal: NativeId::new(principal),
        resource: NativeId::new(resource),
        action: NativeAction::new("SELECT"),
        session: SessionContext::default(),
        synthetic_existing_row: BTreeMap::new(),
        synthetic_proposed_row: Some(BTreeMap::new()),
        expected_visibility: None,
        expected_write_acceptance: None,
    }
}

// Policy Lab never reports full rows when the statement authorization is not a definite ALLOWED.
#[test]
fn policy_lab_propagates_unknown_and_conditional_authorization() {
    let mut snap = complete_snapshot(DatabaseType::Postgres);
    add_user(&mut snap, "alice");
    add_schema_and_table(&mut snap, "public", "notes", "postgres");
    let pg = adapter_for(DatabaseType::Postgres);
    let sc = lab_scenario("alice", "public.notes");
    let mut base = pg.evaluate(
        &snap,
        &AccessRequest::new("alice", "public.notes", "SELECT"),
    );

    base.authorization = Outcome::Allowed;
    let allowed = run_policy_lab_scenario(&snap, &base, &sc);
    assert_eq!(allowed.effective_row_outcome, DataOutcome::FullRows);
    assert_eq!(allowed.row_visibility, PredicateEval::True);

    base.authorization = Outcome::Unknown;
    let unknown = run_policy_lab_scenario(&snap, &base, &sc);
    assert_eq!(unknown.authorization, Outcome::Unknown);
    assert_eq!(unknown.effective_row_outcome, DataOutcome::Unknown);
    assert!(matches!(
        unknown.row_visibility,
        PredicateEval::Unknown { .. }
    ));
    assert!(matches!(
        unknown.write_acceptance,
        Some(PredicateEval::Unknown { .. })
    ));

    base.authorization = Outcome::Conditional;
    let conditional = run_policy_lab_scenario(&snap, &base, &sc);
    assert_eq!(conditional.authorization, Outcome::Conditional);
    assert_eq!(conditional.effective_row_outcome, DataOutcome::Unknown);
    assert!(matches!(
        conditional.row_visibility,
        PredicateEval::Unknown { .. }
    ));

    // A row the policies hide stays hidden under a conditional grant: that part is certain.
    let tenant_snap = demo_postgres_snapshot();
    let mut tenant_sc = lab_scenario("api_worker", "app.invoices");
    tenant_sc.session.tenant_id = Some("tenant-a".to_string());
    tenant_sc
        .session
        .attributes
        .insert("app.tenant_id".to_string(), "tenant-a".to_string());
    tenant_sc.synthetic_existing_row.insert(
        "tenant_id".to_string(),
        PredicateValue::Text("tenant-b".to_string()),
    );
    tenant_sc.synthetic_proposed_row = None;
    let mut tenant_base = pg.evaluate(
        &tenant_snap,
        &AccessRequest::new("api_worker", "app.invoices", "SELECT")
            .with_session(tenant_sc.session.clone()),
    );
    tenant_base.authorization = Outcome::Conditional;
    let hidden = run_policy_lab_scenario(&tenant_snap, &tenant_base, &tenant_sc);
    assert_eq!(hidden.row_visibility, PredicateEval::False);
    assert_eq!(hidden.effective_row_outcome, DataOutcome::NoRows);
}

// Bypass attributes are the session role's own: a login that merely inherits a BYPASSRLS
// role is still filtered (PostgreSQL never inherits SUPERUSER or BYPASSRLS), and SQL Server
// filters everyone, dbo and the table owner included.
#[test]
fn policy_lab_bypass_is_not_inherited_and_sql_server_has_none() {
    let mut snap = demo_postgres_snapshot();
    add_role(&mut snap, "rls_admins", false);
    snap.principals
        .last_mut()
        .expect("role")
        .attributes
        .bypass_rls = true;
    snap.memberships.push(Membership {
        grantor: None,
        member: NativeId::new("api_worker"),
        role: NativeId::new("rls_admins"),
        options: MembershipOptions::default(),
        provenance: None,
    });
    let pg = adapter_for(DatabaseType::Postgres);
    let mut sc = lab_scenario("api_worker", "app.invoices");
    sc.session.tenant_id = Some("1".to_string());
    sc.session
        .attributes
        .insert("app.tenant_id".to_string(), "1".to_string());
    sc.synthetic_existing_row.insert(
        "tenant_id".to_string(),
        PredicateValue::Text("2".to_string()),
    );
    sc.synthetic_proposed_row = None;
    let base = pg.evaluate(
        &snap,
        &AccessRequest::new("api_worker", "app.invoices", "SELECT")
            .with_session(sc.session.clone()),
    );
    let r = run_policy_lab_scenario(&snap, &base, &sc);
    assert_eq!(r.rls_bypassed_reason, None);
    assert_eq!(r.row_visibility, PredicateEval::False);

    let mut mssql = demo_sqlserver_snapshot();
    let tsql = adapter_for(DatabaseType::SqlServer);
    let mut admin = lab_scenario("dbo", "HR.Payroll");
    admin
        .session
        .attributes
        .insert("TenantId".to_string(), "1".to_string());
    admin.synthetic_existing_row.insert(
        "TenantId".to_string(),
        PredicateValue::Text("2".to_string()),
    );
    admin.synthetic_proposed_row = None;
    if let Some(dbo) = mssql.principals.iter_mut().find(|p| p.id.as_str() == "dbo") {
        dbo.attributes.is_superuser = true;
    }
    let mut base = tsql.evaluate(
        &mssql,
        &AccessRequest::new("dbo", "HR.Payroll", "SELECT").with_session(admin.session.clone()),
    );
    base.authorization = Outcome::Allowed;
    let r = run_policy_lab_scenario(&mssql, &base, &admin);
    assert_eq!(r.rls_bypassed_reason, None);
    assert_eq!(r.row_visibility, PredicateEval::False);
}

/// Layered role graph where every role in layer N is a member of every role in layer N+1.
fn dense_role_graph(layers: usize, width: usize) -> SecuritySnapshot {
    let mut snap = complete_snapshot(DatabaseType::Postgres);
    add_user(&mut snap, "u");
    for l in 0..layers {
        for w in 0..width {
            add_role(&mut snap, &format!("r{l}_{w}"), false);
        }
    }
    for w in 0..width {
        snap.memberships.push(Membership {
            grantor: None,
            member: NativeId::new("u"),
            role: NativeId::new(format!("r0_{w}")),
            options: MembershipOptions::default(),
            provenance: None,
        });
    }
    for l in 0..layers - 1 {
        for a in 0..width {
            for b in 0..width {
                snap.memberships.push(Membership {
                    grantor: None,
                    member: NativeId::new(format!("r{l}_{a}")),
                    role: NativeId::new(format!("r{}_{b}", l + 1)),
                    options: MembershipOptions::default(),
                    provenance: None,
                });
            }
        }
    }
    snap
}

// PostgreSQL 16+: the per-grant INHERIT option alone decides inheritance in the shared
// closure (used by the Policy Lab), so a NOINHERIT member still inherits through a grant
// made WITH INHERIT TRUE; older engines keep the member-level NOINHERIT.
#[test]
fn shared_closure_honours_per_grant_inherit_option() {
    let mut snap = complete_snapshot(DatabaseType::MySql);
    add_role(&mut snap, "r_data", false);
    add_user(&mut snap, "noinh");
    if let Some(p) = snap
        .principals
        .iter_mut()
        .find(|p| p.id.as_str() == "noinh")
    {
        p.attributes.inherit_privileges = false;
    }
    snap.memberships.push(Membership {
        grantor: None,
        member: NativeId::new("noinh"),
        role: NativeId::new("r_data"),
        options: MembershipOptions::default(),
        provenance: None,
    });
    let active = |snap: &SecuritySnapshot| {
        snap.membership_closure(&NativeId::new("noinh"), &SessionContext::default())
            .active_roles
            .contains(&NativeId::new("r_data"))
    };
    assert!(!active(&snap), "member-level NOINHERIT applies by default");
    snap.config.membership_inherit_per_grant = true;
    assert!(active(&snap), "per-grant INHERIT TRUE wins when flagged");

    let mut pg = snap.clone();
    pg.database_type = DatabaseType::Postgres;
    pg.config.membership_inherit_per_grant = false;
    pg.engine_version = EngineVersion::parse("16.4", None, false);
    assert!(
        active(&pg),
        "PostgreSQL 16 snapshots infer per-grant inheritance"
    );
    pg.engine_version = EngineVersion::parse("15.8", None, false);
    assert!(!active(&pg));
}

// 6^30 simple paths: path enumeration would never finish; the memoized closure must.
#[test]
fn membership_closure_is_linear_on_dense_role_graphs() {
    let snap = dense_role_graph(30, 6);
    let started = std::time::Instant::now();
    let closure = snap.membership_closure(&NativeId::new("u"), &SessionContext::default());
    assert!(
        started.elapsed() < std::time::Duration::from_secs(5),
        "closure took {:?}",
        started.elapsed()
    );
    assert_eq!(closure.active_roles.len(), 1 + 30 * 6);
    let deepest = &closure.active_paths[&NativeId::new("r29_5")];
    assert!(!deepest.is_empty() && deepest.len() <= 8);
    assert_eq!(deepest[0].len(), 31, "shortest chain is listed first");
    assert!(
        deepest
            .iter()
            .all(|p| p.first() == Some(&NativeId::new("u")))
    );
}

// NOINHERIT keeps a role activatable but not active; roles beyond it stay activatable too.
#[test]
fn membership_closure_keeps_noinherit_roles_activatable() {
    let mut snap = complete_snapshot(DatabaseType::Postgres);
    add_user(&mut snap, "u");
    add_role(&mut snap, "direct", false);
    add_role(&mut snap, "gated", false);
    add_role(&mut snap, "beyond", false);
    snap.memberships.push(Membership {
        grantor: None,
        member: NativeId::new("u"),
        role: NativeId::new("direct"),
        options: MembershipOptions::default(),
        provenance: None,
    });
    snap.memberships.push(Membership {
        grantor: None,
        member: NativeId::new("direct"),
        role: NativeId::new("gated"),
        options: MembershipOptions {
            inherit: false,
            ..Default::default()
        },
        provenance: None,
    });
    snap.memberships.push(Membership {
        grantor: None,
        member: NativeId::new("gated"),
        role: NativeId::new("beyond"),
        options: MembershipOptions::default(),
        provenance: None,
    });
    let closure = snap.membership_closure(&NativeId::new("u"), &SessionContext::default());
    assert!(closure.active_roles.contains(&NativeId::new("direct")));
    assert!(!closure.active_roles.contains(&NativeId::new("gated")));
    assert!(closure.activatable_roles.contains(&NativeId::new("gated")));
    assert!(closure.activatable_roles.contains(&NativeId::new("beyond")));

    // SET ROLE gated activates it, and with it everything it inherits.
    let session = SessionContext {
        activated_roles: Some(vec![
            NativeId::new("direct"),
            NativeId::new("gated"),
            NativeId::new("beyond"),
        ]),
        ..Default::default()
    };
    let activated = snap.membership_closure(&NativeId::new("u"), &session);
    assert!(activated.active_roles.contains(&NativeId::new("gated")));
    assert!(activated.active_roles.contains(&NativeId::new("beyond")));
}

// A 200,000-role membership chain ending in a cycle: recursive DFS would overflow the stack.
#[test]
fn cycle_detection_survives_very_long_chains() {
    let mut snap = complete_snapshot(DatabaseType::Postgres);
    let n = 200_000;
    for i in 0..n {
        snap.memberships.push(Membership {
            grantor: None,
            member: NativeId::new(format!("c{i}")),
            role: NativeId::new(format!("c{}", i + 1)),
            options: MembershipOptions::default(),
            provenance: None,
        });
    }
    snap.memberships.push(Membership {
        grantor: None,
        member: NativeId::new(format!("c{n}")),
        role: NativeId::new(format!("c{}", n - 2)),
        options: MembershipOptions::default(),
        provenance: None,
    });
    let closure = snap.membership_closure(&NativeId::new("c0"), &SessionContext::default());
    assert_eq!(closure.cycles.len(), 1);
    assert_eq!(closure.cycles[0].len(), 4, "{:?}", closure.cycles[0]);
}

// JSON export is a curated document, not a serialized snapshot.
#[test]
fn json_export_is_curated_and_scrubbed() {
    let mut snap = demo_postgres_snapshot();
    snap.config.authorizer_name = Some("internal-authorizer-xyz".to_string());
    snap.partial_errors
        .push("connect failed: Password=Hunter2!; token sk-1234567890abcdefghijklmnop".to_string());
    for p in &mut snap.principals {
        p.provenance = Some(CatalogProvenance {
            source_object: "pg_authid".to_string(),
            query_or_api: "SELECT rolpassword FROM pg_authid".to_string(),
            observed_at_utc: "2026-12-03T12:00:00Z".to_string(),
            raw_detail: Some("SCRAM-SHA-256$4096:raw-hash-material".to_string()),
        });
    }
    let pg = adapter_for(DatabaseType::Postgres);
    let mut dec = pg.evaluate(
        &snap,
        &AccessRequest::new("api_worker", "app.invoices", "SELECT"),
    );
    dec.evidence.push(Evidence {
        category: EvidenceCategory::ObjectPermissions,
        summary: SimText::raw("evidence-marker api_key=sk-1234567890abcdefghijklmnop"),
        source: "pg_class.relacl".to_string(),
        is_runtime_observed: false,
    });
    let opts = ExportOptions {
        format: ReportFormat::Json,
        redact_secrets: true,
        redact_policy_literals: true,
    };

    let curated = export_security_review(&snap, std::slice::from_ref(&dec), &[], None, &opts);
    let doc: serde_json::Value = serde_json::from_str(&curated.body).expect("valid json");
    for leaked in [
        "Hunter2",
        "sk-1234567890",
        "raw-hash-material",
        "rolpassword",
        "internal-authorizer-xyz",
        "evidence-marker",
    ] {
        assert!(
            !curated.body.contains(leaked),
            "curated JSON leaked {leaked}"
        );
    }
    assert!(
        doc.get("snapshot").is_none(),
        "raw snapshot must not be exported"
    );
    assert!(doc.get("config").is_none());
    assert_eq!(doc["decisions"][0]["principal"], "api_worker");
    assert!(doc["decisions"][0].get("evidence").is_none());
    assert!(doc["inventory"]["principals"].as_u64().unwrap() > 0);

    let detailed = export_security_review_with_detail(
        &snap,
        std::slice::from_ref(&dec),
        &[],
        None,
        &opts,
        JsonExportDetail::IncludeFreeText,
    );
    let doc: serde_json::Value = serde_json::from_str(&detailed.body).expect("valid json");
    assert!(detailed.body.contains("evidence-marker"));
    for leaked in [
        "Hunter2",
        "sk-1234567890",
        "raw-hash-material",
        "rolpassword",
    ] {
        assert!(
            !detailed.body.contains(leaked),
            "detailed JSON leaked {leaked}"
        );
    }
    assert!(doc.get("snapshot").is_none());
}

fn read_plan(kind: ProbeKind, stmt: &str) -> ProbePlan {
    ProbePlan {
        kind,
        verification_level: VerificationLevel::ObservedBoundedRead,
        target_principal: NativeId::new("alice"),
        target_resource: NativeId::new("HR.Payroll"),
        requires_ephemeral_connection: true,
        requires_impersonation: false,
        statements: vec![stmt.to_string()],
        cleanup_statements: Vec::new(),
        row_limit: 1,
        timeout_ms: 1000,
        notes: Vec::new(),
    }
}

// Newlines, parentheses and comments no longer slip side effects past the probe safety check,
// while the statements the real adapters plan still pass.
#[test]
fn probe_safety_scan_is_token_based() {
    let snap = demo_sqlserver_snapshot();
    let approval = ProbeApproval {
        approved_by_user: true,
        allow_impersonation: true,
        isolated_sandbox_confirmed_for_writes: false,
        is_production_connection: false,
    };
    for evasive in [
        "COPY\n(SELECT 1) TO PROGRAM 'id'",
        "SELECT 1 FROM t; DROP TABLE t",
        "CREATE(x int)",
        "SELECT 1/**/;DELETE FROM t",
        "/*!50000 DROP TABLE t */",
        "SELECT *\nINTO\tcopy_of_t FROM t",
        "EXEC('DROP TABLE t')",
        "EXEC sp_executesql N'SELECT 1'",
        "SELECT pg_read_file\n('/etc/passwd')",
        "SELECT * FROM url\n('http://x', CSV)",
        "SELECT 1 INTO\nOUTFILE '/tmp/x'",
        "SELECT * FROM t FOR\nUPDATE",
        "SELECT dblink_exec('host=x', 'DROP TABLE t')",
    ] {
        assert!(
            matches!(
                validate_probe_safety(
                    &snap,
                    &read_plan(ProbeKind::BoundedRead, evasive),
                    &approval,
                    None
                ),
                Err(ProbeError::UnsafeRoutineOrSideEffect { .. })
            ),
            "must reject: {evasive:?}"
        );
    }
    for planned in [
        "SELECT HAS_PERMS_BY_NAME(N'HR.Payroll', N'OBJECT', N'UPDATE') AS has_perm",
        "EXECUTE AS USER = N'alice'",
        "EXEC sys.sp_set_session_context @key = N'TenantId', @value = N't1'",
        "SELECT TOP (1) 1 AS probe_marker FROM [HR].[Update Log]",
        "SELECT pg_catalog.has_table_privilege('alice', 'app.invoices', 'DELETE')",
        "SELECT replace(name, 'a', 'b') FROM t LIMIT 1",
        "CHECK GRANT ALTER UPDATE ON `db`.`t`",
        "SHOW GRANTS FOR 'app'@'%'",
    ] {
        let kind = if planned.starts_with("CHECK") || planned.starts_with("SHOW") {
            ProbeKind::NativePermissionCheck
        } else {
            ProbeKind::BoundedRead
        };
        assert!(
            validate_probe_safety(&snap, &read_plan(kind, planned), &approval, None).is_ok(),
            "must allow: {planned:?}"
        );
    }
}
