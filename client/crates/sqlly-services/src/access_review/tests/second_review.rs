//! One test or more for each finding of the second review, through the real entry points.

use sqlly_core::connection::{KubePortForward, SshAuth, SshHop, SshTunnelConfig, SsmPortForward};

use super::findings::{also, collect_all, first, position, revoke};
use super::*;

fn named(engine: DatabaseType, name: &str) -> ConnectionProfile {
    let mut p = profile(engine);
    p.name = name.to_string();
    p
}

fn possibly_same(review: &AccessReview) -> usize {
    review
        .warnings
        .iter()
        .filter(|w| matches!(w.message, Notice::PossiblySameServer { .. }))
        .count()
}

fn addresses(review: &AccessReview) -> Vec<&str> {
    review.servers.iter().map(|s| s.address.as_str()).collect()
}

fn decide(review: &mut AccessReview, decision: Decision, which: impl Fn(&AccessItem) -> bool) {
    let keys: Vec<String> = review
        .items
        .iter()
        .filter(|i| which(i))
        .map(|i| i.key.clone())
        .collect();
    record_decision(review, &keys, decision, "Kim", "", AT).expect("something matches");
}

// ---- N1, N2, N10: which connections are one server ----

/// The folder's name is often a person's, so it must go, however Windows or its user writes it,
/// and only that folder.
#[test]
fn a_path_loses_the_home_folder_and_nothing_else() {
    use super::super::collect::without_homes;
    let windows = ["/c/Users/lee".to_string(), r"C:\Users\lee".to_string()];
    for (path, shown) in [
        (r"C:\Users\lee\.kube\config", r"~\.kube\config"),
        (r"c:\users\LEE\.kube\config", r"~\.kube\config"),
        ("C:/Users/lee/.kube/config", "~/.kube/config"),
        (r"C:\Users\leeann\config", r"C:\Users\leeann\config"),
        (r"D:\Users\lee\config", r"D:\Users\lee\config"),
    ] {
        assert_eq!(without_homes(path, &windows), shown, "{path}");
    }
    let share = [String::new(), r"\\files\home\Jörg".to_string()];
    assert_eq!(without_homes(r"\\FILES\home\JÖRG\k", &share), r"~\k");
    let unix = ["/home/lee/".to_string(), String::new()];
    for (path, shown) in [
        ("/home/lee/.kube/config", "~/.kube/config"),
        ("/home/lee", "~"),
        ("/home/leeann/config", "/home/leeann/config"),
        ("/home/Lee/config", "/home/Lee/config"),
        ("/etc/eu.yaml", "/etc/eu.yaml"),
    ] {
        assert_eq!(without_homes(path, &unix), shown, "{path}");
    }
    let service = ["/".to_string(), String::new()];
    assert_eq!(without_homes("/etc/eu.yaml", &service), "/etc/eu.yaml");
}

#[test]
fn an_address_names_the_whole_way_to_the_server() {
    let kube = |config: Option<&str>| {
        let mut p = profile(DatabaseType::MariaDb);
        p.transport.kube = Some(KubePortForward {
            kubeconfig: config.map(str::to_string),
            context: None,
            namespace: "shop".to_string(),
            target_kind: Default::default(),
            target_name: "mariadb-0".to_string(),
            remote_port: 3306,
        });
        server_address(&p)
    };
    assert_ne!(kube(Some("/etc/eu.yaml")), kube(Some("/etc/us.yaml")));
    assert_ne!(kube(None), kube(Some("/etc/us.yaml")));

    let ssm = |region: &str, account: &str| {
        let mut p = profile(DatabaseType::Postgres);
        p.transport.ssm = Some(SsmPortForward {
            target: "ecs:web_1_2".to_string(),
            region: Some(region.to_string()),
            profile: Some(account.to_string()),
            remote_host: None,
        });
        server_address(&p)
    };
    assert_ne!(ssm("eu-west-1", "prod"), ssm("us-east-1", "prod"));
    assert_ne!(ssm("eu-west-1", "prod"), ssm("eu-west-1", "test"));

    let jump = |host: &str| {
        let hop = |host: &str| SshHop {
            host: host.to_string(),
            port: 22,
            username: "someone".to_string(),
            auth: SshAuth::Agent,
        };
        let mut p = profile(DatabaseType::Postgres);
        p.ssh_tunnel = Some(SshTunnelConfig {
            target: hop("10.0.0.5"),
            jump: Some(hop(host)),
            keepalive: Default::default(),
        });
        server_address(&p)
    };
    assert_ne!(jump("bastion-eu"), jump("bastion-us"));
    assert!(!jump("bastion-eu").contains("someone"));

    let azure = |database: &str| {
        let mut p = profile(DatabaseType::AzureSqlDatabase);
        p.database = Some(database.to_string());
        server_address(&p)
    };
    assert_ne!(azure("orders"), azure("billing"));
}

/// Every copy of one chart has the same hostname, port, server id and data folder.
#[tokio::test]
async fn servers_that_only_look_alike_are_both_read() {
    let mariadb = first(
        mysql(),
        None,
        "@@server_id",
        Ok(vec![vec![
            NULL,
            NULL,
            s("mariadb-0 3306 1 /var/lib/mysql/"),
        ]]),
    );
    let oracle_like = first(
        oracle(),
        None,
        "'SERVER_HOST'",
        Ok(vec![vec![NULL, NULL, s("ORCL PDB1 db")]]),
    );
    for (server, engine) in [
        (mariadb, DatabaseType::MariaDb),
        (oracle_like, DatabaseType::Oracle),
    ] {
        let review = collect_all(&server, vec![named(engine, "eu"), named(engine, "us")]).await;
        let [one, two] = addresses(&review)[..] else {
            panic!("{engine:?} skipped a server: {:#?}", review.warnings);
        };
        assert_ne!(one, two);
        assert_eq!(possibly_same(&review), 1);
        assert!(review.items.iter().any(|i| i.server == one));
        assert!(review.items.iter().any(|i| i.server == two));
    }
}

/// A copied data folder brings its server_uuid along, but not the start time.
#[tokio::test]
async fn a_mysql_copy_with_the_same_uuid_is_another_server() {
    let answer = |started: i64| Ok(vec![vec![s("uuid-1 db 3306"), n(started), s("uuid-1")]]);
    let of = |second: i64| {
        let server = first(mysql(), None, "@@server_uuid", answer(1_000));
        first(server, Some("b"), "@@server_uuid", answer(second))
    };
    let targets = || {
        let mut b = named(DatabaseType::MySql, "two");
        b.database = Some("b".to_string());
        vec![named(DatabaseType::MySql, "one"), b]
    };
    assert_eq!(collect_all(&of(1_001), targets()).await.servers.len(), 1);
    assert_eq!(collect_all(&of(5_000), targets()).await.servers.len(), 2);
}

