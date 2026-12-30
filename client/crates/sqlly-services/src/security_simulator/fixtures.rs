use sqlly_core::DatabaseType;

use super::adapters::redis::parse_redis_acl_line;
use super::core::{
    CatalogProvenance, Effect, EngineVersion, EvidenceCategory, EvidenceCompleteness,
    ExecutionSecurityMode, Grant, MaskKind, MaskingRule, Membership, MembershipOptions,
    NativeAction, NativeId, PolicyCommand, PolicyModality, PolicyRule, Principal,
    PrincipalAttributes, PrincipalKind, Resource, ResourceAttributes, ResourceKind, ScopeId,
    SecuritySnapshot, SqlServerPredicateKind,
};

fn mark_all_complete(snap: &mut SecuritySnapshot) {
    for cat in [
        EvidenceCategory::Principals,
        EvidenceCategory::RoleMemberships,
        EvidenceCategory::ServerPermissions,
        EvidenceCategory::ObjectPermissions,
        EvidenceCategory::ColumnPermissions,
        EvidenceCategory::Ownership,
        EvidenceCategory::RowPolicies,
        EvidenceCategory::ColumnMasks,
        EvidenceCategory::EncryptionMetadata,
        EvidenceCategory::RoutinesAndViews,
        EvidenceCategory::SessionContext,
    ] {
        snap.completeness
            .insert(cat, EvidenceCompleteness::Complete);
    }
}

