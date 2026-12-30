use sqlly_core::connection::{ConnectionRoute, SshAuth, SshHop, SshTunnelConfig};

use super::*;

/// Puts an answer in front of the ones the fake already has.
pub(super) fn first(
    mut server: FakeServer,
    database: Option<&'static str>,
    fragment: &'static str,
    answer: Result<Rows, &'static str>,
) -> FakeServer {
    server.answers.insert(0, (database, fragment, answer));
    server
}

/// Adds rows to an answer the fake already gives.
pub(super) fn also(mut server: FakeServer, fragment: &str, rows: Rows) -> FakeServer {
    let (_, _, answer) = server
        .answers
        .iter_mut()
        .find(|(_, f, _)| *f == fragment)
        .expect("known answer");
    answer.as_mut().unwrap().extend(rows);
    server
}

pub(super) async fn collect_all(
    server: &FakeServer,
    targets: Vec<ConnectionProfile>,
) -> AccessReview {
    let targets: Vec<CollectTarget> = targets
        .into_iter()
        .map(|profile| CollectTarget {
            profile,
            databases: DatabaseChoice::All,
        })
        .collect();
    collect(server, &targets, &options(), &CancelToken::new(), &|_| {})
        .await
        .expect("collects")
}

fn is_duplicate(w: &ReviewWarning) -> bool {
    matches!(w.message, Notice::DuplicateConnection { .. })
}

/// The revoke script for everything `which` matches.
pub(super) fn revoke(review: &AccessReview, which: impl Fn(&AccessItem) -> bool) -> RevokeScript {
    let mut r = review.clone();
    let keys: Vec<String> = r
        .items
        .iter()
        .filter(|i| which(i))
        .map(|i| i.key.clone())
        .collect();
    record_decision(&mut r, &keys, Decision::Revoke, "Lee", "", AT).expect("something matches");
    super::super::revoke::revoke_script(&r, true).remove(0)
}

pub(super) fn position(text: &str, part: &str) -> usize {
    text.find(part)
        .unwrap_or_else(|| panic!("no {part:?} in:\n{text}"))
}

// ---- 1: which server a connection is ----

#[tokio::test]
async fn two_oracle_services_on_one_listener_are_two_servers() {
    let at = |service: &str| {
        let mut p = profile(DatabaseType::Oracle);
        p.port = 1521;
        p.database = Some(service.to_string());
        p
    };
    let review = collect_all(&oracle(), vec![at("PDB1"), at("PDB2")]).await;
    assert_eq!(review.servers.len(), 2, "{:#?}", review.warnings);
    assert!(!review.warnings.iter().any(is_duplicate));
    let keys: BTreeSet<&str> = review.items.iter().map(|i| i.key.as_str()).collect();
    assert_eq!(keys.len(), review.items.len());
    let one = collect_all(&oracle(), vec![at("PDB1")]).await;
    let two = collect_all(&oracle(), vec![at("PDB2")]).await;
    assert!(
        one.items
            .iter()
            .all(|i| two.items.iter().all(|j| i.key != j.key))
    );
}

#[tokio::test]
async fn one_local_address_behind_two_routes_is_two_servers() {
    let local = |name: &str| {
        let mut p = profile(DatabaseType::Postgres);
        p.name = name.to_string();
        p.server = "localhost".to_string();
        p.port = 5432;
        p
    };
    let mut direct = local("direct");
    direct.port = 5432;
    let mut tunnelled = local("tunnel");
    tunnelled.ssh_tunnel = Some(SshTunnelConfig {
        target: SshHop {
            host: "bastion".to_string(),
            port: 22,
            username: "someone".to_string(),
            auth: SshAuth::Agent,
        },
        jump: None,
        keepalive: Default::default(),
    });
    let mut relayed = local("relay");
    relayed.route = ConnectionRoute::ViaRelay {
        relay_device_id: "device-7".to_string(),
        pair_id: "pair".to_string(),
        relay_hint: None,
    };
    let review = collect_all(&postgres(), vec![direct, tunnelled, relayed]).await;
    let addresses: Vec<&str> = review.servers.iter().map(|s| s.address.as_str()).collect();
    assert_eq!(addresses.len(), 3, "{addresses:?}");
    assert_eq!(addresses[0], "localhost:5432");
    assert!(!addresses[1].contains("someone"), "{addresses:?}");
}

/// Collects while `way` answers which way leads to a connection's server.
async fn collect_while(
    server: &FakeServer,
    targets: &[ConnectionProfile],
    way: impl Fn(&ConnectionProfile) -> Option<String> + Send + Sync + 'static,
) -> AccessReview {
    let targets: Vec<CollectTarget> = targets
        .iter()
        .map(|profile| CollectTarget {
            profile: profile.clone(),
            databases: DatabaseChoice::All,
        })
        .collect();
    let cancel = CancelToken::new();
    super::super::collect::collect_along(&way, server, &targets, &options(), &cancel, &|_| {})
        .await
        .expect("collects")
}