#[tokio::test]
async fn names_and_order_of_connections_do_not_change_an_identity() {
    let server = |database: &'static str, id: &str| (database, id.to_string());
    let fake = [server("a", "7001"), server("b", "7002")].into_iter().fold(
        postgres(),
        |fake, (database, id)| {
            first(
                fake,
                Some(database),
                "pg_control_system",
                Ok(vec![vec![s(&format!("{id} start")), NULL, s(&id)]]),
            )
        },
    );
    let to = |name: &str, database: &str| {
        let mut p = named(DatabaseType::Postgres, name);
        p.database = Some(database.to_string());
        p
    };
    let before = collect_all(&fake, vec![to("one", "a"), to("two", "b")]).await;
    let after = collect_all(&fake, vec![to("renamed", "b"), to("other", "a")]).await;
    assert_eq!(before.servers.len(), 2);
    let set = |r: &AccessReview| -> BTreeSet<String> {
        addresses(r).into_iter().map(str::to_string).collect()
    };
    assert_eq!(set(&before), set(&after));
    let c = compare_reviews(&before, &after, &[], TODAY);
    assert!(c.changes.is_empty(), "{:#?}", c.changes);
    assert_eq!(
        possibly_same(&before),
        0,
        "two proofs that differ settle it"
    );
}

// ---- N3, N4, N9, N11: the revoke script ----

/// ann passed SELECT on to bob, and bob to cat.
async fn passed_on() -> AccessReview {
    let acl = |to: &str, by: &str| vec![s("sales.invoices"), s(to), s("SELECT"), n(1), s(by)];
    let server = also(
        postgres(),
        "SELECT 'schema:' || n.nspname",
        vec![acl("ann", "owner"), acl("bob", "ann"), acl("staff", "bob")],
    );
    run_on(&server, DatabaseType::Postgres).await
}

fn on_invoices(i: &AccessItem) -> bool {
    i.resource_id.as_deref() == Some("sales.invoices")
}

#[tokio::test]
async fn postgres_says_who_else_would_lose_a_right_and_adds_no_cascade() {
    let mut review = passed_on().await;
    decide(&mut review, Decision::Keep, |i| {
        on_invoices(i) && i.principal == "staff"
    });
    let script = revoke(&review, |i| on_invoices(i) && i.principal == "ann");
    let text = &script.text;
    assert!(!text.contains("CASCADE;"), "{text}");
    assert!(text.contains("REVOKE SELECT ON TABLE \"sales\".\"invoices\" FROM \"ann\""));
    let warning = text
        .lines()
        .find(|l| l.starts_with("-- WARNING:"))
        .expect("a warning");
    assert!(warning.contains("staff (marked KEEP by Kim)"), "{warning}");
    assert!(warning.contains("bob (not decided)"), "{warning}");

    let all = revoke(&passed_on().await, on_invoices).text;
    // bob is a superuser, which has a warning of its own. Nobody else loses anything.
    assert_eq!(all.matches("WARNING").count(), 1, "{all}");
    assert!(all.contains("--   bob: SELECT on sales.invoices"), "{all}");
    assert!(!all.contains("CASCADE;"), "{all}");
    assert!(position(&all, "FROM \"staff\"") < position(&all, "FROM \"ann\""));
}

fn schema_grant(to: &str, state: &str, by: &str) -> Vec<CellValue> {
    vec![
        s(to),
        s(state),
        s("UPDATE"),
        s("SCHEMA"),
        s("dbo"),
        NULL,
        NULL,
        s(by),
        NULL,
    ]
}

const DATABASE_GRANTS: &str =
    "FROM sys.database_permissions pe JOIN sys.database_principals gp ON pe.grantee";

#[tokio::test]
async fn sql_server_cascades_only_when_nobody_else_loses_anything() {
    let grantable = |to: &str, by: &str| schema_grant(to, "GRANT_WITH_GRANT_OPTION", by);
    let alone = also(
        complete_sql_server(),
        DATABASE_GRANTS,
        vec![grantable("ann", "dbo")],
    );
    let review = run(&alone, &options()).await;
    let text = revoke(&review, |i| i.entitlement == "UPDATE").text;
    assert!(
        text.contains("REVOKE UPDATE ON SCHEMA::[dbo] FROM [ann] CASCADE AS [dbo];"),
        "{text}"
    );
    assert!(text.contains("nobody else who would lose it"), "{text}");

    let shared = also(
        alone,
        DATABASE_GRANTS,
        vec![schema_grant("ghost", "GRANT", "ann")],
    );
    let mut review = run(&shared, &options()).await;
    decide(&mut review, Decision::Keep, |i| {
        i.entitlement == "UPDATE" && i.principal == "ghost"
    });
    let text = revoke(&review, |i| {
        i.entitlement == "UPDATE" && i.principal == "ann"
    })
    .text;
    assert!(
        text.contains("REVOKE UPDATE ON SCHEMA::[dbo] FROM [ann] AS [dbo];"),
        "{text}"
    );
    assert!(text.contains("ghost (marked KEEP by Kim)"), "{text}");
}

#[tokio::test]
async fn oracle_rights_somebody_keeps_are_not_taken_with_their_grantors() {
    let row = |to: &str, by: &str| vec![s(to), s("HR"), s("RATES"), s("SELECT"), s("YES"), s(by)];
    let server = also(
        oracle(),
        "FROM DBA_TAB_PRIVS",
        vec![row("BOB", "HR"), row("CLEO", "BOB")],
    );
    let mut review = run_on(&server, DatabaseType::Oracle).await;
    let on_rates = |i: &AccessItem| i.resource.as_deref() == Some("HR.RATES");
    decide(&mut review, Decision::Keep, |i| {
        on_rates(i) && i.principal == "CLEO"
    });
    let script = revoke(&review, |i| on_rates(i) && i.principal == "BOB");
    assert_eq!(
        (script.statements, script.by_hand),
        (0, 1),
        "{}",
        script.text
    );
    assert!(script.text.contains("CLEO (marked KEEP by Kim)"));

    let both = revoke(&review, on_rates).text;
    assert!(both.contains("Sign in as BOB and run"), "{both}");
}

/// The collector gets its access through a role; that role's rights go last as well.
#[tokio::test]
async fn the_collecting_accounts_own_access_comes_last() {
    let server = also(
        postgres(),
        "rolinherit, rolcanlogin",
        vec![
            vec![s("dba"), n(0), n(1), n(1), n(0), NULL],
            vec![s("admins"), n(0), n(1), n(0), n(0), NULL],
        ],
    );
    let server = also(
        server,
        "FROM pg_catalog.pg_auth_members",
        vec![vec![s("admins"), s("dba"), n(0), n(1), n(1)]],
    );
    let server = also(
        server,
        "SELECT 'schema:' || n.nspname",
        vec![vec![
            s("sales.orders"),
            s("admins"),
            s("SELECT"),
            n(0),
            s("ann"),
        ]],
    );
    let review = run_on(&server, DatabaseType::Postgres).await;
    let text = revoke(&review, |i| {
        ["dba", "admins", "staff", "ann"].contains(&i.principal.as_str())
            && i.kind != AssignmentKind::Ownership
    })
    .text;
    let last = position(&text, "LAST: access of the account that collected");
    assert!(text[last..].contains("DIFFERENT administrator"));
    for own in ["FROM \"dba\"", "FROM \"admins\"", "ALTER ROLE \"dba\""] {
        assert!(position(&text, own) > last, "{own} in {text}");
    }
    for other in ["FROM \"staff\"", "ALTER ROLE \"ann\""] {
        assert!(position(&text, other) < last, "{other} in {text}");
    }
}

