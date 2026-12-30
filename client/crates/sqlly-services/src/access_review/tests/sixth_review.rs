use super::fifth_review::member;
use super::third_review::{ENGINES, mark, on_engine, right};
use super::worlds::passes;
use super::*;
use crate::security_simulator::{
    EncryptedSnapshotStore, SnapshotKeyProvider, SnapshotMasterKey, SnapshotStoreError,
    demo_postgres_snapshot, load_or_create_once,
};

const MS: DatabaseType = DatabaseType::SqlServer;
const PG: DatabaseType = DatabaseType::Postgres;
const MY: DatabaseType = DatabaseType::MySql;

fn account(id: &str, database: Option<&str>) -> AccessItem {
    let mut i = member(id, "CONNECT");
    i.kind = AssignmentKind::Account;
    i.database = database.map(str::to_string);
    i.principal = id.trim_start_matches("server:").to_string();
    if database.is_some() {
        i.login = Some(i.principal.clone());
    }
    i.key = i.compute_key();
    i
}

fn everywhere(mut i: AccessItem) -> AccessItem {
    i.database = None;
    i.key = i.compute_key();
    i
}

/// The script for the first item.
fn first(
    engine: DatabaseType,
    items: Vec<AccessItem>,
    change: impl Fn(&mut AccessReview),
) -> String {
    let key = items[0].key.clone();
    let mut r = on_engine(engine, items);
    change(&mut r);
    mark(&mut r, Decision::Revoke, |i| i.key == key);
    super::super::revoke::revoke_script(&r, true).remove(0).text
}

fn by_hand(text: &str, part: &str) {
    let line = text.lines().find(|l| l.starts_with("-- BY HAND: "));
    assert!(line.is_some_and(|l| l.contains(part)), "no {part}: {text}");
    assert!(!has_statement(text), "{text}");
}

fn has_statement(text: &str) -> bool {
    text.lines()
        .any(|l| !l.is_empty() && !l.starts_with("--") && !l.starts_with("USE "))
}

/// The kinds of change, after checking that a scheduled run would not pass.
fn noticed(was: &AccessReview, is: &AccessReview) -> Vec<ChangeKind> {
    let c = compare_reviews(was, is, &[], TODAY);
    assert!(!passes(&c, is), "{:#?}", c.changes);
    c.changes.iter().map(|c| c.kind).collect()
}

// ---- 1: a DENY that came with the server ----

#[test]
fn a_deny_that_came_with_the_server_counts() {
    let msdb = |mut i: AccessItem| {
        i.database = Some("msdb".to_string());
        i.key = i.compute_key();
        i
    };
    let shipped = |r: &mut AccessReview| {
        r.servers[0].databases_seen.push("msdb".to_string());
        r.scopes.push(scope(Some("msdb"), ScopeState::Complete));
        r.built_in.push(BuiltInRight {
            server: ADDRESS.to_string(),
            database: Some("msdb".to_string()),
            principal: "SQLAgentUserRole".to_string(),
            entitlement: "EXECUTE".to_string(),
            resource: Some("dbo.sp_x".to_string()),
            denied: true,
        });
        r.seal();
    };
    let items = || {
        vec![
            msdb(member("ann", "SQLAgentUserRole")),
            msdb(member("ann", "jobs")),
        ]
    };
    let text = first(MS, items(), shipped);
    by_hand(&text, "DENY EXECUTE on dbo.sp_x (held by SQLAgentUserRole)");
    let (mut was, mut is) = (on_engine(MS, items()), on_engine(MS, items()[1..].to_vec()));
    shipped(&mut was);
    shipped(&mut is);
    assert_eq!(noticed(&was, &is), [ChangeKind::Escalated]);
}

// ---- 2 and 3: SQL Server account rows ----

#[test]
fn taking_connect_away_is_left_to_a_person() {
    let mut ann = account("ann", Some("Sales"));
    ann.can_grant = true;
    ann.grantors = vec!["dbo".to_string()];
    let mut deny = right("bob", "CONNECT", "database:current", &[]);
    deny.denied = true;
    deny.grantors = vec!["ann".to_string()];
    deny.key = deny.compute_key();
    let text = first(MS, vec![ann, deny], |_| {});
    by_hand(&text, "guest");
    assert!(text.contains("every DENY that ann made"), "{text}");
}

#[test]
fn a_login_that_lost_its_user_may_come_in_as_guest_or_through_a_group() {
    let guest = || {
        let mut i = account("guest", Some("Sales"));
        i.login = None;
        i
    };
    let was = on_engine(
        MS,
        vec![
            account("ann", Some("Sales")),
            account("server:ann", None),
            guest(),
        ],
    );
    let is = on_engine(MS, vec![account("server:ann", None), guest()]);
    assert_eq!(noticed(&was, &is), [ChangeKind::Escalated]);
    // Without guest, or without the login, nobody comes in.
    let closed = |items: Vec<AccessItem>| {
        let (was, is) = (
            on_engine(MS, items.clone()),
            on_engine(MS, items[1..].to_vec()),
        );
        let c = compare_reviews(&was, &is, &[], TODAY);
        assert_eq!(kinds(&c), [(ChangeKind::Removed, "ann")]);
        assert!(passes(&c, &is));
    };
    closed(vec![
        account("ann", Some("Sales")),
        account("server:ann", None),
    ]);
    closed(vec![account("ann", Some("Sales")), guest()]);

    let people = |who: &str| {
        let mut r = on_engine(
            MS,
            vec![
                account("server:CORP\\ann", None),
                account("server:CORP\\Fin", None),
            ],
        );
        r.groups = vec![GroupExpansion {
            server: ADDRESS.to_string(),
            group: "CORP\\Fin".to_string(),
            status: GroupStatus::Expanded,
            source: GroupSource::Server,
            notes: Vec::new(),
            members: vec![GroupMember {
                name: who.to_string(),
                kind: MemberKind::Person,
                path: vec!["CORP\\Fin".to_string()],
            }],
        }];
        r
    };
    let mut is = people("CORP\\ann");
    is.items.remove(0);
    assert_eq!(noticed(&people("CORP\\ann"), &is), [ChangeKind::Escalated]);
    // Someone who is not in it.
    let mut is = people("CORP\\bob");
    is.items.remove(0);
    let c = compare_reviews(&people("CORP\\bob"), &is, &[], TODAY);
    assert_eq!(kinds(&c), [(ChangeKind::Removed, "CORP\\ann")]);
}

// ---- 4: "removed" is about the grant ----

#[test]
fn access_that_stays_another_way_is_not_just_removed() {
    for engine in ENGINES {
        let own = right("ann", "SELECT", "hr.pay", &[]);
        let role = right("staff", "SELECT", "hr.pay", &[]);
        let other = right("clerks", "SELECT", "hr.pay", &[]);
        let (a, b) = (member("ann", "staff"), member("ann", "clerks"));
        let there = [account("ann", Some("Sales")), role, other];
        let with = |rows: &[&AccessItem]| {
            let mut items: Vec<AccessItem> = rows.iter().map(|i| (*i).clone()).collect();
            items.extend(there.iter().cloned());
            on_engine(engine, items)
        };
        for (was, is) in [
            // The own grant is gone, a role still has it.
            (with(&[&own, &a]), with(&[&a])),
            // One role is gone, the other gives the same.
            (with(&[&a, &b]), with(&[&b])),
        ] {
            assert_eq!(noticed(&was, &is), [ChangeKind::AccessStays], "{engine:?}");
            let text = compare_reviews(&was, &is, &[], TODAY).changes[0].detail[0].to_string();
            assert!(text.contains("SELECT on hr.pay ("), "{text}");
        }
        let is = with(&[]);
        let c = compare_reviews(&with(&[&own]), &is, &[], TODAY);
        assert_eq!(kinds(&c), [(ChangeKind::Removed, "ann")], "{engine:?}");
        assert!(passes(&c, &is));
    }
}

