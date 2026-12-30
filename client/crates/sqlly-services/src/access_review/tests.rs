use std::collections::BTreeSet;
use std::sync::Mutex;

use async_trait::async_trait;
use sqlly_core::{CellValue, ConnectionProfile, DatabaseType, ResultColumn, StudioResult};
use tokio::sync::mpsc;

use super::*;
use crate::query::{QueryEvent, QueryExecutor, QueryHandle};
use crate::security_simulator::{CancelToken, PrincipalKind};

type Rows = Vec<Vec<CellValue>>;

/// Answers by database and by a fragment of the statement. Anything unlisted returns no rows.
#[derive(Default)]
struct FakeServer {
    answers: Vec<(
        Option<&'static str>,
        &'static str,
        Result<Rows, &'static str>,
    )>,
    /// Statements containing this end without a terminal event.
    cut_off: Option<&'static str>,
    /// Column names, for the readers that look columns up by name.
    columns: Vec<(&'static str, &'static str)>,
    /// This exact statement fails.
    broken: Option<String>,
    asked: Mutex<Vec<String>>,
}

fn s(text: &str) -> CellValue {
    CellValue::String(text.to_string())
}

fn n(value: i64) -> CellValue {
    CellValue::I64(value)
}

const NULL: CellValue = CellValue::Null;

impl FakeServer {
    fn on(
        mut self,
        database: Option<&'static str>,
        fragment: &'static str,
        answer: Result<Rows, &'static str>,
    ) -> Self {
        self.answers.push((database, fragment, answer));
        self
    }
}

#[async_trait]
impl QueryExecutor for FakeServer {
    async fn execute(
        &self,
        profile: &ConnectionProfile,
        sql: &str,
        _row_buffer: usize,
    ) -> StudioResult<QueryHandle> {
        self.asked.lock().unwrap().push(sql.to_string());
        let answer = self
            .answers
            .iter()
            .find(|(db, fragment, _)| {
                sql.contains(fragment) && db.is_none_or(|d| profile.database.as_deref() == Some(d))
            })
            .map_or_else(|| Ok(Vec::new()), |(_, _, a)| a.clone());
        let answer = if self.broken.as_deref() == Some(sql) {
            Err("permission denied")
        } else {
            answer
        };
        let (tx, events) = mpsc::channel(4);
        match answer {
            Ok(rows) => {
                if let Some((_, names)) = self.columns.iter().find(|(f, _)| sql.contains(f)) {
                    let columns = names
                        .split(',')
                        .map(|name| ResultColumn {
                            name: name.to_string(),
                            data_type: String::new(),
                            nullable: true,
                        })
                        .collect();
                    tx.try_send(QueryEvent::ResultSet { index: 0, columns })
                        .unwrap();
                }
                tx.try_send(QueryEvent::Rows { index: 0, rows }).unwrap();
                if self.cut_off.is_none_or(|c| !sql.contains(c)) {
                    tx.try_send(QueryEvent::Completed { elapsed_ms: 1 })
                        .unwrap();
                }
            }
            Err(message) => tx
                .try_send(QueryEvent::Error {
                    message: message.to_string(),
                })
                .unwrap(),
        }
        Ok(QueryHandle {
            task_id: "t".to_string(),
            events,
        })
    }

    async fn cancel(&self, _task_id: &str) -> StudioResult<()> {
        Ok(())
    }
}

/// CORP\Finance holds db_owner in Sales through a custom role; ann holds SELECT; Archive is offline.
fn sql_server() -> FakeServer {
    FakeServer::default()
        .on(None, "SERVERPROPERTY('ServerName')", Ok(vec![vec![
            s("SQL01"), s("16.0.1"), s("Developer"), s("CORP\\dba"), s("2026-12-24T10:00:00Z"), s("3"),
        ]]))
        .on(None, "FROM sys.databases ORDER BY name", Ok(vec![
            vec![s("Archive"), s("OFFLINE"), n(0), s("sa"), n(0), n(1)],
            vec![s("Sales"), s("ONLINE"), n(1), s("sa"), n(0), n(1)],
        ]))
        .on(None, "SELECT ORIGINAL_LOGIN(), USER_NAME()", Ok(vec![vec![
            s("CORP\\dba"), s("dbo"), s("16.0.1"), s("Developer"), n(1), n(1), n(1),
        ]]))
        .on(None, "FROM sys.database_principals dp LEFT JOIN", Ok(vec![
            vec![s("ann"), s("S"), s("INSTANCE"), s("dbo"), s("0x01"), s("ann"), n(0)],
            vec![s("ghost"), s("S"), s("INSTANCE"), s("dbo"), s("0x02"), NULL, n(0)],
            vec![s("CORP\\Finance"), s("G"), s("WINDOWS"), NULL, s("0x03"), s("CORP\\Finance"), n(0)],
            vec![s("app_admins"), s("R"), s("NONE"), NULL, NULL, NULL, n(0)],
            vec![s("db_owner"), s("R"), s("NONE"), NULL, NULL, NULL, n(0)],
            vec![s("public"), s("R"), s("NONE"), NULL, NULL, NULL, n(0)],
        ]))
        .on(None, "FROM sys.database_role_members", Ok(vec![
            vec![s("db_owner"), s("app_admins")],
            vec![s("app_admins"), s("CORP\\Finance")],
        ]))
        .on(None, "FROM sys.server_principals WHERE type IN ('S','U','G','R'", Ok(vec![
            vec![s("ann"), s("S"), n(0), n(0)],
            vec![s("old_app"), s("S"), n(1), n(0)],
            vec![s("CORP\\Finance"), s("G"), n(0), n(0)],
        ]))
        .on(None, "FROM sys.database_permissions pe JOIN sys.database_principals gp ON pe.grantee", Ok(vec![
            vec![s("ann"), s("GRANT"), s("CONNECT"), s("DATABASE"), NULL, NULL, NULL, s("dbo"), NULL],
            vec![s("ann"), s("GRANT"), s("SELECT"), s("SCHEMA"), s("dbo"), NULL, NULL, s("dbo"), NULL],
        ]))
        .on(None, "@acctname = N'CORP\\Finance'", Ok(vec![
            vec![s("CORP\\lee"), s("user    "), s("user     ")],
            vec![s("CORP\\Interns"), s("group   "), s("user     ")],
        ]))
        .on(None, "@acctname = N'CORP\\Interns'", Err(
            "Could not obtain information about Windows NT group/user 'CORP\\Interns', error code 0x5.",
        ))
}

fn profile(engine: DatabaseType) -> ConnectionProfile {
    let mut p = ConnectionProfile::azure_sql_entra_browser("Prod", "sql01", "master");
    p.database_type = engine;
    p.port = 1433;
    p.database = None;
    p
}

fn options() -> CollectOptions {
    CollectOptions {
        name: "Q4 review".to_string(),
        ..Default::default()
    }
}

async fn run(server: &FakeServer, options: &CollectOptions) -> AccessReview {
    let target = CollectTarget {
        profile: profile(DatabaseType::SqlServer),
        databases: DatabaseChoice::All,
    };
    collect(server, &[target], options, &CancelToken::new(), &|_| {})
        .await
        .expect("collects")
}

fn find<'a>(review: &'a AccessReview, principal: &str, entitlement: &str) -> &'a AccessItem {
    review
        .items
        .iter()
        .find(|i| i.principal == principal && i.entitlement == entitlement)
        .unwrap_or_else(|| panic!("no {entitlement} for {principal}: {:#?}", review.items))
}

const ADDRESS: &str = "sql01:1433";

