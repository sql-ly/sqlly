use super::findings::{position, revoke};
use super::third_review::{ENGINES, STAYS, mark, on_engine, right};
use super::*;

const MAY: &str = "-- MAY STILL HAVE ACCESS: ";

fn at(mut i: AccessItem, database: Option<&str>) -> AccessItem {
    i.database = database.map(str::to_string);
    i.key = i.compute_key();
    i
}

fn attribute(who: &str, what: &str) -> AccessItem {
    let mut i = item(who, what, Elevation::Critical);
    i.kind = AssignmentKind::Attribute;
    at(i, None)
}

fn owner(who: &str, on: &str) -> AccessItem {
    let mut i = right(who, "OWNER", on, &[]);
    i.kind = AssignmentKind::Ownership;
    at(i, Some("Sales"))
}

fn account(id: &str, database: Option<&str>) -> AccessItem {
    let mut i = item(id, "CONNECT", Elevation::None);
    i.kind = AssignmentKind::Account;
    i.principal = id.trim_start_matches("server:").to_string();
    at(i, database)
}

fn from(mut i: AccessItem, grantors: &[&str], can_grant: bool) -> AccessItem {
    i.grantors = grantors.iter().map(|g| (*g).to_string()).collect();
    i.can_grant = can_grant;
    i
}

/// A membership as the engine's options leave it. Set through the file format.
fn member(who: &str, role: &str, automatic: bool, by_switching: bool) -> AccessItem {
    let i = at(item(who, role, Elevation::None), None);
    let mut value = serde_json::to_value(i).expect("json");
    value["activation"] = serde_json::json!({"automatic": automatic, "by_switching": by_switching});
    serde_json::from_value(value).expect("item")
}

fn finance(member: &str) -> GroupExpansion {
    GroupExpansion {
        server: ADDRESS.to_string(),
        group: "CORP\\Finance".to_string(),
        status: GroupStatus::Expanded,
        source: GroupSource::Server,
        notes: Vec::new(),
        members: vec![GroupMember {
            name: member.to_string(),
            kind: MemberKind::Person,
            path: vec!["CORP\\Finance".to_string()],
        }],
    }
}

/// The script for the first item, the one being revoked.
fn first(engine: DatabaseType, items: Vec<AccessItem>) -> String {
    let key = items[0].key.clone();
    revoke(&on_engine(engine, items), |i| i.key == key).text
}

fn is_certain(text: &str) -> bool {
    text.contains(STAYS)
}

fn is_possible(text: &str) -> bool {
    text.contains(MAY) && !text.contains(STAYS)
}

fn is_silent(text: &str) -> bool {
    !text.contains(STAYS) && !text.contains(MAY)
}

// ---- 1: roles and attributes outside the database the right is in ----

/// SQL Server keeps memberships in the database, the others keep them for the whole server.
#[test]
fn a_right_that_stays_through_a_role_is_named_on_every_engine() {
    for engine in ENGINES {
        let everywhere = engine != DatabaseType::SqlServer;
        let own_database = !matches!(engine, DatabaseType::MySql | DatabaseType::Oracle);
        let place = own_database.then_some("Sales");
        let text = first(
            engine,
            vec![
                at(right("ann", "SELECT", "sales.pay", &[]), place),
                at(right("inner", "SELECT", "sales.pay", &[]), place),
                at(
                    item("ann", "outer", Elevation::None),
                    if everywhere { None } else { place },
                ),
                at(
                    item("outer", "inner", Elevation::None),
                    if everywhere { None } else { place },
                ),
            ],
        );
        assert!(
            text.contains(&format!(
                "{STAYS}ann gets this through the role outer and the role inner, which has SELECT on sales.pay."
            )),
            "{engine:?}: {text}"
        );
    }
}

#[test]
fn a_postgres_superuser_keeps_everything() {
    let sold = right("ann", "SELECT", "sales.pay", &[]);
    let text = first(
        DatabaseType::Postgres,
        vec![sold.clone(), attribute("ann", "SUPERUSER")],
    );
    assert!(
        text.contains(&format!("{STAYS}ann also has SUPERUSER")),
        "{text}"
    );
    let text = first(
        DatabaseType::Postgres,
        vec![sold, attribute("bob", "SUPERUSER")],
    );
    assert!(is_silent(&text), "{text}");
}

