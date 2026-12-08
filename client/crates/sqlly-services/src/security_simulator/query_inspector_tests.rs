use super::*;
use crate::security_simulator::adapters::SecurityAdapter;
use crate::security_simulator::adapters::fallback::FallbackSecurityAdapter;
use crate::security_simulator::adapters::redis::{RedisSecurityAdapter, parse_redis_acl_line};
use crate::security_simulator::core::{
    Principal, PrincipalAttributes, PrincipalKind, Resource, ResourceAttributes, ScopeId,
};

fn snapshot(db: DatabaseType, resources: &[&str]) -> SecuritySnapshot {
    let scope = ScopeId::database("c", "appdb");
    let mut s = SecuritySnapshot::empty("s", "c", "c", db, scope.clone());
    for r in resources {
        s.resources.push(Resource {
            id: NativeId::new(*r),
            display_name: r.to_string(),
            kind: ResourceKind::Table,
            scope: scope.clone(),
            parent: None,
            attributes: ResourceAttributes::default(),
            provenance: None,
        });
    }
    s
}

fn user(s: &mut SecuritySnapshot, name: &str, default_schema: Option<&str>, login: Option<&str>) {
    s.principals.push(Principal {
        id: NativeId::new(name),
        display_name: name.to_string(),
        kind: PrincipalKind::DatabaseUser,
        scope: s.scope.clone(),
        attributes: PrincipalAttributes {
            default_schema: default_schema.map(str::to_string),
            mapped_login: login.map(NativeId::new),
            ..Default::default()
        },
        provenance: None,
    });
}

fn inspect(
    s: &SecuritySnapshot,
    principal: &str,
    search_path: &[&str],
    sql: &str,
) -> QueryAuthorizationReport {
    let fallback = FallbackSecurityAdapter::new(s.database_type);
    let path: Vec<String> = search_path.iter().map(|p| p.to_string()).collect();
    inspect_query_authorization(
        s,
        &NativeId::new(principal),
        &SessionContext::default(),
        &path,
        sql,
        |snap, req| fallback.evaluate(snap, req),
    )
}

fn resolved(r: &QueryAuthorizationReport) -> Vec<(Option<String>, String)> {
    r.required_privileges
        .iter()
        .map(|p| {
            (
                p.resource.as_ref().map(|id| id.0.clone()),
                p.action.0.clone(),
            )
        })
        .collect()
}

fn some(id: &str, action: &str) -> (Option<String>, String) {
    (Some(id.to_string()), action.to_string())
}

#[test]
fn tsql_set_is_not_a_redis_command() {
    let s = snapshot(DatabaseType::SqlServer, &["dbo.Orders"]);
    let r = inspect(&s, "u", &[], "SET NOCOUNT ON; SELECT * FROM dbo.Orders");
    assert_eq!(resolved(&r), vec![some("dbo.Orders", "SELECT")]);
    let r = inspect(&s, "u", &[], "SET XACT_ABORT ON");
    assert!(r.required_privileges.is_empty());
}

#[test]
fn redis_commands_only_on_redis_snapshots() {
    let mut s = snapshot(DatabaseType::Redis, &[]);
    s.principals
        .push(parse_redis_acl_line("user app on ~app:* -@all +get +set", &s.scope).unwrap());
    let redis = RedisSecurityAdapter::new(DatabaseType::Redis);
    let r = inspect_query_authorization(
        &s,
        &NativeId::new("app"),
        &SessionContext::default(),
        &[],
        "GET app:1\nSET \"other key\" v\nMSET app:2 x app:3 y",
        |snap, req| redis.evaluate(snap, req),
    );
    assert_eq!(
        resolved(&r),
        vec![
            some("key:app:1", "GET"),
            some("key:other key", "SET"),
            some("key:app:2", "MSET"),
            some("key:app:3", "MSET"),
        ]
    );
    let outcomes: Vec<Outcome> = r
        .required_privileges
        .iter()
        .map(|p| p.decision.as_ref().unwrap().authorization)
        .collect();
    assert_eq!(
        outcomes,
        vec![
            Outcome::Allowed,
            Outcome::Denied,
            Outcome::Denied,
            Outcome::Denied
        ]
    );
    assert_eq!(r.overall_outcome, Outcome::Denied);
}

