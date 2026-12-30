use super::findings::revoke;
use super::third_review::{ENGINES, STAYS, on_engine, right};
use super::*;

const MS: DatabaseType = DatabaseType::SqlServer;

fn deny(who: &str, what: &str, on: &str, columns: &[&str]) -> AccessItem {
    let mut i = right(who, what, on, columns);
    i.denied = true;
    i.key = i.compute_key();
    i
}

/// Columns taken out of `who`'s right on a table.
fn hole(who: &str, what: &str, on: &str, columns: &[&str]) -> AccessItem {
    let mut i = right(who, what, on, columns);
    (i.denied, i.exception) = (true, true);
    i.key = i.compute_key();
    i
}

pub(super) fn member(who: &str, role: &str) -> AccessItem {
    item(who, role, Elevation::None)
}

fn pay(who: &str) -> AccessItem {
    right(who, "SELECT", "hr.pay", &[])
}

fn group(name: &str, people: &[&str], status: GroupStatus) -> GroupExpansion {
    GroupExpansion {
        server: ADDRESS.to_string(),
        group: name.to_string(),
        status,
        source: GroupSource::Server,
        notes: Vec::new(),
        members: people
            .iter()
            .map(|p| GroupMember {
                name: (*p).to_string(),
                kind: MemberKind::Person,
                path: vec![name.to_string()],
            })
            .collect(),
    }
}

/// The script for the first item.
fn first(items: Vec<AccessItem>) -> RevokeScript {
    let key = items[0].key.clone();
    revoke(&on_engine(MS, items), |i| i.key == key)
}

/// Nothing runs by itself, and a line for a person has all of `parts`.
fn left_to_a_person(script: &RevokeScript, parts: &[&str]) {
    let text = &script.text;
    assert_eq!((script.statements, script.by_hand), (0, 1), "{text}");
    for part in parts {
        assert!(
            text.lines()
                .any(|l| l.starts_with("-- BY HAND: ") && l.contains(part)),
            "no {part}: {text}"
        );
    }
}

fn runs(script: &RevokeScript) {
    let text = &script.text;
    assert_eq!((script.statements, script.by_hand), (1, 0), "{text}");
}

// ---- A: steps that end a DENY or open a column ----

#[test]
fn leaving_a_role_with_a_deny_names_what_that_opens() {
    let leaving = [
        "DENY SELECT on hr.pay (held by no_pay)",
        "ann also has db_datareader",
        "ALTER ROLE [no_pay] DROP MEMBER [ann];",
    ];
    left_to_a_person(
        &first(vec![
            member("ann", "no_pay"),
            deny("no_pay", "SELECT", "hr.pay", &[]),
            member("ann", "db_datareader"),
        ]),
        &leaving,
    );
    // The DENY may sit in a role above, or cover the schema, or be a role itself.
    left_to_a_person(
        &first(vec![
            member("ann", "clerks"),
            member("clerks", "no_pay"),
            deny("no_pay", "SELECT", "schema:hr", &[]),
            pay("ann"),
        ]),
        &["held by no_pay", "ann also has SELECT on hr.pay"],
    );
    left_to_a_person(
        &first(vec![
            member("ann", "clerks"),
            member("clerks", "db_denydatareader"),
            pay("ann"),
        ]),
        &["db_denydatareader", "ann also has SELECT on hr.pay"],
    );
    // A role in a role: its members are the ones who gain.
    left_to_a_person(
        &first(vec![
            member("clerks", "no_pay"),
            deny("no_pay", "SELECT", "hr.pay", &[]),
            member("ann", "clerks"),
            member("ann", "db_datareader"),
        ]),
        &["ann also has db_datareader"],
    );
    // Nothing visible opens, but someone meant that DENY.
    left_to_a_person(
        &first(vec![
            member("ann", "no_pay"),
            deny("no_pay", "SELECT", "hr.pay", &[]),
        ]),
        &["The review shows no other access there"],
    );
}

#[test]
fn leaving_a_role_runs_when_nothing_else_happens() {
    runs(&first(vec![member("ann", "staff"), pay("staff")]));
}