#[tokio::test]
async fn collects_nested_rights_and_says_what_it_could_not_read() {
    let server = sql_server();
    let review = run(&server, &options()).await;

    let through_role = find(&review, "CORP\\Finance", "app_admins");
    assert_eq!(through_role.elevation, Elevation::Elevated);
    assert_eq!(through_role.elevation_source.as_deref(), Some("db_owner"));
    assert_eq!(through_role.database.as_deref(), Some("Sales"));
    assert!(find(&review, "ghost", "CONNECT").has_flag(AccountFlag::Orphaned));
    assert!(find(&review, "old_app", "CONNECT").has_flag(AccountFlag::Disabled));
    // CONNECT is the account row, not a second permission row.
    let ann_in_sales = review
        .items
        .iter()
        .filter(|i| i.principal == "ann" && i.database.is_some())
        .count();
    assert_eq!(ann_in_sales, 2);

    let archive = review.scope(ADDRESS, Some("Archive")).expect("listed");
    assert_eq!(archive.state, ScopeState::Failed);
    assert_eq!(
        archive.reasons,
        [Notice::DatabaseUnavailable {
            state: "OFFLINE".to_string()
        }]
    );
    assert!(review.is_incomplete());

    assert!(review.effective.iter().any(|e| {
        e.principal == "CORP\\Finance"
            && e.entitlement == "db_owner"
            && e.via == ["CORP\\Finance", "app_admins"]
    }));
    let asked = server.asked.lock().unwrap().len();
    let recorded: usize = review.queries.iter().map(|q| q.runs.len()).sum();
    assert_eq!(asked, recorded, "the evidence lists every statement sent");
}

/// The hash and the saved file must not depend on a language, so they hold codes, not sentences.
#[tokio::test]
async fn saved_reviews_and_comparisons_hold_codes_instead_of_sentences() {
    let mut server = sql_server();
    server.cut_off = Some("FROM sys.database_role_members");
    let review = run(&server, &options()).await;
    let earlier = {
        let mut r = review.clone();
        r.items.retain(|i| i.principal != "ann");
        r.servers[0].collector = Some("CORP\\other".to_string());
        r.seal();
        r
    };
    let comparison = compare_reviews(&earlier, &review, &[], TODAY);
    let notices: Vec<&Notice> = review
        .warnings
        .iter()
        .map(|w| &w.message)
        .chain(review.scopes.iter().flat_map(|s| &s.reasons))
        .chain(review.groups.iter().flat_map(|g| &g.notes))
        .chain(comparison.changes.iter().flat_map(|c| &c.detail))
        .chain(&comparison.notes)
        .collect();
    assert!(notices.contains(&&Notice::NestedGroupsCaveat));
    assert!(
        comparison
            .changes
            .iter()
            .any(|c| matches!(c.detail[..], [Notice::AdditionUnconfirmed { .. }]))
    );
    let [
        Notice::CurrentIncomplete,
        Notice::EarlierIncomplete,
        Notice::EarlierRestrictionsUnknown { .. },
        Notice::EarlierRestrictionsUnknown { .. },
        Notice::CollectorChanged { .. },
        groups @ ..,
    ] = &comparison.notes[..]
    else {
        panic!("{:?}", comparison.notes);
    };
    let policies = |n: &&Notice| matches!(n, Notice::RowPoliciesChanged { .. });
    assert_eq!(groups.iter().filter(policies).count(), 1);
    let unread: Vec<&str> = groups
        .iter()
        .filter(|n| !policies(n))
        .map(|n| match n {
            Notice::GroupNotCompared { group, .. } => group.as_str(),
            n => panic!("{n:?}"),
        })
        .collect();
    let expected = review.groups.iter().filter(|g| g.has_gap());
    let expected: Vec<&str> = expected.map(|g| g.group.as_str()).collect();
    assert_eq!(unread, expected);
    assert!(!unread.is_empty());

    // The statement log records errors as they came and appears only in the evidence files.
    let mut without_log = review.clone();
    without_log.queries.clear();
    let saved =
        serde_json::to_string(&without_log).unwrap() + &serde_json::to_string(&comparison).unwrap();
    for notice in notices {
        let message = notice.message();
        let Some(key) = message.key() else { continue };
        let code = key.rsplit('.').next().unwrap();
        assert!(saved.contains(&format!("\"code\":\"{code}\"")), "{code}");
        assert!(!saved.contains(message.fallback()), "{notice}");
    }
    let reopened: AccessReview =
        serde_json::from_str(&serde_json::to_string(&review).unwrap()).unwrap();
    assert_eq!(reopened, review);
    assert_eq!(reopened.content_hash(), review.content_sha256);
}

#[tokio::test]
async fn a_group_the_server_cannot_read_is_never_empty() {
    let review = run(&sql_server(), &options()).await;
    let group = review.group(ADDRESS, "corp\\finance").expect("group");
    assert_eq!(group.status, GroupStatus::Partial);
    assert_eq!(group.people().count(), 1);
    assert!(
        group
            .notes
            .iter()
            .any(|n| matches!(n, Notice::GroupUnread { name, error } if name == "CORP\\Interns" && error.to_string().contains("0x5")))
    );

    // No rows at all: valid group, no login of its own, or no domain controller.
    let silent = FakeServer {
        answers: sql_server()
            .answers
            .into_iter()
            .filter(|(_, f, _)| !f.starts_with("@acctname"))
            .collect(),
        ..Default::default()
    };
    let review = run(&silent, &options()).await;
    let group = review.group(ADDRESS, "CORP\\Finance").expect("group");
    assert_eq!(group.status, GroupStatus::NotExpanded);
    assert_eq!(group.source, GroupSource::Unread);
    assert!(!group.notes.is_empty());
    let csv = decision_sheet_csv(&review, None);
    assert!(csv.contains("not known"));
}

#[tokio::test]
async fn a_membership_file_replaces_the_server_lookup() {
    let file = "group,member,member_type\r\nCORP\\Finance,CORP\\lee,user\r\ncorp\\finance,CORP\\Interns,group\r\nCORP\\Interns,CORP\\sam,user\r\nCORP\\Interns,CORP\\Finance,group\r\nCORP\\Typo,CORP\\x,user\r\n";
    let options = CollectOptions {
        imported_groups: Some(parse_group_file(file).expect("parses")),
        ..options()
    };
    let server = sql_server();
    let review = run(&server, &options).await;
    let group = review.group(ADDRESS, "CORP\\Finance").expect("group");
    assert_eq!(group.status, GroupStatus::Expanded);
    assert_eq!(group.source, GroupSource::ImportedFile);
    let sam = group.people().find(|m| m.name == "CORP\\sam").expect("sam");
    assert_eq!(sam.path, ["CORP\\Finance", "CORP\\Interns"]);
    assert!(
        !server
            .asked
            .lock()
            .unwrap()
            .iter()
            .any(|q| q.contains("xp_logininfo"))
    );
    assert!(
        review
            .warnings
            .iter()
            .any(|w| w.message.to_string().contains("CORP\\Typo"))
    );

    let (access, unread) = review.access_for_person("sam");
    assert!(unread.is_empty());
    assert!(access.iter().any(|a| {
        a.entitlement == "db_owner" && a.via == ["CORP\\Finance", "CORP\\Interns", "app_admins"]
    }));
}

/// Without a type, a nested group looked like a person and the group as if it was read in full.
#[test]
fn a_member_without_a_type_is_never_taken_for_a_person_without_saying_so() {
    // The file has B's members, so B is a group.
    let groups = parse_group_file("group,member\nA,B\nB,ann\n").unwrap();
    let a = groups.expand("srv", "A").expect("listed");
    assert_eq!(a.status, GroupStatus::Partial, "ann may be a group");
    let nested = a.members.iter().find(|m| m.name == "B").expect("B");
    assert_eq!(nested.kind, MemberKind::Group);
    let ann = a.people().find(|m| m.name == "ann").expect("ann");
    assert_eq!(ann.path, ["A", "B"]);
    assert_eq!(
        a.notes,
        [Notice::MembersWithoutType {
            count: "1".to_string()
        }]
    );

    // One row says it, the other does not, and an empty group is still a group.
    for file in [
        "group,member,member_type\nA,B,\nB,ann,user\n",
        "group,member,member_type\nA,B,user\nA,ann,user\nB,,\n",
    ] {
        let a = parse_group_file(file).unwrap().expand("srv", "A").unwrap();
        assert_eq!(a.status, GroupStatus::Expanded, "{file}");
        assert_eq!(a.people().count(), 1, "{file}: {:?}", a.members);
    }
}