#[test]
fn a_marked_row_that_is_still_there_is_noticed() {
    let mut was = on_engine(MS, vec![right("ann", "SELECT", "hr.pay", &[])]);
    let is = was.clone();
    mark(&mut was, Decision::Revoke, |_| true);
    assert_eq!(noticed(&was, &is), []);
}

// ---- 5: row security ----

#[test]
fn a_row_policy_stops_a_step_and_a_claim() {
    let items = || {
        let leaves = |engine| match engine {
            DatabaseType::Postgres => everywhere(member("ann", "contractor")),
            _ => member("ann", "contractor"),
        };
        [MS, PG].map(|engine| {
            (
                engine,
                vec![leaves(engine), right("ann", "SELECT", "hr.pay", &[])],
            )
        })
    };
    let found = |policies: Option<&'static str>| {
        move |r: &mut AccessReview| {
            for s in &mut r.scopes {
                s.row_policies =
                    policies.map(|p| p.split_whitespace().map(str::to_string).collect());
            }
        }
    };
    for (engine, items) in items() {
        for (policies, said) in [(Some("p_contr"), "p_contr"), (None, "could not be read")] {
            // Leaving the role, and losing a plain right.
            by_hand(&first(engine, items.clone(), found(policies)), said);
            let mut turned = items.clone();
            turned.reverse();
            by_hand(&first(engine, turned, found(policies)), said);
            // A right on the table, gone in the same way.
            for keep in [&items[1..], &items[..1]] {
                let (mut was, mut is) = (
                    on_engine(engine, items.clone()),
                    on_engine(engine, keep.to_vec()),
                );
                found(policies)(&mut was);
                found(policies)(&mut is);
                assert_eq!(
                    noticed(&was, &is),
                    [ChangeKind::EffectUnknown],
                    "{engine:?}"
                );
            }
        }
        let text = first(engine, items, found(Some("")));
        assert!(has_statement(&text), "{text}");
    }
}

/// A PostgreSQL role counts in every database, so each one has to be read.
#[test]
fn leaving_a_postgres_role_needs_a_review_of_the_whole_server() {
    let items = || vec![everywhere(member("ann", "contractor"))];
    let text = first(PG, items(), |r| {
        r.servers[0].databases_seen.push("ledger".to_string());
    });
    by_hand(&text, "These were not part of the review: ledger");
    by_hand(&text, "without a choice of databases");
    let filtered = |items: Vec<AccessItem>| {
        let mut r = on_engine(PG, items);
        r.servers[0].databases_seen.push("ledger".to_string());
        r
    };
    let kinds = noticed(&filtered(items()), &filtered(Vec::new()));
    assert_eq!(kinds, [ChangeKind::EffectUnknown]);
    let text = first(PG, items(), |r| {
        r.servers[0].databases_seen.push("ledger".to_string());
        let mut closed = scope(Some("ledger"), ScopeState::Failed);
        closed.row_policies = None;
        r.scopes.push(closed);
    });
    by_hand(&text, "of ledger could not be read");
}

// ---- 6: rights that keep others from taking an account over ----

#[test]
fn losing_a_right_that_protects_an_account_is_not_just_a_removal() {
    let critical = |mut i: AccessItem| {
        i.elevation = Elevation::Critical;
        everywhere(i)
    };
    let attribute = |who: &str, what: &str| {
        let mut i = member(who, what);
        i.kind = AssignmentKind::Attribute;
        critical(i)
    };
    for (engine, protects, changes) in [
        (
            MY,
            critical(right("'dba'@'%'", "SYSTEM_USER", "*.*", &[])),
            critical(right("'help'@'%'", "CREATE USER", "*.*", &[])),
        ),
        (
            MS,
            critical(member("server:dba", "server:sysadmin")),
            critical(right(
                "server:help",
                "ALTER ANY LOGIN",
                "server:current",
                &[],
            )),
        ),
        (
            PG,
            attribute("dba", "SUPERUSER"),
            attribute("help", "CREATEROLE"),
        ),
    ] {
        let owner = everywhere(account(&protects.principal_id, None));
        let text = first(
            engine,
            vec![protects.clone(), changes.clone(), owner.clone()],
            |_| {},
        );
        assert!(!has_statement(&text), "{text}");
        let was = on_engine(
            engine,
            vec![protects.clone(), changes.clone(), owner.clone()],
        );
        let is = on_engine(engine, vec![changes, owner.clone()]);
        assert_eq!(
            noticed(&was, &is),
            [ChangeKind::EffectUnknown],
            "{engine:?}"
        );
        let c = compare_reviews(
            &on_engine(engine, vec![protects, owner.clone()]),
            &on_engine(engine, vec![owner]),
            &[],
            TODAY,
        );
        // What a role that came with the server gives is never fully known.
        let kind = if engine == MS {
            ChangeKind::EffectUnknown
        } else {
            ChangeKind::Removed
        };
        assert_eq!(c.count(kind), 1, "{engine:?}");
    }
}

// ---- the list itself ----

#[test]
fn a_script_without_steps_that_run_promises_none() {
    for engine in ENGINES {
        let who = if engine == MY { "'ann'@'%'" } else { "ann" };
        let mut r = on_engine(engine, vec![right(who, "SELECT", "hr.pay", &[])]);
        mark(&mut r, Decision::Revoke, |_| true);
        let with = super::super::revoke::revoke_script(&r, true).remove(0);
        assert_eq!((with.statements, with.by_hand), (1, 0), "{}", with.text);
        assert!(with.text.contains("stands on a line of its own only when"));
        let without = super::super::revoke::revoke_script(&r, false).remove(0);
        assert_eq!(
            (without.statements, without.by_hand),
            (0, 1),
            "{}",
            without.text
        );
        assert!(!has_statement(&without.text), "{}", without.text);
        by_hand(&without.text, "REVOKE SELECT ON");
        let group =
            "Nothing in this review speaks against these, but SQLly doesn't check everything";
        assert!(without.text.contains(group), "{}", without.text);
        assert!(
            !without.text.to_lowercase().contains("safe"),
            "{}",
            without.text
        );
        super::worlds::nothing_runs(&r);
        assert!(
            without
                .text
                .contains("so running this file as it is changes nothing.")
        );
        assert!(
            !without.text.contains("line of its own"),
            "{}",
            without.text
        );
    }
}

/// Tools replace these even inside a quoted name, or end the batch there.
#[test]
fn a_name_a_tool_would_change_is_left_to_a_person() {
    for (engine, name) in [
        (MS, "a$(x)"),
        (MS, "a\nGO\nb"),
        (DatabaseType::Oracle, "A&X"),
        (PG, "a\nb"),
    ] {
        let text = first(engine, vec![right(name, "SELECT", "HR.PAY", &[])], |_| {});
        by_hand(&text, "command-line tool");
    }
}

/// The everyday cases. If one of these stops running, the list has become too short to be useful.
#[test]
fn ordinary_grants_and_custom_roles_run() {
    for engine in ENGINES {
        let (who, role, on, call) = match engine {
            DatabaseType::MySql => ("'ann'@'%'", "'staff'@'%'", "hr.pay", "hr.raise"),
            DatabaseType::Oracle => ("ANN", "STAFF", "HR.PAY", "HR.RAISE"),
            DatabaseType::Postgres => ("ann", "staff", "hr.pay", "hr.raise(integer)"),
            _ => ("ann", "staff", "hr.pay", "hr.raise"),
        };
        // Others work there too, in and out of the role.
        let others = [
            right("bob", "SELECT", on, &[]),
            right(role, "SELECT", on, &[]),
            member("bob", role),
        ];
        let script = |row: AccessItem| {
            let mut items = vec![row];
            items.extend(others.iter().cloned());
            first(engine, items, |_| {})
        };
        for (what, on) in [("SELECT", on), ("INSERT", on), ("EXECUTE", call)] {
            let text = script(right(who, what, on, &[]));
            assert!(has_statement(&text), "{engine:?} {what}: {text}");
            assert!(!text.contains("-- BY HAND: "), "{engine:?} {what}: {text}");
        }
        let text = script(member(who, role));
        if engine == DatabaseType::Oracle {
            by_hand(&text, "can check who has an Oracle role");
        } else if engine == MY {
            by_hand(
                &text,
                "With no role active, MySQL may use other grants for the same user name.",
            );
        } else {
            assert!(has_statement(&text), "{engine:?}: {text}");
            assert!(!text.contains("-- BY HAND: "), "{engine:?}: {text}");
        }
    }
}

