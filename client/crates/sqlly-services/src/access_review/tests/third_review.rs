use super::findings::{position, revoke};
use super::*;

/// A direct right. Ids follow what the collectors store.
pub(super) fn right(who: &str, right: &str, on: &str, columns: &[&str]) -> AccessItem {
    let mut i = item(who, right, Elevation::None);
    i.kind = AssignmentKind::Permission;
    i.resource = Some(on.to_string());
    i.resource_id = Some(on.to_string());
    i.columns = columns.iter().map(|c| (*c).to_string()).collect();
    i.key = i.compute_key();
    i
}

pub(super) fn on_engine(engine: DatabaseType, items: Vec<AccessItem>) -> AccessReview {
    let mut r = review(items);
    r.servers[0].engine = engine;
    r.seal();
    r
}

pub(super) fn mark(r: &mut AccessReview, decision: Decision, which: impl Fn(&AccessItem) -> bool) {
    let keys: Vec<String> = r
        .items
        .iter()
        .filter(|i| which(i))
        .map(|i| i.key.clone())
        .collect();
    record_decision(r, &keys, decision, "Kim", "", AT).expect("something matches");
}

fn is_wide(i: &AccessItem) -> bool {
    i.columns.is_empty()
}

pub(super) const ENGINES: [DatabaseType; 4] = [
    DatabaseType::SqlServer,
    DatabaseType::Postgres,
    DatabaseType::MySql,
    DatabaseType::Oracle,
];

/// The account as each engine spells it, with a right every engine has for single columns.
fn wide_and_column(engine: DatabaseType) -> AccessReview {
    let who = if engine == DatabaseType::MySql {
        "'ann'@'%'"
    } else {
        "ann"
    };
    let place = "sales.pay";
    on_engine(
        engine,
        vec![
            right(who, "UPDATE", place, &[]),
            right(who, "UPDATE", place, &["amount"]),
        ],
    )
}

// ---- 1: a REVOKE on the table takes the account's own column rights ----

#[test]
fn a_table_revoke_never_takes_unmarked_column_rights_silently() {
    for engine in ENGINES {
        for (decision, said) in [
            (Some(Decision::Keep), "(marked KEEP by Kim)"),
            (Some(Decision::FollowUp), "by Kim)"),
            (None, "(not decided)"),
        ] {
            let mut r = wide_and_column(engine);
            if let Some(decision) = decision {
                mark(&mut r, decision, |i| !is_wide(i));
            }
            let script = revoke(&r, is_wide);
            let text = &script.text;
            assert_eq!((script.statements, script.by_hand), (0, 1), "{text}");
            let line = text
                .lines()
                .find(|l| l.starts_with("-- BY HAND:") && l.contains("single columns"))
                .unwrap_or_else(|| panic!("{engine:?}: {text}"));
            assert!(line.contains("UPDATE on sales.pay (amount)"), "{line}");
            assert!(line.contains(said), "{line}");
            assert!(line.contains("REVOKE UPDATE"), "{line}");
        }
    }
}

/// MySQL answers error 1147 when the column right went first, together with the table's.
#[test]
fn column_rights_are_revoked_before_the_table() {
    for engine in [
        DatabaseType::SqlServer,
        DatabaseType::Postgres,
        DatabaseType::MySql,
    ] {
        let script = revoke(&wide_and_column(engine), |_| true);
        let text = &script.text;
        assert_eq!((script.statements, script.by_hand), (1, 1), "{text}");
        let statements: Vec<&str> = text
            .lines()
            .filter(|l| l.contains("REVOKE UPDATE"))
            .collect();
        assert!(statements[0].contains("amount"), "{text}");
        assert!(!statements[1].contains("amount"), "{text}");
    }
}

