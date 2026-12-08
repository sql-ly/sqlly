use super::*;
use crate::security_simulator::core::Grant;
use sqlly_intel::query::safety::redis::tokenize_line;

fn scope() -> ScopeId {
    ScopeId::server("t", "redis:6379")
}

fn snap(lines: &[&str]) -> SecuritySnapshot {
    let mut s = SecuritySnapshot::empty("s", "t", "t", DatabaseType::Redis, scope());
    for l in lines {
        s.principals
            .push(parse_redis_acl_line(l, &scope()).expect("acl line parses"));
    }
    s
}

fn eval(s: &SecuritySnapshot, user: &str, key: &str, cmd: &str) -> Outcome {
    RedisSecurityAdapter::new(DatabaseType::Redis)
        .evaluate(s, &AccessRequest::new(user, key, cmd))
        .authorization
}

#[test]
fn category_rules_use_real_categories() {
    let s = snap(&[
        "user str on ~* +@string",
        "user nodanger on ~* +@all -@dangerous",
        "user adm on ~* +@admin",
    ]);
    // +@string covers GET (was a false DENY).
    assert_eq!(eval(&s, "str", "key:a", "GET"), Outcome::Allowed);
    assert_eq!(eval(&s, "str", "key:a", "HGET"), Outcome::Denied);
    // KEYS is @dangerous (was a false ALLOW), SORT too; GET is not.
    assert_eq!(
        eval(&s, "nodanger", "command:keys", "KEYS"),
        Outcome::Denied
    );
    assert_eq!(eval(&s, "nodanger", "key:a", "SORT"), Outcome::Denied);
    assert_eq!(eval(&s, "nodanger", "key:a", "GET"), Outcome::Allowed);
    // @admin is not @dangerous: KEYS is dangerous but not admin.
    assert_eq!(eval(&s, "adm", "command:keys", "KEYS"), Outcome::Denied);
    assert_eq!(eval(&s, "adm", "command:x", "CONFIG GET"), Outcome::Allowed);
}

#[test]
fn bare_rules_apply_in_order() {
    let s = snap(&[
        "user r1 on ~* +@all reset on ~a:* +get",
        "user r2 on allkeys allcommands resetkeys ~b:*",
        "user r3 on ~* allcommands nocommands +set",
        "user r4 on ~* +@all off",
        "user r5 ~* +@all",
    ]);
    assert_eq!(eval(&s, "r1", "key:a:1", "GET"), Outcome::Allowed);
    assert_eq!(eval(&s, "r1", "key:z", "GET"), Outcome::Denied);
    assert_eq!(eval(&s, "r1", "key:a:1", "SET"), Outcome::Denied);
    assert_eq!(eval(&s, "r2", "key:a", "GET"), Outcome::Denied);
    assert_eq!(eval(&s, "r2", "key:b:1", "GET"), Outcome::Allowed);
    assert_eq!(eval(&s, "r3", "key:x", "GET"), Outcome::Denied);
    assert_eq!(eval(&s, "r3", "key:x", "SET"), Outcome::Allowed);
    assert_eq!(eval(&s, "r4", "key:x", "GET"), Outcome::Denied);
    // A user line without on/off is off, as a fresh ACL SETUSER user is.
    assert_eq!(eval(&s, "r5", "key:x", "GET"), Outcome::Denied);
    let r1 = s.principal(&NativeId::new("r1")).unwrap();
    assert_eq!(r1.attributes.redis_commands, vec!["-@all", "+get"]);
    assert!(!r1.attributes.is_superuser);
}

#[test]
fn reset_clears_selectors_channels_and_superuser() {
    let s = snap(&["user u on ~* &* +@all (~x +get) reset on"]);
    let u = s.principal(&NativeId::new("u")).unwrap();
    assert!(u.attributes.redis_selectors.is_empty());
    assert!(u.attributes.redis_channel_patterns.is_empty());
    assert!(u.attributes.redis_key_patterns.is_empty());
    assert!(!u.attributes.is_superuser);
    let su = snap(&["user default on nopass ~* &* +@all"]);
    assert!(su.principals[0].attributes.is_superuser);
}