/// `+blocked` in a rejecting line of pg_hba.conf turns its members away.
#[test]
fn leaving_a_role_that_sign_in_rules_name_is_left_to_a_person() {
    let items = || {
        vec![
            everywhere(member("ann", "staff")),
            everywhere(member("staff", "blocked")),
        ]
    };
    let rules = |names: Option<&'static str>| {
        move |r: &mut AccessReview| {
            r.servers[0].sign_in_roles =
                names.map(|n| n.split_whitespace().map(str::to_string).collect());
        }
    };
    for named in ["staff", "other blocked"] {
        let text = first(PG, items(), rules(Some(named)));
        by_hand(&text, "Sign-in rules in pg_hba.conf name");
        let (mut was, mut is) = (on_engine(PG, items()), on_engine(PG, items()[1..].to_vec()));
        rules(Some(named))(&mut was);
        rules(Some(named))(&mut is);
        assert_eq!(noticed(&was, &is), [ChangeKind::EffectUnknown]);
    }
    let unread = "the sign-in rules in pg_hba.conf were not read";
    for (names, said) in [(Some("other"), false), (None, true)] {
        let text = first(PG, items(), rules(names));
        assert!(has_statement(&text), "{text}");
        assert_eq!(text.contains(unread), said, "{text}");
        assert!(text.contains("Views, procedures, triggers and applications"));
    }
    let text = first(MS, items(), rules(None));
    assert!(!text.contains(unread), "{text}");
}

#[tokio::test]
async fn sign_in_rules_are_read_or_said_to_be_unread() {
    for (rows, found) in [
        (vec![], Some(vec![])),
        (vec![vec![s("blocked")]], Some(vec!["blocked".to_string()])),
        // A line PostgreSQL could not parse.
        (vec![vec![s("blocked")], vec![NULL]], None),
    ] {
        let server = postgres().on(None, "pg_hba_file_rules", Ok(rows));
        let review = run_on(&server, PG).await;
        assert_eq!(review.servers[0].sign_in_roles, found);
    }
}

// ---- eighth review: what a comparison must not call clean ----

#[test]
fn a_login_that_reads_every_database_keeps_its_access_without_a_user() {
    let server = |what: &str| {
        let mut i = everywhere(right("server:ann", what, "server:current", &[]));
        i.principal = "ann".to_string();
        i.login = Some("ann".to_string());
        i
    };
    let login = account("server:ann", None);
    let read = right("ann", "SELECT", "dbo.t", &[]);
    let left = vec![
        login,
        server("CONNECT ANY DATABASE"),
        server("SELECT ALL USER SECURABLES"),
    ];
    let mut had = left.clone();
    had.extend([account("ann", Some("Sales")), read]);
    let found = noticed(&on_engine(MS, had), &on_engine(MS, left));
    assert!(found.contains(&ChangeKind::AccessStays), "{found:?}");
    assert!(!found.contains(&ChangeKind::Removed), "{found:?}");
}

#[test]
fn a_fixed_role_that_is_gone_is_never_simply_removed() {
    let ann = account("ann", Some("Sales"));
    let role = member("ann", "db_owner");
    let mut control = right("ann", "CONTROL", "database:Sales", &[]);
    control.elevation = Elevation::Elevated;
    let kinds = |rest: Vec<AccessItem>| {
        let mut had = rest.clone();
        had.push(role.clone());
        noticed(&on_engine(MS, had), &on_engine(MS, rest))
    };
    assert_eq!(kinds(vec![ann.clone(), control]), [ChangeKind::AccessStays]);
    assert_eq!(kinds(vec![ann.clone()]), [ChangeKind::EffectUnknown]);
    let mut owner = right("sa", "OWNER", "database:Sales", &[]);
    owner.kind = AssignmentKind::Ownership;
    owner.elevation = Elevation::Critical;
    owner.key = owner.compute_key();
    assert_eq!(kinds(vec![ann, owner]), [ChangeKind::EffectUnknown]);
}

#[test]
fn row_policies_that_differ_or_may_be_cut_are_named() {
    let with = |n: usize, extra: &str| {
        let mut r = on_engine(MS, vec![account("ann", Some("Sales"))]);
        for s in &mut r.scopes {
            let mut names: Vec<String> = (0..n).map(|i| format!("dbo.p{i}")).collect();
            names.extend((!extra.is_empty()).then(|| extra.to_string()));
            s.row_policies_sha256 = Some(names.join(","));
            s.row_policies = Some(names);
        }
        r
    };
    let marked = |sha256: Option<&str>| {
        let mut r = with(2, "");
        for s in &mut r.scopes {
            s.row_policies_sha256 = sha256.map(str::to_string);
        }
        r
    };
    let unread = || {
        let mut r = with(0, "");
        for s in &mut r.scopes {
            s.row_policies = None;
            s.row_policies_sha256 = None;
        }
        r
    };
    let clean = compare_reviews(&with(2, ""), &with(2, ""), &[], TODAY);
    assert!(passes(&clean, &with(2, "")), "{:?}", clean.notes);
    assert_eq!(clean.no_changes_but(&with(2, "")), None);
    for (was, is) in [
        (with(2, "dbo.x"), with(2, "")),
        (with(2, ""), with(2, "dbo.x")),
        // The same names: another text, too many, or a definition that was hidden.
        (marked(Some("one text")), marked(Some("another"))),
        (marked(None), marked(None)),
        (unread(), unread()),
    ] {
        assert!(noticed(&was, &is).is_empty());
        let c = compare_reviews(&was, &is, &[], TODAY);
        assert!(
            c.notes
                .iter()
                .any(|n| matches!(n, Notice::RowPoliciesChanged { .. }))
        );
        assert_eq!(c.no_changes_but(&is), Some(Notice::OnlyRowPolicies));
    }
}

/// Proved on MySQL 8.4: without the role, the session uses the other account's grants.
#[test]
fn a_mysql_role_that_is_gone_may_let_another_accounts_grants_apply() {
    let here = account("'ann'@'localhost'", None);
    let mut role = everywhere(member("'ann'@'localhost'", "'r'@'%'"));
    role.activation = Some(Activation {
        automatic: true,
        by_switching: true,
    });
    let off = AccessItem {
        activation: Some(Activation {
            automatic: false,
            by_switching: true,
        }),
        ..role.clone()
    };
    for other in ["'ann'@'%'", "''@'%'", "'bob'@'%'"] {
        let rest = vec![here.clone(), account(other, None)];
        let with = |i: &AccessItem| {
            let mut items = rest.clone();
            items.push(i.clone());
            on_engine(MY, items)
        };
        let was = with(&role);
        for is in [on_engine(MY, rest.clone()), with(&off)] {
            let c = compare_reviews(&was, &is, &[], TODAY);
            let unknown = c.count(ChangeKind::EffectUnknown);
            assert_eq!(unknown, usize::from(other != "'bob'@'%'"), "{other}");
        }
    }
}