fn tunnel_changed(review: &AccessReview, server: &str) -> Vec<bool> {
    let scopes = review.scopes.iter().filter(|s| s.server == server);
    scopes
        .map(|s| s.state != ScopeState::Complete && s.reasons.contains(&Notice::TunnelChanged))
        .collect()
}

/// The tunnel is looked up at the start, before every query and at the end. Whichever of them is
/// the first to see another one, nothing read from that server counts as complete.
#[tokio::test]
async fn a_tunnel_edited_during_a_collection_leaves_the_connection_unread() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let target = [profile(DatabaseType::SqlServer)];
    let looked = Arc::new(AtomicUsize::new(0));
    let count = looked.clone();
    let server = complete_sql_server();
    let steady = collect_while(&server, &target, move |_| {
        count.fetch_add(1, Ordering::SeqCst);
        Some("a".into())
    })
    .await;
    assert!(!steady.has_unread(), "{:#?}", steady.scopes);
    let looks = looked.load(Ordering::SeqCst);
    assert_eq!(looks, server.asked.lock().unwrap().len() + 2);

    for edited_at in 1..looks {
        // Changing it back does not help: the answers in between are still in doubt.
        for changed_back in [false, true] {
            let server = complete_sql_server();
            let look = AtomicUsize::new(0);
            let review = collect_while(&server, &target, move |_| {
                let n = look.fetch_add(1, Ordering::SeqCst);
                let edited = n == edited_at || (n > edited_at && !changed_back);
                Some(if edited { "b" } else { "a" }.into())
            })
            .await;
            let at = format!("look {edited_at}, changed back: {changed_back}");
            assert!(review.has_unread() && review.is_incomplete(), "{at}");
            let marked = tunnel_changed(&review, ADDRESS);
            assert!(!marked.is_empty() && marked.iter().all(|m| *m), "{at}");
            let asked = server.asked.lock().unwrap().len();
            assert_eq!(asked, edited_at - 1, "{at}: asked after the edit");
        }
    }
}

#[tokio::test]
async fn a_server_reached_by_an_edited_tunnel_is_never_taken_for_a_duplicate() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let same = first(
        postgres(),
        None,
        "pg_postmaster_start_time",
        Ok(vec![vec![s("10")]]),
    );
    let (one, two) = (
        profile(DatabaseType::Postgres),
        profile(DatabaseType::Postgres),
    );
    let (edited, started) = (two.id, AtomicBool::new(false));
    let review = collect_while(&same, &[one, two], move |p| {
        let later = p.id == edited && started.swap(true, Ordering::SeqCst);
        Some(if later { "b" } else { "a" }.into())
    })
    .await;
    assert!(!review.warnings.iter().any(is_duplicate));
    assert_eq!(review.servers.len(), 2, "{:#?}", review.warnings);
    let marked = |n: usize| tunnel_changed(&review, &review.servers[n].address);
    assert!(marked(0).iter().all(|m| !m), "{:#?}", review.scopes);
    assert_eq!(marked(1), [true], "{:#?}", review.scopes);
}

#[tokio::test]
async fn a_repeated_address_is_a_duplicate_only_when_the_same_server_answers() {
    let to = |name: &str, database: &str| {
        let mut p = profile(DatabaseType::Postgres);
        p.name = name.to_string();
        p.database = Some(database.to_string());
        p
    };
    let started = |at: &str| Ok(vec![vec![s(at)]]);
    let same = first(postgres(), None, "pg_postmaster_start_time", started("10"));
    let review = collect_all(&same, vec![to("one", "a"), to("two", "b")]).await;
    assert_eq!(review.servers.len(), 1);
    assert_eq!(
        review.warnings.iter().filter(|w| is_duplicate(w)).count(),
        1
    );

    let other = first(same, Some("b"), "pg_postmaster_start_time", started("99"));
    let silent = first(
        postgres(),
        None,
        "pg_postmaster_start_time",
        Err("permission denied"),
    );
    for server in [other, silent] {
        let review = collect_all(&server, vec![to("one", "a"), to("two", "b")]).await;
        assert_eq!(review.servers.len(), 2, "{:#?}", review.warnings);
        assert!(!review.warnings.iter().any(is_duplicate));
        assert_ne!(review.servers[0].address, review.servers[1].address);
        assert!(
            review
                .items
                .iter()
                .any(|i| i.server == review.servers[1].address)
        );
    }
}

// ---- 2: guest ----

fn with_guest(connect: bool) -> FakeServer {
    let server = also(
        complete_sql_server(),
        "FROM sys.database_principals dp LEFT JOIN",
        vec![vec![
            s("guest"),
            s("S"),
            s("NONE"),
            s("guest"),
            s("0x00"),
            NULL,
            n(0),
        ]],
    );
    if !connect {
        return server;
    }
    also(
        server,
        "FROM sys.database_permissions pe JOIN sys.database_principals gp ON pe.grantee",
        vec![vec![
            s("guest"),
            s("GRANT"),
            s("CONNECT"),
            s("DATABASE"),
            NULL,
            NULL,
            NULL,
            s("dbo"),
            NULL,
        ]],
    )
}