#[test]
fn default_schema_comes_from_the_requesting_principal() {
    let mut s = snapshot(DatabaseType::SqlServer, &["HR.Payroll", "dbo.Payroll"]);
    user(&mut s, "alice", Some("HR"), None);
    user(&mut s, "bob", Some("dbo"), Some("bob_login"));
    // A principal named like the schema must not be consulted.
    user(&mut s, "HR", Some("dbo"), None);
    let r = inspect(&s, "alice", &[], "SELECT * FROM Payroll");
    assert_eq!(resolved(&r), vec![some("HR.Payroll", "SELECT")]);
    let r = inspect(&s, "bob", &[], "SELECT * FROM Payroll");
    assert_eq!(resolved(&r), vec![some("dbo.Payroll", "SELECT")]);
    // A login resolves through the database user mapped to it.
    let mut s2 = snapshot(DatabaseType::SqlServer, &["HR.Payroll"]);
    user(&mut s2, "alice_user", Some("HR"), Some("alice_login"));
    let r = inspect(&s2, "alice_login", &[], "SELECT * FROM Payroll");
    assert_eq!(resolved(&r), vec![some("HR.Payroll", "SELECT")]);
}

#[test]
fn quoted_names_keep_their_dots_and_escapes() {
    let s = snapshot(DatabaseType::SqlServer, &["dbo.My.Table", "dbo.a]b"]);
    let r = inspect(&s, "u", &[], "SELECT * FROM [dbo].[My.Table]");
    assert_eq!(resolved(&r), vec![some("dbo.My.Table", "SELECT")]);
    let r = inspect(&s, "u", &[], "SELECT * FROM [My.Table]");
    assert_eq!(resolved(&r), vec![some("dbo.My.Table", "SELECT")]);
    let r = inspect(&s, "u", &[], "DELETE FROM dbo.[a]]b]");
    assert_eq!(resolved(&r), vec![some("dbo.a]b", "DELETE")]);

    let pg = snapshot(DatabaseType::Postgres, &["public.My.Table", "public.a\"b"]);
    let r = inspect(&pg, "u", &[], "SELECT * FROM \"My.Table\"");
    assert_eq!(resolved(&r), vec![some("public.My.Table", "SELECT")]);
    let r = inspect(&pg, "u", &[], "SELECT * FROM public.\"a\"\"b\"");
    assert_eq!(resolved(&r), vec![some("public.a\"b", "SELECT")]);

    let my = snapshot(DatabaseType::MySql, &["appdb.My.Table"]);
    let r = inspect(&my, "u", &[], "SELECT * FROM `My.Table`");
    assert_eq!(resolved(&r), vec![some("appdb.My.Table", "SELECT")]);
}

#[test]
fn identifier_case_folding_follows_the_engine() {
    let pg = snapshot(DatabaseType::Postgres, &["public.Orders", "public.items"]);
    let r = inspect(&pg, "u", &[], "SELECT * FROM orders");
    assert_eq!(
        resolved(&r)[0].0,
        None,
        "unquoted orders folds to lower case"
    );
    let r = inspect(&pg, "u", &[], "SELECT * FROM \"Orders\"");
    assert_eq!(resolved(&r), vec![some("public.Orders", "SELECT")]);
    let r = inspect(&pg, "u", &[], "SELECT * FROM PUBLIC.ITEMS");
    assert_eq!(resolved(&r), vec![some("public.items", "SELECT")]);

    let ora = snapshot(DatabaseType::Oracle, &["HR.EMP", "HR.MixedCase"]);
    let r = inspect(&ora, "u", &[], "SELECT * FROM hr.emp");
    assert_eq!(resolved(&r), vec![some("HR.EMP", "SELECT")]);
    let r = inspect(&ora, "u", &[], "SELECT * FROM hr.mixedcase");
    assert_eq!(resolved(&r)[0].0, None);
    let r = inspect(&ora, "hr", &[], "SELECT * FROM emp");
    assert_eq!(resolved(&r), vec![some("HR.EMP", "SELECT")], "own schema");

    let ss = snapshot(DatabaseType::SqlServer, &["dbo.Orders"]);
    let r = inspect(&ss, "u", &[], "select * from DBO.ORDERS");
    assert_eq!(resolved(&r), vec![some("dbo.Orders", "SELECT")]);
}