#[test]
fn someone_who_left_a_group_may_still_have_its_access() {
    let group = "CORP\\Fin";
    let mut gives = right(group, "SELECT", "hr.pay", &[]);
    gives.principal_kind = PrincipalKind::Group;
    let own = right("bob", "SELECT", "hr.pay", &[]);
    let mut user = account("bob", Some("Sales"));
    user.login = Some("CORP\\bob".to_string());
    let review = |own: Option<&AccessItem>, inside: bool| {
        let mut items = vec![gives.clone(), user.clone()];
        items.extend(own.cloned());
        let mut r = on_engine(MS, items);
        r.groups = vec![GroupExpansion {
            server: ADDRESS.to_string(),
            group: group.to_string(),
            status: GroupStatus::Expanded,
            source: GroupSource::Server,
            notes: Vec::new(),
            members: inside
                .then(|| GroupMember {
                    name: "CORP\\bob".to_string(),
                    kind: MemberKind::Person,
                    path: vec![group.to_string()],
                })
                .into_iter()
                .collect(),
        }];
        r
    };
    let kinds = |own: Option<&AccessItem>| -> Vec<ChangeKind> {
        compare_reviews(&review(own, true), &review(own, false), &[], TODAY)
            .changes
            .iter()
            .map(|c| c.kind)
            .collect()
    };
    assert_eq!(kinds(None), [ChangeKind::MemberRemoved]);
    assert_eq!(kinds(Some(&own)), [ChangeKind::AccessStays]);
}

/// Names with line ends and comment marks, on every engine, in every place a script shows one.
#[test]
fn no_name_makes_a_line_that_runs() {
    for engine in ENGINES {
        for name in [
            "a\nDROP TABLE t;",
            "b\r\nGO\r\nc",
            "*/ x",
            "d\u{2028}e",
            "f\u{85}g",
        ] {
            let mut items = vec![
                right(name, "SELECT", name, &[name]),
                member(name, name),
                account(name, Some(name)),
            ];
            for i in &mut items {
                i.database = Some(name.to_string());
                i.key = i.compute_key();
            }
            let mut r = on_engine(engine, items);
            mark(&mut r, Decision::Revoke, |_| true);
            super::worlds::nothing_runs(&r);
        }
    }
}

// ---- ninth review ----

/// A role inside a role that came with the server gives what no row says.
#[test]
fn leaving_a_role_inside_a_fixed_role_looks_at_both() {
    let pg = |i: AccessItem| {
        let mut i = everywhere(i);
        i.activation = Some(Activation {
            automatic: true,
            by_switching: true,
        });
        i
    };
    for (engine, fixed) in [
        (MS, "db_datareader"),
        (MS, "db_owner"),
        (PG, "pg_read_all_data"),
    ] {
        let dress = |i: AccessItem| if engine == PG { pg(i) } else { i };
        let person = account("ann", (engine == MS).then_some("Sales"));
        let staff = dress(member("ann", "staff"));
        let inside = dress(member("staff", fixed));
        let base = vec![person, inside];
        let kinds = |rest: Vec<AccessItem>| {
            let mut had = rest.clone();
            had.push(staff.clone());
            compare_reviews(
                &on_engine(engine, had),
                &on_engine(engine, rest),
                &[],
                TODAY,
            )
        };
        // Still in the same role another way.
        let mut other = base.clone();
        other.push(dress(member("ann", "clerks")));
        other.push(dress(member("clerks", fixed)));
        let c = kinds(other);
        assert_eq!(
            c.count(ChangeKind::AccessStays),
            1,
            "{fixed}: {:#?}",
            c.changes
        );
        assert!(
            c.changes[0]
                .detail
                .iter()
                .any(|n| n.to_string().contains("clerks"))
        );
        // Not in it any more. What `db_datareader` gave is known.
        let gone = if fixed == "db_datareader" {
            ChangeKind::Removed
        } else {
            ChangeKind::EffectUnknown
        };
        assert_eq!(kinds(base.clone()).count(gone), 1, "{fixed}");
        if fixed == "db_owner" {
            let mut control = right("ann", "CONTROL", "database:current", &[]);
            control.elevation = Elevation::Elevated;
            let mut kept = base;
            kept.push(control);
            assert_eq!(kinds(kept).count(ChangeKind::AccessStays), 1);
        }
    }
}

/// The owner of a database is named by login, and a user of that name can have another login.
#[test]
fn a_former_owner_is_looked_up_by_login() {
    let mut owner = right("ann", "OWNER", "database:Sales", &[]);
    owner.kind = AssignmentKind::Ownership;
    owner.elevation = Elevation::Elevated;
    owner.key = owner.compute_key();
    let mut user = account("ann", Some("Sales"));
    user.login = Some("bob".to_string());
    let logins = [account("server:ann", None), account("server:bob", None)];
    let kinds = |rest: Vec<AccessItem>| -> Vec<ChangeKind> {
        let mut had = rest.clone();
        had.push(owner.clone());
        compare_reviews(&on_engine(MS, had), &on_engine(MS, rest), &[], TODAY)
            .changes
            .iter()
            .map(|c| c.kind)
            .collect()
    };
    let admin = |who: &str| {
        let mut i = everywhere(member(who, "server:sysadmin"));
        i.elevation = Elevation::Critical;
        i
    };
    let mut rest = vec![user];
    rest.extend(logins);
    let with = |i: AccessItem| {
        let mut all = rest.clone();
        all.push(i);
        all
    };
    assert_eq!(kinds(rest.clone()), [ChangeKind::Removed]);
    assert_eq!(kinds(with(admin("server:ann"))), [ChangeKind::AccessStays]);
    // Neither bob's login nor bob's user is the former owner.
    assert_eq!(kinds(with(admin("server:bob"))), [ChangeKind::Removed]);
    assert_eq!(
        kinds(with(member("ann", "db_owner"))),
        [ChangeKind::Removed]
    );
}

/// A policy can ask about a group that has no rights in any row.
#[test]
fn leaving_a_group_without_rights_looks_at_every_policy() {
    let group = |inside: bool, policies: Option<&str>| {
        let mut r = on_engine(MS, vec![account("ann", Some("Sales"))]);
        for s in &mut r.scopes {
            s.row_policies = policies.map(|p| p.split_whitespace().map(str::to_string).collect());
            s.row_policies_sha256 = policies.map(str::to_string);
        }
        r.groups = vec![GroupExpansion {
            server: ADDRESS.to_string(),
            group: "CORP\\Night".to_string(),
            status: GroupStatus::Expanded,
            source: GroupSource::ImportedFile,
            notes: Vec::new(),
            members: inside
                .then(|| GroupMember {
                    name: "CORP\\bob".to_string(),
                    kind: MemberKind::Person,
                    path: vec!["CORP\\Night".to_string()],
                })
                .into_iter()
                .collect(),
        }];
        r
    };
    for (policies, kind) in [
        (Some(""), ChangeKind::MemberRemoved),
        (Some("hr.night"), ChangeKind::EffectUnknown),
        (None, ChangeKind::EffectUnknown),
    ] {
        let c = compare_reviews(&group(true, policies), &group(false, policies), &[], TODAY);
        let found: Vec<ChangeKind> = c.changes.iter().map(|c| c.kind).collect();
        assert_eq!(found, [kind], "{policies:?}");
    }
}