#[tokio::test]
async fn guest_that_may_connect_is_an_elevated_account() {
    let closed = run(&with_guest(false), &options()).await;
    assert!(closed.items.iter().all(|i| i.principal != "guest"));

    let open = run(&with_guest(true), &options()).await;
    let row = find(&open, "guest", "CONNECT");
    assert_eq!(row.kind, AssignmentKind::Account);
    assert_eq!(row.database.as_deref(), Some("Sales"));
    assert_eq!(row.elevation, Elevation::Elevated);
    assert!(!row.has_flag(AccountFlag::Orphaned));
    assert!(
        open.effective
            .iter()
            .any(|e| e.principal == "guest" && e.entitlement == "CONNECT")
    );
    let c = compare_reviews(&closed, &open, &[], TODAY);
    assert_eq!(
        c.changes
            .iter()
            .filter(|x| x.principal == "guest" && x.kind != ChangeKind::UnconfirmedAddition)
            .count(),
        1
    );
    let script = revoke(&open, |i| i.principal == "guest");
    assert!(script.text.contains("REVOKE CONNECT FROM [guest]"));
}

// ---- 3: reviewer spreadsheets ----

/// Edits a sheet by column name, as a person would.
fn edit(sheet: &str, change: impl Fn(&mut dyn FnMut(&str, Option<&str>) -> String)) -> String {
    let mut reader = csv::Reader::from_reader(sheet.as_bytes());
    let header = reader.headers().unwrap().clone();
    let mut out = csv::Writer::from_writer(Vec::new());
    out.write_record(&header).unwrap();
    for record in reader.records() {
        let mut row: Vec<String> = record.unwrap().iter().map(str::to_string).collect();
        change(&mut |name, value| {
            let n = header.iter().position(|h| h == name).expect("column");
            if let Some(value) = value {
                row[n] = value.to_string();
            }
            row[n].clone()
        });
        out.write_record(&row).unwrap();
    }
    String::from_utf8(out.into_inner().unwrap()).unwrap()
}

#[tokio::test]
async fn an_old_sheet_never_replaces_a_newer_decision() {
    let mut r = run(&complete_sql_server(), &options()).await;
    let key = find(&r, "ann", "CONNECT").key.clone();
    let keys = [key.clone()];
    record_decision(&mut r, &keys, Decision::Keep, "Lee", "", AT).unwrap();
    let sheet = decision_sheet_csv(&r, None);
    record_decision(&mut r, &keys, Decision::Revoke, "Kim", "left", AT).unwrap();

    let refused = import(&mut r, &sheet, "");
    assert!(
        matches!(&refused, Err(SheetError::Rows { problems }) if problems.len() == 1),
        "{refused:?}"
    );
    assert_eq!(current_decisions(&r)[&key].decision, Decision::Revoke);
    // The sheet as it is now says the same as the log, so it goes through and adds nothing.
    let fresh = decision_sheet_csv(&r, None);
    assert_eq!(import(&mut r, &fresh, ""), Ok(0));
}

#[tokio::test]
async fn a_sheet_with_shuffled_columns_is_refused() {
    let mut r = run(&complete_sql_server(), &options()).await;
    let sheet = decision_sheet_csv(&r, None);
    for column in ["server", "database", "principal", "type", "access"] {
        let shuffled = edit(&sheet, |cell| {
            if cell("principal", None) == "ann" && cell("type", None) == "account" {
                cell(column, Some("something else"));
                cell("decision", Some("keep"));
                cell("reviewer", Some("Lee"));
            }
        });
        let refused = import(&mut r, &shuffled, "");
        assert!(matches!(refused, Err(SheetError::Rows { .. })), "{column}");
        assert!(r.decisions.is_empty());
    }
}

/// A name the spreadsheet guard touches still matches its row.
#[tokio::test]
async fn mysql_and_formula_names_survive_the_sheet() {
    let server = also(
        mysql(),
        "FROM mysql.user",
        vec![vec![s("=x"), s("%"), s("N"), NULL, s("N"), s("N")]],
    );
    let mut r = run_on(&server, DatabaseType::MySql).await;
    let filled = edit(&decision_sheet_csv(&r, None), |cell| {
        cell("decision", Some("keep"));
        cell("reviewer", Some("Lee"));
    });
    let all = r.items.len();
    assert_eq!(import(&mut r, &filled, ""), Ok(all));
}

// ---- 4 and 5: Oracle ----

#[tokio::test]
async fn every_password_file_privilege_is_read() {
    let row = |held: usize| {
        let mut row = vec![s("ANN")];
        row.extend((0..6).map(|i| s(if i == held { "TRUE" } else { "FALSE" })));
        Ok(vec![row])
    };
    for (n, privilege) in ["SYSDBA", "SYSOPER", "SYSASM", "SYSBACKUP", "SYSDG", "SYSKM"]
        .into_iter()
        .enumerate()
    {
        let server = first(oracle(), None, "FROM V$PWFILE_USERS", row(n));
        let review = run_on(&server, DatabaseType::Oracle).await;
        let item = find(&review, "ANN", privilege);
        assert!(item.is_elevated(), "{privilege}");
        assert!(
            revoke(&review, |i| i.key == item.key)
                .text
                .contains(&format!("REVOKE {privilege} FROM \"ANN\";"))
        );
    }
}