#[test]
fn postgres_search_path_user_and_mysql_current_database() {
    let pg = snapshot(DatabaseType::Postgres, &["alice.notes", "public.notes"]);
    let r = inspect(&pg, "alice", &[], "SELECT * FROM notes");
    assert_eq!(resolved(&r), vec![some("alice.notes", "SELECT")]);
    let r = inspect(&pg, "alice", &["public"], "SELECT * FROM notes");
    assert_eq!(resolved(&r), vec![some("public.notes", "SELECT")]);
    let r = inspect(
        &pg,
        "alice",
        &["\"$user\"", "public"],
        "SELECT * FROM notes",
    );
    assert_eq!(resolved(&r), vec![some("alice.notes", "SELECT")]);

    let my = snapshot(DatabaseType::MySql, &["appdb.t", "dbo.t"]);
    let r = inspect(&my, "u", &[], "SELECT * FROM t");
    assert_eq!(resolved(&r), vec![some("appdb.t", "SELECT")]);
}

#[test]
fn three_part_names_in_the_snapshot_database() {
    let s = snapshot(DatabaseType::SqlServer, &["dbo.Orders"]);
    let r = inspect(&s, "u", &[], "SELECT * FROM appdb.dbo.Orders");
    assert_eq!(resolved(&r), vec![some("dbo.Orders", "SELECT")]);
    let r = inspect(&s, "u", &[], "SELECT * FROM otherdb.dbo.Orders");
    assert_eq!(resolved(&r)[0].0, None);
}

#[test]
fn ctes_aliases_subqueries_and_comma_joins() {
    let s = snapshot(
        DatabaseType::Postgres,
        &[
            "public.real",
            "public.a",
            "public.b",
            "public.c",
            "public.orders",
        ],
    );
    let r = inspect(
        &s,
        "u",
        &[],
        "WITH orders AS (SELECT * FROM public.real), x(n) AS MATERIALIZED (SELECT 1) SELECT * FROM orders o JOIN x ON true",
    );
    assert_eq!(resolved(&r), vec![some("public.real", "SELECT")]);

    let r = inspect(
        &s,
        "u",
        &[],
        "SELECT * FROM a x, b AS y, (SELECT * FROM c) z JOIN orders ON 1=1",
    );
    assert_eq!(
        resolved(&r),
        vec![
            some("public.a", "SELECT"),
            some("public.b", "SELECT"),
            some("public.c", "SELECT"),
            some("public.orders", "SELECT"),
        ]
    );

    let r = inspect(&s, "u", &[], "SELECT * FROM a WHERE id = 1 FOR UPDATE");
    assert_eq!(resolved(&r), vec![some("public.a", "SELECT")]);
}

#[test]
fn update_with_where_needs_implicit_read() {
    let s = snapshot(DatabaseType::SqlServer, &["dbo.T"]);
    let r = inspect(&s, "u", &[], "UPDATE T SET [a.b] = 1, c = 2 WHERE id = 3");
    assert_eq!(r.required_privileges[0].columns, vec!["a.b", "c"]);
    assert!(
        r.required_privileges
            .iter()
            .any(|p| p.is_implicit_read && p.resource == Some(NativeId::new("dbo.T")))
    );
}