/// Rules nobody read count when a membership is gone, and only then.
#[test]
fn unread_sign_in_rules_count_when_a_membership_is_gone() {
    let staff = everywhere(member("ann", "staff"));
    let with = |items: &[AccessItem], read: [bool; 2]| -> [AccessReview; 2] {
        let mut both = [
            on_engine(PG, items.to_vec()),
            on_engine(PG, items[..1].to_vec()),
        ];
        for (r, read) in both.iter_mut().zip(read) {
            r.servers[0].sign_in_roles = read.then(Vec::new);
        }
        both
    };
    let items = [everywhere(account("ann", None)), staff];
    for read in [[true, false], [false, true], [false, false]] {
        let [was, is] = with(&items, read);
        let c = compare_reviews(&was, &is, &[], TODAY);
        assert_eq!(c.changes[0].detail, [Notice::SignInRulesUnread]);
        assert!(!passes(&c, &is));
        let same = compare_reviews(&was, &was, &[], TODAY);
        assert!(passes(&same, &was), "{:?}", same.notes);
        assert_eq!(same.no_changes_but(&was), None);
    }
    let [was, is] = with(&items, [true, true]);
    assert_eq!(
        compare_reviews(&was, &is, &[], TODAY).count(ChangeKind::Removed),
        1
    );
}

#[tokio::test]
async fn a_policy_with_a_hidden_definition_counts_as_not_read() {
    let read = |rows: Vec<Vec<CellValue>>| async move {
        let server = postgres().on(None, "pg_catalog.pg_policy p", Ok(rows));
        let review = run_on(&server, PG).await;
        let s = review.scopes.iter().find(|s| s.database.is_some()).unwrap();
        (
            s.row_policies.clone().unwrap(),
            s.row_policies_sha256.clone(),
        )
    };
    let (none, empty) = read(Vec::new()).await;
    assert!(none.is_empty() && empty.is_some());
    let (names, first) = read(vec![vec![s("p on hr.pay"), s("using true")]]).await;
    assert_eq!(names, ["p on hr.pay"]);
    let (_, second) = read(vec![vec![s("p on hr.pay"), s("using false")]]).await;
    assert!(first.is_some() && second.is_some() && first != second && first != empty);
    let (names, hidden) = read(vec![vec![s("p on hr.pay"), NULL]]).await;
    assert_eq!((names.len(), hidden), (1, None));
    let many = |n: usize| (0..n).map(|i| vec![s(&format!("p{i}")), s("x")]).collect();
    assert_eq!(read(many(MAX_ROW_POLICIES)).await.1, None);
    assert!(read(many(MAX_ROW_POLICIES - 1)).await.1.is_some());
}

/// The access may be in a database that was not read, if that one can be this one renamed.
#[test]
fn a_removal_is_not_confirmed_while_an_unread_database_may_hold_it() {
    let was = on_engine(MS, vec![right("ann", "SELECT", "hr.pay", &[])]);
    let gone = |databases: &[&str], more: Option<(&str, ScopeState)>| {
        let mut is = on_engine(MS, Vec::new());
        is.servers[0].databases_seen = databases.iter().map(|d| d.to_string()).collect();
        if !databases.contains(&"Sales") {
            is.scopes.remove(0);
        }
        is.scopes
            .extend(more.map(|(database, state)| scope(Some(database), state)));
        is.seal();
        is
    };
    // The database is gone, or only the row.
    for databases in [&["Sales2"][..], &["Sales", "Sales2"][..]] {
        let is = gone(databases, Some(("Sales2", ScopeState::Failed)));
        let c = compare_reviews(&was, &is, &[], TODAY);
        assert_eq!(kinds(&c), [(ChangeKind::UnconfirmedRemoval, "ann")]);
        let why = english(&c.changes[0].detail);
        assert!(why.contains("Sales2 was not read in full"), "{why}");
        assert!(c.has_unconfirmed(&is));

        let is = gone(databases, Some(("Sales2", ScopeState::Complete)));
        let c = compare_reviews(&was, &is, &[], TODAY);
        assert_eq!(kinds(&c), [(ChangeKind::Removed, "ann")]);
        assert!(passes(&c, &is));
    }

    // Nobody asked for the new database, so it was not read either.
    let is = gone(&["Sales2"], None);
    let c = compare_reviews(&was, &is, &[], TODAY);
    assert_eq!(kinds(&c), [(ChangeKind::UnconfirmedRemoval, "ann")]);

    // It was there last time beside this one, so it holds what it always held.
    let mut both = was.clone();
    both.servers[0].databases_seen.push("Sales2".to_string());
    for state in [ScopeState::Failed, ScopeState::Partial] {
        let is = gone(&["Sales", "Sales2"], Some(("Sales2", state)));
        let c = compare_reviews(&both, &is, &[], TODAY);
        assert_eq!(kinds(&c), [(ChangeKind::Removed, "ann")]);
        assert!(is.is_incomplete(), "the review itself still is");
        // This database is gone, and the other may have been replaced by it.
        let is = gone(&["Sales2"], Some(("Sales2", state)));
        let c = compare_reviews(&both, &is, &[], TODAY);
        assert_eq!(kinds(&c), [(ChangeKind::UnconfirmedRemoval, "ann")]);
    }

    // An unread place on another server says nothing about this one.
    let mut is = gone(&["Sales"], None);
    let mut elsewhere = scope(Some("Sales2"), ScopeState::Failed);
    elsewhere.server = "other:1433".to_string();
    is.scopes.push(elsewhere);
    let c = compare_reviews(&was, &is, &[], TODAY);
    assert_eq!(kinds(&c), [(ChangeKind::Removed, "ann")]);

    // A new DENY was seen, so it is there whatever else was not read.
    let mut deny = right("ann", "SELECT", "hr.pay", &[]);
    deny.denied = true;
    deny.key = deny.compute_key();
    let mut is = gone(&["Sales", "Sales2"], Some(("Sales2", ScopeState::Failed)));
    is.items = vec![was.items[0].clone(), deny];
    let c = compare_reviews(&was, &is, &[], TODAY);
    assert_eq!(kinds(&c), [(ChangeKind::Removed, "ann")]);
}

/// Logins, role members and group members are read from the server's own lists.
#[test]
fn what_belongs_to_the_server_needs_the_lists_of_the_server() {
    let people = |names: &[&str]| GroupExpansion {
        server: ADDRESS.to_string(),
        group: "CORP\\Finance".to_string(),
        status: GroupStatus::Expanded,
        source: GroupSource::ImportedFile,
        notes: Vec::new(),
        members: names
            .iter()
            .map(|n| GroupMember {
                name: (*n).to_string(),
                kind: MemberKind::Person,
                path: vec!["CORP\\Finance".to_string()],
            })
            .collect(),
    };
    let mut was = on_engine(
        MS,
        vec![
            everywhere(member("ann", "server:sysadmin")),
            right("bob", "SELECT", "hr.pay", &[]),
        ],
    );
    was.groups = vec![people(&["CORP\\cat"])];
    let is = |change: &dyn Fn(&mut AccessReview)| {
        let mut r = on_engine(MS, Vec::new());
        r.groups = vec![people(&[])];
        change(&mut r);
        r.seal();
        r
    };
    let found = |is: &AccessReview| -> BTreeSet<ChangeKind> {
        let c = compare_reviews(&was, is, &[], TODAY);
        assert_eq!(c.changes.len(), 3, "{:#?}", c.changes);
        c.changes.iter().map(|c| c.kind).collect()
    };
    let sure = BTreeSet::from([ChangeKind::Removed, ChangeKind::MemberRemoved]);
    let unsure = BTreeSet::from([ChangeKind::UnconfirmedRemoval]);
    assert_eq!(found(&is(&|_| ())), sure);
    // An offline database holds no logins.
    let offline = is(&|r| {
        r.servers[0].databases_seen.push("Archive".to_string());
        r.scopes.push(scope(Some("Archive"), ScopeState::Failed));
    });
    let c = compare_reviews(&was, &offline, &[], TODAY);
    let of_server = c.changes.iter().filter(|c| c.database.is_none());
    assert!(of_server.clone().count() == 2 && of_server.clone().all(|c| sure.contains(&c.kind)));
    assert_eq!(c.count(ChangeKind::UnconfirmedRemoval), 1, "Archive is new");

    for state in [ScopeState::Partial, ScopeState::Failed] {
        assert_eq!(found(&is(&|r| r.scopes[1] = scope(None, state))), unsure);
    }
    for message in [
        Notice::DatabaseListPartial,
        Notice::DatabaseListUnread {
            error: Box::new(Notice::ConnectionEnded),
        },
    ] {
        let unlisted = is(&|r| {
            r.warnings.push(ReviewWarning {
                level: WarningLevel::Incomplete,
                server: Some(ADDRESS.to_string()),
                database: None,
                message: message.clone(),
            });
        });
        assert_eq!(found(&unlisted), unsure);
    }
}