#[tokio::test]
async fn an_account_that_still_gets_in_through_a_role_is_not_called_blocked() {
    // boss is in db_owner and has no CONNECT of its own, as after running a revoke script.
    let server = also(
        complete_sql_server(),
        "FROM sys.database_principals dp LEFT JOIN",
        vec![vec![
            s("boss"),
            s("S"),
            s("INSTANCE"),
            s("dbo"),
            s("0x07"),
            s("boss"),
            n(0),
        ]],
    );
    let bare = run(&server, &options()).await;
    assert!(find(&bare, "boss", "CONNECT").has_flag(AccountFlag::CannotConnect));

    let server = also(
        server,
        "FROM sys.database_role_members",
        vec![vec![s("db_owner"), s("boss")]],
    );
    let mut before = run(&server, &options()).await;
    let row = find(&before, "boss", "CONNECT").clone();
    assert!(!row.has_flag(AccountFlag::CannotConnect));
    assert!(row.connects_through.iter().any(|r| r.right == "db_owner"));

    let only_connect = revoke(&before, |i| i.key == row.key).text;
    assert!(
        only_connect.contains("ALTER ROLE [db_owner] DROP MEMBER [boss];"),
        "{only_connect}"
    );
    let both = revoke(&before, |i| i.principal == "boss" && i.database.is_some());
    assert!(!both.text.contains("can still connect"), "{}", both.text);

    decide(&mut before, Decision::Revoke, |i| i.key == row.key);
    let c = compare_reviews(&before, &before.clone(), &[], TODAY);
    assert_eq!(c.outstanding_revokes, [row.key]);
}

#[tokio::test]
async fn every_script_says_that_open_sessions_stay() {
    for (server, engine, view) in [
        (
            complete_sql_server(),
            DatabaseType::SqlServer,
            "sys.dm_exec_sessions",
        ),
        (postgres(), DatabaseType::Postgres, "pg_stat_activity"),
        (
            mysql(),
            DatabaseType::MySql,
            "information_schema.PROCESSLIST",
        ),
        (oracle(), DatabaseType::Oracle, "V$SESSION"),
    ] {
        let review = run_on(&server, engine).await;
        let text = revoke(&review, |i| i.kind == AssignmentKind::Account).text;
        assert!(text.contains("does not end the sessions it has open"));
        assert!(text.contains(view), "{engine:?}: {text}");
    }
}

// ---- N5: what Excel does to a sheet ----

/// Changes cells of the row of one account, and writes the file with this separator.
fn excel(sheet: &str, delimiter: u8, principal: &str, changes: &[(&str, &str)]) -> String {
    let mut reader = csv::Reader::from_reader(sheet.as_bytes());
    let header = reader.headers().unwrap().clone();
    let at = |name: &str| header.iter().position(|h| h == name).expect("column");
    let mut out = csv::WriterBuilder::new()
        .delimiter(delimiter)
        .from_writer(Vec::new());
    out.write_record(&header).unwrap();
    for record in reader.records() {
        let mut row: Vec<String> = record.unwrap().iter().map(str::to_string).collect();
        if row[at("principal")] == principal {
            for (name, value) in changes {
                row[at(name)] = (*value).to_string();
            }
        }
        out.write_record(&row).unwrap();
    }
    String::from_utf8(out.into_inner().unwrap()).unwrap()
}

fn numbers_and_names() -> AccessReview {
    review(
        ["00123", "true", "MAR1", "jürgen", "ann"]
            .map(|p| item(p, "reader", Elevation::None))
            .into(),
    )
}

const KEEP: [(&str, &str); 2] = [("decision", "keep"), ("reviewer", "Lee")];

#[test]
fn a_sheet_saved_by_excel_is_read_in_every_shape_it_has() {
    let fresh = numbers_and_names();
    let sheet = decision_sheet_csv(&fresh, None);
    assert!(sheet.starts_with('\u{feff}'), "or Excel misreads the names");

    let filled = excel(&sheet, b';', "jürgen", &KEEP);
    let regional: Vec<u8> = filled
        .chars()
        .map(|c| u8::try_from(u32::from(c)).expect("in Latin-1"))
        .collect();
    let utf16: Vec<u8> = std::iter::once(0xFEFF)
        .chain(excel(&sheet, b'\t', "jürgen", &KEEP).encode_utf16())
        .flat_map(u16::to_le_bytes)
        .collect();
    let marked = format!("sep=;\r\n{filled}").into_bytes();
    for bytes in [filled.into_bytes(), regional, utf16, marked] {
        let mut r = fresh.clone();
        let import = apply_decision_sheet(&mut r, &bytes, "", false, AT).unwrap();
        assert_eq!((import.applied, import.questions.len()), (1, 0));
    }

    for (name, changed) in [("00123", "123"), ("true", "WAHR"), ("MAR1", "01-Mar")] {
        let mut r = fresh.clone();
        let mut cells = KEEP.to_vec();
        cells.push(("principal", changed));
        let saved = excel(&sheet, b',', name, &cells);
        assert_eq!(import(&mut r, &saved, ""), Ok(1), "{name}");
        let key = &r.decisions[0].items[0];
        assert_eq!(r.item(key).unwrap().principal, name);
    }
}

#[test]
fn a_different_row_is_still_refused_and_the_error_says_what_to_do() {
    let mut r = numbers_and_names();
    let sheet = decision_sheet_csv(&r, None);
    for other in ["124", "ann", "jurgen"] {
        let mut cells = KEEP.to_vec();
        cells.push(("principal", other));
        let error = import(&mut r, &excel(&sheet, b',', "00123", &cells), "")
            .unwrap_err()
            .to_string();
        assert!(error.contains("export the spreadsheet again"), "{error}");
    }
    // A workbook is not a CSV file.
    let error = apply_decision_sheet(&mut r, b"PK\x03\x04...", "", false, AT).unwrap_err();
    assert!(error.to_string().contains("CSV UTF-8"), "{error}");

    // 123 could be either of two accounts, so a person has to say.
    let mut twins = review(
        ["00123", "0123"]
            .map(|p| item(p, "reader", Elevation::None))
            .into(),
    );
    let sheet = decision_sheet_csv(&twins, None);
    let mut cells = KEEP.to_vec();
    cells.push(("principal", "123"));
    let error = import(&mut twins, &excel(&sheet, b',', "00123", &cells), "").unwrap_err();
    assert!(error.to_string().contains("fits both"), "{error}");
    assert!(r.decisions.is_empty() && twins.decisions.is_empty());
}