#[test]
fn a_role_right_in_another_postgres_database_does_not_count() {
    let text = first(
        DatabaseType::Postgres,
        vec![
            right("ann", "SELECT", "sales.pay", &[]),
            at(right("staff", "SELECT", "sales.pay", &[]), Some("Other")),
            member("ann", "staff", true, true),
        ],
    );
    assert!(is_silent(&text), "{text}");
}

#[tokio::test]
async fn a_collected_postgres_review_leads_through_its_roles() {
    let mut server = postgres();
    for (_, fragment, answer) in &mut server.answers {
        if fragment.starts_with("SELECT 'schema:'") {
            let row = |who: &str| vec![s("sales.orders"), s(who), s("SELECT"), n(0), s("ann")];
            *answer = Ok(vec![row("staff"), row("bob"), row("temp")]);
        }
        if fragment.contains("pg_auth_members") {
            *answer = Ok(vec![
                vec![s("staff"), s("bob"), n(0), n(0), n(0)],
                vec![s("staff"), s("temp"), n(0), n(1), n(1)],
            ]);
        }
    }
    let r = run_on(&server, DatabaseType::Postgres).await;
    let sold = |who: &str| revoke(&r, |i| i.principal == who && i.entitlement == "SELECT").text;
    assert!(
        sold("temp").contains(&format!("{STAYS}temp gets this through the role staff")),
        "{}",
        sold("temp")
    );
    // bob is a superuser, and his membership neither inherits nor allows SET ROLE.
    let bob = sold("bob");
    assert!(
        bob.contains(&format!("{STAYS}bob also has SUPERUSER")),
        "{bob}"
    );
    assert!(!bob.contains("the role staff"), "{bob}");
}

// ---- 2: Oracle takes column rights that were passed on ----

fn oracle_columns(rows: Vec<Vec<CellValue>>, tables: Vec<Vec<CellValue>>) -> FakeServer {
    let mut server = oracle();
    for (_, fragment, answer) in &mut server.answers {
        if fragment.contains("DBA_COL_PRIVS") {
            *answer = Ok(rows.clone());
        } else if fragment.contains("DBA_TAB_PRIVS") {
            *answer = Ok(tables.clone());
        }
    }
    server
}

fn table_right(who: &str, passes_on: &str) -> Vec<CellValue> {
    vec![
        s(who),
        s("HR"),
        s("PAY"),
        s("UPDATE"),
        s(passes_on),
        s("HR"),
    ]
}

fn column_right(who: &str, by: CellValue) -> Vec<CellValue> {
    vec![
        s(who),
        s("HR"),
        s("PAY"),
        s("RATE"),
        s("UPDATE"),
        s("NO"),
        by,
    ]
}

#[tokio::test]
async fn an_oracle_column_right_that_was_passed_on_is_never_taken_silently() {
    let server = oracle_columns(
        vec![column_right("CLEO", s("BOB"))],
        vec![table_right("BOB", "YES")],
    );
    let r = run_on(&server, DatabaseType::Oracle).await;
    assert_eq!(find(&r, "CLEO", "UPDATE").grantors, ["BOB"]);
    let bob = |i: &AccessItem| i.principal == "BOB" && i.entitlement == "UPDATE";
    let script = revoke(&r, bob);
    let text = &script.text;
    assert_eq!((script.statements, script.by_hand), (0, 1), "{text}");
    assert!(text.contains("BOB passed this right on"), "{text}");
    assert!(text.contains("CLEO (not decided)"), "{text}");

    // Marked as well, it is still for a person.
    let both = revoke(&r, |i| i.entitlement == "UPDATE" && i.principal != "STAFF");
    let text = &both.text;
    assert_eq!((both.statements, both.by_hand), (0, 2), "{text}");
    assert!(text.contains("The account passed this on"), "{text}");
    // Alone, it takes BOB to do it.
    let alone = revoke(&r, |i| i.principal == "CLEO" && i.entitlement == "UPDATE").text;
    assert!(
        alone.contains("signed in as BOB, then grant it again"),
        "{alone}"
    );
}

#[tokio::test]
async fn an_oracle_right_from_an_unknown_grantor_is_left_to_a_person() {
    let server = oracle_columns(
        vec![column_right("CLEO", NULL)],
        vec![table_right("BOB", "YES"), table_right("DEE", "NO")],
    );
    let r = run_on(&server, DatabaseType::Oracle).await;
    let of =
        |who: &'static str| move |i: &AccessItem| i.principal == who && i.entitlement == "UPDATE";
    let script = revoke(&r, of("BOB"));
    let text = &script.text;
    assert_eq!((script.statements, script.by_hand), (0, 1), "{text}");
    assert!(
        text.contains("does not say who gave it to CLEO (not decided)"),
        "{text}"
    );
    assert!(text.contains("then run: REVOKE UPDATE ON"), "{text}");
    // DEE cannot pass it on, so CLEO did not get it there.
    let dee = revoke(&r, of("DEE")).text;
    assert!(!dee.contains("CLEO"), "{dee}");
}

