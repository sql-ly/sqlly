//! Live Redis / Valkey checks for the Security Simulator's Redis adapter: ACL users covering each
//! rule form are created on a throwaway server, discovery runs through the real adapter path
//! (`DefaultQueryExecutor`), and every `evaluate()` verdict is compared with what the server does
//! when the command actually runs as that user (AUTH), cross-checked with `ACL DRYRUN`.
//!
//! Opt-in only; every test skips unless `SQLLY_SECSIM_LIVE=1` and an admin URL is set:
//!
//! ```text
//! docker run -d --name sqlly-secsim-redis-redis-qi -p 60140:6379 redis:8.0 redis-server --requirepass adminpw
//! docker run -d --name sqlly-secsim-valkey-redis-qi -p 60141:6379 valkey/valkey:8 valkey-server --requirepass adminpw
//! SQLLY_SECSIM_LIVE=1 \
//!   SQLLY_SECSIM_REDIS_URL=redis://default:adminpw@127.0.0.1:60140 \
//!   SQLLY_SECSIM_VALKEY_URL=redis://default:adminpw@127.0.0.1:60141 \
//!   cargo test -p sqlly-services --test security_simulator_redis_qi_live -- --test-threads=1 --nocapture
//! ```
//!
//! The tests create users prefixed `secsim_` and run `FLUSHALL`, so never point them at a server
//! holding data you care about.

#![cfg(not(target_arch = "wasm32"))]
#![recursion_limit = "256"]

use sqlly_core::{CellValue, ConnectionProfile, DatabaseType};
use sqlly_engines::redis::{RedisClient, open_client, profile_from_url, query_rows_on_client};
use sqlly_intel::query::safety::redis::quote_argument;
use sqlly_services::DefaultQueryExecutor;
use sqlly_services::security_simulator::adapters::redis::RedisCatalogSource;
use sqlly_services::security_simulator::{
    AccessRequest, CancelToken, DiscoveryScope, EvidenceCategory, NativeId, Outcome,
    SecuritySnapshot, SessionContext, adapter_for, inspect_query_authorization,
};

fn admin_url(var: &str) -> Option<String> {
    if std::env::var("SQLLY_SECSIM_LIVE").ok().as_deref() != Some("1") {
        eprintln!("skipping: SQLLY_SECSIM_LIVE is not 1");
        return None;
    }
    let url = std::env::var(var).ok().filter(|v| !v.is_empty());
    if url.is_none() {
        eprintln!("skipping: {var} is not set");
    }
    url
}

fn user_url(admin: &str, user: &str, password: &str) -> String {
    let (scheme, rest) = admin.split_once("://").expect("scheme");
    let host = rest.rsplit_once('@').map(|(_, h)| h).unwrap_or(rest);
    format!("{scheme}://{user}:{password}@{host}")
}

fn profile(url: &str, db: DatabaseType) -> ConnectionProfile {
    let mut p = profile_from_url("secsim-live", url).expect("usable URL");
    p.database_type = db;
    p
}

fn text(cell: &CellValue) -> String {
    match cell {
        CellValue::String(s) => s.clone(),
        CellValue::I64(n) => n.to_string(),
        CellValue::F64(f) => f.to_string(),
        CellValue::Bool(b) => b.to_string(),
        CellValue::Null => String::new(),
        CellValue::Bytes(b) => String::from_utf8_lossy(b).into_owned(),
    }
}

fn line(args: &[&str]) -> String {
    args.iter()
        .map(|a| quote_argument(a.as_bytes()))
        .collect::<Vec<_>>()
        .join(" ")
}

async fn admin_run(client: &RedisClient, args: &[&str]) -> String {
    let rs = query_rows_on_client(client, &line(args))
        .await
        .unwrap_or_else(|e| panic!("{args:?}: {e}"));
    rs.rows
        .first()
        .and_then(|r| r.last())
        .map(text)
        .unwrap_or_default()
}