/// The same address can lead to another server, whose rights say nothing about the first one.
#[test]
fn another_server_at_the_same_address_is_never_a_pass() {
    for engine in ENGINES {
        let there = account("ann", Some("Sales"));
        let own = right("ann", "SELECT", "hr.pay", &[]);
        let was = on_engine(engine, vec![there, own]);
        let mut same = was.clone();
        same.servers[0].reported_name = Some("SQL02".to_string());
        let c = compare_reviews(&was, &same, &[], TODAY);
        assert!(c.changes.is_empty() && c.has_unconfirmed(&same));
        assert!(!passes(&c, &same), "{engine:?}");
        assert_eq!(
            c.no_changes_but(&same),
            Some(Notice::NoChangesInWhatWasRead)
        );
        let said = english(&c.notes);
        for word in ["SQL02", "failover", "recreated container"] {
            assert!(said.contains(word), "{word}: {said}");
        }

        let mut fewer = same;
        fewer.items.truncate(1);
        let c = compare_reviews(&was, &fewer, &[], TODAY);
        assert_eq!(
            kinds(&c),
            [(ChangeKind::UnconfirmedRemoval, "ann")],
            "{engine:?}"
        );
    }
}

/// Both names, who accepted it, when and why stand in everything that leaves the app.
#[test]
fn an_accepted_other_server_stays_visible_in_every_export() {
    let own = right("ann", "SELECT", "hr.pay", &[]);
    let was = on_engine(MS, vec![account("ann", Some("Sales")), own]);
    let mut is = was.clone();
    is.servers[0].reported_name = Some("SQL02".to_string());
    is.items.truncate(1);
    is.seal();
    let c = compare_reviews(&was, &is, &[], TODAY);
    let accept =
        |is: &mut AccessReview, who: &str, why: &str| accept_other_servers(is, &c, who, why, AT);
    assert_eq!(accept(&mut is, " ", "why"), Err(AcceptError::NoName));
    assert_eq!(accept(&mut is, "Lee", " "), Err(AcceptError::NoReason));
    // It is not a kind that can be accepted without looking at the comparison.
    let blind = accept_gaps(&mut is, &GapKind::ALL, &[], "Lee", "why", AT);
    assert_eq!(blind, Err(AcceptError::NothingOpen));
    assert!(c.has_unconfirmed(&is));
    accept(&mut is, "Lee", "planned failover").unwrap();
    assert_eq!(
        accept(&mut is, "Lee", "again"),
        Err(AcceptError::NothingOpen)
    );

    let c = compare_reviews(&was, &is, &[], TODAY);
    assert!(!c.has_unconfirmed(&is), "{:#?}", c.changes);
    assert_eq!(kinds(&c), [(ChangeKind::UnconfirmedRemoval, "ann")]);
    let (read, integrity) = AccessReview::from_json(&is.to_json()).unwrap();
    assert!(integrity.is_intact() && read == is);
    let mut forged = is.clone();
    forged.acceptances[0].servers[0].now = "SQL03".to_string();
    assert!(!verify_acceptances(&forged));

    let says = |text: &str| {
        ["SQL01", "SQL02", "Lee", AT, "planned failover"]
            .iter()
            .all(|part| text.contains(part))
    };
    assert!(says(&english(&c.notes)) && says(&english(&c.changes[0].detail)));
    // With the earlier review at hand, and without it.
    for comparison in [Some(&c), None] {
        let pack = build_evidence_pack(&is, comparison, comparison.map(|_| &was), AT);
        for file in &pack.files {
            let name = file.name.as_str();
            if name.ends_with(".csv") {
                let rows = file.contents.lines().skip(1);
                assert!(rows.clone().count() > 0 && rows.clone().all(says), "{name}");
            } else if matches!(name, "report.html" | "review.json") {
                assert!(says(&file.contents), "{name}");
            }
        }
    }

    // It covers these two names only.
    is.servers[0].reported_name = Some("SQL03".to_string());
    let c = compare_reviews(&was, &is, &[], TODAY);
    assert!(c.has_unconfirmed(&is));
}

/// What a comparison says about a server that nobody accepted, and about one that was accepted for
/// another comparison.
#[test]
fn an_acceptance_counts_for_its_own_comparison_only() {
    let mut was = on_engine(MS, vec![right("ann", "SELECT", "hr.pay", &[])]);
    let group = |members: &[&str]| GroupExpansion {
        server: ADDRESS.to_string(),
        group: "CORP\\Finance".to_string(),
        status: GroupStatus::Expanded,
        source: GroupSource::ImportedFile,
        notes: Vec::new(),
        members: (members.iter())
            .map(|m| GroupMember {
                name: (*m).to_string(),
                kind: MemberKind::Person,
                path: Vec::new(),
            })
            .collect(),
    };
    was.groups = vec![group(&["CORP\\cat"])];
    was.seal();
    let mut is = was.clone();
    is.servers[0].reported_name = Some("SQL02".to_string());
    is.items.clear();
    is.groups = vec![group(&[])];
    is.seal();
    let file = |review: &AccessReview, c: &Comparison, name: &str| {
        let pack = build_evidence_pack(review, Some(c), Some(&was), AT);
        let file = pack.files.into_iter().find(|f| f.name == name);
        file.unwrap().contents
    };

    let open = compare_reviews(&was, &is, &[], TODAY);
    let (gone, left) = ([ChangeKind::Removed], [ChangeKind::MemberRemoved]);
    assert_eq!(open.count(ChangeKind::UnconfirmedRemoval), 2);
    assert!(open.unexpected(&gone).is_empty() && open.unexpected(&left).is_empty());
    assert!(changes_csv(&open).contains("no: another server answered"));
    assert!(!changes_csv(&open).contains(",yes"));
    let report = file(&is, &open, "report.html");
    assert!(report.contains("and nobody accepted it: sql01:1433: SQL01 before, now SQL02."));

    accept_other_servers(&mut is, &open, "Lee", "planned failover", AT).unwrap();
    let accepted = compare_reviews(&was, &is, &[], TODAY);
    assert_eq!(accepted.count(ChangeKind::UnconfirmedRemoval), 2);
    for kinds in [&gone, &left] {
        assert_eq!(
            accepted.unexpected(kinds).len(),
            1,
            "{:#?}",
            accepted.changes
        );
    }
    // An approved removal covers it as well.
    let approved = "server,database,principal,entitlement,resource,reason,expires,change\n*,*,ann,*,*,CHG-7,,removed\n";
    let approved = parse_expected_changes(approved).unwrap();
    let c = compare_reviews(&was, &is, &approved, TODAY);
    assert!(c.unexpected(&gone).is_empty());
    assert!(changes_csv(&accepted).contains("yes. "));
    let report = file(&is, &accepted, "report.html");
    assert!(report.contains("Compared with another server."));
    assert!(!report.contains("nobody accepted it") && !report.contains("not in this report"));

    // Compared with a review of the same server, it is on record and says nothing about the changes.
    let same = compare_reviews(&is, &is, &[], TODAY);
    let report = file(&is, &same, "report.html");
    assert!(!report.contains("Compared with another server."));
    let elsewhere = "From a comparison that is not in this report: ";
    assert!(report.contains(elsewhere) && report.contains("Lee"));
    // Without an earlier review nothing was compared at all.
    let pack = build_evidence_pack(&is, None, None, AT);
    let report = &pack
        .files
        .iter()
        .find(|f| f.name == "report.html")
        .unwrap()
        .contents;
    assert!(!report.contains("Compared with another server.") && report.contains(elsewhere));
    assert!(!changes_csv(&same).contains("Lee"));

    // The script names it as well, on one line.
    is.acceptances.clear();
    is.items = was.items.clone();
    is.seal();
    accept_other_servers(&mut is, &open, "Lee", "planned\nDROP ROLE x", AT).unwrap();
    let is = decide(&is, "ann", Decision::Revoke, "Kim");
    let script = build_revoke_script(&is).remove(0).text;
    let line = script.lines().find(|l| l.contains("LIMITS ACCEPTED"));
    let line = line.expect("named at the top");
    assert!(
        line.contains("Accepted by Lee") && line.contains("planned DROP ROLE x"),
        "{line}"
    );
}