/// SQL Server drops a column DENY with the grant on the table, whoever decided what.
#[test]
fn a_table_revoke_that_drops_a_deny_says_so() {
    let mut deny = right("ann", "SELECT", "sales.pay", &["salary"]);
    deny.denied = true;
    deny.key = deny.compute_key();
    let items = vec![right("ann", "SELECT", "sales.pay", &[]), deny];
    let r = on_engine(DatabaseType::SqlServer, items);
    let script = revoke(&r, |i| !i.denied);
    let text = &script.text;
    assert_eq!((script.statements, script.by_hand), (0, 1), "{text}");
    assert!(text.contains("DENY SELECT on sales.pay (salary)"), "{text}");
    assert!(text.contains("Put a lost DENY back at once"), "{text}");
}

/// Seen live: only the rows of the grantor who takes the right back go with it.
#[test]
fn column_rights_from_someone_else_do_not_stop_a_revoke() {
    for engine in [DatabaseType::SqlServer, DatabaseType::Postgres] {
        let mut wide = right("ann", "SELECT", "sales.pay", &[]);
        wide.grantors = vec!["owner".to_string()];
        wide.resource_owner = Some("owner".to_string());
        let mut column = right("ann", "SELECT", "sales.pay", &["amount"]);
        column.grantors = vec!["lee".to_string()];
        let r = on_engine(engine, vec![wide, column]);
        let script = revoke(&r, is_wide);
        assert_eq!(
            (script.statements, script.by_hand),
            (1, 0),
            "{}",
            script.text
        );
    }
}

// ---- 2: access that survives ----

pub(super) const STAYS: &str = "-- STILL HAS ACCESS: ";

#[test]
fn a_revoke_says_when_a_role_or_group_still_gives_the_right() {
    let mut r = on_engine(
        DatabaseType::SqlServer,
        vec![
            right("ann", "SELECT", "sales.pay", &[]),
            item("ann", "readers", Elevation::None),
            item("readers", "db_datareader", Elevation::None),
            right("CORP\\bob", "SELECT", "sales.pay", &[]),
            right("CORP\\Finance", "SELECT", "schema:sales", &[]),
            right("cat", "SELECT", "sales.pay", &[]),
            item("cat", "db_datawriter", Elevation::None),
        ],
    );
    r.groups = vec![GroupExpansion {
        server: ADDRESS.to_string(),
        group: "CORP\\Finance".to_string(),
        status: GroupStatus::Expanded,
        source: GroupSource::Server,
        notes: Vec::new(),
        members: vec![GroupMember {
            name: "CORP\\bob".to_string(),
            kind: MemberKind::Person,
            path: vec!["CORP\\Finance".to_string()],
        }],
    }];
    let script = |who: &str, r: &AccessReview| {
        revoke(r, |i| {
            i.principal == who && i.kind == AssignmentKind::Permission
        })
        .text
    };
    let ann = script("ann", &r);
    assert!(
        ann.contains(&format!("{STAYS}ann gets this through the role readers")),
        "{ann}"
    );
    assert!(ann.contains("db_datareader"), "{ann}");
    let bob = script("CORP\\bob", &r);
    assert!(bob.contains("through the group CORP\\Finance"), "{bob}");
    let cat = script("cat", &r);
    assert!(!cat.contains(STAYS), "db_datawriter does not read: {cat}");

    // Marked as well, the membership no longer counts.
    mark(&mut r, Decision::Revoke, |i| {
        i.principal == "ann" && i.kind == AssignmentKind::RoleMembership
    });
    let ann = script("ann", &r);
    assert!(!ann.contains(STAYS), "{ann}");
}

/// On SQL Server revoking one column blocks it even while the table is granted. Not so elsewhere.
#[test]
fn a_column_revoke_under_a_table_grant_says_whether_it_does_anything() {
    for engine in ENGINES {
        let text = revoke(&wide_and_column(engine), |i| !is_wide(i)).text;
        let nothing = text.contains(STAYS) && text.contains("also has UPDATE on sales.pay");
        assert_eq!(
            nothing,
            engine != DatabaseType::SqlServer,
            "{engine:?} {text}"
        );
    }
}