/// Whether it would open anything is never worked out: that went wrong each time.
#[test]
fn a_restriction_is_enough_to_leave_a_step_to_a_person() {
    // Still held back through another role, unless that one goes as well.
    left_to_a_person(
        &first(vec![
            member("ann", "no_pay"),
            deny("no_pay", "SELECT", "hr.pay", &[]),
            member("ann", "clerks"),
            member("clerks", "no_pay"),
            member("ann", "db_datareader"),
        ]),
        &["DENY SELECT on hr.pay (held by no_pay)"],
    );
    // The role's own gap goes with the role's grant.
    left_to_a_person(
        &first(vec![
            member("ann", "staff"),
            pay("staff"),
            hole("staff", "SELECT", "hr.pay", &["amount"]),
        ]),
        &["except (amount) (held by staff)"],
    );
    // A DENY of another right on the same table, on its schema or on the server.
    let on_server = |mut i: AccessItem| {
        (i.database, i.login) = (None, None);
        i.key = i.compute_key();
        i
    };
    for held in [
        deny("ann", "INSERT", "hr.pay", &[]),
        deny("ann", "SELECT", "schema:hr", &[]),
        deny("public", "UPDATE", "database:current", &[]),
        on_server(deny(
            "server:ann",
            "SELECT ALL USER SECURABLES",
            "server:current",
            &[],
        )),
    ] {
        let mut mine = pay("ann");
        mine.login = Some("ann".to_string());
        let mut held = held;
        if held.principal_id == "public" {
            held.flags.insert(AccountFlag::Public);
        }
        left_to_a_person(&first(vec![mine, held]), &["holds accounts back here"]);
    }
    // Elsewhere it does not matter.
    runs(&first(vec![
        pay("ann"),
        deny("ann", "SELECT", "hr.other", &[]),
        deny("ann", "SELECT", "schema:fin", &[]),
        deny("bob", "SELECT", "hr.pay", &[]),
    ]));
    // What the review could not read may hold someone back too.
    let mut unread = on_engine(MS, vec![pay("ann")]);
    unread.scopes = vec![scope(Some("Sales"), ScopeState::Partial)];
    left_to_a_person(&revoke(&unread, |_| true), &["was not fully read"]);
}

/// Each would leave the other's gap in place; together they open the column.
#[test]
fn two_revokes_that_open_a_column_together_are_both_left_to_a_person() {
    let rows = vec![
        pay("ann"),
        amount(),
        pay("staff"),
        hole("staff", "SELECT", "hr.pay", &["amount"]),
        member("ann", "staff"),
        member("ann", "db_datareader"),
    ];
    let script = revoke(&on_engine(MS, rows), |i| !i.denied && i.resource.is_some());
    assert_eq!(
        (script.statements, script.by_hand),
        (0, 2),
        "{}",
        script.text
    );
    // What is marked still counts as access: its own step may not have run.
    let named = script
        .text
        .lines()
        .filter(|l| l.starts_with("-- BY HAND: ") && l.contains("ann also has db_datareader"));
    assert_eq!(named.count(), 2, "{}", script.text);
}