#[test]
fn a_nested_group_missing_from_the_file_makes_the_result_partial() {
    let groups = parse_group_file("group,member,member_type\nA,B,group\nA,ann,user\n").unwrap();
    let expanded = groups.expand("srv", "a").expect("listed");
    assert_eq!(expanded.status, GroupStatus::Partial);
    assert_eq!(
        expanded.notes,
        [Notice::NestedGroupNotInFile {
            name: "B".to_string()
        }]
    );
    assert!(parse_group_file("name\nx\n").is_err());
    assert!(parse_group_file("group,member,type\nA,ann,robot\n").is_err());
    let empty = parse_group_file("group,member\nA,\n").unwrap();
    assert_eq!(
        empty.expand("srv", "A").unwrap().status,
        GroupStatus::Expanded
    );
}

#[tokio::test]
async fn a_result_that_stops_early_is_a_failure_not_a_short_list() {
    let mut server = sql_server();
    server.cut_off = Some("FROM sys.database_role_members");
    let review = run(&server, &options()).await;
    let sales = review.scope(ADDRESS, Some("Sales")).expect("scope");
    assert_eq!(sales.state, ScopeState::Partial);
    assert!(sales.reasons.iter().any(|r| r == &Notice::ConnectionEnded
        || r.to_string().contains("before the result was complete")));
}

#[tokio::test]
async fn a_collector_that_sees_too_little_gets_a_coded_reason() {
    let mut server = sql_server();
    for (_, fragment, answer) in &mut server.answers {
        if fragment.starts_with("SELECT ORIGINAL_LOGIN()") {
            let row = &mut answer.as_mut().unwrap()[0];
            row[4..].fill(n(0));
        }
    }
    let review = run(&server, &options()).await;
    let sales = review.scope(ADDRESS, Some("Sales")).expect("scope");
    assert_eq!(sales.reasons, [Notice::NoViewDefinition]);
    let whole = review.scope(ADDRESS, None).expect("scope");
    assert_eq!(whole.reasons, [Notice::NoViewAnyDefinition]);
}

async fn run_on(server: &FakeServer, engine: DatabaseType) -> AccessReview {
    let target = CollectTarget {
        profile: profile(engine),
        databases: DatabaseChoice::All,
    };
    collect(server, &[target], &options(), &CancelToken::new(), &|_| {})
        .await
        .expect("collects")
}

/// One database, every group readable, an expired and a disabled login, an endpoint grant.
fn complete_sql_server() -> FakeServer {
    let mut server = sql_server();
    for (_, fragment, answer) in &mut server.answers {
        if fragment.starts_with("FROM sys.databases") {
            answer.as_mut().unwrap().remove(0);
        }
        if fragment.contains("Interns") {
            *answer = Ok(vec![vec![s("CORP\\sam"), s("user"), s("user")]]);
        }
    }
    server
        .on(None, "LOGINPROPERTY", Ok(vec![vec![s("old_app"), NULL, NULL, n(1)]]))
        .on(None, "LEFT JOIN sys.endpoints", Ok(vec![
            vec![s("ann"), s("GRANT"), s("CONTROL"), s("ENDPOINT"), s("Mirroring")],
        ]))
        .on(None, "FROM sys.server_role_members", Ok(vec![vec![s("sysadmin"), s("old_app")]]))
        .on(None, "FROM sys.server_permissions sp JOIN sys.server_principals g ON g.principal_id = sp.grantee_principal_id LEFT JOIN sys.server_principals", Ok(vec![
            vec![s("ann"), s("GRANT"), s("CONNECT SQL"), s("SERVER"), NULL],
        ]))
        .on(None, "FROM sys.schemas s", Ok(vec![vec![s("sales"), s("ann")]]))
        .on(None, "LEFT JOIN sys.types ty", Ok(vec![
            vec![s("ann"), s("GRANT"), s("CONTROL"), s("CERTIFICATE"), s("Signing")],
        ]))
}

fn postgres() -> FakeServer {
    FakeServer::default()
        .on(None, "WITH acls(kind", Ok(Vec::new()))
        .on(
            None,
            "host(inet_server_addr())",
            Ok(vec![vec![
                s("10.0.0.1:5432"),
                s("17.2"),
                NULL,
                s("dba"),
                s("2026-12-24T10:00:00Z"),
                NULL,
            ]]),
        )
        .on(
            None,
            "FROM pg_catalog.pg_database WHERE datname <>",
            Ok(vec![vec![
                s("ledger"),
                s("ONLINE"),
                n(1),
                s("ann"),
                n(0),
                n(1),
            ]]),
        )
        .on(
            None,
            "current_setting('server_version_num')",
            Ok(vec![vec![s("dba"), s("dba"), s("17.2"), s("170002")]]),
        )
        .on(
            None,
            "rolinherit, rolcanlogin",
            Ok(vec![
                vec![s("ann"), n(0), n(1), n(1), n(0), NULL],
                vec![s("bob"), n(1), n(1), n(1), n(0), s("2026-01-01")],
                vec![s("staff"), n(0), n(1), n(0), n(0), NULL],
                vec![s("pg_database_owner"), n(0), n(1), n(0), n(0), NULL],
            ]),
        )
        .on(
            None,
            "rolcreaterole, rolcreatedb",
            Ok(vec![vec![
                s("bob"),
                n(1),
                n(0),
                n(0),
                n(0),
                n(0),
                s("2026-01-01"),
                n(1),
            ]]),
        )
        .on(
            None,
            "FROM pg_catalog.pg_auth_members",
            Ok(vec![vec![s("staff"), s("ann"), n(0), n(1), n(1)]]),
        )
        .on(
            None,
            "WHERE datname = current_database()",
            Ok(vec![vec![s("ann")]]),
        )
        .on(
            None,
            "SELECT n.nspname, pg_catalog.pg_get_userbyid(n.nspowner)",
            Ok(vec![vec![s("sales"), s("ann"), n(0)]]),
        )
        .on(
            None,
            "SELECT n.nspname, p.proname",
            Ok(vec![vec![s("sales"), s("close()"), s("f"), s("bob"), n(0)]]),
        )
        .on(
            None,
            "SELECT 'schema:' || n.nspname",
            Ok(vec![vec![
                s("sales.orders"),
                s("staff"),
                s("SELECT"),
                n(0),
                s("ann"),
            ]]),
        )
        .on(
            None,
            "a.attname",
            Ok(vec![vec![
                s("sales.orders"),
                s("total"),
                s("staff"),
                s("UPDATE"),
                n(0),
            ]]),
        )
        .on(
            None,
            "aclexplode(COALESCE(d.datacl",
            Ok(vec![vec![s("staff"), s("CREATE"), n(0)]]),
        )
        .on(
            None,
            "FROM pg_catalog.pg_default_acl",
            Ok(vec![vec![s("0")]]),
        )
}

const MYSQL_USER: &str = "User,Host,account_locked,User_attributes,Grant_priv,Select_priv";