/// Users covering each ACL rule form. Passwords are `pw-<name>`. Every user that runs commands
/// keeps `+ping`, which the SQLLY driver sends when it connects.
const USERS: &[(&str, &[&str])] = &[
    ("secsim_str", &["on", "~*", "+@string", "+ping"]),
    (
        "secsim_nodanger",
        &["on", "~*", "&*", "+@all", "-@dangerous"],
    ),
    ("secsim_admin", &["on", "~*", "+@admin", "+ping"]),
    // Everything before `reset` must be forgotten.
    (
        "secsim_reset",
        &[
            "on", "~*", "&*", "+@all", "reset", "on", "~a:*", "+get", "+ping",
        ],
    ),
    (
        "secsim_bare",
        &[
            "on",
            "allkeys",
            "allcommands",
            "resetkeys",
            "~b:*",
            "nocommands",
            "+get",
            "+set",
            "+ping",
        ],
    ),
    (
        "secsim_sub",
        &[
            "on",
            "~*",
            "-@all",
            "+client|list",
            "+config|get",
            "+select|0",
            "+ping",
        ],
    ),
    ("secsim_sub2", &["on", "~*", "+@all", "-config|set"]),
    ("secsim_rw", &["on", "%R~r:*", "%W~w:*", "~both:*", "+@all"]),
    ("secsim_merge", &["on", "%R~m", "%W~m", "+@all"]),
    (
        "secsim_sel",
        &["on", "~a:*", "-@all", "+get", "+ping", "(~b:* +set)"],
    ),
    ("secsim_chan", &["on", "resetchannels", "&news:*", "+@all"]),
    ("secsim_glob", &["on", "~t[ab]:*", "~lit\\*", "+@all"]),
    ("secsim_off", &["off", "~*", "+@all"]),
    // Discovery collectors with less than full access.
    (
        "secsim_collect_cat",
        &[
            "on",
            "+acl|list",
            "+acl|whoami",
            "+acl|cat",
            "+info",
            "+ping",
        ],
    ),
    (
        "secsim_collect_min",
        &["on", "+acl|list", "+acl|whoami", "+info", "+ping"],
    ),
];

#[derive(Clone, Copy)]
enum Check {
    /// Run the command as the user; NOPERM / failed AUTH means denied.
    Exec,
    /// The SQLLY Redis driver intercepts or refuses this command (KEYS is a virtual scan,
    /// SUBSCRIBE blocks), so the server's `ACL DRYRUN` is the ground truth.
    DryRun,
}

struct Case {
    user: &'static str,
    args: &'static [&'static str],
    resource: &'static str,
    action: &'static str,
    check: Check,
}

const fn case(
    user: &'static str,
    args: &'static [&'static str],
    resource: &'static str,
    action: &'static str,
    check: Check,
) -> Case {
    Case {
        user,
        args,
        resource,
        action,
        check,
    }
}