/// MySQL looks at one grant of all that match, whatever that one gives.
#[test]
fn a_mysql_grant_that_hides_another_is_left_to_a_person() {
    const LOCAL: &str = "'ann'@'localhost'";
    const ANY: &str = "'ann'@'%'";
    let row = |who: &str, what: &str, on: &str| {
        let mut i = right(who, what, on, &[]);
        i.database = None;
        i.key = i.compute_key();
        i
    };
    let script = |rows: Vec<AccessItem>| {
        let key = rows[0].key.clone();
        revoke(&on_engine(DatabaseType::MySql, rows), |i| i.key == key)
    };
    for (mine, theirs) in [
        ((ANY, "d_.*"), (ANY, "d%.*")),
        ((ANY, "d1.*"), (ANY, "d_.*")),
        ((LOCAL, "d1.*"), (ANY, "d1.*")),
        ((LOCAL, "d1.t"), (ANY, "d1.t")),
        ((LOCAL, "d1.*"), ("''@'%'", "d%.*")),
        ((ANY, "d%.*"), ("'staff'@'%'", "d1.*")),
    ] {
        let mut link = member(ANY, "'staff'@'%'");
        link.database = None;
        link.key = link.compute_key();
        let script = script(vec![
            row(mine.0, "SELECT", mine.1),
            row(theirs.0, "INSERT", theirs.1),
            link,
        ]);
        left_to_a_person(
            &script,
            &[
                "uses only one, and which one is not always clear",
                "INSERT on ",
            ],
        );
    }
    for (mine, theirs) in [
        ((ANY, "d1.*"), (ANY, "d2.*")),
        ((ANY, "d\\_.*"), (ANY, "d1.*")),
        ((ANY, "d1.*"), ("'bob'@'%'", "d%.*")),
        ((ANY, "d1.*"), (ANY, "d1.t")),
        // A role's grant on the same name adds up with the account's.
        ((ANY, "d1.*"), ("'staff'@'%'", "d1.*")),
    ] {
        let mut link = member(ANY, "'staff'@'%'");
        link.database = None;
        link.key = link.compute_key();
        runs(&script(vec![
            row(mine.0, "SELECT", mine.1),
            row(theirs.0, "INSERT", theirs.1),
            link,
        ]));
    }
}

#[test]
fn leaving_a_role_with_a_closed_column_names_what_that_opens() {
    left_to_a_person(
        &first(vec![
            member("ann", "staff"),
            pay("staff"),
            hole("staff", "SELECT", "hr.pay", &["amount"]),
            member("ann", "db_datareader"),
        ]),
        &[
            "SELECT on hr.pay except (amount) (held by staff)",
            "ann also has db_datareader",
        ],
    );
}

#[test]
fn revoking_a_roles_grant_looks_at_its_members() {
    let rows = || {
        vec![
            pay("staff"),
            hole("staff", "SELECT", "hr.pay", &["amount"]),
            member("team", "staff"),
            member("ann", "team"),
        ]
    };
    left_to_a_person(&first(rows()), &["The review shows no other access there"]);
    let mut open = rows();
    open.push(member("ann", "db_datareader"));
    left_to_a_person(
        &first(open),
        &[
            "SELECT on hr.pay except (amount) (held by staff)",
            "ann also has db_datareader",
            "REVOKE SELECT ON [hr].[pay] FROM [staff]",
        ],
    );
    // A DENY on one of the columns goes with the grant too.
    left_to_a_person(
        &first(vec![
            pay("staff"),
            deny("staff", "SELECT", "hr.pay", &["amount"]),
            member("ann", "staff"),
            member("ann", "db_datareader"),
        ]),
        &[
            "DENY SELECT on hr.pay (amount) (held by staff)",
            "ann also has db_datareader",
        ],
    );
}

#[test]
fn a_windows_groups_people_may_get_in_another_way() {
    let script = |other: GroupStatus, person: &str| {
        let mut r = on_engine(
            MS,
            vec![
                pay("CORP\\Finance"),
                hole("CORP\\Finance", "SELECT", "hr.pay", &["amount"]),
                member("CORP\\Audit", "db_datareader"),
            ],
        );
        r.groups = vec![
            group("CORP\\Finance", &["CORP\\ann"], GroupStatus::Expanded),
            group("CORP\\Audit", &[person], other),
        ];
        revoke(&r, |i| !i.denied && i.resource.is_some())
    };
    left_to_a_person(
        &script(GroupStatus::Expanded, "CORP\\ann"),
        &["the group CORP\\Audit, which may have the same members"],
    );
    left_to_a_person(
        &script(GroupStatus::Partial, "CORP\\bob"),
        &["the group CORP\\Audit"],
    );
    left_to_a_person(
        &script(GroupStatus::Expanded, "CORP\\bob"),
        &["The review shows no other access there"],
    );
}

#[test]
fn cascade_that_takes_a_deny_is_left_to_a_person() {
    let mut given = pay("lee");
    given.can_grant = true;
    given.grantors = vec!["dbo".to_string()];
    let mut denied = deny("ann", "SELECT", "hr.pay", &[]);
    denied.grantors = vec!["lee".to_string()];
    left_to_a_person(
        &first(vec![given, denied, member("ann", "db_datareader")]),
        &[
            "DENY SELECT on hr.pay (held by ann)",
            "ann also has db_datareader",
        ],
    );
}