fn mysql() -> FakeServer {
    let mut server = FakeServer::default()
        .on(
            None,
            "SELECT COUNT(*) FROM mysql.user WHERE is_role",
            Ok(vec![vec![s("0")]]),
        )
        .on(
            None,
            "SELECT @@hostname",
            Ok(vec![vec![
                s("db1"),
                s("8.4.0"),
                s("MySQL"),
                s("dba@%"),
                s("2026-12-24T10:00:00Z"),
                NULL,
            ]]),
        )
        .on(
            None,
            "@@GLOBAL.partial_revokes",
            Ok(vec![vec![
                s("dba@%"),
                s("dba@%"),
                s("8.4.0"),
                n(0),
                n(0),
                s("staff@%"),
            ]]),
        )
        .on(
            None,
            "SELECT USER(), CURRENT_USER(), VERSION()",
            Ok(vec![vec![s("dba@%"), s("dba@%"), s("8.4.0")]]),
        )
        .on(
            None,
            "FROM information_schema.COLUMNS",
            Ok(MYSQL_USER.split(',').map(|c| vec![s(c)]).collect()),
        )
        .on(
            None,
            "password_last_changed",
            Ok(vec![vec![s("old"), s("%"), NULL, n(1)]]),
        )
        .on(
            None,
            "FROM mysql.user",
            Ok(vec![
                vec![s("ann"), s("%"), s("N"), NULL, s("N"), s("Y")],
                vec![s("old"), s("%"), s("Y"), NULL, s("N"), s("N")],
                vec![s("dba"), s("%"), s("N"), NULL, s("N"), s("N")],
                vec![s("staff"), s("%"), s("Y"), NULL, s("N"), s("N")],
            ]),
        )
        .on(
            None,
            "FROM mysql.global_grants",
            Ok(vec![vec![s("ann"), s("%"), s("BACKUP_ADMIN"), s("N")]]),
        )
        .on(
            None,
            "FROM mysql.role_edges",
            Ok(vec![vec![s("staff"), s("%"), s("ann"), s("%"), s("N")]]),
        )
        .on(
            None,
            "SELECT * FROM mysql.db",
            Ok(vec![vec![s("%"), s("shop"), s("ann"), s("N"), s("Y")]]),
        )
        .on(
            None,
            "FROM mysql.tables_priv",
            Ok(vec![vec![
                s("%"),
                s("shop"),
                s("ann"),
                s("orders"),
                s("dba@%"),
                s("Insert"),
            ]]),
        )
        .on(
            None,
            "FROM mysql.columns_priv",
            Ok(vec![vec![
                s("%"),
                s("shop"),
                s("ann"),
                s("orders"),
                s("total"),
                s("Update"),
            ]]),
        )
        .on(
            None,
            "FROM mysql.procs_priv",
            Ok(vec![vec![
                s("%"),
                s("shop"),
                s("ann"),
                s("close"),
                s("PROCEDURE"),
                s("dba@%"),
                s("Execute"),
            ]]),
        );
    server.columns = vec![
        ("`User`", MYSQL_USER),
        ("FROM mysql.db", "Host,Db,User,Grant_priv,Select_priv"),
    ];
    server
}

fn oracle() -> FakeServer {
    FakeServer::default()
        .on(None, "'system object' CLASS", Ok(Vec::new()))
        .on(
            None,
            "WHERE GRANTEE = 'PUBLIC' AND OWNER IN",
            Ok(vec![vec![s("GRANT"), s("EXECUTE"), s("SYS.DBMS_OUTPUT")]]),
        )
        .on(
            None,
            "'DB_UNIQUE_NAME'",
            Ok(vec![vec![
                s("ORCL/PDB1"),
                s("23.0"),
                NULL,
                s("DBA1"),
                s("2026-12-24T10:00:00Z"),
                NULL,
            ]]),
        )
        .on(
            None,
            "TO_CHAR(CREATED",
            Ok(vec![vec![
                s("OLD"),
                s("2020-01-01T00:00:00"),
                NULL,
                NULL,
                s("EXPIRED"),
            ]]),
        )
        .on(
            None,
            "ACCOUNT_STATUS, COMMON, ORACLE_MAINTAINED FROM DBA_USERS",
            Ok(vec![
                vec![s("ANN"), s("OPEN"), s("NO"), s("N")],
                vec![s("OLD"), s("EXPIRED & LOCKED"), s("NO"), s("N")],
            ]),
        )
        .on(
            None,
            "ORACLE_MAINTAINED FROM ALL_USERS",
            Ok(vec![
                vec![s("ANN"), s("OPEN"), s("NO"), s("N")],
                vec![s("OLD"), s("OPEN"), s("NO"), s("N")],
            ]),
        )
        .on(
            None,
            "FROM DBA_ROLES",
            Ok(vec![vec![s("STAFF"), s("NONE"), s("NO"), s("N")]]),
        )
        .on(
            None,
            "FROM DBA_ROLE_PRIVS",
            Ok(vec![vec![s("ANN"), s("STAFF"), s("NO"), s("YES")]]),
        )
        .on(
            None,
            "FROM DBA_SYS_PRIVS",
            Ok(vec![vec![s("ANN"), s("CREATE SESSION"), s("NO")]]),
        )
        .on(
            None,
            "FROM DBA_SCHEMA_PRIVS",
            Ok(vec![vec![
                s("ANN"),
                s("SELECT ANY TABLE"),
                s("HR"),
                s("NO"),
            ]]),
        )
        .on(
            None,
            "FROM DBA_TAB_PRIVS",
            Ok(vec![vec![
                s("STAFF"),
                s("HR"),
                s("PAY"),
                s("SELECT"),
                s("NO"),
                s("HR"),
            ]]),
        )
        .on(
            None,
            "FROM DBA_COL_PRIVS",
            Ok(vec![vec![
                s("STAFF"),
                s("HR"),
                s("PAY"),
                s("RATE"),
                s("UPDATE"),
                s("NO"),
            ]]),
        )
        .on(
            None,
            "FROM V$PWFILE_USERS",
            Ok(vec![vec![s("ANN"), s("TRUE"), s("FALSE")]]),
        )
}

/// Reads that serve the simulator only: what they return is not part of a review.
const NOT_IN_A_REVIEW: &[&str] = &[
    "is_trustworthy_on",
    "sys.crypt_properties",
    "sys.sql_expression_dependencies",
    "sys.masked_columns",
    "sys.security_predicates",
    // Unread policies count where someone leaves a role, and only there.
    "sys.security_policies",
    "pg_catalog.pg_policy p",
    "pg_catalog.pg_hba_file_rules",
    "pg_catalog.pg_rewrite",
    "pg_catalog.pg_policies",
    "information_schema.ROUTINES",
    "information_schema.VIEWS",
    "REDACTION_COLUMNS",
    "DBA_POLICIES",
    "DBA_DEPENDENCIES",
    "FROM DBA_PROCEDURES",
    "SELECT VERSION_FULL",
];

/// Fails every statement of a complete collection in turn. Whatever could not be read, the review
/// must say it is incomplete, and must not turn the missing rows into a change.
#[tokio::test]
async fn no_failed_read_passes_for_missing_access() {
    let mut quiet = Vec::new();
    for (engine, make) in [
        (
            DatabaseType::SqlServer,
            complete_sql_server as fn() -> FakeServer,
        ),
        (DatabaseType::Postgres, postgres),
        (DatabaseType::MySql, mysql),
        (DatabaseType::Oracle, oracle),
    ] {
        let healthy = make();
        let full = run_on(&healthy, engine).await;
        assert!(
            !full.has_unread(),
            "{engine:?}: {:#?} {:#?} {:#?}",
            full.scopes,
            full.groups,
            full.warnings
        );
        assert!(full.items.len() > 5, "{engine:?}: {:#?}", full.items);
        let asked: BTreeSet<String> = healthy.asked.into_inner().unwrap().into_iter().collect();
        for sql in asked {
            if NOT_IN_A_REVIEW.iter().any(|f| sql.contains(f)) {
                continue;
            }
            let mut server = make();
            server.broken = Some(sql.clone());
            let partial = run_on(&server, engine).await;
            if !partial.has_unread() && partial.all_gaps() == full.all_gaps() {
                quiet.push(format!("{engine:?} not reported: {sql}"));
            }
            let c = compare_reviews(&full, &partial, &[], TODAY);
            for change in c.changes.iter().filter(|x| {
                !matches!(
                    x.kind,
                    ChangeKind::UnconfirmedRemoval | ChangeKind::UnconfirmedAddition
                )
            }) {
                quiet.push(format!(
                    "{engine:?} false {:?} {} {} {:?}: {sql}",
                    change.kind, change.principal, change.entitlement, change.detail
                ));
            }
        }
    }
    assert!(quiet.is_empty(), "{}", quiet.join("\n"));
}