/// Deterministic SQL Server fixture exercising `alice -> PayrollReaders -> SELECT on HR.Payroll -> tenant predicate -> masked TaxId`,
/// plus ownership chaining, dynamic SQL, orphaned user, and column vs table DENY exceptions.
pub fn demo_sqlserver_snapshot() -> SecuritySnapshot {
    let scope = ScopeId::database("demo-mssql", "CorpDb");
    let mut snap = SecuritySnapshot::empty(
        "fixture-mssql-corpdb",
        "demo-mssql",
        "SQL Server Demo (CorpDb)",
        DatabaseType::SqlServer,
        scope.clone(),
    );
    snap.captured_at_utc = "2026-12-03T12:00:00Z".to_string();
    snap.collector_identity = "sec_auditor (db user: sec_auditor)".to_string();
    snap.engine_version = EngineVersion::parse(
        "16.0.4135.4",
        Some("Developer Edition (64-bit)".to_string()),
        false,
    );
    mark_all_complete(&mut snap);

    let prov = Some(CatalogProvenance {
        source_object: "sys.database_principals".to_string(),
        query_or_api: "fixture".to_string(),
        observed_at_utc: snap.captured_at_utc.clone(),
        raw_detail: None,
    });

    snap.principals = vec![
        Principal {
            id: NativeId::new("public"),
            display_name: "public".to_string(),
            kind: PrincipalKind::PublicPseudoRole,
            scope: scope.clone(),
            attributes: PrincipalAttributes {
                inherit_privileges: true,
                default_role_all: true,
                ..Default::default()
            },
            provenance: prov.clone(),
        },
        Principal {
            id: NativeId::new("dbo"),
            display_name: "dbo".to_string(),
            kind: PrincipalKind::DatabaseUser,
            scope: scope.clone(),
            attributes: PrincipalAttributes {
                is_superuser: true,
                can_login: true,
                inherit_privileges: true,
                default_schema: Some("dbo".to_string()),
                default_role_all: true,
                ..Default::default()
            },
            provenance: prov.clone(),
        },
        Principal {
            id: NativeId::new("alice"),
            display_name: "alice".to_string(),
            kind: PrincipalKind::DatabaseUser,
            scope: scope.clone(),
            attributes: PrincipalAttributes {
                can_login: true,
                inherit_privileges: true,
                mapped_login: Some(NativeId::new("server:CORP\\alice")),
                default_schema: Some("HR".to_string()),
                default_role_all: true,
                ..Default::default()
            },
            provenance: prov.clone(),
        },
        Principal {
            id: NativeId::new("bob"),
            display_name: "bob".to_string(),
            kind: PrincipalKind::DatabaseUser,
            scope: scope.clone(),
            attributes: PrincipalAttributes {
                can_login: true,
                inherit_privileges: true,
                mapped_login: Some(NativeId::new("server:bob_sql")),
                default_schema: Some("dbo".to_string()),
                default_role_all: true,
                ..Default::default()
            },
            provenance: prov.clone(),
        },
        Principal {
            id: NativeId::new("legacy_restore_user"),
            display_name: "legacy_restore_user".to_string(),
            kind: PrincipalKind::DatabaseUser,
            scope: scope.clone(),
            attributes: PrincipalAttributes {
                can_login: false,
                is_orphaned: true,
                inherit_privileges: true,
                ..Default::default()
            },
            provenance: prov.clone(),
        },
        Principal {
            id: NativeId::new("PayrollReaders"),
            display_name: "PayrollReaders".to_string(),
            kind: PrincipalKind::Role,
            scope: scope.clone(),
            attributes: PrincipalAttributes {
                inherit_privileges: true,
                default_role_all: true,
                ..Default::default()
            },
            provenance: prov.clone(),
        },
        Principal {
            id: NativeId::new("PayrollAuditors"),
            display_name: "PayrollAuditors".to_string(),
            kind: PrincipalKind::Role,
            scope: scope.clone(),
            attributes: PrincipalAttributes {
                inherit_privileges: true,
                default_role_all: true,
                ..Default::default()
            },
            provenance: prov.clone(),
        },
        Principal {
            id: NativeId::new("db_datareader"),
            display_name: "db_datareader".to_string(),
            kind: PrincipalKind::Role,
            scope: scope.clone(),
            attributes: PrincipalAttributes {
                inherit_privileges: true,
                is_fixed_role: true,
                default_role_all: true,
                ..Default::default()
            },
            provenance: prov,
        },
    ];

    snap.memberships = vec![
        Membership {
            grantor: None,
            member: NativeId::new("alice"),
            role: NativeId::new("PayrollReaders"),
            options: MembershipOptions::default(),
            provenance: None,
        },
        Membership {
            grantor: None,
            member: NativeId::new("PayrollAuditors"),
            role: NativeId::new("PayrollReaders"),
            options: MembershipOptions::default(),
            provenance: None,
        },
    ];

    snap.resources = vec![
        Resource {
            id: NativeId::new("schema:HR"),
            display_name: "HR".to_string(),
            kind: ResourceKind::Schema,
            scope: scope.clone(),
            parent: None,
            attributes: ResourceAttributes {
                owner: Some(NativeId::new("dbo")),
                ..Default::default()
            },
            provenance: None,
        },
        Resource {
            id: NativeId::new("HR.Payroll"),
            display_name: "HR.Payroll".to_string(),
            kind: ResourceKind::Table,
            scope: scope.clone(),
            parent: Some(NativeId::new("schema:HR")),
            attributes: ResourceAttributes {
                owner: Some(NativeId::new("dbo")),
                rls_enabled: true,
                columns: vec![
                    "PayrollId".to_string(),
                    "TenantId".to_string(),
                    "EmployeeName".to_string(),
                    "Salary".to_string(),
                    "TaxId".to_string(),
                    "BankRoutingEncrypted".to_string(),
                ],
                sensitive_classification: Some("Confidential / PII".to_string()),
                is_tenant_scoped: true,
                tenant_column: Some("TenantId".to_string()),
                ..Default::default()
            },
            provenance: None,
        },
        Resource {
            id: NativeId::new("HR.PayrollSummaryView"),
            display_name: "HR.PayrollSummaryView".to_string(),
            kind: ResourceKind::View,
            scope: scope.clone(),
            parent: Some(NativeId::new("schema:HR")),
            attributes: ResourceAttributes {
                owner: Some(NativeId::new("dbo")),
                security_mode: Some(ExecutionSecurityMode::OwnerChained),
                dependencies: vec![NativeId::new("HR.Payroll")],
                ..Default::default()
            },
            provenance: None,
        },
        Resource {
            id: NativeId::new("HR.SearchPayrollDynamic"),
            display_name: "HR.SearchPayrollDynamic".to_string(),
            kind: ResourceKind::Procedure,
            scope: scope.clone(),
            parent: Some(NativeId::new("schema:HR")),
            attributes: ResourceAttributes {
                owner: Some(NativeId::new("dbo")),
                security_mode: Some(ExecutionSecurityMode::OwnerChained),
                has_dynamic_sql: true,
                dependencies: vec![NativeId::new("HR.Payroll")],
                ..Default::default()
            },
            provenance: None,
        },
    ];

    snap.grants = vec![
        Grant {
            subject: NativeId::new("PayrollReaders"),
            resource: NativeId::new("HR.Payroll"),
            action: NativeAction::new("SELECT"),
            columns: Vec::new(),
            effect: Effect::Allow,
            grantor: Some(NativeId::new("dbo")),
            delegable: false,
            is_default_acl: false,
            is_future_grant: false,
            host_scope: None,
            condition: None,
            provenance: None,
        },
        Grant {
            subject: NativeId::new("bob"),
            resource: NativeId::new("HR.Payroll"),
            action: NativeAction::new("SELECT"),
            columns: Vec::new(),
            effect: Effect::Deny,
            grantor: Some(NativeId::new("dbo")),
            delegable: false,
            is_default_acl: false,
            is_future_grant: false,
            host_scope: None,
            condition: None,
            provenance: None,
        },
        Grant {
            subject: NativeId::new("bob"),
            resource: NativeId::new("HR.Payroll"),
            action: NativeAction::new("SELECT"),
            columns: vec!["EmployeeName".to_string()],
            effect: Effect::Allow,
            grantor: Some(NativeId::new("dbo")),
            delegable: false,
            is_default_acl: false,
            is_future_grant: false,
            host_scope: None,
            condition: None,
            provenance: None,
        },
        Grant {
            subject: NativeId::new("bob"),
            resource: NativeId::new("HR.PayrollSummaryView"),
            action: NativeAction::new("SELECT"),
            columns: Vec::new(),
            effect: Effect::Allow,
            grantor: Some(NativeId::new("dbo")),
            delegable: false,
            is_default_acl: false,
            is_future_grant: false,
            host_scope: None,
            condition: None,
            provenance: None,
        },
        Grant {
            subject: NativeId::new("bob"),
            resource: NativeId::new("HR.SearchPayrollDynamic"),
            action: NativeAction::new("EXECUTE"),
            columns: Vec::new(),
            effect: Effect::Allow,
            grantor: Some(NativeId::new("dbo")),
            delegable: false,
            is_default_acl: false,
            is_future_grant: false,
            host_scope: None,
            condition: None,
            provenance: None,
        },
    ];

    snap.policies = vec![
        PolicyRule {
            id: NativeId::new("HR.TenantPayrollPolicy:filter"),
            name: "TenantPayrollFilter".to_string(),
            resource: NativeId::new("HR.Payroll"),
            enabled: true,
            modality: PolicyModality::Restrictive,
            command: PolicyCommand::Select,
            sql_server_kind: Some(SqlServerPredicateKind::Filter),
            target_roles: Vec::new(),
            using_predicate: Some("TenantId = SESSION_CONTEXT(N'TenantId')".to_string()),
            check_predicate: None,
            context_requirements: vec!["TenantId".to_string()],
            provenance: None,
        },
        PolicyRule {
            id: NativeId::new("HR.TenantPayrollPolicy:block"),
            name: "TenantPayrollBlock".to_string(),
            resource: NativeId::new("HR.Payroll"),
            enabled: true,
            modality: PolicyModality::Restrictive,
            command: PolicyCommand::All,
            sql_server_kind: Some(SqlServerPredicateKind::BlockAfterInsert),
            target_roles: Vec::new(),
            using_predicate: None,
            check_predicate: Some("TenantId = SESSION_CONTEXT(N'TenantId')".to_string()),
            context_requirements: vec!["TenantId".to_string()],
            provenance: None,
        },
    ];

    snap.masks = vec![
        MaskingRule {
            id: NativeId::new("ddm:HR.Payroll.TaxId"),
            resource: NativeId::new("HR.Payroll"),
            column: "TaxId".to_string(),
            kind: MaskKind::DynamicDataMask,
            mask_expression: "partial(0,\"XXX-XX-\",4)".to_string(),
            unmask_action: Some(NativeAction::new("UNMASK")),
            unmask_roles: vec![NativeId::new("dbo")],
            requires_client_key: false,
            provenance: None,
        },
        MaskingRule {
            id: NativeId::new("ae:HR.Payroll.BankRoutingEncrypted"),
            resource: NativeId::new("HR.Payroll"),
            column: "BankRoutingEncrypted".to_string(),
            kind: MaskKind::AlwaysEncryptedDeterministic,
            mask_expression: "DETERMINISTIC (CMK_Auto1)".to_string(),
            unmask_action: None,
            unmask_roles: Vec::new(),
            requires_client_key: true,
            provenance: None,
        },
    ];

    snap
}