#[tokio::test]
async fn an_older_password_file_view_is_read_and_marked_partial() {
    let old = first(
        oracle(),
        None,
        "SYSBACKUP",
        Err("ORA-00904: \"SYSKM\": invalid identifier"),
    );
    let review = run_on(&old, DatabaseType::Oracle).await;
    find(&review, "ANN", "SYSDBA");
    assert!(review.is_incomplete());
    let scope = review.scope(ADDRESS, None).unwrap();
    assert_eq!(scope.state, ScopeState::Partial);
    assert!(english(&scope.reasons).contains("V$PWFILE_USERS"));
}

fn oracle_in(container: i64, name: &'static str) -> FakeServer {
    first(
        oracle(),
        None,
        "'DB_UNIQUE_NAME'",
        Ok(vec![vec![
            s(name),
            s("23.0"),
            NULL,
            s("DBA1"),
            s("2026-12-24T10:00:00Z"),
            n(container),
        ]]),
    )
}

#[tokio::test]
async fn the_oracle_root_names_the_databases_it_did_not_read() {
    let root = || oracle_in(1, "ORCL/CDB$ROOT");
    let pdbs = first(
        root(),
        None,
        "FROM V$PDBS",
        Ok(vec![
            vec![s("PDB$SEED")],
            vec![s("SALESPDB")],
            vec![s("HRPDB")],
        ]),
    );
    let review = run_on(&pdbs, DatabaseType::Oracle).await;
    let scope = review.scope(ADDRESS, None).unwrap();
    assert_eq!(scope.state, ScopeState::Partial);
    let why = english(&scope.reasons);
    assert!(why.contains("SALESPDB") && why.contains("HRPDB"), "{why}");

    let hidden = first(root(), None, "FROM V$PDBS", Err("ORA-00942"));
    assert!(run_on(&hidden, DatabaseType::Oracle).await.is_incomplete());
    // An account that may not see other containers gets an empty list; the seed is always there.
    assert!(run_on(&root(), DatabaseType::Oracle).await.is_incomplete());
    let empty = first(root(), None, "FROM V$PDBS", Ok(vec![vec![s("PDB$SEED")]]));
    assert!(!run_on(&empty, DatabaseType::Oracle).await.is_incomplete());

    let inside = run_on(&oracle_in(3, "ORCL/SALESPDB"), DatabaseType::Oracle).await;
    assert!(!inside.is_incomplete());
    assert!(inside.warnings.iter().any(|w| {
        w.level == WarningLevel::Information && w.message.to_string().contains("SALESPDB")
    }));
}

// ---- 6: a database hidden on one server ----

#[tokio::test]
async fn a_named_database_hidden_on_one_server_fails_there() {
    let sales = |visible: i64, name: &str| {
        Ok(vec![vec![
            s(name),
            s("ONLINE"),
            n(1),
            s("sa"),
            n(0),
            n(visible),
        ]])
    };
    let server = first(
        complete_sql_server(),
        Some("elsewhere"),
        "FROM sys.databases ORDER BY name",
        sales(0, "Other"),
    );
    let named = |host: &str, database: Option<&str>| {
        let mut p = profile(DatabaseType::SqlServer);
        p.server = host.to_string();
        p.database = database.map(str::to_string);
        CollectTarget {
            profile: p,
            databases: DatabaseChoice::Named(vec!["Sales".to_string()]),
        }
    };
    let review = collect(
        &server,
        &[named("sql01", None), named("sql02", Some("elsewhere"))],
        &options(),
        &CancelToken::new(),
        &|_| {},
    )
    .await
    .unwrap();
    assert_eq!(
        review.scope("sql02:1433", Some("Sales")).map(|s| s.state),
        Some(ScopeState::Failed)
    );
    assert!(review.is_incomplete());
}

// ---- 7: a MySQL account used as a role ----

#[tokio::test]
async fn a_mysql_account_granted_to_another_stays_an_account() {
    let server = also(
        mysql(),
        "FROM mysql.role_edges",
        vec![vec![s("dba"), s("%"), s("ann"), s("%"), s("N")]],
    );
    let review = run_on(&server, DatabaseType::MySql).await;
    let account = find(&review, "'dba'@'%'", "CONNECT");
    assert_eq!(account.kind, AssignmentKind::Account);
    find(&review, "'ann'@'%'", "'dba'@'%'");
    // What CREATE ROLE makes is locked, and is not an account.
    assert!(
        !review
            .items
            .iter()
            .any(|i| i.kind == AssignmentKind::Account && i.principal == "'staff'@'%'")
    );
}

// ---- 8: scripts that take away every grant ----