// ---- 3: MySQL and the order of column and table ----

#[test]
fn column_rights_go_first_even_when_only_the_table_right_names_a_grantor() {
    for engine in ENGINES.into_iter().filter(|e| *e != DatabaseType::Oracle) {
        let who = if engine == DatabaseType::MySql {
            "'ann'@'%'"
        } else {
            "ann"
        };
        let mut r = on_engine(
            engine,
            vec![
                from(right(who, "UPDATE", "sales.pay", &[]), &["root@%"], false),
                right(who, "UPDATE", "sales.pay", &["amount"]),
            ],
        );
        r.seal();
        let text = revoke(&r, |_| true).text;
        let column = text
            .lines()
            .position(|l| l.contains("REVOKE UPDATE") && l.contains("amount"));
        let table = text
            .lines()
            .position(|l| l.contains("REVOKE UPDATE") && !l.contains("amount"));
        assert!(column.is_some() && column < table, "{engine:?}: {text}");
    }
}

// ---- 4: SQL Server columns taken out of a grant ----

/// `ann` may read a table but for one column.
fn with_a_column_out(rows: &[(&str, &str, CellValue)]) -> FakeServer {
    let mut server = sql_server();
    for (_, fragment, answer) in &mut server.answers {
        if fragment.starts_with(
            "FROM sys.database_permissions pe JOIN sys.database_principals gp ON pe.grantee",
        ) {
            let rows = rows.iter().map(|(state, right, column)| {
                vec![
                    s("ann"),
                    s(state),
                    s(right),
                    s("OBJECT_OR_COLUMN"),
                    s("dbo"),
                    s("pay"),
                    column.clone(),
                    s("dbo"),
                    NULL,
                ]
            });
            let connect = vec![
                s("ann"),
                s("GRANT"),
                s("CONNECT"),
                s("DATABASE"),
                NULL,
                NULL,
                NULL,
                s("dbo"),
                NULL,
            ];
            *answer = Ok(std::iter::once(connect).chain(rows).collect());
        }
    }
    server
}

#[tokio::test]
async fn a_column_taken_out_of_a_grant_is_shown() {
    let table = ("GRANT", "SELECT", NULL);
    let out = ("REVOKE", "SELECT", s("amount"));
    let holed = run(&with_a_column_out(&[table.clone(), out]), &options()).await;
    let shown: Vec<String> = holed
        .items
        .iter()
        .filter(|i| i.principal_id == "ann" && i.kind == AssignmentKind::Permission)
        .map(AccessItem::describe)
        .collect();
    assert!(
        shown
            .iter()
            .any(|d| d == "SELECT on dbo.pay except (amount)"),
        "{shown:?}"
    );
    let pack = build_evidence_pack(&holed, None, None, AT);
    let file = |name: &str| {
        let f = pack.files.iter().find(|f| f.name == name).expect("file");
        f.contents.clone()
    };
    let effective = file("effective-access.csv");
    let line = effective
        .lines()
        .find(|l| l.contains("dbo.pay"))
        .expect("row");
    assert!(
        line.contains("amount") && line.contains("allowed"),
        "{line}"
    );

    // The hole closes: the account reads the column again.
    let whole = run(&with_a_column_out(std::slice::from_ref(&table)), &options()).await;
    let closed = compare_reviews(&holed, &whole, &[], TODAY);
    let [change] = closed.changes.as_slice() else {
        panic!("{:#?}", closed.changes);
    };
    assert_eq!(change.kind, ChangeKind::Escalated);
    assert_eq!(change.resource.as_deref(), Some("dbo.pay except (amount)"));

    // The grant goes and takes the hole with it. The column may be open from elsewhere now.
    let none = run(&with_a_column_out(&[]), &options()).await;
    let gone = compare_reviews(&holed, &none, &[], TODAY);
    assert_eq!(gone.changes.len(), 2, "{:#?}", gone.changes);
    let kinds: Vec<ChangeKind> = gone.changes.iter().map(|c| c.kind).collect();
    // Another database is offline, as it was last time. It cannot hold what was in this one.
    assert_eq!(kinds, [ChangeKind::Escalated, ChangeKind::Removed]);
}