/// Deterministic PostgreSQL 17 fixture exercising schema USAGE prerequisites, role INHERIT vs SET ROLE,
/// permissive + restrictive RLS, USING vs WITH CHECK, and FORCE RLS.
pub fn demo_postgres_snapshot() -> SecuritySnapshot {
    let scope = ScopeId::database("demo-pg", "saas_prod");
    let mut snap = SecuritySnapshot::empty(
        "fixture-pg-saas",
        "demo-pg",
        "PostgreSQL Demo (saas_prod)",
        DatabaseType::Postgres,
        scope.clone(),
    );
    snap.captured_at_utc = "2026-12-03T12:00:00Z".to_string();
    snap.collector_identity = "postgres".to_string();
    snap.engine_version = EngineVersion::parse("17.2", None, false);
    mark_all_complete(&mut snap);

    snap.principals = vec![
        Principal {
            id: NativeId::new("PUBLIC"),
            display_name: "PUBLIC".to_string(),
            kind: PrincipalKind::PublicPseudoRole,
            scope: scope.clone(),
            attributes: PrincipalAttributes {
                inherit_privileges: true,
                default_role_all: true,
                ..Default::default()
            },
            provenance: None,
        },
        Principal {
            id: NativeId::new("postgres"),
            display_name: "postgres".to_string(),
            kind: PrincipalKind::Login,
            scope: scope.clone(),
            attributes: PrincipalAttributes {
                is_superuser: true,
                bypass_rls: true,
                can_login: true,
                inherit_privileges: true,
                default_role_all: true,
                ..Default::default()
            },
            provenance: None,
        },
        Principal {
            id: NativeId::new("app_owner"),
            display_name: "app_owner".to_string(),
            kind: PrincipalKind::Role,
            scope: scope.clone(),
            attributes: PrincipalAttributes {
                inherit_privileges: true,
                default_role_all: true,
                ..Default::default()
            },
            provenance: None,
        },
        Principal {
            id: NativeId::new("tenant_reader"),
            display_name: "tenant_reader".to_string(),
            kind: PrincipalKind::Role,
            scope: scope.clone(),
            attributes: PrincipalAttributes {
                inherit_privileges: true,
                default_role_all: true,
                ..Default::default()
            },
            provenance: None,
        },
        Principal {
            id: NativeId::new("breakglass_admin"),
            display_name: "breakglass_admin".to_string(),
            kind: PrincipalKind::Role,
            scope: scope.clone(),
            attributes: PrincipalAttributes {
                bypass_rls: true,
                inherit_privileges: true,
                default_role_all: true,
                ..Default::default()
            },
            provenance: None,
        },
        Principal {
            id: NativeId::new("api_worker"),
            display_name: "api_worker".to_string(),
            kind: PrincipalKind::Login,
            scope: scope.clone(),
            attributes: PrincipalAttributes {
                can_login: true,
                inherit_privileges: true,
                default_role_all: true,
                ..Default::default()
            },
            provenance: None,
        },
    ];

    snap.memberships = vec![
        Membership {
            grantor: None,
            member: NativeId::new("api_worker"),
            role: NativeId::new("tenant_reader"),
            options: MembershipOptions {
                inherit: true,
                can_set_role: true,
                admin_option: false,
                default_active: true,
            },
            provenance: None,
        },
        Membership {
            grantor: None,
            member: NativeId::new("api_worker"),
            role: NativeId::new("breakglass_admin"),
            options: MembershipOptions {
                inherit: false,
                can_set_role: true,
                admin_option: false,
                default_active: false,
            },
            provenance: None,
        },
    ];

    snap.resources = vec![
        Resource {
            id: NativeId::new("schema:app"),
            display_name: "app".to_string(),
            kind: ResourceKind::Schema,
            scope: scope.clone(),
            parent: None,
            attributes: ResourceAttributes {
                owner: Some(NativeId::new("app_owner")),
                ..Default::default()
            },
            provenance: None,
        },
        Resource {
            id: NativeId::new("schema:locked_hr"),
            display_name: "locked_hr".to_string(),
            kind: ResourceKind::Schema,
            scope: scope.clone(),
            parent: None,
            attributes: ResourceAttributes {
                owner: Some(NativeId::new("app_owner")),
                ..Default::default()
            },
            provenance: None,
        },
        Resource {
            id: NativeId::new("app.invoices"),
            display_name: "app.invoices".to_string(),
            kind: ResourceKind::Table,
            scope: scope.clone(),
            parent: Some(NativeId::new("schema:app")),
            attributes: ResourceAttributes {
                owner: Some(NativeId::new("app_owner")),
                rls_enabled: true,
                force_rls: false,
                is_tenant_scoped: true,
                tenant_column: Some("tenant_id".to_string()),
                columns: vec![
                    "invoice_id".to_string(),
                    "tenant_id".to_string(),
                    "status".to_string(),
                    "amount_cents".to_string(),
                ],
                ..Default::default()
            },
            provenance: None,
        },
        Resource {
            id: NativeId::new("locked_hr.compensation"),
            display_name: "locked_hr.compensation".to_string(),
            kind: ResourceKind::Table,
            scope: scope.clone(),
            parent: Some(NativeId::new("schema:locked_hr")),
            attributes: ResourceAttributes {
                owner: Some(NativeId::new("app_owner")),
                rls_enabled: true,
                force_rls: true,
                ..Default::default()
            },
            provenance: None,
        },
    ];

    snap.grants = vec![
        Grant {
            subject: NativeId::new("tenant_reader"),
            resource: NativeId::new("schema:app"),
            action: NativeAction::new("USAGE"),
            columns: Vec::new(),
            effect: Effect::Allow,
            grantor: Some(NativeId::new("app_owner")),
            delegable: false,
            is_default_acl: false,
            is_future_grant: false,
            host_scope: None,
            condition: None,
            provenance: None,
        },
        Grant {
            subject: NativeId::new("tenant_reader"),
            resource: NativeId::new("app.invoices"),
            action: NativeAction::new("SELECT"),
            columns: Vec::new(),
            effect: Effect::Allow,
            grantor: Some(NativeId::new("app_owner")),
            delegable: false,
            is_default_acl: false,
            is_future_grant: false,
            host_scope: None,
            condition: None,
            provenance: None,
        },
        Grant {
            subject: NativeId::new("tenant_reader"),
            resource: NativeId::new("app.invoices"),
            action: NativeAction::new("INSERT"),
            columns: Vec::new(),
            effect: Effect::Allow,
            grantor: Some(NativeId::new("app_owner")),
            delegable: false,
            is_default_acl: false,
            is_future_grant: false,
            host_scope: None,
            condition: None,
            provenance: None,
        },
        // Table grant WITHOUT schema USAGE on `locked_hr` (exercises AC13).
        Grant {
            subject: NativeId::new("tenant_reader"),
            resource: NativeId::new("locked_hr.compensation"),
            action: NativeAction::new("SELECT"),
            columns: Vec::new(),
            effect: Effect::Allow,
            grantor: Some(NativeId::new("app_owner")),
            delegable: false,
            is_default_acl: false,
            is_future_grant: false,
            host_scope: None,
            condition: None,
            provenance: None,
        },
        Grant {
            subject: NativeId::new("breakglass_admin"),
            resource: NativeId::new("schema:locked_hr"),
            action: NativeAction::new("USAGE"),
            columns: Vec::new(),
            effect: Effect::Allow,
            grantor: Some(NativeId::new("app_owner")),
            delegable: false,
            is_default_acl: false,
            is_future_grant: false,
            host_scope: None,
            condition: None,
            provenance: None,
        },
        Grant {
            subject: NativeId::new("breakglass_admin"),
            resource: NativeId::new("locked_hr.compensation"),
            action: NativeAction::new("SELECT"),
            columns: Vec::new(),
            effect: Effect::Allow,
            grantor: Some(NativeId::new("app_owner")),
            delegable: false,
            is_default_acl: false,
            is_future_grant: false,
            host_scope: None,
            condition: None,
            provenance: None,
        },
    ];

    snap.policies = vec![PolicyRule {
        id: NativeId::new("app.invoices:tenant_isolation"),
        name: "tenant_isolation".to_string(),
        resource: NativeId::new("app.invoices"),
        enabled: true,
        modality: PolicyModality::Permissive,
        command: PolicyCommand::All,
        sql_server_kind: None,
        target_roles: vec![NativeId::new("tenant_reader")],
        using_predicate: Some("tenant_id = current_setting('app.tenant_id', true)".to_string()),
        check_predicate: Some("tenant_id = current_setting('app.tenant_id', true)".to_string()),
        context_requirements: vec!["app.tenant_id".to_string()],
        provenance: None,
    }];

    snap
}