const CASES: &[Case] = &[
    case("secsim_str", &["GET", "k"], "key:k", "GET", Check::Exec),
    case(
        "secsim_str",
        &["SET", "k", "v"],
        "key:k",
        "SET",
        Check::Exec,
    ),
    case(
        "secsim_str",
        &["HGET", "h", "f"],
        "key:h",
        "HGET",
        Check::Exec,
    ),
    case(
        "secsim_nodanger",
        &["GET", "k"],
        "key:k",
        "GET",
        Check::Exec,
    ),
    case(
        "secsim_nodanger",
        &["KEYS", "*"],
        "command:keys",
        "KEYS",
        Check::DryRun,
    ),
    case(
        "secsim_nodanger",
        &["SORT", "l"],
        "key:l",
        "SORT",
        Check::Exec,
    ),
    case(
        "secsim_nodanger",
        &["FLUSHDB"],
        "command:flushdb",
        "FLUSHDB",
        Check::DryRun,
    ),
    case(
        "secsim_nodanger",
        &["CONFIG", "GET", "maxmemory"],
        "command:config",
        "CONFIG GET",
        Check::Exec,
    ),
    case(
        "secsim_admin",
        &["CONFIG", "GET", "maxmemory"],
        "command:config",
        "CONFIG GET",
        Check::Exec,
    ),
    case(
        "secsim_admin",
        &["KEYS", "*"],
        "command:keys",
        "KEYS",
        Check::DryRun,
    ),
    case("secsim_admin", &["GET", "k"], "key:k", "GET", Check::Exec),
    case(
        "secsim_reset",
        &["GET", "a:1"],
        "key:a:1",
        "GET",
        Check::Exec,
    ),
    case("secsim_reset", &["GET", "z"], "key:z", "GET", Check::Exec),
    case(
        "secsim_reset",
        &["SET", "a:1", "v"],
        "key:a:1",
        "SET",
        Check::Exec,
    ),
    case(
        "secsim_reset",
        &["PUBLISH", "news:1", "x"],
        "channel:news:1",
        "PUBLISH",
        Check::Exec,
    ),
    case("secsim_bare", &["GET", "a"], "key:a", "GET", Check::Exec),
    case(
        "secsim_bare",
        &["SET", "b:1", "v"],
        "key:b:1",
        "SET",
        Check::Exec,
    ),
    case(
        "secsim_bare",
        &["DEL", "b:1"],
        "key:b:1",
        "DEL",
        Check::Exec,
    ),
    case(
        "secsim_sub",
        &["CLIENT", "LIST"],
        "command:client",
        "CLIENT LIST",
        Check::Exec,
    ),
    case(
        "secsim_sub",
        &["CLIENT", "KILL", "ID", "999999"],
        "command:client",
        "CLIENT KILL",
        Check::DryRun,
    ),
    case(
        "secsim_sub",
        &["CONFIG", "GET", "maxmemory"],
        "command:config",
        "CONFIG GET",
        Check::Exec,
    ),
    case(
        "secsim_sub",
        &["CONFIG", "SET", "maxmemory", "0"],
        "command:config",
        "CONFIG SET",
        Check::DryRun,
    ),
    case(
        "secsim_sub",
        &["SELECT", "0"],
        "command:select",
        "SELECT 0",
        Check::DryRun,
    ),
    case(
        "secsim_sub",
        &["SELECT", "1"],
        "command:select",
        "SELECT 1",
        Check::DryRun,
    ),
    case("secsim_sub", &["GET", "k"], "key:k", "GET", Check::Exec),
    case(
        "secsim_sub2",
        &["CONFIG", "GET", "maxmemory"],
        "command:config",
        "CONFIG GET",
        Check::Exec,
    ),
    case(
        "secsim_sub2",
        &["CONFIG", "SET", "maxmemory", "0"],
        "command:config",
        "CONFIG SET",
        Check::DryRun,
    ),
    case("secsim_rw", &["GET", "r:1"], "key:r:1", "GET", Check::Exec),
    case(
        "secsim_rw",
        &["SET", "r:1", "v"],
        "key:r:1",
        "SET",
        Check::Exec,
    ),
    case(
        "secsim_rw",
        &["SET", "w:1", "v"],
        "key:w:1",
        "SET",
        Check::Exec,
    ),
    case(
        "secsim_rw",
        &["SET", "w:1", "v", "GET"],
        "key:w:1",
        "SET GET",
        Check::Exec,
    ),
    case("secsim_rw", &["GET", "w:1"], "key:w:1", "GET", Check::Exec),
    case(
        "secsim_rw",
        &["INCR", "w:n"],
        "key:w:n",
        "INCR",
        Check::Exec,
    ),
    case(
        "secsim_rw",
        &["INCR", "both:n"],
        "key:both:n",
        "INCR",
        Check::Exec,
    ),
    case(
        "secsim_rw",
        &["EXISTS", "w:1"],
        "key:w:1",
        "EXISTS",
        Check::Exec,
    ),
    case(
        "secsim_rw",
        &["EXISTS", "r:1"],
        "key:r:1",
        "EXISTS",
        Check::Exec,
    ),
    case(
        "secsim_rw",
        &["LPUSH", "w:l", "x"],
        "key:w:l",
        "LPUSH",
        Check::Exec,
    ),
    case(
        "secsim_rw",
        &["LPUSH", "r:l", "x"],
        "key:r:l",
        "LPUSH",
        Check::Exec,
    ),
    case("secsim_rw", &["DEL", "w:1"], "key:w:1", "DEL", Check::Exec),
    case("secsim_merge", &["INCR", "m"], "key:m", "INCR", Check::Exec),
    case("secsim_sel", &["GET", "a:1"], "key:a:1", "GET", Check::Exec),
    case(
        "secsim_sel",
        &["SET", "b:1", "v"],
        "key:b:1",
        "SET",
        Check::Exec,
    ),
    case("secsim_sel", &["GET", "b:1"], "key:b:1", "GET", Check::Exec),
    case(
        "secsim_sel",
        &["SET", "a:1", "v"],
        "key:a:1",
        "SET",
        Check::Exec,
    ),
    case(
        "secsim_chan",
        &["PUBLISH", "news:1", "x"],
        "channel:news:1",
        "PUBLISH",
        Check::Exec,
    ),
    case(
        "secsim_chan",
        &["PUBLISH", "other", "x"],
        "channel:other",
        "PUBLISH",
        Check::Exec,
    ),
    case(
        "secsim_chan",
        &["SUBSCRIBE", "news:1"],
        "channel:news:1",
        "SUBSCRIBE",
        Check::DryRun,
    ),
    case(
        "secsim_chan",
        &["PSUBSCRIBE", "news:*"],
        "channel:news:*",
        "PSUBSCRIBE",
        Check::DryRun,
    ),
    case(
        "secsim_chan",
        &["PSUBSCRIBE", "news:a*"],
        "channel:news:a*",
        "PSUBSCRIBE",
        Check::DryRun,
    ),
    case(
        "secsim_glob",
        &["GET", "ta:1"],
        "key:ta:1",
        "GET",
        Check::Exec,
    ),
    case(
        "secsim_glob",
        &["GET", "tc:1"],
        "key:tc:1",
        "GET",
        Check::Exec,
    ),
    case(
        "secsim_glob",
        &["GET", "lit*"],
        "key:lit*",
        "GET",
        Check::Exec,
    ),
    case(
        "secsim_glob",
        &["GET", "litx"],
        "key:litx",
        "GET",
        Check::Exec,
    ),
    case("secsim_off", &["GET", "k"], "key:k", "GET", Check::Exec),
];