#[test]
fn losing_connect_does_not_shut_out_a_member_of_a_listed_group() {
    let account = |name: &str| {
        let mut i = item(name, "CONNECT", Elevation::None);
        i.kind = AssignmentKind::Account;
        i.key = i.compute_key();
        i
    };
    let mut r = review(vec![account("CORP\\bob"), account("CORP\\Finance")]);
    r.groups = vec![GroupExpansion {
        server: ADDRESS.to_string(),
        group: "CORP\\Finance".to_string(),
        status: GroupStatus::Expanded,
        source: GroupSource::Server,
        notes: Vec::new(),
        members: vec![GroupMember {
            name: "corp\\bob".to_string(),
            kind: MemberKind::Person,
            path: vec!["CORP\\Finance".to_string()],
        }],
    }];
    const SAID: &str = "CORP\\bob can still connect through the group CORP\\Finance";
    let text = revoke(&r, |i| i.principal == "CORP\\bob").text;
    assert!(text.contains(SAID), "{text}");
    let both = revoke(&r, |_| true).text;
    assert!(!both.contains(SAID), "{both}");
}

#[test]
fn every_script_says_what_a_revoke_leaves_alone() {
    let r = review(vec![item("ann", "db_datareader", Elevation::None)]);
    let text = revoke(&r, |_| true).text;
    let line = position(&text, "Access through a role, a group, PUBLIC or a wider");
    assert!(line < position(&text, "-- ====="), "{text}");
}

// ---- 3: an accepted limit settles the comparison ----

#[test]
fn accepting_unlisted_rights_settles_the_removals_they_hide() {
    let hidden = right("ann", "EXECUTE", "other:object or column:xp_cmdshell", &[]);
    let before = review(vec![hidden]);
    let mut after = review(vec![]);
    after.warnings.push(ReviewWarning {
        level: WarningLevel::MayHide,
        server: Some(ADDRESS.to_string()),
        database: Some("Sales".to_string()),
        message: Notice::OtherRightsUnread {
            error: Box::new(Notice::ServerText {
                text: "no permission".to_string(),
            }),
        },
    });
    after.seal();
    let c = compare_reviews(&before, &after, &[], TODAY);
    assert_eq!(c.count(ChangeKind::UnconfirmedRemoval), 1);
    assert!(c.has_unconfirmed(&after));
    accept_gaps(&mut after, &[GapKind::UnlistedRights], &[], "Lee", "", AT).unwrap();
    assert!(!after.is_incomplete());
    assert!(!c.has_unconfirmed(&after), "{:#?}", c.changes);
}

// ---- 4: a group is accepted by its exact name ----

fn unread(names: &[&str]) -> AccessReview {
    let mut r = review(vec![]);
    r.groups = names
        .iter()
        .map(|name| GroupExpansion {
            server: ADDRESS.to_string(),
            group: (*name).to_string(),
            status: GroupStatus::NotExpanded,
            source: GroupSource::Unread,
            notes: Vec::new(),
            members: Vec::new(),
        })
        .collect();
    r
}

/// The option a scheduled run was given for `Finance` must not accept `finance` once the first is
/// readable, or gone.
#[test]
fn a_group_is_accepted_only_by_its_exact_name() {
    let accept = |r: &mut AccessReview, group: &str| {
        let name = [format!("{ADDRESS} / {group}")];
        accept_gaps(r, &[], &name, "Lee", "", AT)
    };
    let mut gone = unread(&["finance"]);
    assert_eq!(accept(&mut gone, "Finance"), Err(AcceptError::NothingOpen));
    let mut readable = unread(&["Finance", "finance"]);
    readable.groups[0].status = GroupStatus::Expanded;
    assert_eq!(
        accept(&mut readable, "Finance"),
        Err(AcceptError::NothingOpen)
    );
    assert!(readable.is_incomplete());

    let mut two = unread(&["CORP\\Ops", "CORP\\OPS", "Sales / East", "Sales/East"]);
    accept(&mut two, "CORP\\Ops").unwrap();
    accept(&mut two, "Sales / East").unwrap();
    let open: Vec<String> = two.open_gaps().iter().map(|g| g.place()).collect();
    let still = ["CORP\\OPS", "Sales/East"].map(|g| format!("{ADDRESS} / {g}"));
    assert_eq!(open, still);
}