#[test]
fn a_note_only_excel_changed_is_a_question_and_not_a_decision() {
    let mut r = numbers_and_names();
    let key = [r.items[0].key.clone()];
    record_decision(&mut r, &key, Decision::Keep, "Lee", "0042", AT).unwrap();
    let name = r.items[0].principal.clone();
    let saved = excel(
        &decision_sheet_csv(&r, None),
        b',',
        &name,
        &[("note", "42")],
    );

    let asked = apply_decision_sheet(&mut r, saved.as_bytes(), "", false, AT).unwrap();
    assert_eq!(asked.applied, 0);
    assert_eq!(asked.questions.len(), 1);
    assert_eq!(asked.questions[0].recorded.1, "0042");
    assert_eq!(asked.questions[0].in_sheet.1, "42");
    assert_eq!(r.decisions.len(), 1);

    let taken = apply_decision_sheet(&mut r, saved.as_bytes(), "", true, AT).unwrap();
    assert_eq!((taken.applied, taken.questions.len()), (1, 0));
    assert_eq!(r.decisions[1].note, "42");

    let real = excel(
        &decision_sheet_csv(&r, None),
        b',',
        &name,
        &[("note", "left")],
    );
    assert_eq!(import(&mut r, &real, ""), Ok(1));
}

// ---- N7, N8, N12 ----

#[test]
fn a_file_from_an_earlier_build_is_refused_by_name() {
    let mut value: serde_json::Value = serde_json::from_str(&review(vec![]).to_json()).unwrap();
    value["format_version"] = serde_json::json!(1);
    let refused = AccessReview::from_json(&value.to_string()).unwrap_err();
    assert_eq!(refused, ReviewFileError::OlderFormat { version: 1 });
    assert!(refused.to_string().contains("ollect"), "{refused}");
}

/// Oracle opens such an account again after PASSWORD_LOCK_TIME, without anyone doing anything.
#[tokio::test]
async fn an_account_locked_for_a_while_is_not_shut_out() {
    let status = |status: &'static str| {
        also(
            oracle(),
            "ACCOUNT_STATUS, COMMON, ORACLE_MAINTAINED FROM DBA_USERS",
            vec![vec![s("TEMP"), s(status), s("NO"), s("N")]],
        )
    };
    let mut before = run_on(&status("OPEN"), DatabaseType::Oracle).await;
    let key = find(&before, "TEMP", "CONNECT").key.clone();
    decide(&mut before, Decision::Revoke, |i| i.key == key);

    let timed = run_on(&status("LOCKED(TIMED)"), DatabaseType::Oracle).await;
    let row = find(&timed, "TEMP", "CONNECT");
    assert!(!row.has_flag(AccountFlag::Disabled));
    assert!(row.has_flag(AccountFlag::TemporarilyLocked));
    let c = compare_reviews(&before, &timed, &[], TODAY);
    assert_eq!(c.outstanding_revokes, [key]);

    let locked = run_on(&status("LOCKED"), DatabaseType::Oracle).await;
    assert!(find(&locked, "TEMP", "CONNECT").has_flag(AccountFlag::Disabled));
    let c = compare_reviews(&before, &locked, &[], TODAY);
    assert!(c.outstanding_revokes.is_empty());
}

#[test]
fn macos_companion_files_are_not_unlisted_evidence() {
    let manifest = build_evidence_pack(&review(vec![]), None, None, AT)
        .files
        .into_iter()
        .find(|f| f.name == MANIFEST)
        .unwrap()
        .contents;
    let present = [
        "report.html",
        "._report.html",
        "._manifest.json",
        "._x",
        "x",
    ];
    let found = unlisted_files(&manifest, &present.map(str::to_string));
    let names: Vec<&str> = found.iter().filter_map(|f| f.split(':').next()).collect();
    assert_eq!(names, ["._x", "x"]);
}

#[test]
fn files_the_system_leaves_behind_are_known_in_any_case() {
    for name in [
        ".DS_Store",
        "Thumbs.db",
        "THUMBS.DB",
        "desktop.ini",
        "Desktop.ini",
    ] {
        assert!(left_by_the_system(name), "{name}");
        assert!(
            unlisted_files("{}", &[name.to_string()]).is_empty(),
            "{name}"
        );
    }
    assert!(!left_by_the_system("desktop.ini.csv"));
}

// ---- limits, acceptance, and what is only stated ----

const ALL_KINDS: [GapKind; 6] = GapKind::ALL;

#[tokio::test]
async fn a_limit_ends_incomplete_until_someone_accepts_it_for_this_review() {
    let mut r = run(&complete_sql_server(), &options()).await;
    let kinds: Vec<GapKind> = r.open_gaps().iter().map(|g| g.kind).collect();
    assert_eq!(kinds, [GapKind::UnverifiedGroups]);
    assert!(r.is_incomplete());
    assert_eq!(
        accept_gaps(&mut r, &ALL_KINDS, &[], " ", "", AT),
        Err(AcceptError::NoName)
    );
    assert_eq!(
        accept_gaps(&mut r, &[GapKind::SystemDatabases], &[], "Lee", "", AT),
        Err(AcceptError::NothingOpen)
    );
    assert_eq!(
        accept_gaps(
            &mut r,
            &ALL_KINDS,
            &[],
            "Lee",
            "checked in the directory",
            AT
        ),
        Ok(vec![GapKind::UnverifiedGroups])
    );
    assert!(!r.is_incomplete());
    let (_, integrity) = AccessReview::from_json(&r.to_json()).unwrap();
    assert!(integrity.is_intact());
    let mut edited = r.clone();
    edited.acceptances[0].accepted_by = "Someone else".to_string();
    let (_, integrity) = AccessReview::from_json(&edited.to_json()).unwrap();
    assert!(!integrity.is_intact());

    let pack = build_evidence_pack(&r, None, None, AT);
    let file = |name: &str| &pack.files.iter().find(|f| f.name == name).unwrap().contents;
    let report = file("report.html");
    let said = position(report, "Limits accepted by Lee");
    assert!(report.contains("checked in the directory"));
    assert!(said < position(report, "What this review does not cover"));
    assert!(file("completeness.csv").contains("Lee on"));

    // Dropping the record from the file does not go unnoticed.
    let mut cut = r.clone();
    cut.acceptances.clear();
    let cut = cut.to_json();
    let manifest = file(MANIFEST).replace(
        &sha256_hex(file("review.json").as_bytes()),
        &sha256_hex(cut.as_bytes()),
    );
    let read = |name: &str| {
        Ok(if name == "review.json" {
            cut.clone().into_bytes()
        } else {
            file(name).clone().into_bytes()
        })
    };
    let problems = verify_manifest(&manifest, &read).unwrap();
    assert!(
        problems.iter().any(|p| p.contains("accepted limits")),
        "{problems:?}"
    );

    // The next review starts without it.
    let next = run(&complete_sql_server(), &options()).await;
    compare_reviews(&r, &next, &[], TODAY);
    assert!(next.is_incomplete());
}