/// Logins are read through a database. With none open, the server has unread logins, not none.
#[tokio::test]
async fn a_server_whose_databases_do_not_open_keeps_its_logins() {
    let full = run(&complete_sql_server(), &options()).await;
    let mut closed = complete_sql_server();
    for (_, fragment, answer) in &mut closed.answers {
        if fragment.starts_with("SELECT ORIGINAL_LOGIN()") || fragment.contains("principals") {
            *answer = Err("Cannot open database");
        }
    }
    let review = run(&closed, &options()).await;
    assert_eq!(
        review.scope(ADDRESS, None).unwrap().state,
        ScopeState::Partial
    );
    let c = compare_reviews(&full, &review, &[], TODAY);
    assert!(c.count(ChangeKind::UnconfirmedRemoval) > 3);
    assert_eq!(c.count(ChangeKind::Removed), 0);
    assert!(c.notes.contains(&Notice::CurrentIncomplete));
}

#[tokio::test]
async fn databases_the_server_hides_are_a_gap_and_not_gone() {
    let full = run(&complete_sql_server(), &options()).await;
    let mut hiding = complete_sql_server();
    for (_, fragment, answer) in &mut hiding.answers {
        if fragment.starts_with("FROM sys.databases") {
            *answer = Ok(vec![vec![
                s("Other"),
                s("ONLINE"),
                n(1),
                s("sa"),
                n(0),
                n(0),
            ]]);
        }
    }
    let review = run(&hiding, &options()).await;
    assert!(review.is_incomplete());
    let c = compare_reviews(&full, &review, &[], TODAY);
    assert!(
        c.changes
            .iter()
            .filter(|x| x.database.as_deref() == Some("Sales"))
            .all(|x| x.kind == ChangeKind::UnconfirmedRemoval)
    );
    assert!(c.has_unconfirmed(&review));
}

/// `staff` owns something in one database only; the shared membership shows its strongest reading.
#[tokio::test]
async fn a_server_wide_row_keeps_the_strongest_level_of_any_database() {
    let mut server = postgres();
    for (_, fragment, answer) in &mut server.answers {
        if fragment.starts_with("FROM pg_catalog.pg_database WHERE datname <>") {
            let rows = answer.as_mut().unwrap();
            let mut second = rows[0].clone();
            second[0] = s("other");
            rows.push(second);
        }
    }
    server.answers.insert(
        0,
        (
            Some("other"),
            "SELECT 'schema:' || n.nspname",
            Ok(vec![vec![
                s("schema:x"),
                s("staff"),
                s("CREATE"),
                n(1),
                s("ann"),
            ]]),
        ),
    );
    let one = run_on(&postgres(), DatabaseType::Postgres).await;
    let both = run_on(&server, DatabaseType::Postgres).await;
    let level = |r: &AccessReview| find(r, "ann", "staff").elevation;
    assert!(level(&both) >= level(&one));
    let strongest = both
        .items
        .iter()
        .filter(|i| i.principal == "staff")
        .map(|i| i.elevation)
        .max();
    assert_eq!(Some(level(&both)), strongest);
}

#[tokio::test]
async fn an_unreachable_server_is_recorded_and_the_rest_still_runs() {
    let server =
        FakeServer::default().on(None, "SERVERPROPERTY('ServerName')", Err("login timeout"));
    let review = run(&server, &options()).await;
    assert_eq!(
        review.scope(ADDRESS, None).unwrap().state,
        ScopeState::Failed
    );
    assert!(review.items.is_empty() && review.is_incomplete());

    let cancel = CancelToken::new();
    cancel.cancel();
    let target = CollectTarget {
        profile: profile(DatabaseType::SqlServer),
        databases: DatabaseChoice::All,
    };
    let stopped = collect(&sql_server(), &[target], &options(), &cancel, &|_| {}).await;
    assert_eq!(stopped.unwrap_err(), CollectError::Cancelled);
}

#[tokio::test]
async fn a_named_database_counts_as_missing_only_when_no_server_has_it() {
    let named = |host: &str, names: &[&str]| {
        let mut p = profile(DatabaseType::SqlServer);
        p.server = host.to_string();
        CollectTarget {
            profile: p,
            databases: DatabaseChoice::Named(names.iter().map(|n| n.to_string()).collect()),
        }
    };
    let server = sql_server();
    let run = |targets: Vec<CollectTarget>| {
        let server = &server;
        async move {
            collect(server, &targets, &options(), &CancelToken::new(), &|_| {})
                .await
                .unwrap()
        }
    };
    let typo = run(vec![named("sql01", &["Sales", "Slaes"])]).await;
    assert_eq!(
        typo.scope(ADDRESS, Some("Slaes")).unwrap().state,
        ScopeState::Failed
    );

    // Twice in another case is one database, and not one that is missing.
    let twice = run(vec![named("sql01", &["Sales", "SALES", "Sales"])]).await;
    let said: Vec<&Notice> = (twice.warnings.iter())
        .map(|w| &w.message)
        .filter(|m| {
            matches!(
                m,
                Notice::DatabaseNamedTwice { .. } | Notice::DatabaseElsewhere { .. }
            )
        })
        .collect();
    let name = "SALES".to_string();
    assert_eq!(said, [&Notice::DatabaseNamedTwice { name }]);
    assert!(twice.scope(ADDRESS, Some("SALES")).is_none());

    // The second server lists the database under another connection's choice only.
    let mut other = sql_server();
    other.answers.insert(
        0,
        (
            Some("elsewhere"),
            "FROM sys.databases ORDER BY name",
            Ok(vec![vec![
                s("Ledger"),
                s("ONLINE"),
                n(1),
                s("sa"),
                n(0),
                n(1),
            ]]),
        ),
    );
    let mut second = named("sql02", &["Sales", "Ledger"]);
    second.profile.database = Some("elsewhere".to_string());
    let split = collect(
        &other,
        &[named("sql01", &["Sales", "Ledger"]), second],
        &options(),
        &CancelToken::new(),
        &|_| {},
    )
    .await
    .unwrap();
    assert!(split.scope(ADDRESS, Some("Ledger")).is_none());
    assert!(split.scope("sql02:1433", Some("Ledger")).is_some());
    assert!(split.scope("sql02:1433", Some("Sales")).is_none());
    assert_eq!(
        split
            .warnings
            .iter()
            .filter(|w| matches!(w.message, Notice::DatabaseElsewhere { .. }))
            .count(),
        2
    );
}

#[test]
fn mysql_grant_all_is_one_row_and_locked_roles_are_not_disabled_accounts() {
    use super::collect::grant;
    use super::items::{Context, Extras, Family, build};
    use crate::security_simulator::{
        Effect, NativeId, Principal, PrincipalAttributes, ScopeId, SecuritySnapshot,
    };
    let principal = |name: &str, kind| Principal {
        id: NativeId::new(name),
        display_name: name.to_string(),
        kind,
        scope: ScopeId::server("c", "db"),
        attributes: PrincipalAttributes {
            is_disabled: true,
            ..Default::default()
        },
        provenance: None,
    };
    let mut snap = SecuritySnapshot::empty(
        "s",
        "c",
        "Shop",
        DatabaseType::MySql,
        ScopeId::server("c", "db"),
    );
    snap.principals = vec![
        principal("root@%", PrincipalKind::Login),
        principal("support@%", PrincipalKind::Role),
    ];
    let every = "ALTER,ALTER ROUTINE,CREATE,CREATE ROUTINE,CREATE TABLESPACE,CREATE TEMPORARY TABLES,CREATE USER,CREATE VIEW,DELETE,DROP,EVENT,EXECUTE,FILE,INDEX,INSERT,LOCK TABLES,PROCESS,REFERENCES,RELOAD,REPLICATION CLIENT,REPLICATION SLAVE,SELECT,SHOW DATABASES,SHOW VIEW,SHUTDOWN,SUPER,TRIGGER,UPDATE,ROLE_ADMIN";
    snap.grants = every
        .split(',')
        .map(|r| grant("root@%", "*.*", r, Effect::Allow, false))
        .collect();
    snap.grants
        .push(grant("support@%", "shop.*", "SELECT", Effect::Allow, false));
    let extras = Extras::default();
    let items = |snap: &SecuritySnapshot| {
        build(&Context {
            server: ADDRESS,
            database: None,
            family: Family::MySql,
            snap,
            extras: &extras,
        })
        .items
    };
    let full = items(&snap);
    let rights: Vec<_> = full
        .iter()
        .filter(|i| i.kind == AssignmentKind::Permission)
        .map(|i| (i.principal.as_str(), i.describe(), i.elevation))
        .collect();
    assert_eq!(rights.len(), 2, "{rights:?}");
    assert!(rights.contains(&(
        "root@%",
        "ALL PRIVILEGES on *.*".to_string(),
        Elevation::Critical
    )));
    assert!(
        full.iter()
            .all(|i| i.has_flag(AccountFlag::Disabled) == (i.principal == "root@%"))
    );

    // Losing one privilege is a removal, not two dozen additions; gaining it back is one change.
    snap.grants.remove(0);
    let (all, fewer) = (review(full), review(items(&snap)));
    let down = compare_reviews(&all, &fewer, &[], TODAY);
    assert_eq!(kinds(&down), [(ChangeKind::Removed, "root@%")]);
    let up = compare_reviews(&fewer, &all, &[], TODAY);
    assert_eq!(kinds(&up), [(ChangeKind::Added, "root@%")]);

    // The row also stands for rights its name does not promise, and says which.
    let mut more = all.clone();
    let row = more
        .items
        .iter_mut()
        .find(|i| i.entitlement == "ALL PRIVILEGES");
    let row = row.expect("the one row");
    assert_eq!(row.includes, ["ROLE_ADMIN"]);
    row.includes.push("SET_ANY_DEFINER".to_string());
    let gained = compare_reviews(&all, &more, &[], TODAY);
    assert_eq!(kinds(&gained), [(ChangeKind::Escalated, "root@%")]);
    let detail = gained.changes[0].detail[0].to_string();
    assert_eq!(detail, "Now also includes SET_ANY_DEFINER.");
}