// ---- 5: STILL HAS ACCESS that was not true ----

#[test]
fn a_deny_role_or_a_disabled_login_ends_the_other_routes() {
    let sold = || {
        let mut i = right("ann", "SELECT", "sales.pay", &[]);
        i.login = Some("ann".to_string());
        i
    };
    let reader = || item("ann", "db_datareader", Elevation::None);
    let ms = DatabaseType::SqlServer;
    assert!(is_certain(&first(ms, vec![sold(), reader()])));
    let denied = first(
        ms,
        vec![
            sold(),
            reader(),
            item("ann", "db_denydatareader", Elevation::None),
        ],
    );
    assert!(is_silent(&denied), "{denied}");
    let written = first(
        ms,
        vec![
            sold(),
            reader(),
            item("ann", "db_denydatawriter", Elevation::None),
        ],
    );
    assert!(is_certain(&written), "it only blocks writing: {written}");

    for (engine, login) in [
        (ms, account("server:ann", None)),
        (DatabaseType::Postgres, account("ann", None)),
        (DatabaseType::MySql, account("ann", None)),
        (DatabaseType::Oracle, account("ann", None)),
    ] {
        let place = (engine == ms).then_some("Sales");
        let mut r = on_engine(
            engine,
            vec![
                sold(),
                right("staff", "SELECT", "sales.pay", &[]),
                at(item("ann", "staff", Elevation::None), place),
                login,
            ],
        );
        mark(&mut r, Decision::Revoke, |i| {
            i.kind == AssignmentKind::Account
        });
        let text = revoke(&r, |i| {
            i.principal_id == "ann" && i.kind == AssignmentKind::Permission
        })
        .text;
        assert!(is_silent(&text), "{engine:?}: {text}");
    }
}

#[test]
fn a_name_without_a_domain_is_not_the_person_in_the_group() {
    let script = |who: &str, login: Option<&str>, listed: &str| {
        let mut sold = right(who, "SELECT", "sales.pay", &[]);
        sold.login = login.map(str::to_string);
        let mut connects = account(who, Some("Sales"));
        connects.login = login.map(str::to_string);
        let mut r = review(vec![
            sold,
            right("CORP\\Finance", "SELECT", "schema:sales", &[]),
            connects,
            account("CORP\\Finance", Some("Sales")),
        ]);
        r.groups = vec![finance(listed)];
        let rights = revoke(&r, |i| {
            i.principal == who && i.kind == AssignmentKind::Permission
        });
        let connect = revoke(&r, |i| {
            i.principal == who && i.kind == AssignmentKind::Account
        });
        (rights.text, connect.text)
    };
    // A login with a password has nothing to do with the Windows account of that name.
    let (rights, connect) = script("ann", Some("ann"), "CORP\\ann");
    assert!(is_silent(&rights), "{rights}");
    assert!(!connect.contains("through the group"), "{connect}");
    // The user's name is free; the login decides.
    let (rights, connect) = script("ann", Some("CORP\\ann"), "corp\\ANN");
    assert!(is_certain(&rights), "{rights}");
    assert!(
        connect.contains("can still connect through the group"),
        "{connect}"
    );
    // An imported list may leave the domain out.
    let (rights, connect) = script("CORP\\ann", None, "ann");
    assert!(is_possible(&rights), "{rights}");
    assert!(
        connect.contains("may still connect through the group"),
        "{connect}"
    );
}

#[test]
fn a_postgres_membership_counts_only_as_far_as_its_options_go() {
    let script = |automatic, by_switching, admin| {
        let mut m = member("ann", "staff", automatic, by_switching);
        m.can_grant = admin;
        first(
            DatabaseType::Postgres,
            vec![
                right("ann", "SELECT", "sales.pay", &[]),
                right("staff", "SELECT", "sales.pay", &[]),
                m,
            ],
        )
    };
    assert!(is_certain(&script(true, false, false)));
    let switching = script(false, true, false);
    assert!(is_possible(&switching), "{switching}");
    assert!(
        switching.contains("the role staff after SET ROLE"),
        "{switching}"
    );
    assert!(is_possible(&script(false, false, true)));
    let neither = script(false, false, false);
    assert!(is_silent(&neither), "{neither}");

    // A role's SUPERUSER is not inherited; it takes SET ROLE.
    let through = |by_switching| {
        first(
            DatabaseType::Postgres,
            vec![
                right("ann", "SELECT", "sales.pay", &[]),
                attribute("admins", "SUPERUSER"),
                member("ann", "admins", true, by_switching),
            ],
        )
    };
    assert!(is_possible(&through(true)), "{}", through(true));
    assert!(is_silent(&through(false)), "{}", through(false));
}