#[tokio::test]
async fn postgres_grants_by_two_people_need_two_revokes() {
    let acl = |to: &str, by: &str| vec![s("sales.orders"), s(to), s("SELECT"), n(1), s(by)];
    let server = also(
        postgres(),
        "SELECT 'schema:' || n.nspname",
        vec![acl("bob", "ann"), acl("staff", "bob")],
    );
    let server = also(
        server,
        "SELECT n.nspname, pg_catalog.pg_get_userbyid(n.nspowner)",
        Vec::new(),
    );
    let server = first(
        server,
        None,
        "FROM pg_catalog.pg_auth_members",
        Ok(vec![
            vec![s("staff"), s("ann"), n(0), n(1), n(1), s("postgres")],
            vec![s("staff"), s("ann"), n(0), n(1), n(1), s("bob")],
        ]),
    );
    let review = run_on(&server, DatabaseType::Postgres).await;

    let text = revoke(&review, |i| {
        i.resource_id.as_deref() == Some("sales.orders") && i.entitlement == "SELECT"
    })
    .text;
    let plain = "REVOKE SELECT ON TABLE \"sales\".\"orders\" FROM \"staff\";";
    assert_eq!(text.matches(plain).count(), 2, "{text}");
    let as_bob = position(&text, "SET ROLE \"bob\";");
    assert!(text[as_bob..].contains("RESET ROLE;"));
    // Taking bob's own right first would leave nothing for bob to revoke with.
    assert!(as_bob < position(&text, "FROM \"bob\";"), "{text}");

    let mut chain = review.clone();
    let mut passed_on = chain
        .items
        .iter()
        .find(|i| i.entitlement == "staff")
        .unwrap()
        .clone();
    passed_on.principal = "yara".into();
    passed_on.principal_id = "yara".into();
    passed_on.grantors = vec!["ann".into()];
    passed_on.key = passed_on.compute_key();
    chain.items.push(passed_on);
    let text = revoke(&chain, |i| i.entitlement == "staff").text;
    assert!(
        position(&text, "FROM \"yara\"") < position(&text, "FROM \"ann\""),
        "{text}"
    );

    let text = revoke(&review, |i| i.entitlement == "staff").text;
    for by in ["postgres", "bob"] {
        assert!(
            text.contains(&format!(
                "REVOKE \"staff\" FROM \"ann\" GRANTED BY \"{by}\""
            )),
            "{text}"
        );
    }
}

#[tokio::test]
async fn sql_server_revokes_name_every_grantor() {
    let grant = |by: &str| {
        vec![
            s("ann"),
            s("GRANT"),
            s("UPDATE"),
            s("SCHEMA"),
            s("dbo"),
            NULL,
            NULL,
            s(by),
            NULL,
        ]
    };
    let server = also(
        complete_sql_server(),
        "FROM sys.database_permissions pe JOIN sys.database_principals gp ON pe.grantee",
        vec![grant("dbo"), grant("lead]er")],
    );
    let review = run(&server, &options()).await;
    let script = revoke(&review, |i| i.entitlement == "UPDATE");
    for by in ["[dbo]", "[lead]]er]"] {
        assert!(
            script.text.contains(&format!(
                "REVOKE UPDATE ON SCHEMA::[dbo] FROM [ann] AS {by};"
            )),
            "{}",
            script.text
        );
    }
    assert_eq!((script.statements, script.by_hand), (0, 1));
}

#[tokio::test]
async fn oracle_revokes_that_would_do_too_much_or_too_little_are_left_to_a_person() {
    let server = also(
        oracle(),
        "FROM DBA_TAB_PRIVS",
        vec![vec![
            s("STAFF"),
            s("HR"),
            s("PAY"),
            s("SELECT"),
            s("NO"),
            s("BOB"),
        ]],
    );
    let review = run_on(&server, DatabaseType::Oracle).await;
    let column = revoke(&review, |i| !i.columns.is_empty());
    assert_eq!(
        (column.statements, column.by_hand),
        (0, 1),
        "{}",
        column.text
    );
    assert!(column.text.contains("every column"));

    let table = revoke(&review, |i| {
        i.resource.as_deref() == Some("HR.PAY") && i.entitlement == "SELECT"
    });
    assert_eq!((table.statements, table.by_hand), (0, 1), "{}", table.text);
    assert!(table.text.contains("BOB"));
}

#[tokio::test]
async fn an_oracle_grant_somebody_passed_on_is_left_to_that_person() {
    let row = |to: &str, by: &str| vec![s(to), s("HR"), s("RATES"), s("SELECT"), s("YES"), s(by)];
    let server = also(
        oracle(),
        "FROM DBA_TAB_PRIVS",
        vec![row("BOB", "HR"), row("CLEO", "BOB"), row("STAFF", "CLEO")],
    );
    let review = run_on(&server, DatabaseType::Oracle).await;
    let on_rates = |i: &AccessItem| i.resource.as_deref() == Some("HR.RATES");

    let all = revoke(&review, on_rates);
    assert_eq!((all.statements, all.by_hand), (0, 3), "{}", all.text);
    let from_bob = position(&all.text, "FROM \"BOB\";");
    for by in ["BOB", "CLEO"] {
        assert!(position(&all.text, &format!("Sign in as {by} and run")) < from_bob);
    }

    let some = revoke(&review, |i| on_rates(i) && i.principal != "BOB");
    assert_eq!((some.statements, some.by_hand), (0, 2), "{}", some.text);
    assert!(some.text.contains("This grant came from BOB"));
}