// ---- comparison, decisions and output work on hand-made reviews ----

fn item(principal: &str, role: &str, elevation: Elevation) -> AccessItem {
    let mut item = AccessItem {
        key: String::new(),
        server: ADDRESS.to_string(),
        database: Some("Sales".to_string()),
        kind: AssignmentKind::RoleMembership,
        principal: principal.to_string(),
        principal_id: principal.to_string(),
        principal_kind: PrincipalKind::DatabaseUser,
        entitlement: role.to_string(),
        entitlement_id: role.to_string(),
        resource: None,
        resource_id: None,
        columns: Vec::new(),
        denied: false,
        exception: false,
        activation: None,
        includes: Vec::new(),
        can_grant: false,
        elevation,
        elevation_source: None,
        flags: Default::default(),
        facts: Default::default(),
        grantors: Vec::new(),
        resource_owner: None,
        login: None,
        connects_through: Vec::new(),
        connection_unknown: false,
    };
    item.key = item.compute_key();
    item
}

fn scope(database: Option<&str>, state: ScopeState) -> ScopeStatus {
    ScopeStatus {
        server: ADDRESS.to_string(),
        database: database.map(str::to_string),
        state,
        reasons: if state == ScopeState::Complete {
            Vec::new()
        } else {
            vec![Notice::ServerText {
                text: "no permission".to_string(),
            }]
        },
        collected_at_utc: "2026-12-24T10:00:00Z".to_string(),
        row_policies: Some(Vec::new()),
        row_policies_sha256: Some("none".to_string()),
    }
}

fn review(items: Vec<AccessItem>) -> AccessReview {
    let mut review = AccessReview {
        format: REVIEW_FORMAT.to_string(),
        format_version: REVIEW_VERSION,
        id: uuid::Uuid::new_v4().to_string(),
        name: "Q4".to_string(),
        started_at_utc: "2026-12-24T10:00:00Z".to_string(),
        finished_at_utc: "2026-12-24T10:01:00Z".to_string(),
        tool_version: "test".to_string(),
        servers: vec![ServerRecord {
            address: ADDRESS.to_string(),
            connection_name: "Prod".to_string(),
            engine: DatabaseType::SqlServer,
            reported_name: Some("SQL01".to_string()),
            version: None,
            edition: None,
            collector: Some("CORP\\dba".to_string()),
            server_time_utc: None,
            databases_seen: vec!["Sales".to_string()],
            sign_in_roles: Some(Vec::new()),
        }],
        scopes: vec![
            scope(Some("Sales"), ScopeState::Complete),
            scope(None, ScopeState::Complete),
        ],
        items,
        effective: Vec::new(),
        built_in: Vec::new(),
        groups: Vec::new(),
        warnings: Vec::new(),
        queries: Vec::new(),
        content_sha256: String::new(),
        baseline: None,
        decisions: Vec::new(),
        acceptances: Vec::new(),
        library_copy: None,
    };
    review.seal();
    review
}

/// Imports a sheet as the app does, without taking notes a spreadsheet may have changed.
fn import(r: &mut AccessReview, sheet: &str, reviewer: &str) -> Result<usize, SheetError> {
    apply_decision_sheet(r, sheet.as_bytes(), reviewer, false, AT).map(|i| i.applied)
}

const TODAY: &str = "2026-12-24";
const AT: &str = "2026-12-24T11:00:00Z";

fn kinds(c: &Comparison) -> Vec<(ChangeKind, &str)> {
    c.changes
        .iter()
        .map(|x| (x.kind, x.principal.as_str()))
        .collect()
}

#[test]
fn comparison_separates_new_people_from_escalation() {
    let before = review(vec![
        item("ann", "reader", Elevation::None),
        item("bob", "reader", Elevation::None),
    ]);
    let after = review(vec![
        item("ann", "reader", Elevation::None),
        item("ann", "db_owner", Elevation::Elevated),
        item("cat", "db_owner", Elevation::Elevated),
    ]);
    let c = compare_reviews(&before, &after, &[], TODAY);
    assert_eq!(
        kinds(&c),
        [
            (ChangeKind::Escalated, "ann"),
            (ChangeKind::Added, "cat"),
            (ChangeKind::Removed, "bob"),
        ]
    );
    assert_eq!(c.unchanged, 1);
}

#[test]
fn incomplete_collections_never_claim_a_removal_or_an_addition() {
    let before = review(vec![item("bob", "reader", Elevation::None)]);
    let mut after = review(vec![]);
    after.scopes[0] = scope(Some("Sales"), ScopeState::Partial);
    let c = compare_reviews(&before, &after, &[], TODAY);
    assert_eq!(kinds(&c), [(ChangeKind::UnconfirmedRemoval, "bob")]);
    assert!(c.has_unconfirmed(&after));
    let c = compare_reviews(&after, &before, &[], TODAY);
    assert_eq!(kinds(&c), [(ChangeKind::UnconfirmedAddition, "bob")]);

    // A database the server no longer lists really is gone.
    let mut dropped = review(vec![]);
    dropped.scopes[0] = scope(Some("Other"), ScopeState::Complete);
    dropped.servers[0].databases_seen = vec!["Other".to_string()];
    let c = compare_reviews(&before, &dropped, &[], TODAY);
    assert_eq!(kinds(&c), [(ChangeKind::Removed, "bob")]);
}

#[test]
fn removing_a_deny_and_reenabling_an_account_are_escalations() {
    let mut deny = item("ann", "SELECT", Elevation::None);
    deny.denied = true;
    deny.key = deny.compute_key();
    let mut account = item("old", "CONNECT", Elevation::None);
    account.kind = AssignmentKind::Account;
    account.key = account.compute_key();
    let mut disabled = account.clone();
    disabled.flags.insert(AccountFlag::Disabled);
    let c = compare_reviews(
        &review(vec![deny, disabled]),
        &review(vec![account]),
        &[],
        TODAY,
    );
    assert_eq!(c.count(ChangeKind::Escalated), 2);
}