/// A CSV is copied and mailed without the report.
#[test]
fn every_csv_file_says_whether_the_review_is_complete() {
    let whole = on_engine(MS, vec![right("ann", "SELECT", "hr.pay", &[])]);
    let mut part = whole.clone();
    part.scopes[0] = scope(Some("Sales"), ScopeState::Partial);
    part.seal();
    let mut empty = part.clone();
    empty.items.clear();
    empty.seal();
    for (review, says) in [(&whole, "yes"), (&part, "no: "), (&empty, "no: ")] {
        let c = compare_reviews(&whole, review, &[], TODAY);
        let pack = build_evidence_pack(review, Some(&c), Some(&whole), AT);
        let tables = pack.files.iter().filter(|f| f.name.ends_with(".csv"));
        let mut seen = 0;
        for table in tables {
            let text = table.contents.trim_start_matches('\u{feff}');
            let mut reader = csv::Reader::from_reader(text.as_bytes());
            let header = reader.headers().unwrap().clone();
            assert_eq!(header.iter().next_back(), Some("review_complete"));
            let rows: Vec<csv::StringRecord> = reader.records().map(Result::unwrap).collect();
            assert!(says == "yes" || !rows.is_empty(), "{}", table.name);
            for row in rows {
                let last = row.iter().next_back().unwrap();
                assert!(last.starts_with(says), "{}: {row:?}", table.name);
            }
            seen += 1;
        }
        assert!(seen >= 7, "{seen}");
    }
    // The extra row of an empty sheet is not a decision.
    let sheet = decision_sheet_csv(&empty, None);
    assert_eq!(import(&mut empty, &sheet, "Lee"), Ok(0));
}

// ---- the same review saved from two places ----

fn library() -> (tempfile::TempDir, ReviewStore) {
    let dir = tempfile::tempdir().unwrap();
    let key = std::sync::Arc::new(crate::security_simulator::MemorySnapshotKey::default());
    let store = ReviewStore::new(dir.path().join("reviews"), key);
    (dir, store)
}

fn four() -> AccessReview {
    on_engine(
        MS,
        ["ann", "bob", "cat", "dan"]
            .map(|p| member(p, "r"))
            .to_vec(),
    )
}

fn decide(review: &AccessReview, who: &str, decision: Decision, by: &str) -> AccessReview {
    let mut r = review.clone();
    let keys: Vec<String> = (r.items.iter())
        .filter(|i| i.principal == who)
        .map(|i| i.key.clone())
        .collect();
    record_decision(&mut r, &keys, decision, by, "", AT).unwrap();
    r
}

/// Who decided what, by account, and that the log verifies.
fn decided(store: &ReviewStore, id: &str) -> Vec<(String, Decision, String)> {
    let (review, integrity) = store.load(id).unwrap();
    assert!(integrity.is_intact());
    let mut out: Vec<_> = current_decisions(&review)
        .into_iter()
        .map(|(key, d)| {
            let who = review.item(&key).unwrap().principal.clone();
            (who, d.decision, d.reviewer.clone())
        })
        .collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

#[test]
fn a_save_adds_to_what_somebody_else_saved_meanwhile() {
    let (_dir, store) = library();
    let start = decide(&four(), "ann", Decision::Keep, "Kim");
    assert_eq!(store.save(&start).unwrap().kept, Kept::Alone);
    let theirs = decide(&start, "bob", Decision::Revoke, "Lee");
    let ours = decide(&start, "cat", Decision::Keep, "Kim");
    assert_eq!(store.save(&theirs).unwrap().kept, Kept::Alone);
    let saved = store.save(&ours).unwrap();
    assert_eq!(saved.kept, Kept::Merged);
    assert_eq!(saved.review.library_id(), start.id);
    let all = |keep: Decision| {
        [
            ("ann", Decision::Keep, "Kim"),
            ("bob", Decision::Revoke, "Lee"),
            ("cat", keep, "Kim"),
        ]
        .map(|(who, d, by)| (who.to_string(), d, by.to_string()))
    };
    assert_eq!(decided(&store, &start.id), all(Decision::Keep));

    // Going on from the copy without Lee's decision does not write anything twice.
    let more = decide(&ours, "cat", Decision::Revoke, "Kim");
    let saved = store.save(&more).unwrap();
    assert_eq!(
        (saved.kept, saved.review.decisions.len()),
        (Kept::Merged, 4)
    );
    assert_eq!(decided(&store, &start.id), all(Decision::Revoke));
    // An older copy takes nothing away.
    assert_eq!(store.save(&start).unwrap().review.decisions.len(), 4);
    assert_eq!(decided(&store, &start.id), all(Decision::Revoke));
    assert_eq!(store.list().unwrap().0.len(), 1);

    // Deciding the same is no conflict.
    let (dan, dan_too) = (
        decide(&saved.review, "dan", Decision::Keep, "Lee"),
        decide(&saved.review, "dan", Decision::Keep, "Kim"),
    );
    store.save(&dan).unwrap();
    let saved = store.save(&dan_too).unwrap();
    assert_eq!(
        (saved.kept, saved.review.decisions.len()),
        (Kept::Merged, 6)
    );
}

#[test]
fn decisions_that_differ_are_both_kept() {
    let (_dir, store) = library();
    let start = decide(&four(), "ann", Decision::Keep, "Kim");
    store.save(&start).unwrap();
    let theirs = decide(&start, "ann", Decision::Revoke, "Lee");
    let ours = decide(
        &decide(&start, "bob", Decision::Keep, "Kim"),
        "ann",
        Decision::FollowUp,
        "Kim",
    );
    store.save(&theirs).unwrap();
    let saved = store.save(&ours).unwrap();
    assert_eq!(saved.kept, Kept::Both);
    assert_eq!(store.load(&start.id).unwrap().0, theirs, "untouched");
    let (copy, integrity) = store.load(saved.review.library_id()).unwrap();
    assert!(integrity.is_intact());
    assert_eq!(copy.decisions, ours.decisions);
    let mut names: Vec<String> = (store.list().unwrap().0.into_iter())
        .map(|s| s.name)
        .collect();
    names.sort();
    assert_eq!(names, ["Q4".to_string(), format!("Q4 (Kim, {AT})")]);
    // From then on it is saved in its own place.
    let more = decide(&saved.review, "cat", Decision::Keep, "Kim");
    assert_eq!(store.save(&more).unwrap().kept, Kept::Alone);
    assert_eq!(store.list().unwrap().0.len(), 2);
    // Changing a decision after seeing it is no conflict.
    let after = decide(&theirs, "ann", Decision::Keep, "Kim");
    assert_eq!(store.save(&after).unwrap().kept, Kept::Alone);
}

#[test]
fn acceptances_from_two_places_are_both_kept() {
    let (_dir, store) = library();
    let mut start = four();
    start.groups = vec![GroupExpansion {
        server: ADDRESS.to_string(),
        group: "CORP\\Finance".to_string(),
        status: GroupStatus::Unverified,
        source: GroupSource::Server,
        notes: Vec::new(),
        members: Vec::new(),
    }];
    start.warnings = vec![ReviewWarning {
        level: WarningLevel::MayHide,
        server: Some(ADDRESS.to_string()),
        database: None,
        message: Notice::AzureServerLevel,
    }];
    start.seal();
    store.save(&start).unwrap();
    for kind in [GapKind::UnverifiedGroups, GapKind::AzureServerLevel] {
        let mut r = start.clone();
        accept_gaps(&mut r, &[kind], &[], "Lee", "", AT).unwrap();
        store.save(&r).unwrap();
    }
    let (saved, integrity) = store.load(&start.id).unwrap();
    assert!(integrity.is_intact() && saved.open_gaps().is_empty());
}

#[test]
fn a_saved_copy_that_cannot_be_read_is_not_written_over() {
    let (_dir, store) = library();
    let start = four();
    store.save(&start).unwrap();
    let file = store.root().join(format!("{}.sqlly-review", start.id));
    std::fs::write(&file, "damaged").unwrap();
    let ours = decide(&start, "ann", Decision::Keep, "Kim");
    let saved = store.save(&ours).unwrap();
    assert_eq!(saved.kept, Kept::Unread);
    assert_eq!(std::fs::read(&file).unwrap(), b"damaged");
    assert_eq!(decided(&store, saved.review.library_id()).len(), 1);
}

/// Two programs share nothing but the folder and the key.
#[test]
fn two_programs_saving_at_once_lose_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let key = std::sync::Arc::new(crate::security_simulator::MemorySnapshotKey::default());
    let people: Vec<String> = (0..12).map(|n| format!("p{n:02}")).collect();
    let items = people.iter().map(|p| member(p, "r")).collect();
    let start = on_engine(MS, items);
    let program = || ReviewStore::new(dir.path().join("reviews"), key.clone());
    program().save(&start).unwrap();
    std::thread::scope(|threads| {
        for (n, by) in ["Kim", "Lee", "Pat"].into_iter().enumerate() {
            let (store, start, people) = (program(), &start, &people);
            threads.spawn(move || {
                let mut mine = start.clone();
                for who in people.iter().skip(n).step_by(3) {
                    mine = decide(&mine, who, Decision::Keep, by);
                    assert_ne!(store.save(&mine).unwrap().kept, Kept::Both);
                }
            });
        }
    });
    let found = decided(&program(), &start.id);
    assert_eq!(found.len(), people.len(), "{found:?}");
    assert_eq!(program().load(&start.id).unwrap().0.decisions.len(), 12);
    assert_eq!(program().list().unwrap().0.len(), 1);
}