#[tokio::test]
async fn mysql_routines_keep_their_type_and_grant_option_goes_too() {
    let routine = |kind: &str| {
        vec![
            s("%"),
            s("shop"),
            s("ann"),
            s("close"),
            s(kind),
            s("dba@%"),
            s("Execute,Grant"),
        ]
    };
    let server = also(mysql(), "FROM mysql.procs_priv", vec![routine("FUNCTION")]);
    let review = run_on(&server, DatabaseType::MySql).await;
    let script = revoke(&review, |i| i.entitlement == "EXECUTE");
    let text = &script.text;
    let of =
        |what: &str, kind: &str| format!("REVOKE {what} ON {kind} `shop`.`close` FROM `ann`@`%`;");
    assert!(text.contains(&of("EXECUTE", "FUNCTION")), "{text}");
    assert!(text.contains(&of("EXECUTE", "PROCEDURE")), "{text}");
    assert!(text.contains(&of("GRANT OPTION", "FUNCTION")), "{text}");
    assert!(!text.contains("use FUNCTION instead"));
}

#[tokio::test]
async fn a_right_to_pass_on_rights_is_listed_even_alone() {
    let server = also(
        mysql(),
        "FROM mysql.user",
        vec![vec![s("lone"), s("%"), s("N"), NULL, s("Y"), s("N")]],
    );
    let review = run_on(&server, DatabaseType::MySql).await;
    let row = find(&review, "'lone'@'%'", "GRANT OPTION");
    assert_eq!(row.elevation, Elevation::Critical);
}

// ---- 9: names in scripts ----

const NASTY: &str = "o'neil\\";

fn with_nasty_user() -> FakeServer {
    also(
        mysql(),
        "FROM mysql.user",
        vec![vec![s(NASTY), s("%"), s("N"), NULL, s("N"), s("Y")]],
    )
}

#[tokio::test]
async fn a_mysql_name_cannot_leave_its_quotes() {
    let review = run_on(&with_nasty_user(), DatabaseType::MySql).await;
    let script = revoke(&review, |i| i.principal.contains("neil"));
    let text = &script.text;
    assert!(
        text.contains("ALTER USER `o'neil\\`@`%` ACCOUNT LOCK;"),
        "{text}"
    );
    assert!(
        text.contains("REVOKE SELECT ON *.* FROM `o'neil\\`@`%`;"),
        "{text}"
    );
    // A right on every database and a role are left to a person.
    assert_eq!((script.statements, script.by_hand), (1, 2), "{text}");
}

#[tokio::test]
async fn mysql_account_facts_and_the_collector_warning_attach() {
    let review = run_on(&mysql(), DatabaseType::MySql).await;
    assert!(find(&review, "'old'@'%'", "CONNECT").has_flag(AccountFlag::Expired));
    let own = revoke(&review, |i| i.principal == "'dba'@'%'");
    assert!(
        own.text
            .contains("LAST: access of the account that collected")
    );
    let other = revoke(&review, |i| i.principal == "'ann'@'%'");
    assert!(!other.text.contains("LAST:") && !other.text.contains("DIFFERENT administrator"));
    let (rows, _) = review.access_for_person("ann@%");
    assert!(!rows.is_empty());
}

#[tokio::test]
async fn oracle_and_dotted_names_are_not_turned_into_other_names() {
    let server = also(
        oracle(),
        "ACCOUNT_STATUS, COMMON, ORACLE_MAINTAINED FROM DBA_USERS",
        vec![vec![s("ann"), s("OPEN"), s("NO"), s("N")]],
    );
    let server = also(
        server,
        "FROM DBA_TAB_PRIVS",
        vec![
            vec![s("ann"), s("hr"), s("pay"), s("SELECT"), s("NO"), s("hr")],
            vec![s("ann"), s("HR"), s("A.B"), s("SELECT"), s("NO"), s("HR")],
        ],
    );
    let review = run_on(&server, DatabaseType::Oracle).await;
    let script = revoke(&review, |i| i.principal == "ann" && i.resource.is_some());
    assert!(
        script
            .text
            .contains("REVOKE SELECT ON \"hr\".\"pay\" FROM \"ann\";"),
        "{}",
        script.text
    );
    assert_eq!(
        (script.statements, script.by_hand),
        (0, 2),
        "{}",
        script.text
    );
}

#[test]
fn a_review_file_cannot_put_its_own_sql_in_a_script() {
    let mut bad = item("bob", "SUPERUSER; DROP ROLE x", Elevation::Critical);
    bad.kind = AssignmentKind::Attribute;
    bad.database = None;
    bad.key = bad.compute_key();
    let mut r = review(vec![bad]);
    r.servers[0].engine = DatabaseType::Postgres;
    let script = revoke(&r, |_| true);
    assert_eq!((script.statements, script.by_hand), (0, 1));
}