/// Deterministic Redis 7 ACL fixture exercising key-pattern denials and hash stripping.
pub fn demo_redis_snapshot() -> SecuritySnapshot {
    let scope = ScopeId::server("demo-redis", "redis.internal:6379");
    let mut snap = SecuritySnapshot::empty(
        "fixture-redis-acl",
        "demo-redis",
        "Redis 7 ACL Demo",
        DatabaseType::Redis,
        scope.clone(),
    );
    snap.captured_at_utc = "2026-12-03T12:00:00Z".to_string();
    snap.collector_identity = "default".to_string();
    snap.engine_version = EngineVersion::parse("7.2.4", None, false);
    mark_all_complete(&mut snap);

    for line in [
        "user default on #8c6976e5b5410415bde908bd4dee15dfb167a9c873fc4bb8a81f6f2ab448a918 ~* &* +@all",
        "user cache_reader on #2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824 ~tenant_a:* +@read -keys",
        "user billing_svc on resetkeys (%R~tenant_a:invoice:* +get +hgetall) (%W~tenant_a:queue:* +lpush)",
    ] {
        if let Some(p) = parse_redis_acl_line(line, &scope) {
            snap.principals.push(p);
        }
    }

    snap.resources = vec![
        Resource {
            id: NativeId::new("key:tenant_a:profile:1"),
            display_name: "tenant_a:profile:1".to_string(),
            kind: ResourceKind::RedisKey,
            scope: scope.clone(),
            parent: None,
            attributes: ResourceAttributes::default(),
            provenance: None,
        },
        Resource {
            id: NativeId::new("key:tenant_b:profile:1"),
            display_name: "tenant_b:profile:1".to_string(),
            kind: ResourceKind::RedisKey,
            scope,
            parent: None,
            attributes: ResourceAttributes::default(),
            provenance: None,
        },
    ];

    snap
}

pub fn demo_snapshot_for(database_type: DatabaseType) -> SecuritySnapshot {
    match database_type {
        DatabaseType::Postgres
        | DatabaseType::AmazonAuroraPostgres
        | DatabaseType::AmazonRdsPostgres
        | DatabaseType::AzurePostgresFlexible
        | DatabaseType::CloudSqlPostgres
        | DatabaseType::Neon
        | DatabaseType::Supabase
        | DatabaseType::WarehousePg => demo_postgres_snapshot(),
        DatabaseType::Redis
        | DatabaseType::Valkey
        | DatabaseType::KeyDb
        | DatabaseType::DragonflyDb
        | DatabaseType::AmazonElastiCache
        | DatabaseType::AmazonMemoryDb => demo_redis_snapshot(),
        _ => demo_sqlserver_snapshot(),
    }
}