async fn setup(admin: &RedisClient) {
    admin_run(admin, &["FLUSHALL"]).await;
    for (user, rules) in USERS {
        let _ = query_rows_on_client(admin, &line(&["ACL", "DELUSER", user])).await;
        let pw = format!(">pw-{user}");
        let mut args = vec!["ACL", "SETUSER", user, pw.as_str()];
        args.extend_from_slice(rules);
        // `reset` drops the password, so re-add it after any reset.
        if rules.contains(&"reset") {
            args.push(pw.as_str());
        }
        assert_eq!(admin_run(admin, &args).await, "OK", "{args:?}");
    }
}

async fn cleanup(admin: &RedisClient) {
    for (user, _) in USERS {
        let _ = query_rows_on_client(admin, &line(&["ACL", "DELUSER", user])).await;
    }
}

/// Runs `args` as `user`; Allowed unless the server answers NOPERM or AUTH fails.
async fn actual_exec(url: &str, user: &str, args: &[&str]) -> (Outcome, String) {
    let p = profile(
        &user_url(url, user, &format!("pw-{user}")),
        DatabaseType::Redis,
    );
    let client = match open_client(&p).await {
        Ok(c) => c,
        Err(e) => return (Outcome::Denied, format!("connect: {e}")),
    };
    match query_rows_on_client(&client, &line(args)).await {
        Ok(_) => (Outcome::Allowed, "ok".to_string()),
        Err(e) => {
            let msg = e.to_string();
            if msg.contains("NOPERM") || msg.to_ascii_lowercase().contains("no permissions") {
                (Outcome::Denied, msg)
            } else {
                // Any other error (wrong type, no such client) got past the ACL check.
                (Outcome::Allowed, msg)
            }
        }
    }
}