#[test]
fn azure_scripts_do_not_switch_database() {
    let mut r = review(vec![item("bob", "db_owner", Elevation::Elevated)]);
    r.servers[0].engine = DatabaseType::AzureSqlDatabase;
    let script = revoke(&r, |_| true);
    assert!(!script.text.contains("\nUSE "), "{}", script.text);
    assert!(script.text.contains("Connect to Sales"));
}

/// A database user named like a login id must not be mistaken for that login.
#[tokio::test]
async fn a_user_named_like_a_login_is_reported() {
    let server = also(
        complete_sql_server(),
        "FROM sys.database_principals dp LEFT JOIN",
        vec![vec![
            s("server:old_app"),
            s("S"),
            s("DATABASE"),
            NULL,
            s("0x09"),
            NULL,
            n(0),
        ]],
    );
    let review = run(&server, &options()).await;
    let scope = review.scope(ADDRESS, Some("Sales")).unwrap();
    assert_eq!(scope.state, ScopeState::Partial);
    assert!(english(&scope.reasons).contains("server:old_app"));
}

// ---- 10: groups the server may have cut short ----

#[tokio::test]
async fn members_listed_by_sql_server_are_not_called_complete() {
    let review = run(&complete_sql_server(), &options()).await;
    let group = review.group(ADDRESS, "CORP\\Finance").unwrap();
    assert_eq!(group.status.code(), "unverified");
    assert!(group.people().count() > 0);
    assert!(
        review.is_incomplete() && !review.has_unread(),
        "listed, though not proven complete"
    );
    let pack = build_evidence_pack(&review, None, None, AT);
    let file = |name: &str| &pack.files.iter().find(|f| f.name == name).unwrap().contents;
    let report = file("report.html");
    assert!(!report.contains("Every server, database and directory group"));
    assert!(
        report.contains("may leave out nested domain groups"),
        "{report}"
    );
    assert!(file("completeness.csv").contains("group unverified"));
    assert!(file("access.csv").contains("at least"));
    // The person may be in a group that was cut short.
    let (_, unsure) = review.access_for_person("CORP\\nobody");
    assert_eq!(unsure.len(), 1);

    let mut fewer = review.clone();
    fewer.groups[0].members.retain(|m| m.name != "CORP\\lee");
    let gone = compare_reviews(&review, &fewer, &[], TODAY);
    assert_eq!(
        kinds(&gone),
        [(ChangeKind::UnconfirmedRemoval, "CORP\\lee")]
    );
    let joined = compare_reviews(&fewer, &review, &[], TODAY);
    assert_eq!(kinds(&joined), [(ChangeKind::MemberAdded, "CORP\\lee")]);
}

// ---- 11: approvals ----

#[test]
fn an_approved_addition_does_not_approve_an_escalation() {
    let list = |header: &str, row: &str| {
        parse_expected_changes(&format!(
            "server,database,principal,entitlement,resource,reason{header}\n{row}\n"
        ))
    };
    let mut off = item("cat", "CONNECT", Elevation::None);
    off.kind = AssignmentKind::Account;
    off.key = off.compute_key();
    let on = off.clone();
    off.flags.insert(AccountFlag::Disabled);
    let (none, before, after) = (review(vec![]), review(vec![off]), review(vec![on]));
    let unexpected = |b: &AccessReview, approved: &[ExpectedChange]| {
        compare_reviews(b, &after, approved, TODAY)
            .unexpected(&[ChangeKind::Added, ChangeKind::Escalated])
            .len()
    };
    let plain = list("", "*,Sales,cat,CONNECT,,CHG-1").unwrap();
    assert_eq!(unexpected(&none, &plain), 0);
    assert_eq!(unexpected(&before, &plain), 1);
    let blank = list(",change", "*,Sales,cat,CONNECT,,CHG-1,").unwrap();
    assert_eq!(unexpected(&before, &blank), 1);
    let named = list(",change", "*,Sales,cat,CONNECT,,CHG-1,escalated").unwrap();
    assert_eq!(unexpected(&before, &named), 0);
    assert_eq!(unexpected(&none, &named), 1);
    assert!(list(",change", "*,Sales,cat,CONNECT,,CHG-1,anything").is_err());
}

// ---- 12: evidence ----

#[test]
fn a_log_from_another_review_does_not_verify() {
    let mut mine = review(vec![item("ann", "db_owner", Elevation::Elevated)]);
    let mut theirs = review(vec![item("ann", "db_owner", Elevation::Elevated)]);
    theirs.name = "Other".to_string();
    theirs.seal();
    let keys = [theirs.items[0].key.clone()];
    record_decision(&mut theirs, &keys, Decision::Keep, "Lee", "", AT).unwrap();
    mine.decisions = theirs.decisions.clone();
    let (_, integrity) = AccessReview::from_json(&mine.to_json()).unwrap();
    assert!(integrity.content_matches && !integrity.decisions_match);
}