#[test]
fn people_joining_a_group_are_changes_and_unread_groups_are_not_departures() {
    let group = |status, people: &[&str]| GroupExpansion {
        server: ADDRESS.to_string(),
        group: "CORP\\Finance".to_string(),
        status,
        source: GroupSource::Server,
        notes: Vec::new(),
        members: people
            .iter()
            .map(|p| GroupMember {
                name: (*p).to_string(),
                kind: MemberKind::Person,
                path: vec!["CORP\\Finance".to_string()],
            })
            .collect(),
    };
    let mut before = review(vec![item("CORP\\Finance", "db_owner", Elevation::Elevated)]);
    let mut after = before.clone();
    before.groups = vec![group(GroupStatus::Expanded, &["ann"])];
    after.groups = vec![group(GroupStatus::Expanded, &["bob"])];
    let c = compare_reviews(&before, &after, &[], TODAY);
    assert_eq!(
        kinds(&c),
        [
            (ChangeKind::MemberAdded, "bob"),
            (ChangeKind::MemberRemoved, "ann")
        ]
    );
    assert_eq!(c.changes[0].elevation, Elevation::Elevated);
    after.groups = vec![group(GroupStatus::NotExpanded, &[])];
    let c = compare_reviews(&before, &after, &[], TODAY);
    assert_eq!(kinds(&c), [(ChangeKind::UnconfirmedRemoval, "ann")]);
}

#[test]
fn approvals_cover_only_what_they_name_and_lapse() {
    let before = review(vec![]);
    let after = review(vec![
        item("cat", "db_owner", Elevation::Elevated),
        item("dan", "db_owner", Elevation::Elevated),
    ]);
    let header = "server,database,principal,entitlement,resource,reason,expires\n";
    let list = |row: &str| parse_expected_changes(&format!("{header}{row}\n"));
    let good = list("*,Sales,cat,db_owner,,CHG-1,2026-12-24").unwrap();
    let c = compare_reviews(&before, &after, &good, TODAY);
    let left: Vec<&str> = c
        .unexpected(&[ChangeKind::Added])
        .iter()
        .map(|x| x.principal.as_str())
        .collect();
    assert_eq!(left, ["dan"]);
    let c = compare_reviews(&before, &after, &good, "2026-12-25");
    assert_eq!(c.unexpected(&[ChangeKind::Added]).len(), 2);
    assert!(list("*,*,*,*,*,all,").is_err());
    assert!(list("*,*,cat,db_owner,*,,").is_err());
    assert!(list("*,*,cat,db_owner,*,why,next week").is_err());
}

#[test]
fn decisions_append_and_the_log_shows_tampering() {
    let mut r = review(vec![item("ann", "db_owner", Elevation::Elevated)]);
    let key = r.items[0].key.clone();
    let keys = [key.clone()];
    assert_eq!(
        record_decision(&mut r, &keys, Decision::Keep, "  ", "", AT),
        Err(DecisionError::NoReviewer)
    );
    record_decision(&mut r, &keys, Decision::Keep, "Lee", "", AT).unwrap();
    record_decision(&mut r, &keys, Decision::Revoke, "Lee", "left", AT).unwrap();
    assert_eq!(r.decisions.len(), 2);
    assert_eq!(current_decisions(&r)[&key].decision, Decision::Revoke);
    let (_, integrity) = AccessReview::from_json(&r.to_json()).unwrap();
    assert!(
        integrity.is_intact(),
        "deciding does not change the collected data"
    );

    let mut edited = r.clone();
    edited.decisions[0].reviewer = "Someone else".to_string();
    assert!(!verify_decision_log(&edited));
    let mut dropped = r.clone();
    dropped.decisions.remove(0);
    assert!(!verify_decision_log(&dropped));

    let c = compare_reviews(&r, &r.clone(), &[], TODAY);
    assert_eq!(c.outstanding_revokes, [key]);
}

#[test]
fn review_files_detect_edits_and_survive_newer_fields() {
    let r = review(vec![item("ann", "db_owner", Elevation::Elevated)]);
    let edited = r.to_json().replace("\"ann\"", "\"bob\"");
    let (_, integrity) = AccessReview::from_json(&edited).unwrap();
    assert!(!integrity.content_matches);

    // A later version adds a field and hashes it; this version must not call that tampering.
    let mut value: serde_json::Value = serde_json::from_str(&r.to_json()).unwrap();
    value["added_later"] = serde_json::json!(1);
    let (_, integrity) = AccessReview::from_json(&value.to_string()).unwrap();
    assert!(
        !integrity.content_matches,
        "an unhashed extra field is a change"
    );
    value["content_sha256"] = serde_json::json!(model::content_hash_of(&value));
    let (_, integrity) = AccessReview::from_json(&value.to_string()).unwrap();
    assert!(
        integrity.is_intact(),
        "a field this version does not know still verifies"
    );
    assert_eq!(
        AccessReview::from_json("{}").unwrap_err(),
        ReviewFileError::NotAReview
    );
    value["format_version"] = serde_json::json!(99);
    assert!(matches!(
        AccessReview::from_json(&value.to_string()),
        Err(ReviewFileError::NewerFormat { version: 99 })
    ));
}

#[test]
fn a_filled_in_sheet_applies_all_or_nothing() {
    let mut r = review(vec![
        item("=cmd|calc", "db_owner", Elevation::Elevated),
        item("bob", "reader", Elevation::None),
    ]);
    let sheet = decision_sheet_csv(&r, None);
    assert!(
        sheet.contains("'=cmd|calc"),
        "a name must not run as a formula"
    );
    let fill = |text: &str, principal: &str, decision: &str, reviewer: &str| {
        let mut reader = csv::Reader::from_reader(text.as_bytes());
        let mut out = csv::Writer::from_writer(Vec::new());
        out.write_record(reader.headers().unwrap().clone().iter())
            .unwrap();
        for row in reader.records() {
            let mut row: Vec<String> = row.unwrap().iter().map(str::to_string).collect();
            if row[5].contains(principal) {
                row[12] = decision.to_string();
                row[13] = reviewer.to_string();
            }
            out.write_record(&row).unwrap();
        }
        String::from_utf8(out.into_inner().unwrap()).unwrap()
    };
    let good = fill(
        &fill(&sheet, "cmd", "Revoke", "Lee"),
        "bob",
        "needs follow-up",
        "",
    );
    assert_eq!(import(&mut r, &good, "Kim"), Ok(2));
    assert_eq!(r.decisions.len(), 2);
    assert!(
        r.decisions
            .iter()
            .any(|d| d.reviewer == "Kim" && d.decision == Decision::FollowUp)
    );
    // Importing the same sheet again adds nothing to the log.
    assert_eq!(import(&mut r, &good, "Kim"), Ok(0));

    let fresh = decision_sheet_csv(&r, None);
    let bad = fill(&fill(&fresh, "cmd", "maybe", "Lee"), "bob", "keep", "Lee");
    let before = r.decisions.len();
    assert!(matches!(
        import(&mut r, &bad, ""),
        Err(SheetError::Rows { problems }) if problems.len() == 1
    ));
    assert_eq!(r.decisions.len(), before);
    let mut other = review(r.items.clone());
    assert!(import(&mut other, &good, "Kim").is_err());
}

#[test]
fn revoke_scripts_quote_names_and_cannot_be_broken_out_of() {
    let mut deny = item("ann", "SELECT", Elevation::None);
    deny.kind = AssignmentKind::Permission;
    deny.resource_id = Some("schema:dbo".to_string());
    deny.denied = true;
    let mut group = item("CORP\\Finance", "CONNECT", Elevation::None);
    group.kind = AssignmentKind::Account;
    group.principal_id = "server:CORP\\Finance".to_string();
    group.principal_kind = PrincipalKind::Group;
    group.database = None;
    let mut items = vec![
        item("x]; DROP TABLE t; --", "db_owner", Elevation::Elevated),
        item("CORP\\dba", "db_owner", Elevation::Elevated),
        deny,
        group,
    ];
    for i in &mut items {
        i.key = i.compute_key();
    }
    let mut r = review(items);
    assert!(build_revoke_script(&r).is_empty());
    let keys: Vec<String> = r.items.iter().map(|i| i.key.clone()).collect();
    record_decision(
        &mut r,
        &keys,
        Decision::Revoke,
        "Lee",
        "gone\nDROP DATABASE Sales;",
        AT,
    )
    .unwrap();
    let scripts = build_revoke_script(&r);
    let text = &scripts[0].text;
    assert!(text.contains("ALTER ROLE [db_owner] DROP MEMBER [x]]; DROP TABLE t; --];"));
    assert!(text.contains("REVOKE CONNECT SQL FROM [CORP\\Finance];"));
    assert!(text.contains("USE [Sales];"));
    let last = text
        .find("LAST: access of the account that collected")
        .expect("own section");
    assert!(last < text.find("[CORP\\dba]").expect("the collector's row"));
    assert!(last > text.find("[CORP\\Finance]").expect("the others"));
    assert!(text.lines().all(|l| !l.starts_with("DROP")), "{text}");
    assert_eq!((scripts[0].statements, scripts[0].by_hand), (0, 4));
}