#[test]
fn a_role_that_is_off_by_default_only_may_give_access() {
    for engine in [DatabaseType::MySql, DatabaseType::Oracle] {
        let script = |automatic| {
            first(
                engine,
                vec![
                    at(right("ann", "SELECT", "sales.pay", &[]), None),
                    at(right("staff", "SELECT", "sales.pay", &[]), None),
                    member("ann", "staff", automatic, true),
                ],
            )
        };
        assert!(is_certain(&script(true)), "{engine:?}");
        assert!(is_possible(&script(false)), "{engine:?} {}", script(false));
    }
}

/// Tried on SQL Server 2022: only the same right on the table, or on the column, opens it again.
#[test]
fn a_column_revoked_under_a_table_grant_stays_closed_to_wider_rights() {
    let mut rows = vec![
        from(
            right("ann", "SELECT", "sales.pay", &["amount"]),
            &["dbo"],
            false,
        ),
        from(right("ann", "SELECT", "sales.pay", &[]), &["dbo"], false),
        from(right("ann", "SELECT", "schema:sales", &[]), &["dbo"], false),
        item("ann", "db_datareader", Elevation::None),
        item("ann", "db_owner", Elevation::None),
        item("ann", "staff", Elevation::None),
        right("staff", "CONTROL", "sales.pay", &[]),
    ];
    let ms = DatabaseType::SqlServer;
    let text = first(ms, rows.clone());
    assert!(is_silent(&text), "{text}");
    rows.push(from(
        right("staff", "SELECT", "sales.pay", &[]),
        &["dbo"],
        false,
    ));
    let text = first(ms, rows.clone());
    assert!(
        text.contains(&format!(
            "{STAYS}ann gets this through the role staff, which has SELECT on sales.pay."
        )),
        "{text}"
    );
    rows.pop();
    rows[1].grantors.push("lee".to_string());
    let text = first(ms, rows);
    assert!(is_certain(&text), "{text}");
}

/// The gap goes with the table grant, and db_datareader then reads the column.
#[tokio::test]
async fn a_table_revoke_that_opens_a_column_is_left_to_a_person() {
    let rows = [("GRANT", "SELECT", NULL), ("REVOKE", "SELECT", s("amount"))];
    let script = |reads_all: bool| {
        let mut server = with_a_column_out(&rows);
        if reads_all {
            for (_, fragment, answer) in &mut server.answers {
                if fragment.contains("sys.database_role_members") {
                    *answer = Ok(vec![vec![s("db_datareader"), s("ann")]]);
                }
            }
        }
        async move {
            let r = run(&server, &options()).await;
            revoke(&r, |i| {
                i.describe() == "SELECT on dbo.pay" && i.principal_id == "ann"
            })
        }
    };
    // Whether anything opens is for a person to find out, so both are left to one.
    for (reads_all, named) in [
        (false, "The review shows no other access there"),
        (true, "ann also has db_datareader"),
    ] {
        let script = script(reads_all).await;
        let text = &script.text;
        assert_eq!((script.statements, script.by_hand), (0, 1), "{text}");
        assert!(text.contains("except (amount) (held by ann)"), "{text}");
        assert!(text.contains(named), "{text}");
    }
}

// ---- 6: STILL HAS ACCESS that was missing ----

#[test]
fn wider_rights_count_for_schemas_and_databases_too() {
    let ms = DatabaseType::SqlServer;
    for on in ["schema:sales", "database:current"] {
        let text = first(
            ms,
            vec![
                right("ann", "SELECT", on, &[]),
                item("ann", "db_datareader", Elevation::None),
            ],
        );
        assert!(is_certain(&text), "{on}: {text}");
    }
    let sold = || right("ann", "SELECT", "sales.pay", &[]);
    for on in ["schema:sales", "sales.pay"] {
        let text = first(ms, vec![sold(), owner("ann", on)]);
        assert!(is_certain(&text), "{on}: {text}");
    }
    // One row stands for all the objects someone owns in a schema, so which ones is not known.
    for engine in [ms, DatabaseType::Postgres] {
        let text = first(
            engine,
            vec![sold(), owner("ann", "objects in schema sales")],
        );
        assert!(is_possible(&text), "{engine:?}: {text}");
    }
    // A schema's owner cannot read other people's tables in PostgreSQL.
    let text = first(
        DatabaseType::Postgres,
        vec![sold(), owner("ann", "schema:sales")],
    );
    assert!(is_silent(&text), "{text}");
}