#[test]
fn subcommand_and_first_arg_rules() {
    let s = snap(&[
        "user c on ~* -@all +client|list +config +select|0",
        "user d on ~* +@all -config|set",
    ]);
    assert_eq!(eval(&s, "c", "command:x", "CLIENT LIST"), Outcome::Allowed);
    assert_eq!(eval(&s, "c", "command:x", "client|list"), Outcome::Allowed);
    assert_eq!(eval(&s, "c", "command:x", "CLIENT KILL"), Outcome::Denied);
    assert_eq!(eval(&s, "c", "command:x", "CONFIG GET"), Outcome::Allowed);
    assert_eq!(eval(&s, "c", "command:x", "SELECT 0"), Outcome::Allowed);
    assert_eq!(eval(&s, "c", "command:x", "SELECT 1"), Outcome::Denied);
    assert_eq!(eval(&s, "d", "command:x", "CONFIG GET"), Outcome::Allowed);
    assert_eq!(eval(&s, "d", "command:x", "CONFIG SET"), Outcome::Denied);
}

#[test]
fn read_write_key_permissions_follow_key_specs() {
    let s = snap(&["user rw on %R~r:* %W~w:* ~both:* +@all"]);
    assert_eq!(eval(&s, "rw", "key:r:1", "GET"), Outcome::Allowed);
    assert_eq!(eval(&s, "rw", "key:r:1", "SET"), Outcome::Denied);
    assert_eq!(eval(&s, "rw", "key:w:1", "SET"), Outcome::Allowed);
    // SET ... GET reads the old value too.
    assert_eq!(eval(&s, "rw", "key:w:1", "SET GET"), Outcome::Denied);
    assert_eq!(eval(&s, "rw", "key:w:1", "GET"), Outcome::Denied);
    // INCR reads and writes: needs a pattern carrying both.
    assert_eq!(eval(&s, "rw", "key:w:1", "INCR"), Outcome::Denied);
    assert_eq!(eval(&s, "rw", "key:both:1", "INCR"), Outcome::Allowed);
    // EXISTS has no ACCESS flag: either kind of pattern is enough.
    assert_eq!(eval(&s, "rw", "key:w:1", "EXISTS"), Outcome::Allowed);
    // LPUSH only inserts.
    assert_eq!(eval(&s, "rw", "key:w:1", "LPUSH"), Outcome::Allowed);
}

#[test]
fn same_pattern_read_and_write_merge() {
    let s = snap(&["user m on %R~x %W~x +@all"]);
    let m = s.principal(&NativeId::new("m")).unwrap();
    assert_eq!(m.attributes.redis_key_patterns, vec!["x"]);
    assert!(m.attributes.redis_read_key_patterns.is_empty());
    assert_eq!(eval(&s, "m", "key:x", "INCR"), Outcome::Allowed);
}

#[test]
fn selectors_are_ored_with_root() {
    let s = snap(&["user s on ~a:* resetchannels -@all +get (~b:* resetchannels -@all +set)"]);
    assert_eq!(eval(&s, "s", "key:a:1", "GET"), Outcome::Allowed);
    assert_eq!(eval(&s, "s", "key:b:1", "SET"), Outcome::Allowed);
    assert_eq!(eval(&s, "s", "key:b:1", "GET"), Outcome::Denied);
    assert_eq!(eval(&s, "s", "key:a:1", "SET"), Outcome::Denied);
}

#[test]
fn channel_patterns() {
    let s = snap(&["user p on resetchannels &news:* +@all"]);
    assert_eq!(eval(&s, "p", "channel:news:1", "PUBLISH"), Outcome::Allowed);
    assert_eq!(eval(&s, "p", "channel:other", "PUBLISH"), Outcome::Denied);
    assert_eq!(
        eval(&s, "p", "channel:news:1", "SUBSCRIBE"),
        Outcome::Allowed
    );
    // PSUBSCRIBE patterns must equal a granted pattern literally.
    assert_eq!(
        eval(&s, "p", "channel:news:*", "PSUBSCRIBE"),
        Outcome::Allowed
    );
    assert_eq!(
        eval(&s, "p", "channel:news:a*", "PSUBSCRIBE"),
        Outcome::Denied
    );
}

#[test]
fn glob_matches_redis_semantics() {
    assert!(redis_glob_match("a*", "abc"));
    assert!(redis_glob_match("a?c", "abc"));
    assert!(redis_glob_match("[ab]x", "bx"));
    assert!(!redis_glob_match("[ab]x", "cx"));
    assert!(redis_glob_match("[^ab]x", "cx"));
    assert!(redis_glob_match("[a-c]x", "bx"));
    assert!(redis_glob_match("[c-a]x", "bx"));
    assert!(redis_glob_match("a\\*", "a*"));
    assert!(!redis_glob_match("a\\*", "ab"));
    assert!(redis_glob_match("a[\\]]", "a]"));
    assert!(redis_glob_match("*:*:x", "a:b:x"));
    assert!(!redis_glob_match("*:*:x", "a:b:y"));
    assert!(redis_glob_match("", ""));
    assert!(!redis_glob_match("", "a"));
    // Checked against ACL DRYRUN on Redis 8: an empty key matches no pattern but allkeys, and an
    // unterminated class matches nothing.
    assert!(!redis_glob_match("**", ""));
    assert!(!redis_glob_match("a[", "a["));
    assert!(!redis_glob_match("a[", "a"));
    assert!(redis_glob_match("Key", "Key"));
    assert!(!redis_glob_match("key", "Key"));
}