#[tokio::test]
async fn something_unread_cannot_be_accepted_away() {
    let mut r = run(&sql_server(), &options()).await;
    assert!(r.has_unread());
    let _ = accept_gaps(&mut r, &ALL_KINDS, &[], "Lee", "", AT);
    assert!(r.is_incomplete());
}

/// `master` as a new server has it, plus one right somebody added there.
fn with_master() -> FakeServer {
    let server = also(
        complete_sql_server(),
        "FROM sys.databases ORDER BY name",
        vec![vec![s("master"), s("ONLINE"), n(1), s("sa"), n(1), n(1)]],
    );
    let server = first(
        server,
        Some("master"),
        "FROM sys.database_principals dp LEFT JOIN",
        Ok(vec![
            vec![
                s("ann"),
                s("S"),
                s("INSTANCE"),
                s("dbo"),
                s("0x01"),
                s("ann"),
                n(0),
            ],
            vec![
                s("##MS_PolicyEventProcessingLogin##"),
                s("S"),
                s("INSTANCE"),
                s("dbo"),
                s("0x0A"),
                s("##MS_PolicyEventProcessingLogin##"),
                n(0),
            ],
            vec![s("public"), s("R"), s("NONE"), NULL, NULL, NULL, n(0)],
        ]),
    );
    first(
        server,
        Some("master"),
        DATABASE_GRANTS,
        Ok(vec![
            vec![
                s("ann"),
                s("GRANT"),
                s("CONNECT"),
                s("DATABASE"),
                NULL,
                NULL,
                NULL,
                s("dbo"),
                NULL,
            ],
            vec![
                s("##MS_PolicyEventProcessingLogin##"),
                s("GRANT"),
                s("CONNECT"),
                s("DATABASE"),
                NULL,
                NULL,
                NULL,
                s("dbo"),
                NULL,
            ],
            vec![
                s("public"),
                s("GRANT"),
                s("SELECT"),
                s("SCHEMA"),
                s("dbo"),
                NULL,
                NULL,
                s("dbo"),
                NULL,
            ],
        ]),
    )
}

/// Names SQL Server ships can still be given access it does not ship with.
#[tokio::test]
async fn access_added_for_built_in_names_is_listed() {
    let permission = |who: &str, right: &str, object: &str| {
        vec![
            s(who),
            s("GRANT"),
            s(right),
            s("OBJECT_OR_COLUMN"),
            s("dbo"),
            s(object),
            NULL,
            s("dbo"),
            NULL,
        ]
    };
    let server = first(
        with_master(),
        Some("master"),
        "FROM sys.database_principals dp LEFT JOIN",
        Ok(["guest", "dbo", "public", "db_owner"]
            .map(|p| {
                let kind = if p == "guest" || p == "dbo" { "S" } else { "R" };
                vec![s(p), s(kind), s("NONE"), s("dbo"), s("0x00"), NULL, n(0)]
            })
            .into()),
    );
    let server = first(
        server,
        Some("master"),
        "FROM sys.database_role_members",
        Ok(vec![
            vec![s("db_owner"), s("dbo")],
            vec![s("db_owner"), s("guest")],
        ]),
    );
    let server = first(
        server,
        Some("master"),
        DATABASE_GRANTS,
        Ok(vec![
            permission("public", "SELECT", "spt_values"),
            permission("public", "EXECUTE", "sp_start_job"),
            permission("guest", "SELECT", "spt_values"),
        ]),
    );
    let server = first(
        server,
        None,
        "WHERE is_ms_shipped = 1",
        Ok(vec![vec![s("dbo.spt_values")], vec![s("dbo.sp_start_job")]]),
    );
    let review = run(&server, &options()).await;
    let listed: Vec<(&str, String)> = review
        .items
        .iter()
        .filter(|i| i.database.as_deref() == Some("master"))
        .filter(|i| i.kind != AssignmentKind::Account)
        .map(|i| (i.principal.as_str(), i.describe()))
        .collect();
    let has = |who: &str, what: &str| listed.iter().any(|(p, d)| *p == who && d.contains(what));
    assert!(has("guest", "db_owner"), "{listed:?}");
    assert!(has("public", "sp_start_job"), "{listed:?}");
    assert!(has("guest", "spt_values"), "{listed:?}");
    assert!(!has("dbo", "db_owner"), "{listed:?}");
    assert!(!has("public", "spt_values"), "{listed:?}");
}

#[tokio::test]
async fn system_databases_are_read_unless_left_out() {
    let review = run(&with_master(), &options()).await;
    assert!(
        review.scope(ADDRESS, Some("master")).is_some(),
        "{:#?}",
        review.scopes
    );
    assert!(
        !review
            .all_gaps()
            .iter()
            .any(|g| g.kind == GapKind::SystemDatabases)
    );
    let in_master: Vec<&str> = review
        .items
        .iter()
        .filter(|i| i.database.as_deref() == Some("master"))
        .map(|i| i.principal.as_str())
        .collect();
    assert!(
        in_master.contains(&"public"),
        "added by hand: {in_master:?}"
    );
    assert!(in_master.contains(&"ann"));
    assert!(!in_master.iter().any(|p| p.starts_with("##MS_")));
    assert!(
        review
            .built_in
            .iter()
            .any(|b| b.principal.starts_with("##MS_"))
    );

    let skipping = CollectOptions {
        skip_system_databases: true,
        ..options()
    };
    let mut review = run(&with_master(), &skipping).await;
    assert!(review.scope(ADDRESS, Some("master")).is_none());
    assert!(
        review
            .open_gaps()
            .iter()
            .any(|g| g.kind == GapKind::SystemDatabases)
    );
    accept_gaps(&mut review, &ALL_KINDS, &[], "Lee", "", AT).unwrap();
    assert!(!review.is_incomplete());
}

/// What no query can answer is stated, and does not make every run on an engine incomplete.
#[tokio::test]
async fn a_plain_run_on_each_engine_is_complete_and_states_its_boundaries() {
    let mut no_groups = complete_sql_server();
    for (_, fragment, answer) in &mut no_groups.answers {
        if let Ok(rows) = answer
            && !fragment.starts_with("@acctname")
        {
            rows.retain(|row| !row.contains(&s("CORP\\Finance")));
        }
    }
    for (server, engine) in [
        (no_groups, DatabaseType::SqlServer),
        (postgres(), DatabaseType::Postgres),
        (mysql(), DatabaseType::MySql),
        (oracle(), DatabaseType::Oracle),
    ] {
        let review = run_on(&server, engine).await;
        assert!(
            !review.is_incomplete(),
            "{engine:?}: {:#?} {:#?}",
            review.scopes,
            review.open_gaps()
        );
        let stated = |r: &AccessReview| {
            r.warnings
                .iter()
                .any(|w| w.level == WarningLevel::NotCovered)
        };
        assert!(stated(&review) || engine == DatabaseType::Oracle);
        if engine == DatabaseType::Oracle {
            assert!(review.warnings.iter().any(
                |w| w.message == Notice::OracleOsGroups && w.level == WarningLevel::NotCovered
            ));
            let pack = build_evidence_pack(&review, None, None, AT);
            let report = &pack
                .files
                .iter()
                .find(|f| f.name == "report.html")
                .unwrap()
                .contents;
            assert!(position(report, "OSDBA") > position(report, "does not cover"));
        }
    }
}