#[test]
fn a_shortened_log_does_not_match_its_manifest() {
    let mut r = review(vec![item("ann", "db_owner", Elevation::Elevated)]);
    let keys = [r.items[0].key.clone()];
    record_decision(&mut r, &keys, Decision::Revoke, "Lee", "", AT).unwrap();
    let pack = build_evidence_pack(&r, None, None, AT);
    let file = |name: &str| pack.files.iter().find(|f| f.name == name).unwrap();
    r.decisions.clear();
    let cut = r.to_json();
    // Someone who can fix up a file's hash still has the log to explain.
    let manifest = file(MANIFEST).contents.replace(
        &sha256_hex(file("review.json").contents.as_bytes()),
        &sha256_hex(cut.as_bytes()),
    );
    let read = |name: &str| {
        Ok(if name == "review.json" {
            cut.clone().into_bytes()
        } else {
            file(name).contents.clone().into_bytes()
        })
    };
    let problems = verify_manifest(&manifest, &read).unwrap();
    assert!(
        problems.iter().any(|p| p.contains("decision")),
        "{problems:?}"
    );
}

// ---- found while fixing ----

#[tokio::test]
async fn secrets_in_server_errors_do_not_reach_the_review() {
    for error in [
        "connection to postgres://app:Hunter2secret@db/x failed",
        "invalid connection string: Server=db;User Id=sa;Password=Hunter2secret;",
        "ORA-01017 while connecting app/Hunter2secret@db:1521/x",
        "CREATE USER x IDENTIFIED BY \"Hunter2secret\" failed",
        "ALTER ROLE app PASSWORD 'Hunter2secret'",
    ] {
        let server = FakeServer::default().on(None, "SERVERPROPERTY('ServerName')", Err(error));
        let saved = run(&server, &options()).await.to_json();
        assert!(!saved.contains("Hunter2secret"), "{error}");
    }
}

/// `mysql.user` has no column for the rights MariaDB 10.5 split out of SUPER.
#[tokio::test]
async fn newer_mariadb_rights_are_listed() {
    let server = first(
        mysql(),
        None,
        "FROM information_schema.USER_PRIVILEGES",
        Ok(vec![
            vec![s("'ann'@'%'"), s("READ_ONLY ADMIN"), s("YES")],
            vec![s("'ann'@'%'"), s("SELECT"), s("YES")],
            vec![s("'old'@'%'"), s("USAGE"), s("NO")],
        ]),
    );
    let review = run_on(&server, DatabaseType::MariaDb).await;
    let row = find(&review, "'ann'@'%'", "READ_ONLY ADMIN");
    assert!(row.can_grant && row.is_elevated());
    find(&review, "'ann'@'%'", "SELECT");
    assert!(
        !review
            .items
            .iter()
            .any(|i| i.principal == "'old'@'%'" && i.kind == AssignmentKind::Permission)
    );
    let refused = first(
        mysql(),
        None,
        "FROM information_schema.USER_PRIVILEGES",
        Err("denied"),
    );
    assert!(
        run_on(&refused, DatabaseType::MariaDb)
            .await
            .is_incomplete()
    );
}

/// A role nobody holds any more must not turn into an account that was not there before.
#[tokio::test]
async fn a_mysql_role_granted_to_nobody_is_not_an_account() {
    let role = |no_password: i64| {
        let mut server = mysql();
        server.answers.retain(|(_, f, _)| {
            !matches!(*f, "FROM information_schema.COLUMNS" | "FROM mysql.user")
        });
        for (_, names) in server.columns.iter_mut().filter(|(f, _)| *f == "`User`") {
            *names = "User,Host,account_locked,password_expired,no_password";
        }
        let seen = [
            "account_locked",
            "password_expired",
            "authentication_string",
            "Select_priv",
        ];
        server
            .on(
                None,
                "FROM information_schema.COLUMNS",
                Ok(seen.iter().map(|c| vec![s(c)]).collect()),
            )
            .on(
                None,
                "FROM mysql.user",
                Ok(vec![vec![
                    s("idle"),
                    s("%"),
                    s("Y"),
                    s("Y"),
                    n(no_password),
                ]]),
            )
    };
    let is_account = |r: &AccessReview| r.items.iter().any(|i| i.principal == "'idle'@'%'");
    assert!(!is_account(&run_on(&role(1), DatabaseType::MySql).await));
    assert!(is_account(&run_on(&role(0), DatabaseType::MySql).await));
}

/// A revoke script disables accounts instead of dropping them, so the row stays.
#[test]
fn a_disabled_account_is_no_longer_waiting_for_its_revoke() {
    let mut on = item("cat", "CONNECT", Elevation::None);
    on.kind = AssignmentKind::Account;
    on.key = on.compute_key();
    let mut off = on.clone();
    off.flags.insert(AccountFlag::Disabled);
    let mut before = review(vec![on.clone()]);
    record_decision(
        &mut before,
        &[on.key.clone()],
        Decision::Revoke,
        "Lee",
        "",
        AT,
    )
    .unwrap();
    let outstanding = |now: AccessItem| {
        compare_reviews(&before, &review(vec![now]), &[], TODAY).outstanding_revokes
    };
    assert_eq!(outstanding(on.clone()), [on.key.clone()]);
    assert!(outstanding(off).is_empty());
}