#[test]
fn a_marked_deny_says_what_it_holds_back() {
    let script = first(vec![
        deny("no_pay", "SELECT", "hr.pay", &[]),
        member("ann", "no_pay"),
        member("ann", "db_datareader"),
    ]);
    left_to_a_person(
        &script,
        &["This row is a DENY", "ann also has db_datareader"],
    );
    assert!(!script.text.contains("REVOKE SELECT"), "{}", script.text);
    left_to_a_person(
        &first(vec![member("ann", "db_denydatareader"), pay("ann")]),
        &["ann also has SELECT on hr.pay"],
    );
}

/// SQL Server closes the column in the right on the table, which nobody asked to change.
#[test]
fn a_column_revoke_that_cuts_into_a_kept_right_is_left_to_a_person() {
    let column = || right("ann", "SELECT", "hr.pay", &["amount"]);
    left_to_a_person(
        &first(vec![column(), pay("ann")]),
        &[
            "ann keeps SELECT on hr.pay",
            "leaves amount out of that right",
        ],
    );
    left_to_a_person(&first(vec![column()]), &["on single columns"]);
}

/// Advice inside another line is a step as well.
#[test]
fn advice_to_leave_a_role_or_group_names_what_that_opens() {
    let mut connect = item("ann", "CONNECT", Elevation::None);
    connect.kind = AssignmentKind::Account;
    connect.principal = "CORP\\ann".to_string();
    connect.login = Some("CORP\\ann".to_string());
    connect.connects_through = vec![ConnectRoute {
        right: "CONNECT".to_string(),
        member_of: Some("no_pay".to_string()),
        server_wide: false,
    }];
    connect.key = connect.compute_key();
    let mut finance = item("CORP\\Finance", "CONNECT", Elevation::None);
    finance.kind = AssignmentKind::Account;
    finance.key = finance.compute_key();
    let mut r = on_engine(
        MS,
        vec![
            connect.clone(),
            member("ann", "no_pay"),
            deny("no_pay", "SELECT", "hr.pay", &[]),
            finance,
            deny("CORP\\Finance", "UPDATE", "hr.pay", &[]),
            pay("ann"),
        ],
    );
    r.groups = vec![group(
        "CORP\\Finance",
        &["CORP\\ann"],
        GroupStatus::Expanded,
    )];
    let text = revoke(&r, |i| i.key == connect.key).text;
    let line = |part: &str| {
        text.lines()
            .find(|l| l.contains(part))
            .unwrap_or_else(|| panic!("no {part}: {text}"))
    };
    let role = line("can still connect through the role no_pay");
    assert!(role.contains("DENY SELECT on hr.pay"), "{role}");
    let group = line("can still connect through the group CORP\\Finance");
    assert!(group.contains("DENY UPDATE on hr.pay"), "{group}");
}

/// The other engines have no DENY, so an ordinary step stays one.
#[test]
fn ordinary_steps_still_run_on_every_engine() {
    for engine in ENGINES {
        let who = if engine == DatabaseType::MySql {
            "'ann'@'%'"
        } else {
            "ann"
        };
        let script = revoke(
            &on_engine(engine, vec![right(who, "SELECT", "hr.pay", &[])]),
            |_| true,
        );
        runs(&script);
        assert!(
            script.text.contains("can check who is in a role"),
            "{}",
            script.text
        );
    }
}

// ---- B: what a comparison makes of them ----

fn compared(before: Vec<AccessItem>, after: Vec<AccessItem>) -> Vec<(ChangeKind, String)> {
    let c = compare_reviews(&on_engine(MS, before), &on_engine(MS, after), &[], TODAY);
    c.changes
        .iter()
        .map(|x| {
            (
                x.kind,
                format!("{} {}", x.principal, x.resource.as_deref().unwrap_or("")),
            )
        })
        .collect()
}

fn amount() -> AccessItem {
    hole("ann", "SELECT", "hr.pay", &["amount"])
}