async fn dryrun(admin: &RedisClient, user: &str, args: &[&str]) -> (Outcome, String) {
    let mut full = vec!["ACL", "DRYRUN", user];
    full.extend_from_slice(args);
    match query_rows_on_client(admin, &line(&full)).await {
        Ok(rs) => {
            let reply = rs
                .rows
                .first()
                .and_then(|r| r.last())
                .map(text)
                .unwrap_or_default();
            if reply == "OK" {
                (Outcome::Allowed, reply)
            } else {
                (Outcome::Denied, reply)
            }
        }
        Err(e) => (Outcome::Denied, e.to_string()),
    }
}

async fn discover(url: &str, db: DatabaseType) -> SecuritySnapshot {
    let p = profile(url, db);
    adapter_for(db)
        .discover(
            &DefaultQueryExecutor::new(),
            &p,
            &DiscoveryScope::for_profile(&p),
            &CancelToken::new(),
        )
        .await
}

async fn run_matrix(var: &str, db: DatabaseType, edition: &str) {
    let Some(url) = admin_url(var) else {
        return;
    };
    let admin = open_client(&profile(&url, db))
        .await
        .expect("admin connect");
    setup(&admin).await;

    let snap = discover(&url, db).await;
    eprintln!(
        "{edition} {} — {} principals, partial errors: {:?}",
        snap.engine_version.raw,
        snap.principals.len(),
        snap.partial_errors
    );
    assert_eq!(snap.engine_version.edition.as_deref(), Some(edition));
    assert_eq!(snap.collector_identity, "default");
    let cfg = snap.config.redis.as_ref().expect("redis config");
    assert_eq!(cfg.catalog_source, RedisCatalogSource::CommandInfo);
    assert!(
        cfg.commands.len() < 50,
        "only differences from the bundled table are stored: {:?}",
        cfg.commands.keys().collect::<Vec<_>>()
    );
    assert!(
        snap.completeness[&EvidenceCategory::ObjectPermissions].is_complete(),
        "{:?}",
        snap.completeness
    );
    for (user, _) in USERS {
        assert!(
            snap.principal(&NativeId::new(*user)).is_some(),
            "{user} discovered"
        );
    }
    let dump = serde_json::to_string(&snap).unwrap();
    assert!(!dump.contains("pw-secsim"), "no cleartext passwords");
    assert!(
        !dump
            .split(|c: char| !c.is_ascii_hexdigit())
            .any(|t| t.len() == 64),
        "no password hashes in the snapshot"
    );

    let adapter = adapter_for(db);
    let mut mismatches = Vec::new();
    for c in CASES {
        let sim = adapter
            .evaluate(&snap, &AccessRequest::new(c.user, c.resource, c.action))
            .authorization;
        let (dry, dry_msg) = dryrun(&admin, c.user, c.args).await;
        let (actual, detail) = match c.check {
            Check::Exec => actual_exec(&url, c.user, c.args).await,
            Check::DryRun => (dry, dry_msg.clone()),
        };
        // DRYRUN ignores on/off, so it only cross-checks enabled users.
        let dry_agrees = c.user == "secsim_off" || dry == actual;
        eprintln!(
            "{:<16} {:<34} sim={sim:?} actual={actual:?} dryrun={dry:?} {detail}",
            c.user,
            c.args.join(" ")
        );
        if sim != actual || !dry_agrees {
            mismatches.push(format!(
                "{} `{}`: simulator {sim:?}, server {actual:?} ({detail}), dryrun {dry:?} ({dry_msg})",
                c.user,
                c.args.join(" ")
            ));
        }
    }

    // The probe the adapter plans is the same DRYRUN, and it runs.
    let plan = adapter
        .plan_probe(
            &snap,
            &AccessRequest::new("secsim_sub", "command:config", "CONFIG GET"),
            sqlly_services::security_simulator::ProbeKind::NativePermissionCheck,
        )
        .expect("probe plan");
    let rs = query_rows_on_client(&admin, &plan.statements[0])
        .await
        .expect("dryrun runs");
    assert_eq!(
        text(rs.rows[0].last().unwrap()),
        "OK",
        "{}",
        plan.statements[0]
    );
    for c in CASES.iter().filter(|c| c.user != "secsim_off") {
        let plan = adapter
            .plan_probe(
                &snap,
                &AccessRequest::new(c.user, c.resource, c.action),
                sqlly_services::security_simulator::ProbeKind::NativePermissionCheck,
            )
            .expect("probe plan");
        let reply = query_rows_on_client(&admin, &plan.statements[0])
            .await
            .map(|rs| {
                rs.rows
                    .first()
                    .and_then(|r| r.last())
                    .map(text)
                    .unwrap_or_default()
            })
            .unwrap_or_else(|e| e.to_string());
        let probe = if reply == "OK" {
            Outcome::Allowed
        } else {
            Outcome::Denied
        };
        let sim = adapter
            .evaluate(&snap, &AccessRequest::new(c.user, c.resource, c.action))
            .authorization;
        if probe != sim || reply.contains("ERR") {
            mismatches.push(format!(
                "planned probe `{}` -> {reply} disagrees with simulator {sim:?}",
                plan.statements[0]
            ));
        }
    }

    // The query inspector reads a Redis script command by command.
    let report = inspect_query_authorization(
        &snap,
        &NativeId::new("secsim_rw"),
        &SessionContext::default(),
        &[],
        "GET r:1\nSET w:1 v\nINCR w:n",
        |s, r| adapter.evaluate(s, r),
    );
    let outcomes: Vec<Outcome> = report
        .required_privileges
        .iter()
        .map(|p| p.decision.as_ref().unwrap().authorization)
        .collect();
    assert_eq!(
        outcomes,
        vec![Outcome::Allowed, Outcome::Allowed, Outcome::Denied]
    );

    // Collectors without COMMAND fall back to ACL CAT, then to the bundled table, and say so.
    let cat_snap = discover(
        &user_url(&url, "secsim_collect_cat", "pw-secsim_collect_cat"),
        db,
    )
    .await;
    let cat_cfg = cat_snap.config.redis.as_ref().unwrap();
    assert_eq!(cat_cfg.catalog_source, RedisCatalogSource::AclCat);
    assert!(!cat_snap.completeness[&EvidenceCategory::ObjectPermissions].is_complete());
    let min_snap = discover(
        &user_url(&url, "secsim_collect_min", "pw-secsim_collect_min"),
        db,
    )
    .await;
    let min_cfg = min_snap.config.redis.as_ref().unwrap();
    assert_eq!(min_cfg.catalog_source, RedisCatalogSource::Static);
    assert!(min_cfg.commands.is_empty());
    assert!(!min_snap.completeness[&EvidenceCategory::ObjectPermissions].is_complete());
    // The fallback catalogues give the same verdicts on the matrix.
    for c in CASES {
        let full = adapter
            .evaluate(&snap, &AccessRequest::new(c.user, c.resource, c.action))
            .authorization;
        for (label, s) in [("acl cat", &cat_snap), ("static", &min_snap)] {
            let v = adapter
                .evaluate(s, &AccessRequest::new(c.user, c.resource, c.action))
                .authorization;
            if v != full {
                mismatches.push(format!(
                    "{label} catalogue: {} `{}` gives {v:?}, COMMAND INFO gives {full:?}",
                    c.user,
                    c.args.join(" ")
                ));
            }
        }
    }

    cleanup(&admin).await;
    admin_run(&admin, &["FLUSHALL"]).await;
    assert!(
        mismatches.is_empty(),
        "mismatches:\n{}",
        mismatches.join("\n")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn redis8_simulator_matches_server() {
    run_matrix("SQLLY_SECSIM_REDIS_URL", DatabaseType::Redis, "Redis").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn valkey8_simulator_matches_server() {
    run_matrix("SQLLY_SECSIM_VALKEY_URL", DatabaseType::Valkey, "Valkey").await;
}