// ---- 5 and 6: the administrator warning ----

#[test]
fn indirect_rights_are_named_as_this_version_calls_them() {
    let text = |engine, version: Option<&str>| {
        let mut r = on_engine(engine, vec![item("ann", "readers", Elevation::None)]);
        r.servers[0].version = version.map(str::to_string);
        let text = revoke(&r, |_| true).text;
        let line = text.lines().find(|l| l.starts_with("-- NOT CHECKED:"));
        line.expect("always there").to_string()
    };
    use DatabaseType::{MariaDb, MySql, Postgres};
    for (engine, version, has, has_not) in [
        (MySql, Some("8.4.11"), "SET_ANY_DEFINER", "SET_USER_ID"),
        (MySql, Some("8.0.40"), "SET_USER_ID", "SET_ANY_DEFINER"),
        (MySql, Some("5.7.44"), "CREATE USER", "SET_"),
        (MySql, None, "SET_USER_ID before MySQL 8.2", "SET USER"),
        (MariaDb, Some("11.4.2-MariaDB"), "SET USER", "SET_"),
        (MySql, Some("10.11.6-MariaDB-log"), "SET USER", "SET_"),
        (
            Postgres,
            Some("18.6 (Debian)"),
            "pg_execute_server_program",
            "?",
        ),
        (Postgres, None, "pg_execute_server_program", "?"),
        (Postgres, Some("10.23"), "indirectly.", "pg_"),
    ] {
        let line = text(engine, version);
        assert!(line.contains(has), "{engine:?} {version:?}: {line}");
        assert!(!line.contains(has_not), "{engine:?} {version:?}: {line}");
    }
}

#[test]
fn neon_and_azure_administrators_are_recognised() {
    const SAID: &str = "administrator accounts:";
    let mut member = item("ann", "neon_superuser", Elevation::Critical);
    member.database = None;
    let neon = on_engine(DatabaseType::Postgres, vec![member]);
    let text = revoke(&neon, |_| true).text;
    assert!(text.contains(SAID), "{text}");

    let items = vec![
        item("ann", "db_owner", Elevation::Elevated),
        item("bob", "app_admins", Elevation::None),
        item("app_admins", "db_owner", Elevation::Elevated),
        item("cat", "db_datareader", Elevation::None),
    ];
    let azure = on_engine(DatabaseType::AzureSqlDatabase, items.clone());
    for (who, warned) in [("ann", true), ("bob", true), ("cat", false)] {
        let text = revoke(&azure, |i| i.principal == who).text;
        assert_eq!(text.contains(SAID), warned, "{text}");
    }
    // Elsewhere db_owner rules one database of many, not the server.
    let text = revoke(&review(items), |i| i.principal == "ann").text;
    assert!(!text.contains(SAID), "{text}");
}

// ---- 7: an incomplete review ----

#[test]
fn a_script_from_an_incomplete_review_says_so_at_the_top() {
    let mut r = unread(&["CORP\\Ops"]);
    r.items = vec![item("ann", "db_datareader", Elevation::None)];
    r.seal();
    let text = revoke(&r, |_| true).text;
    assert!(
        position(&text, "-- INCOMPLETE REVIEW:") < position(&text, "-- ====="),
        "{text}"
    );
    r.groups.clear();
    r.seal();
    let text = revoke(&r, |_| true).text;
    assert!(!text.contains("INCOMPLETE REVIEW"), "{text}");
}