#[test]
fn a_new_restriction_is_a_reduction() {
    for new in [
        amount(),
        deny("ann", "SELECT", "hr.pay", &[]),
        member("ann", "db_denydatareader"),
    ] {
        let changes = compared(vec![pay("ann")], vec![pay("ann"), new]);
        assert_eq!(changes.len(), 1, "{changes:?}");
        assert_eq!(changes[0].0, ChangeKind::Removed, "{changes:?}");
    }
}

#[test]
fn a_column_that_opens_again_is_an_escalation_whichever_way() {
    let login = |mut i: AccessItem| {
        i.login = Some("ann".to_string());
        i
    };
    let on_server = |mut i: AccessItem| {
        i.database = None;
        i.key = i.compute_key();
        i
    };
    let public = |mut i: AccessItem| {
        i.flags.insert(AccountFlag::Public);
        i
    };
    let mut owner = right("ann", "OWNER", "schema:hr", &[]);
    owner.kind = AssignmentKind::Ownership;
    owner.key = owner.compute_key();
    let ways = [
        ("PUBLIC", public(pay("public"))),
        (
            "the login's right on the server",
            on_server(right("server:ann", "CONTROL SERVER", "server:current", &[])),
        ),
        (
            "the login's right on all data",
            on_server(right(
                "server:ann",
                "SELECT ALL USER SECURABLES",
                "server:current",
                &[],
            )),
        ),
        (
            "sysadmin",
            on_server(member("server:ann", "server:sysadmin")),
        ),
        ("ownership", owner),
        ("a role", member("ann", "db_datareader")),
    ];
    for (what, way) in ways {
        // One unrelated row keeps the login known.
        let user = login(right("ann", "INSERT", "hr.other", &[]));
        let hole = login(amount());
        let changes = compared(
            vec![login(pay("ann")), hole, way.clone(), user.clone()],
            vec![way, user],
        );
        let kind = changes
            .iter()
            .find(|(_, what)| what.contains("except"))
            .map(|(kind, _)| *kind);
        assert_eq!(kind, Some(ChangeKind::Escalated), "{what}: {changes:?}");
    }
    let gone = compared(vec![pay("ann"), amount()], vec![pay("bob")]);
    // Nothing in the review opens it, which is no proof.
    assert!(
        gone.contains(&(
            ChangeKind::Escalated,
            "ann hr.pay except (amount)".to_string()
        )),
        "{gone:?}"
    );
}

#[test]
fn a_roles_closed_column_opens_for_its_members() {
    let changes = compared(
        vec![
            pay("staff"),
            hole("staff", "SELECT", "hr.pay", &["amount"]),
            member("ann", "staff"),
            member("ann", "db_datareader"),
        ],
        vec![member("ann", "staff"), member("ann", "db_datareader")],
    );
    assert_eq!(
        changes[0],
        (
            ChangeKind::Escalated,
            "staff hr.pay except (amount)".to_string()
        ),
        "{changes:?}"
    );
}

#[test]
fn a_windows_groups_closed_column_may_open_through_another_group() {
    let review = |holed: bool, other: GroupStatus| {
        let mut items = vec![member("CORP\\Audit", "db_datareader")];
        if holed {
            items.push(pay("CORP\\Finance"));
            items.push(hole("CORP\\Finance", "SELECT", "hr.pay", &["amount"]));
        }
        let mut r = on_engine(MS, items);
        r.groups = vec![
            group("CORP\\Finance", &["CORP\\ann"], GroupStatus::Expanded),
            group("CORP\\Audit", &["CORP\\bob"], other),
        ];
        r
    };
    for (status, expected) in [
        (GroupStatus::Unverified, ChangeKind::Escalated),
        (GroupStatus::Expanded, ChangeKind::Escalated),
    ] {
        let c = compare_reviews(&review(true, status), &review(false, status), &[], TODAY);
        let change = c
            .changes
            .iter()
            .find(|x| x.resource.as_deref() == Some("hr.pay except (amount)"))
            .expect("listed");
        assert_eq!(change.kind, expected, "{status:?}");
    }
}