#[tokio::test]
async fn a_right_added_to_public_on_a_built_in_object_shows_in_the_comparison() {
    const PUBLIC: &str = "WHERE GRANTEE = 'PUBLIC' AND OWNER IN";
    let before = run_on(&oracle(), DatabaseType::Oracle).await;
    assert_eq!(before.built_in.len(), 1);
    assert!(
        before
            .warnings
            .iter()
            .any(|w| matches!(&w.message, Notice::BuiltInRights { count } if count == "1"))
    );
    let added = also(
        oracle(),
        PUBLIC,
        vec![vec![s("GRANT"), s("EXECUTE"), s("SYS.UTL_FILE")]],
    );
    let after = run_on(&added, DatabaseType::Oracle).await;
    let c = compare_reviews(&before, &after, &[], TODAY);
    let [change] = &c.changes[..] else {
        panic!("{:#?}", c.changes)
    };
    assert_eq!(change.kind, ChangeKind::Added);
    assert_eq!(change.resource.as_deref(), Some("SYS.UTL_FILE"));
    assert_eq!(c.unexpected(&[ChangeKind::Added]).len(), 1);

    // Unread is not removed, and is a limit somebody has to decide on.
    let denied = first(oracle(), None, PUBLIC, Err("ORA-00942"));
    let unread = run_on(&denied, DatabaseType::Oracle).await;
    assert!(
        unread
            .open_gaps()
            .iter()
            .any(|g| g.kind == GapKind::UnlistedRights)
    );
    let c = compare_reviews(&after, &unread, &[], TODAY);
    assert_eq!(c.count(ChangeKind::Removed), 0, "{:#?}", c.changes);
}

#[tokio::test]
async fn a_cloud_providers_own_database_is_stated_and_not_a_gap() {
    let row = |name: &str, access: i64| vec![s(name), s("ONLINE"), n(access), s("ann"), n(0), n(1)];
    const LIST: &str = "FROM pg_catalog.pg_database WHERE datname <>";
    let rds = also(postgres(), LIST, vec![row("rdsadmin", 0)]);
    let review = run_on(&rds, DatabaseType::Postgres).await;
    assert!(!review.is_incomplete(), "{:#?}", review.scopes);
    assert!(
        review
            .warnings
            .iter()
            .any(|w| matches!(w.message, Notice::ProviderDatabases { .. }))
    );
    let own = also(postgres(), LIST, vec![row("payroll", 0)]);
    assert!(run_on(&own, DatabaseType::Postgres).await.is_incomplete());
}

#[tokio::test]
async fn proxy_accounts_are_access() {
    let mysql = first(
        mysql(),
        None,
        "FROM mysql.proxies_priv",
        Ok(vec![
            vec![s("root"), s("localhost"), s(""), s(""), n(1)],
            vec![s("ann"), s("%"), s("dba"), s("%"), n(0)],
        ]),
    );
    let review = run_on(&mysql, DatabaseType::MySql).await;
    assert!(find(&review, "'ann'@'%'", "PROXY").is_elevated());
    assert!(!review.items.iter().any(|i| i.principal.contains("root")));

    let oracle = first(
        oracle(),
        None,
        "FROM DBA_PROXIES",
        Ok(vec![vec![
            s("ANN"),
            s("GRANT"),
            s("CONNECT THROUGH"),
            s("account"),
            s("HR"),
        ]]),
    );
    let review = run_on(&oracle, DatabaseType::Oracle).await;
    assert!(find(&review, "ANN", "CONNECT THROUGH").is_elevated());
}

/// Accepting a limit also settles what the comparison cannot confirm because of it, and nothing
/// else.
#[tokio::test]
async fn an_accepted_limit_does_not_come_back_through_the_comparison() {
    let before = run(&with_master(), &options()).await;
    let skipping = CollectOptions {
        skip_system_databases: true,
        ..options()
    };
    let mut after = run(&with_master(), &skipping).await;
    after.groups[0].members.retain(|m| m.name != "CORP\\lee");
    after.seal();
    let c = compare_reviews(&before, &after, &[], TODAY);
    assert!(
        c.count(ChangeKind::UnconfirmedRemoval) > 1,
        "{:#?}",
        c.changes
    );
    assert!(c.has_unconfirmed(&after));
    accept_gaps(&mut after, &[GapKind::SystemDatabases], &[], "Lee", "", AT).unwrap();
    assert!(c.has_unconfirmed(&after), "the group is still open");
    accept_gaps(&mut after, &[GapKind::UnverifiedGroups], &[], "Lee", "", AT).unwrap();
    assert!(!c.has_unconfirmed(&after));

    // A database that is missing for another reason stays open.
    after
        .scopes
        .retain(|s| s.database.as_deref() != Some("Sales"));
    after
        .items
        .retain(|i| i.database.as_deref() != Some("Sales"));
    let c = compare_reviews(&before, &after, &[], TODAY);
    assert!(c.has_unconfirmed(&after));
}

/// A review only reads, and the evidence folder hands auditors these statements to run again.
#[tokio::test]
async fn every_statement_of_a_collection_is_a_read() {
    use sqlly_intel::query::safety::classify_select_only_for;

    for (engine, server) in [
        (DatabaseType::SqlServer, complete_sql_server()),
        (DatabaseType::Postgres, postgres()),
        (DatabaseType::MySql, mysql()),
        (DatabaseType::MariaDb, mysql()),
        (DatabaseType::Oracle, oracle()),
    ] {
        run_on(&server, engine).await;
        let asked = server.asked.into_inner().unwrap();
        assert!(asked.len() > 10, "{engine:?} asked {} times", asked.len());
        for sql in asked {
            // Asking Active Directory who is in a group takes a procedure, which changes nothing.
            if sql.starts_with("EXEC master.sys.xp_logininfo @acctname = N'") {
                assert_eq!(engine, DatabaseType::SqlServer);
                continue;
            }
            let verdict = classify_select_only_for(engine, &sql);
            assert!(
                verdict.select_only,
                "{engine:?} {:?}: {sql}",
                verdict.reason
            );
        }
    }
}

const FINANCE: &str = "@acctname = N'CORP\\Finance'";
const REFUSED: &str = "Msg 15404: Could not obtain information about 'CORP\\Finance'";

/// Finance is an administrator of the server, and nobody can say who is in it.
fn with_unread_administrators() -> FakeServer {
    let server = first(complete_sql_server(), None, FINANCE, Err(REFUSED));
    also(
        server,
        "FROM sys.server_role_members",
        vec![vec![s("sysadmin"), s("CORP\\Finance")]],
    )
}