#[test]
fn password_material_never_kept() {
    let p = parse_redis_acl_line(
        "user a on #5fcf82bc15aef42cd3ec93e6d4b51c04df110cf77ee715f62f3f172ff8ed9de9 >secret ~* +@all",
        &scope(),
    )
    .unwrap();
    let dump = serde_json::to_string(&p).unwrap();
    assert!(!dump.contains("5fcf82bc"));
    assert!(!dump.contains("secret"));
}

fn grant(subject: &str, resource: &str, action: &str) -> HypotheticalChange {
    HypotheticalChange::GrantPrivilege {
        subject: NativeId::new(subject),
        resource: NativeId::new(resource),
        action: NativeAction::new(action),
        columns: Vec::new(),
        with_grant_option: false,
    }
}

#[test]
fn render_change_never_injects_extra_rules() {
    let a = RedisSecurityAdapter::new(DatabaseType::Redis);
    let script = a
        .render_change(&grant("app user", "key:* +@all", "get"))
        .expect("renders");
    let line = &script.forward_sql[0];
    let args = tokenize_line(line, 1).expect("tokenizes");
    let args: Vec<String> = args
        .into_iter()
        .map(|a| String::from_utf8(a).unwrap())
        .collect();
    assert_eq!(args, vec!["ACL", "SETUSER", "app user", "+get", "~* +@all"]);
    assert!(script.warnings.iter().any(|w| w.contains("glob")));

    for bad in [
        "get +@all",
        "get ~*",
        "+@all",
        "get\nflushall",
        "@all x",
        "get|a|b c",
    ] {
        assert!(
            a.render_change(&grant("u", "key:k", bad)).is_err(),
            "{bad:?} must be rejected"
        );
    }
    let sub = a.render_change(&grant("u", "key:k", "CONFIG GET")).unwrap();
    assert!(sub.forward_sql[0].contains("+config|get"));
    let cat = a
        .render_change(&grant("u", "channel:news", "@pubsub"))
        .unwrap();
    let args = tokenize_line(&cat.forward_sql[0], 1).unwrap();
    assert_eq!(args.len(), 5);
    assert_eq!(args[4], b"&news");
    assert!(
        a.render_change(&grant("u\0x", "key:k", "get")).is_err(),
        "NUL in user"
    );
    let revoke = HypotheticalChange::RevokePrivilege {
        subject: NativeId::new("u"),
        resource: NativeId::new("key:k"),
        action: NativeAction::new("flushall ~*"),
        columns: Vec::new(),
    };
    assert!(a.render_change(&revoke).is_err());
}

#[test]
fn what_if_overlay_grants_apply_like_acl_setuser() {
    let mut s = snap(&["user u on ~a:* -@all +get"]);
    assert_eq!(eval(&s, "u", "key:b:1", "SET"), Outcome::Denied);
    s.grants.push(Grant {
        subject: NativeId::new("u"),
        resource: NativeId::new("key:b:*"),
        action: NativeAction::new("SET"),
        columns: Vec::new(),
        effect: Effect::Allow,
        grantor: None,
        delegable: false,
        is_default_acl: false,
        is_future_grant: false,
        host_scope: None,
        condition: None,
        provenance: None,
    });
    assert_eq!(eval(&s, "u", "key:b:1", "SET"), Outcome::Allowed);
}