#[test]
fn leaving_what_held_someone_back_is_an_escalation() {
    let no_pay = || deny("no_pay", "SELECT", "hr.pay", &[]);
    let reader = || member("ann", "db_datareader");
    let left = compared(
        vec![member("ann", "no_pay"), no_pay(), reader()],
        vec![no_pay(), reader()],
    );
    assert_eq!(left, [(ChangeKind::Escalated, "ann ".to_string())]);
    let left = compared(
        vec![member("ann", "db_denydatareader"), pay("ann")],
        vec![pay("ann")],
    );
    assert_eq!(left, [(ChangeKind::Escalated, "ann ".to_string())]);
    // Nothing visible opens. The review may not show everything, and exit code 0 would hide it.
    let left = compared(vec![member("ann", "no_pay"), no_pay()], vec![no_pay()]);
    assert_eq!(left, [(ChangeKind::Escalated, "ann ".to_string())]);
    for rows in [
        // Any kind of right may be behind it.
        vec![
            right("no_pay", "CONTROL", "hr.pay", &[]),
            right("ann", "OWNER", "schema:hr", &[]),
        ],
        vec![
            right("no_pay", "SELECT", "schema:hr", &[]),
            right("ann", "CONTROL", "schema:hr", &[]),
        ],
    ] {
        let mut rows = rows;
        rows[0].denied = true;
        rows[0].key = rows[0].compute_key();
        let mut before = rows.clone();
        before.push(member("ann", "no_pay"));
        let left = compared(before, rows);
        assert_eq!(left, [(ChangeKind::Escalated, "ann ".to_string())]);
    }
    // An ordinary role only takes access away when it goes.
    let left = compared(
        vec![member("ann", "staff"), pay("staff")],
        vec![pay("staff")],
    );
    assert_eq!(left, [(ChangeKind::Removed, "ann ".to_string())]);

    // The earlier review could not read the rights, so the role may have held a DENY.
    let mut was = on_engine(MS, vec![member("ann", "staff"), pay("staff")]);
    let is = on_engine(MS, vec![pay("staff")]);
    was.scopes = vec![
        scope(Some("Sales"), ScopeState::Partial),
        scope(None, ScopeState::Complete),
    ];
    let c = compare_reviews(&was, &is, &[], TODAY);
    assert_eq!(kinds(&c), [(ChangeKind::UnconfirmedRemoval, "ann")]);
    // A DENY that both could not see is worth a note even when nothing differs.
    was.items = is.items.clone();
    let c = compare_reviews(&was, &is, &[], TODAY);
    assert!(c.changes.is_empty() && c.has_unconfirmed(&is), "{c:#?}");

    let with = |people: &[&str]| {
        let mut r = on_engine(MS, vec![deny("CORP\\Finance", "SELECT", "hr.pay", &[])]);
        r.groups = vec![group("CORP\\Finance", people, GroupStatus::Expanded)];
        r
    };
    let c = compare_reviews(&with(&["CORP\\ann"]), &with(&[]), &[], TODAY);
    assert_eq!(kinds(&c), [(ChangeKind::Escalated, "CORP\\ann")]);
}