/// Whoever saves last, the later decision is the current one.
#[test]
fn the_newer_of_two_equal_decisions_is_the_current_one() {
    let at = |review: &AccessReview, by: &str, time: &str| {
        let mut r = review.clone();
        let keys = [r.items[0].key.clone()];
        record_decision(&mut r, &keys, Decision::Keep, by, "", time).unwrap();
        r
    };
    let start = decide(&four(), "bob", Decision::Keep, "Kim");
    let older = at(&start, "Kim", "2026-12-24T12:00:00Z");
    let newer = at(&start, "Lee", "2026-12-24T13:00:00Z");
    for (first, second) in [(&older, &newer), (&newer, &older)] {
        let (_dir, store) = library();
        store.save(first).unwrap();
        let saved = store.save(second).unwrap();
        assert_eq!(saved.kept, Kept::Merged);
        assert!(verify_decision_log(&saved.review));
        let key = &start.items[0].key;
        assert_eq!(current_decisions(&saved.review)[key].reviewer, "Lee");
        assert!(saved.review.holds(first) && saved.review.holds(second));
        assert!(!first.holds(&saved.review));
    }
}

/// Like a system keychain: looking for a key and storing one are two steps, with time in between.
#[derive(Default)]
struct SlowKeychain {
    key: Mutex<Option<SnapshotMasterKey>>,
    /// Without it, only the caller's own lock keeps two first keys apart.
    lock: Option<std::path::PathBuf>,
}

impl SnapshotKeyProvider for SlowKeychain {
    fn load(&self) -> Result<Option<SnapshotMasterKey>, SnapshotStoreError> {
        Ok(self.key.lock().unwrap().clone())
    }

    fn load_or_create(&self) -> Result<SnapshotMasterKey, SnapshotStoreError> {
        load_or_create_once(self.lock.as_deref(), || self.load(), || self.reset())
    }

    fn reset(&self) -> Result<SnapshotMasterKey, SnapshotStoreError> {
        std::thread::sleep(std::time::Duration::from_millis(100));
        let key = SnapshotMasterKey::generate();
        *self.key.lock().unwrap() = Some(key.clone());
        Ok(key)
    }
}

#[test]
fn two_programs_saving_their_first_review_share_one_key() {
    let dir = tempfile::tempdir().unwrap();
    let keys = std::sync::Arc::new(SlowKeychain::default());
    let reviews = [four(), four()];
    let program = || ReviewStore::new(dir.path().join("reviews"), keys.clone());
    let together = std::sync::Barrier::new(reviews.len());
    std::thread::scope(|threads| {
        for review in &reviews {
            let (store, together) = (program(), &together);
            threads.spawn(move || {
                together.wait();
                store.save(review).unwrap();
            });
        }
    });
    for review in &reviews {
        assert_eq!(&program().load(&review.id).unwrap().0, review);
    }
    // A new key from elsewhere is the one to use from then on.
    keys.reset().unwrap();
    let third = four();
    program().save(&third).unwrap();
    assert_eq!(program().load(&third.id).unwrap().0, third);
}

/// The Security Simulator uses the same key and knows nothing of the lock on the reviews.
#[test]
fn a_first_review_and_a_first_snapshot_share_one_key() {
    let dir = tempfile::tempdir().unwrap();
    let keys = std::sync::Arc::new(SlowKeychain {
        lock: Some(dir.path().join("key.lock")),
        ..SlowKeychain::default()
    });
    let reviews = ReviewStore::new(dir.path().join("reviews"), keys.clone());
    let snapshots = EncryptedSnapshotStore::new(dir.path().join("snapshots"), keys);
    let (review, snapshot) = (four(), demo_postgres_snapshot());
    let together = std::sync::Barrier::new(2);
    std::thread::scope(|threads| {
        threads.spawn(|| {
            together.wait();
            reviews.save(&review).unwrap();
        });
        threads.spawn(|| {
            together.wait();
            snapshots.save(&snapshot).unwrap();
        });
    });
    assert_eq!(reviews.load(&review.id).unwrap().0, review);
    assert!(snapshots.load_verified(&snapshot.id).unwrap() == (snapshot.clone(), true));
}

#[test]
fn reading_makes_no_key_and_an_unreadable_one_is_never_replaced() {
    let dir = tempfile::tempdir().unwrap();
    let keys = std::sync::Arc::new(SlowKeychain::default());
    let store = ReviewStore::new(dir.path().join("reviews"), keys.clone());
    assert!(store.load(&four().id).is_err() && store.list().unwrap().0.is_empty());
    assert!(keys.load().unwrap().is_none());

    let broken = std::sync::Arc::new(crate::security_simulator::MemorySnapshotKey::corrupted());
    let store = ReviewStore::new(dir.path().join("reviews"), broken.clone());
    assert!(store.save(&four()).is_err());
    assert!(matches!(
        broken.load(),
        Err(SnapshotStoreError::KeyCorrupted)
    ));
    assert!(store.list().unwrap().0.is_empty());
}