#[test]
fn a_deny_does_not_stop_an_administrator() {
    let mut sold = right("ann", "SELECT", "sales.pay", &[]);
    sold.login = Some("ann".to_string());
    let mut deny = right("ann", "SELECT", "schema:sales", &[]);
    deny.denied = true;
    let deny = at(deny, Some("Sales"));
    let script = |extra| {
        first(
            DatabaseType::SqlServer,
            vec![sold.clone(), deny.clone(), extra],
        )
    };
    let admin = script(at(
        item("server:ann", "server:sysadmin", Elevation::Critical),
        None,
    ));
    assert!(is_certain(&admin), "{admin}");
    let owns = script(owner("ann", "database:Sales"));
    assert!(is_certain(&owns), "{owns}");
    let owner_role = script(item("ann", "db_owner", Elevation::Critical));
    assert!(
        is_silent(&owner_role),
        "db_owner obeys a DENY: {owner_role}"
    );
}

#[test]
fn an_oracle_system_right_that_a_role_gives_too_is_named() {
    let system = |who: &str, what: &str| at(right(who, what, "SYSTEM", &[]), None);
    let staff = || at(item("ANN", "STAFF", Elevation::None), None);
    let text = first(
        DatabaseType::Oracle,
        vec![
            system("ANN", "CREATE ANY TABLE"),
            system("STAFF", "CREATE ANY TABLE"),
            staff(),
        ],
    );
    assert!(
        text.contains(&format!("{STAYS}ANN gets this through the role STAFF")),
        "{text}"
    );
    let of_sys = first(
        DatabaseType::Oracle,
        vec![
            at(right("ANN", "SELECT", "SYS.LINK$", &[]), None),
            system("STAFF", "SELECT ANY TABLE"),
            staff(),
        ],
    );
    assert!(is_silent(&of_sys), "ANY rights stop at SYS: {of_sys}");
}

#[test]
fn a_part_that_stays_is_named() {
    for engine in ENGINES {
        let text = first(
            engine,
            vec![
                from(right("ann", "UPDATE", "sales.pay", &[]), &["sales"], false),
                right("staff", "UPDATE", "sales.pay", &["amount"]),
                item("ann", "staff", Elevation::None),
            ],
        );
        assert!(
            text.contains(&format!(
                "{STAYS}ann gets part of this through the role staff, which has UPDATE on sales.pay (amount)."
            )),
            "{engine:?}: {text}"
        );
    }
}

#[test]
fn the_header_says_the_list_may_be_incomplete() {
    for engine in ENGINES {
        let text = first(engine, vec![right("ann", "SELECT", "sales.pay", &[])]);
        assert!(
            position(&text, "may be incomplete") < position(&text, "ann"),
            "{text}"
        );
    }
}

// ---- 7: every Oracle line for a person ends with a statement ----

#[test]
fn an_oracle_line_for_a_person_always_has_its_statement() {
    let chain = |kept: &[&str]| {
        vec![
            from(right("BOB", "UPDATE", "HR.PAY", &[]), &["HR"], true),
            from(right("BOB", "UPDATE", "HR.PAY", kept), &["HR"], true),
            from(right("CLEO", "UPDATE", "HR.PAY", &[]), &["BOB"], false),
        ]
    };
    for (what, text) in [
        ("table", first(DatabaseType::Oracle, chain(&["RATE"]))),
        ("column", {
            let mut items = chain(&["RATE"]);
            items.swap(0, 1);
            first(DatabaseType::Oracle, items)
        }),
    ] {
        let lines: Vec<&str> = text
            .lines()
            .filter(|l| l.starts_with("-- BY HAND:"))
            .collect();
        assert_eq!(lines.len(), 2, "{what}: {text}");
        for line in &lines {
            assert!(line.contains("REVOKE UPDATE ON"), "{what}: {line}");
        }
        assert!(
            lines.iter().any(|l| l.contains("CLEO (not decided)")),
            "{what}: {text}"
        );
    }
}