/// The same assignment can come to mean more.
#[test]
fn a_change_inside_a_row_is_not_unchanged() {
    let role = |automatic, by_switching| {
        let mut m = member("ann", "staff");
        m.activation = Some(Activation {
            automatic,
            by_switching,
        });
        m
    };
    let changed = |engine, a: AccessItem, b: AccessItem| {
        let c = compare_reviews(
            &on_engine(engine, vec![a]),
            &on_engine(engine, vec![b]),
            &[],
            TODAY,
        );
        assert_eq!(c.changes.len() + c.unchanged, 1, "{c:#?}");
        c.changes.first().map(|x| (x.kind, x.detail.clone()))
    };
    let pg = DatabaseType::Postgres;
    let escalated = |why| Some((ChangeKind::Escalated, vec![why]));
    assert_eq!(
        changed(pg, role(false, true), role(true, true)),
        escalated(Notice::RoleNowApplies)
    );
    assert_eq!(
        changed(pg, role(false, false), role(false, true)),
        escalated(Notice::RoleCanBeSwitchedOn)
    );
    assert_eq!(changed(pg, role(true, true), role(false, false)), None);

    let account = |change: &dyn Fn(&mut AccessItem)| {
        let mut i = item("ann", "CONNECT", Elevation::None);
        i.kind = AssignmentKind::Account;
        i.login = Some("ann".to_string());
        i.facts.created = Some("2025-01-01".to_string());
        i.facts.last_login = Some("2026-01-01".to_string());
        change(&mut i);
        i.key = i.compute_key();
        i
    };
    let same = || account(&|_| {});
    for (change, gives) in [
        (
            &(|i: &mut AccessItem| i.login = Some("bob".to_string())) as &dyn Fn(&mut AccessItem),
            true,
        ),
        (&|i| i.facts.created = Some("2026-05-05".to_string()), true),
        (&|i| i.principal_kind = PrincipalKind::Group, true),
        (&|i| i.flags = [AccountFlag::Public].into(), true),
        (
            &|i| i.facts.last_login = Some("2026-12-01".to_string()),
            false,
        ),
        (&|i| i.flags = [AccountFlag::Disabled].into(), false),
        (&|i| i.flags = [AccountFlag::Stale].into(), false),
    ] {
        let now = account(change);
        let found = changed(MS, same(), now.clone()).map(|(kind, _)| kind);
        assert_eq!(found, gives.then_some(ChangeKind::Escalated), "{now:#?}");
    }

    // A second grant does not have the column taken out of it.
    let from = |by: &[&str]| {
        let mut i = pay("ann");
        i.grantors = by.iter().map(|b| (*b).to_string()).collect();
        vec![i, amount()]
    };
    let c = compare_reviews(
        &on_engine(MS, from(&["dbo"])),
        &on_engine(MS, from(&["dbo", "lee"])),
        &[],
        TODAY,
    );
    assert_eq!(kinds(&c), [(ChangeKind::Escalated, "ann")]);
}

#[test]
fn mysql_changes_that_let_another_match_apply_are_escalations() {
    let nowhere = |mut i: AccessItem| {
        i.database = None;
        i.key = i.compute_key();
        i
    };
    let account = |who: &str| {
        let mut i = item(who, "CONNECT", Elevation::None);
        i.kind = AssignmentKind::Account;
        nowhere(i)
    };
    let compared = |before: Vec<AccessItem>, after: Vec<AccessItem>| {
        let my = DatabaseType::MySql;
        let c = compare_reviews(&on_engine(my, before), &on_engine(my, after), &[], TODAY);
        c.changes.iter().map(|x| x.kind).collect::<Vec<_>>()
    };
    const ANN: &str = "'ann'@'%'";
    let narrow = || nowhere(right(ANN, "SELECT", "d_.*", &[]));
    let wide = || nowhere(right(ANN, "INSERT", "d%.*", &[]));
    assert_eq!(
        compared(vec![narrow(), wide()], vec![wide()]),
        [ChangeKind::Escalated]
    );
    assert_eq!(compared(vec![narrow()], vec![]), [ChangeKind::Removed]);
    let local = || account("'ann'@'localhost'");
    assert_eq!(
        compared(vec![local(), account(ANN)], vec![account(ANN)]),
        [ChangeKind::Escalated]
    );
    assert_eq!(
        compared(
            vec![local(), account("'bob'@'%'")],
            vec![account("'bob'@'%'")]
        ),
        [ChangeKind::Removed]
    );
    // The row for all global rights does not speak for a right it does not include.
    let all = || nowhere(right(ANN, "ALL PRIVILEGES", "*.*", &[]));
    let backup = || nowhere(right(ANN, "BACKUP_ADMIN", "*.*", &[]));
    assert_eq!(
        compared(vec![all()], vec![backup()]),
        [ChangeKind::Added, ChangeKind::Removed]
    );
}

// ---- C: reviews in the format before this one ----

fn older(r: &AccessReview) -> AccessReview {
    let mut value: serde_json::Value = serde_json::from_str(&r.to_json()).expect("json");
    value["format_version"] = serde_json::json!(2);
    value["content_sha256"] = serde_json::json!(model::content_hash_of(&value));
    let (old, integrity) = AccessReview::from_json(&value.to_string()).expect("still opens");
    assert!(integrity.is_intact());
    old
}