#[test]
fn dryrun_probe_quotes_every_argument() {
    let s = snap(&["user u on ~* +@all"]);
    let a = RedisSecurityAdapter::new(DatabaseType::Redis);
    let plan = a
        .plan_probe(
            &s,
            &AccessRequest::new("u", "key:a b", "CONFIG GET"),
            ProbeKind::NativePermissionCheck,
        )
        .unwrap();
    // CONFIG GET takes no key, so none is appended; its arity (-3) needs one placeholder.
    let args = tokenize_line(&plan.statements[0], 1).unwrap();
    let args: Vec<String> = args
        .into_iter()
        .map(|a| String::from_utf8(a).unwrap())
        .collect();
    assert_eq!(args, vec!["ACL", "DRYRUN", "u", "CONFIG", "GET", "x"]);
    let plan = a
        .plan_probe(
            &s,
            &AccessRequest::new("u", "key:k", "SET"),
            ProbeKind::NativePermissionCheck,
        )
        .unwrap();
    let args = tokenize_line(&plan.statements[0], 1).unwrap();
    let args: Vec<String> = args
        .into_iter()
        .map(|a| String::from_utf8(a).unwrap())
        .collect();
    assert_eq!(args, vec!["ACL", "DRYRUN", "u", "SET", "k", "x"]);
    let plan = a
        .plan_probe(
            &s,
            &AccessRequest::new("u", "key:a b", "GET"),
            ProbeKind::NativePermissionCheck,
        )
        .unwrap();
    let args = tokenize_line(&plan.statements[0], 1).unwrap();
    assert_eq!(args.last().unwrap(), b"a b");
}

#[test]
fn command_info_json_parses_both_resp_shapes() {
    let mut out = BTreeMap::new();
    let resp3 = serde_json::json!(["copy",-3,["write"],1,2,1,["@keyspace","@write","@slow"],[],
        [{"flags":["RO","access"]},{"flags":["OW","update"]}],[]]);
    let resp2 = serde_json::json!([
        "config",
        -2,
        [],
        0,
        0,
        0,
        ["@slow"],
        [],
        [],
        [[
            "config|get",
            -3,
            ["admin"],
            0,
            0,
            0,
            ["@admin", "@slow", "@dangerous"],
            [],
            [],
            []
        ]]
    ]);
    let flat = serde_json::json!([
        "get",
        2,
        ["readonly"],
        1,
        1,
        1,
        ["@read", "@string", "@fast"],
        [],
        [["flags", ["RO", "access"], "begin_search", ["type", "index"]]],
        []
    ]);
    parse_command_info_json(&resp3, &mut out);
    parse_command_info_json(&resp2, &mut out);
    parse_command_info_json(&flat, &mut out);
    assert_eq!(out["copy"].arity, -3);
    assert_eq!(
        out["copy"].key_specs,
        vec![vec!["RO", "ACCESS"], vec!["OW", "UPDATE"]]
    );
    assert_eq!(
        out["config|get"].categories,
        vec!["admin", "slow", "dangerous"]
    );
    assert_eq!(out["get"].key_specs, vec![vec!["RO", "ACCESS"]]);
    let table = CommandTable::with_overrides(&out);
    assert!(table.is_container("config"));
    assert!(!table.is_container("copy"));
    // Entries equal to the bundled table are not stored in snapshots.
    let mut same = BTreeMap::new();
    same.insert("get".to_string(), static_command_table()["get"].clone());
    same.insert("newcmd".to_string(), RedisCommandInfo::default());
    assert_eq!(
        diff_from_static(same).keys().collect::<Vec<_>>(),
        vec!["newcmd"]
    );
}

#[test]
fn static_table_has_core_commands() {
    let t = static_command_table();
    assert!(t["get"].categories.iter().any(|c| c == "string"));
    assert!(t["keys"].categories.iter().any(|c| c == "dangerous"));
    assert!(t.contains_key("client|list"));
    assert!(
        t.contains_key("commandlog|get"),
        "Valkey-only commands included"
    );
    assert!(t.contains_key("hgetex"), "Redis 8 commands included");
}

#[test]
fn command_operations_for_query_inspector() {
    let s = snap(&[]);
    let ops = |line: &str| {
        let args: Vec<String> = line.split_whitespace().map(str::to_string).collect();
        redis_command_operations(&s, &args)
    };
    assert_eq!(ops("GET a"), vec![("GET".to_string(), "key:a".to_string())]);
    assert_eq!(
        ops("MSET a 1 b 2"),
        vec![
            ("MSET".to_string(), "key:a".to_string()),
            ("MSET".to_string(), "key:b".to_string())
        ]
    );
    assert_eq!(ops("OBJECT ENCODING k")[0].1, "key:k");
    assert_eq!(
        ops("PUBLISH news hi"),
        vec![("PUBLISH".to_string(), "channel:news".to_string())]
    );
    assert_eq!(ops("EVAL s 2 k1 k2 a").len(), 2);
    assert_eq!(ops("PING")[0].1, "command:ping");
}