#[test]
fn evidence_escapes_names_and_verifies() {
    let mut r = review(vec![item(
        "<script>x</script>",
        "db_owner",
        Elevation::Elevated,
    )]);
    let keys = [r.items[0].key.clone()];
    record_decision(&mut r, &keys, Decision::Revoke, "Lee", "", AT).unwrap();
    let c = compare_reviews(&review(vec![]), &r, &[], TODAY);
    let pack = build_evidence_pack(&r, Some(&c), None, AT);
    let file = |name: &str| pack.files.iter().find(|f| f.name == name).expect(name);
    let report = &file("report.html").contents;
    assert!(!report.contains("<script>"));
    assert!(report.contains("not a certification"));
    assert!(
        file("revoke-script-1.sql")
            .contents
            .contains("has not run any of it")
    );

    let manifest = &file(MANIFEST).contents;
    let read = |name: &str| Ok(file(name).contents.clone().into_bytes());
    assert_eq!(verify_manifest(manifest, &read), Ok(Vec::new()));
    let edited = |name: &str| {
        let mut bytes = file(name).contents.clone().into_bytes();
        if name == "access.csv" {
            bytes.push(b' ');
        }
        Ok(bytes)
    };
    let problems = verify_manifest(manifest, &edited).unwrap();
    assert!(problems.len() == 1 && problems[0].starts_with("access.csv"));
    let outside = manifest.replace("access.csv", "../access.csv");
    let touched = |name: &str| {
        assert!(
            !name.contains(".."),
            "a manifest must not read outside its folder"
        );
        Ok(Vec::new())
    };
    assert!(!verify_manifest(&outside, &touched).unwrap().is_empty());
}

const MANIFEST: &str = evidence::MANIFEST_NAME;

#[test]
fn the_library_is_encrypted_and_refuses_swapped_files() {
    use crate::security_simulator::MemorySnapshotKey;
    use std::sync::Arc;
    let dir = tempfile::tempdir().unwrap();
    let store = ReviewStore::new(
        dir.path().join("reviews"),
        Arc::new(MemorySnapshotKey::default()),
    );
    assert_eq!(store.list().unwrap(), (Vec::new(), 0));
    let a = review(vec![item("ann", "db_owner", Elevation::Elevated)]);
    let b = review(vec![item("bob", "reader", Elevation::None)]);
    store.save(&a).unwrap();
    store.save(&b).unwrap();
    let (loaded, integrity) = store.load(&a.id).unwrap();
    assert!(loaded == a && integrity.is_intact());
    let file = |id: &str| store.root().join(format!("{id}.sqlly-review"));
    let raw = std::fs::read(file(&a.id)).unwrap();
    assert!(!raw.windows(8).any(|w| w == b"db_owner"));
    assert_eq!(store.list().unwrap().0.len(), 2);

    std::fs::copy(file(&b.id), file(&a.id)).unwrap();
    assert!(store.load(&a.id).is_err());
    store.delete(&b.id).unwrap();
    assert!(store.load(&b.id).is_err());
    assert!(store.load("../../etc/passwd").is_err());
}

#[test]
fn a_review_a_scanner_has_open_is_saved_a_moment_later_or_stays_as_it_was() {
    use crate::private_file::scanner;
    use crate::security_simulator::MemorySnapshotKey;
    let dir = tempfile::tempdir().unwrap();
    let key = std::sync::Arc::new(MemorySnapshotKey::default());
    let store = ReviewStore::new(dir.path().join("reviews"), key);
    let mut r = review(vec![item("ann", "db_owner", Elevation::Elevated)]);
    store.save(&r).unwrap();
    let files = || std::fs::read_dir(store.root()).unwrap().count();
    let before = files();

    r.name = "Q4, second".to_string();
    scanner::refuses(3);
    store.save(&r).unwrap();
    assert_eq!(store.load(&r.id).unwrap().0.name, "Q4, second");

    r.name = "never saved".to_string();
    scanner::refuses(9);
    assert!(store.save(&r).is_err());
    scanner::refuses(0);
    assert_eq!(store.load(&r.id).unwrap().0.name, "Q4, second");
    assert_eq!(files(), before, "no temporary file");

    scanner::refuses(3);
    store.delete(&r.id).unwrap();
    assert!(store.load(&r.id).is_err());
}

#[test]
fn a_save_clears_old_unfinished_files_of_this_library_only() {
    use crate::private_file::temporary_beside;
    use crate::security_simulator::MemorySnapshotKey;
    let dir = tempfile::tempdir().unwrap();
    let key = std::sync::Arc::new(MemorySnapshotKey::default());
    let store = ReviewStore::new(dir.path().join("reviews"), key);
    let r = review(vec![item("ann", "db_owner", Elevation::Elevated)]);
    store.save(&r).unwrap();

    let put = |path: std::path::PathBuf, hours: u64| {
        std::fs::write(&path, "x").unwrap();
        let at = std::time::SystemTime::now() - std::time::Duration::from_secs(hours * 3600);
        filetime::set_file_mtime(&path, filetime::FileTime::from_system_time(at)).unwrap();
        path
    };
    // Every file a save writes, under the name the writer itself gives it until it is complete.
    let written: Vec<std::path::PathBuf> = std::fs::read_dir(store.root())
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.file_stem().and_then(|s| s.to_str()) == Some(r.id.as_str()))
        .collect();
    assert_eq!(written.len(), 2, "the review and its summary: {written:?}");
    let unfinished = |p: &std::path::PathBuf| temporary_beside(p).unwrap();
    let gone: Vec<_> = written.iter().map(|p| put(unfinished(p), 30)).collect();

    let other = |name: String| store.root().join(name);
    let id = uuid::Uuid::new_v4;
    let stay = [
        put(unfinished(&written[0]), 1),
        put(unfinished(&other("notes.sqlly-review".to_string())), 30),
        put(unfinished(&other(format!("{}.csv", id()))), 30),
        put(unfinished(&written[0]).with_extension("bak"), 30),
        put(other(format!("{}.sqlly-review", id())), 30),
    ];
    store.save(&r).unwrap();
    assert!(gone.iter().all(|p| !p.exists()));
    assert!(stay.iter().all(|p| p.exists()));
    assert!(store.load(&r.id).unwrap().1.is_intact());
}

/// The two have version numbers of their own, and files from before the name was recorded still open.
#[test]
fn the_report_names_the_program_that_collected() {
    for (recorded, shown) in [
        ("1.73.1", ". SQLly 1.73.1."),
        ("sqlly-cli 1.53.0", ". sqlly-cli 1.53.0."),
    ] {
        let mut r = review(vec![item("ann", "db_owner", Elevation::Elevated)]);
        r.tool_version = recorded.to_string();
        r.seal();
        let (r, integrity) = AccessReview::from_json(&r.to_json()).unwrap();
        assert!(integrity.is_intact());
        let pack = build_evidence_pack(&r, None, None, "2026-12-24T12:00:00Z");
        let report = pack.files.iter().find(|f| f.name == "report.html").unwrap();
        assert!(report.contents.contains(shown), "{recorded}");
    }
}

/// Findings of the independent review, each through `collect` or the output a person receives.
mod fifth_review;
mod findings;
mod fourth_review;
mod second_review;
mod sixth_review;
mod third_review;
mod wide_worlds;
mod worlds;