#[test]
fn an_older_review_opens_and_says_what_it_cannot_know() {
    let whole = || on_engine(MS, vec![pay("ann")]);
    let holed = || on_engine(MS, vec![pay("ann"), amount()]);
    let says = |c: &Comparison| {
        c.notes
            .iter()
            .any(|n| n.to_string().contains("is in an older format"))
    };
    let c = compare_reviews(&older(&whole()), &holed(), &[], TODAY);
    assert!(
        c.changes.is_empty(),
        "it may have been so all along: {c:#?}"
    );
    assert!(says(&c), "{:?}", c.notes);
    let c = compare_reviews(&holed(), &older(&whole()), &[], TODAY);
    assert_eq!(kinds(&c), [(ChangeKind::UnconfirmedRemoval, "ann")]);
    let c = compare_reviews(&whole(), &holed(), &[], TODAY);
    assert!(!says(&c), "{:?}", c.notes);
}

#[test]
fn an_older_review_makes_no_certain_claims_and_runs_nothing() {
    for engine in ENGINES {
        let who = if engine == DatabaseType::MySql {
            "'ann'@'%'"
        } else {
            "ann"
        };
        let mut items = vec![pay(who), pay("staff"), member(who, "staff")];
        if engine != MS {
            let everywhere = |i: &AccessItem| {
                engine != DatabaseType::Postgres || i.kind == AssignmentKind::RoleMembership
            };
            for i in items.iter_mut().filter(|i| everywhere(i)) {
                i.database = None;
                i.key = i.compute_key();
            }
        }
        let key = items[0].key.clone();
        let old = older(&on_engine(engine, items));
        let script = revoke(&old, |i| i.key == key);
        left_to_a_person(&script, &["older format", "REVOKE SELECT"]);
        if engine != MS {
            assert!(!script.text.contains(STAYS), "{engine:?}: {}", script.text);
            assert!(script.text.contains("MAY STILL HAVE"), "{}", script.text);
        }
    }
}

// ---- D: rights that are not included ----

#[test]
fn any_table_and_all_privileges_do_not_cover_everything() {
    let nowhere = |mut i: AccessItem| {
        i.database = None;
        i.key = i.compute_key();
        i
    };
    let script = |engine, held: AccessItem, wider: AccessItem| {
        let held = nowhere(held);
        let key = held.key.clone();
        let r = on_engine(engine, vec![held, nowhere(wider)]);
        revoke(&r, |i| i.key == key).text
    };
    let oracle = |what, any| {
        script(
            DatabaseType::Oracle,
            right("ANN", what, "HR.NUMBERS", &[]),
            right("ANN", any, "SYSTEM", &[]),
        )
    };
    for (what, any) in [("SELECT", "SELECT ANY TABLE"), ("ALTER", "ALTER ANY TABLE")] {
        let text = oracle(what, any);
        assert!(!text.contains(STAYS), "it may be a sequence: {text}");
        assert!(text.contains("MAY STILL HAVE ACCESS"), "{text}");
    }
    assert!(oracle("INSERT", "INSERT ANY TABLE").contains(STAYS));

    let mysql = |what, passes_on| {
        let mut all = right("'staff'@'%'", "ALL PRIVILEGES", "*.*", &[]);
        all.can_grant = passes_on;
        let who = "'ann'@'%'";
        let held = nowhere(right(who, what, "*.*", &[]));
        let key = held.key.clone();
        let r = on_engine(
            DatabaseType::MySql,
            vec![held, nowhere(all), nowhere(member(who, "'staff'@'%'"))],
        );
        revoke(&r, |i| i.key == key).text
    };
    let text = mysql("GRANT OPTION", false);
    assert!(
        !text.contains("STILL HAVE ACCESS: ") && !text.contains(STAYS),
        "{text}"
    );
    assert!(mysql("GRANT OPTION", true).contains(STAYS));
    let text = mysql("BACKUP_ADMIN", false);
    assert!(!text.contains(STAYS), "{text}");
    assert!(text.contains("MAY STILL HAVE ACCESS: "), "{text}");
    assert!(mysql("SELECT", false).contains(STAYS));
}