#[tokio::test]
async fn an_unread_group_is_a_limit_of_its_own() {
    let mut r = run(&with_unread_administrators(), &options()).await;
    let place = format!("{ADDRESS} / CORP\\Finance");
    let gaps = r.open_gaps();
    assert_eq!(gaps.len(), 1, "{gaps:#?}");
    assert_eq!(gaps[0].kind, GapKind::UnreadGroups);
    assert_eq!(gaps[0].place(), place);
    let said = english(&gaps[0].reasons);
    assert!(said.contains("anyone could be"), "{said}");
    assert!(
        said.contains(&format!("full control of {ADDRESS}")),
        "{said}"
    );
    assert!(said.contains("15404"), "{said}");
    assert!(r.is_incomplete() && !r.has_unread());

    assert_eq!(
        accept_gaps(&mut r, &[GapKind::UnverifiedGroups], &[], "Lee", "", AT),
        Err(AcceptError::NothingOpen)
    );
    // Not as a kind either: somebody has to say which group.
    assert_eq!(
        accept_gaps(&mut r, &ALL_KINDS, &[], "Lee", "", AT),
        Err(AcceptError::NothingOpen)
    );
    let typed = format!("{ADDRESS} / CORP\\Finance");
    accept_gaps(&mut r, &[], &[typed], "Lee", "looked it up", AT).unwrap();
    assert!(!r.is_incomplete());
    assert_eq!(r.acceptances[0].groups, std::slice::from_ref(&place));
    let (_, integrity) = AccessReview::from_json(&r.to_json()).unwrap();
    assert!(integrity.is_intact());

    let pack = build_evidence_pack(&r, None, None, AT);
    let file = |name: &str| &pack.files.iter().find(|f| f.name == name).unwrap().contents;
    assert!(file("report.html").contains(&format!("unread-groups ({place})")));
    let row = file("completeness.csv")
        .lines()
        .find(|l| l.contains("group not_expanded"))
        .unwrap()
        .to_string();
    assert!(row.contains("15404") && row.contains("Lee on"), "{row}");

    // The record names the groups, so another one is not covered, and naming one afterwards shows.
    let mut other = r.clone();
    let mut group = other.groups[0].clone();
    group.group = "CORP\\Ops".to_string();
    other.groups.push(group);
    assert!(other.is_incomplete());
    other.acceptances[0]
        .groups
        .push(format!("{ADDRESS} / CORP\\Ops"));
    assert!(!verify_acceptances(&other));
}

#[tokio::test]
async fn a_partly_read_group_lists_who_was_read() {
    let server = first(
        complete_sql_server(),
        None,
        "@acctname = N'CORP\\Interns'",
        Err("Msg 15404"),
    );
    let r = run(&server, &options()).await;
    let group = r.group(ADDRESS, "CORP\\Finance").unwrap();
    assert_eq!(group.status, GroupStatus::Partial);
    assert!(group.people().any(|m| m.name == "CORP\\lee"));
    let gaps = r.open_gaps();
    assert_eq!(gaps[0].kind, GapKind::UnreadGroups);
    assert!(english(&gaps[0].reasons).contains("Only some members"));
    let pack = build_evidence_pack(&r, None, None, AT);
    let report = &pack.files.iter().find(|f| f.name == "report.html").unwrap();
    assert!(
        report
            .contents
            .contains("CORP\\lee; others could not be read")
    );
}

#[tokio::test]
async fn members_of_an_unread_group_are_neither_gone_nor_unchanged() {
    let not_compared = |c: &Comparison| {
        c.notes.iter().any(
            |n| matches!(n, Notice::GroupNotCompared { group, .. } if group == "CORP\\Finance"),
        )
    };
    let before = run(&complete_sql_server(), &options()).await;
    let mut after = run(
        &first(complete_sql_server(), None, FINANCE, Err(REFUSED)),
        &options(),
    )
    .await;
    let c = compare_reviews(&before, &after, &[], TODAY);
    assert_eq!(c.count(ChangeKind::MemberRemoved), 0);
    assert!(
        c.changes
            .iter()
            .any(|x| x.kind == ChangeKind::UnconfirmedRemoval && x.principal == "CORP\\lee")
    );
    assert!(not_compared(&c));
    assert!(c.has_unconfirmed(&after));
    let _ = accept_gaps(&mut after, &[GapKind::UnverifiedGroups], &[], "Lee", "", AT);
    assert!(c.has_unconfirmed(&after));
    let finance = format!("{ADDRESS} / CORP\\Finance");
    accept_gaps(&mut after, &[], &[finance], "Lee", "", AT).unwrap();
    assert!(!c.has_unconfirmed(&after));

    // Unread both times: nothing differs, and that is not the same as nothing changed.
    let c = compare_reviews(&after, &after, &[], TODAY);
    assert!(c.changes.is_empty() && not_compared(&c));
}

#[tokio::test]
async fn a_disabled_unread_group_is_described_as_such() {
    let mut r = run(&with_unread_administrators(), &options()).await;
    let row = r
        .items
        .iter_mut()
        .find(|i| {
            i.principal == "CORP\\Finance" && i.entitlement == "CONNECT" && i.database.is_none()
        })
        .expect("its login");
    row.flags.insert(AccountFlag::Disabled);
    let said = english(&r.open_gaps()[0].reasons);
    assert!(said.contains("disabled or denied login"), "{said}");
}

/// Locking `root` or `sa` is a mistake anybody can make in a long list.
#[tokio::test]
async fn a_script_says_first_when_it_hits_an_administrator() {
    const SAID: &str = "takes access from built-in or administrator accounts";
    let root = also(
        mysql(),
        "FROM mysql.user",
        vec![vec![
            s("root"),
            s("localhost"),
            s("N"),
            NULL,
            s("N"),
            s("N"),
        ]],
    );
    let system = also(
        oracle(),
        "ACCOUNT_STATUS, COMMON, ORACLE_MAINTAINED FROM DBA_USERS",
        vec![vec![s("SYSTEM"), s("OPEN"), s("NO"), s("Y")]],
    );
    for (engine, server, name) in [
        (DatabaseType::MySql, root, "'root'@'localhost'"),
        (DatabaseType::Oracle, system, "SYSTEM"),
        // An administrator by what it may do, not by its name.
        (DatabaseType::SqlServer, complete_sql_server(), "old_app"),
    ] {
        let review = run_on(&server, engine).await;
        let text = revoke(&review, |i| i.principal == name).text;
        let warned = position(&text, SAID);
        assert!(warned < position(&text, "-- ====="), "{text}");
        assert!(text[warned..].contains(&format!("--   {name}: ")), "{text}");
    }
    let review = run(&complete_sql_server(), &options()).await;
    let text = revoke(&review, |i| i.principal == "ann").text;
    assert!(!text.contains(SAID), "{text}");
}

#[test]
fn postgres_is_an_administrator_even_without_its_attribute() {
    let mut r = review(vec![item("postgres", "app", Elevation::None)]);
    r.servers[0].engine = DatabaseType::Postgres;
    let text = revoke(&r, |_| true).text;
    assert!(text.contains("--   postgres: app"), "{text}");
}

fn server_wide(principal: &str, role: &str) -> AccessItem {
    let mut i = item(principal, role, Elevation::Critical);
    i.database = None;
    i.key = format!("{principal}-{role}");
    i
}

#[test]
fn a_script_warns_about_administrators_through_roles_and_groups() {
    let group = |name: &str, status, member: &str| GroupExpansion {
        server: ADDRESS.to_string(),
        group: name.to_string(),
        status,
        source: GroupSource::Unread,
        notes: Vec::new(),
        members: vec![GroupMember {
            name: member.to_string(),
            kind: MemberKind::Person,
            path: vec![name.to_string()],
        }],
    };
    let mut r = review(vec![
        server_wide("ops_role", "sysadmin"),
        server_wide("night_role", "ops_role"),
        server_wide("CORP\\DBAs", "sysadmin"),
        item("nested", "db_datareader", Elevation::None),
        item("CORP\\sam", "db_datareader", Elevation::None),
        item("reader", "db_datareader", Elevation::None),
        server_wide("nested", "night_role"),
    ]);
    r.groups = vec![group("CORP\\DBAs", GroupStatus::Expanded, "corp\\Sam")];
    let script = |r: &AccessReview, who: &str| revoke(r, |i| i.principal == who).text;
    let nested = script(&r, "nested");
    assert!(
        nested.contains("--   nested (through night_role): "),
        "{nested}"
    );
    let sam = script(&r, "CORP\\sam");
    assert!(
        sam.contains("--   CORP\\sam (through CORP\\DBAs): "),
        "{sam}"
    );
    assert!(!sam.contains("could not confirm"), "{sam}");
    let reader = script(&r, "reader");
    assert!(!reader.contains("administrator accounts"), "{reader}");

    // Whoever was not read cannot be named, so the script says that instead.
    r.groups[0].status = GroupStatus::Partial;
    let reader = script(&r, "reader");
    assert!(
        reader.contains("every member of CORP\\DBAs is an administrator"),
        "{reader}"
    );
}

/// No warning must not read as "no administrators", so the limit is there either way.
#[test]
fn a_script_always_says_which_administrators_it_cannot_see() {
    for (engine, example) in [
        (DatabaseType::SqlServer, "securityadmin, or IMPERSONATE"),
        (DatabaseType::AzureSqlDatabase, "IMPERSONATE on dbo"),
        (DatabaseType::Postgres, "pg_execute_server_program"),
        (DatabaseType::MySql, "SET_ANY_DEFINER"),
        (DatabaseType::Oracle, "GRANT ANY ROLE"),
    ] {
        let mut r = review(vec![
            server_wide("boss", "sysadmin"),
            item("reader", "db_datareader", Elevation::None),
        ]);
        r.servers[0].engine = engine;
        for (who, warned) in [("boss", true), ("reader", false)] {
            let text = revoke(&r, |i| i.principal == who).text;
            assert_eq!(text.contains("administrator accounts:"), warned, "{text}");
            let limit = position(
                &text,
                "-- NOT CHECKED: rights that can lead to full control",
            );
            assert!(limit < position(&text, "-- ====="), "{text}");
            assert!(text[limit..].contains(example), "{text}");
        }
    }
}

/// Only owners SQL Server itself puts there are left out. A schema named after its owner is the
/// default of old versions and of many tools, and its owner can do anything in it.
#[tokio::test]
async fn an_owner_of_a_schema_with_its_own_name_is_listed() {
    const SCHEMAS: &str = "FROM sys.schemas s LEFT JOIN";
    let owned = |names: &[(&str, &str)]| {
        let rows = names
            .iter()
            .map(|(schema, owner)| vec![s(schema), s(owner)]);
        Ok(rows.collect::<Vec<_>>())
    };
    let server = first(
        with_master(),
        Some("Sales"),
        SCHEMAS,
        owned(&[
            ("ann", "ann"),
            ("Ghost", "ghost"),
            ("pg_import", "pg_import"),
            ("hr", "DBO"),
            ("dbo", "dbo"),
            ("guest", "guest"),
            ("db_owner", "db_owner"),
            ("db_datareader", "ann"),
        ]),
    );
    let server = first(
        server,
        Some("master"),
        SCHEMAS,
        owned(&[("ann", "ann"), ("SQLAgentUserRole", "SQLAgentUserRole")]),
    );
    let review = run(&server, &options()).await;
    let owners = |database: &str| -> BTreeSet<(String, String)> {
        let of = review.items.iter().filter(|i| {
            i.kind == AssignmentKind::Ownership && i.database.as_deref() == Some(database)
        });
        of.filter(|i| {
            let on = i.resource_id.as_deref().unwrap_or_default();
            on.starts_with("schema:")
        })
        .map(|i| (i.principal_id.clone(), i.resource_id.clone().unwrap()))
        .collect()
    };
    let expected = |rows: &[(&str, &str)]| -> BTreeSet<(String, String)> {
        let rows = rows.iter();
        rows.map(|(who, on)| (who.to_string(), format!("schema:{on}")))
            .collect()
    };
    assert_eq!(
        owners("Sales"),
        expected(&[
            ("ann", "ann"),
            ("ghost", "Ghost"),
            ("pg_import", "pg_import"),
            ("DBO", "hr"),
            ("ann", "db_datareader"),
        ])
    );
    assert_eq!(owners("master"), expected(&[("ann", "ann")]));
    assert!(
        review
            .built_in
            .iter()
            .any(|b| b.principal == "SQLAgentUserRole" && b.entitlement == "OWNER"),
        "left out by name, so it is still counted"
    );
}

/// `sys` is a user in every database, and a login can have that name too.
#[tokio::test]
async fn a_login_named_like_a_built_in_user_is_listed() {
    let server = first(
        complete_sql_server(),
        None,
        "FROM sys.server_principals WHERE type IN ('S','U','G','R'",
        Ok(vec![
            vec![s("sys"), s("S"), n(0), n(0)],
            vec![s("guest"), s("S"), n(0), n(0)],
        ]),
    );
    let review = run(&server, &options()).await;
    for login in ["server:sys", "server:guest"] {
        let listed = |i: &&AccessItem| {
            i.kind == AssignmentKind::Account && i.database.is_none() && i.principal_id == login
        };
        assert!(review.items.iter().any(|i| listed(&i)), "{login}");
    }
}

/// What a collection never lists is said for the engine it is true of.
#[tokio::test]
async fn owners_that_are_not_read_are_mentioned() {
    for (engine, server, notice) in [
        (
            DatabaseType::SqlServer,
            complete_sql_server(),
            Notice::SqlServerOwners,
        ),
        (DatabaseType::Postgres, postgres(), Notice::PostgresOwners),
        (DatabaseType::Oracle, oracle(), Notice::OracleOwners),
    ] {
        let review = run_on(&server, engine).await;
        assert!(
            review
                .warnings
                .iter()
                .any(|w| w.message == notice && w.level == WarningLevel::NotCovered),
            "{engine:?}: {:#?}",
            review.warnings
        );
    }
}
