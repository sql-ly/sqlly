//! Prove Migration against live servers: the same rows are written to every
//! server given, each ordered pair is checked, then differences are planted
//! and every one of them has to be found.
//!
//! Opt-in. Each server is `host:port/database/user`, and its password comes
//! from the variable named next to it:
//!
//! - `SQLLY_PROOF_MSSQL`, `SQLLY_PROOF_PG`, `SQLLY_PROOF_MYSQL` with
//!   `SQLLY_PROOF_PASSWORD`
//! - `SQLLY_PROOF_ORACLE` with `SQLLY_PROOF_ORACLE_PASSWORD`
//!
//! The databases must exist; the tables `mp_live` and `mp_live_child` in them
//! are dropped and created again, and dropped at the end. The `hard` tests
//! also create and drop a second database and a login, both named
//! `migration_proof_two`, on SQL Server, PostgreSQL and MySQL.

#![cfg(not(target_arch = "wasm32"))]

use std::sync::Arc;

use sqlly_core::{ConnectionProfile, DatabaseType, SecretProvider, SecretRef};
use sqlly_services::Services;
use sqlly_services::datacompare::proof::checkpoint::{Checkpoint, Earlier, Existing, Header};
use sqlly_services::datacompare::proof::plan::{Endpoint, Plan};
use sqlly_services::datacompare::proof::reader::{Side, Throttle};
use sqlly_services::datacompare::proof::report::{
    Activity, Outcome, Report, StructureStatus, Verdict,
};
use sqlly_services::datacompare::proof::run::{draft_plan, run};
use sqlly_services::datacompare::proof::structure::FindingKind;
use sqlly_services::datacompare::proof::types::Dialect;
use sqlly_services::masking::MaskingRules;
use tokio_util::sync::CancellationToken;

#[path = "migration_proof_live/hard.rs"]
mod hard;

const ROWS: i64 = 400;

struct Server {
    side: Side,
    schemas: Vec<String>,
}

fn server(services: &Services, var: &str, password: &str, kind: DatabaseType) -> Option<Server> {
    let spec = std::env::var(var).ok()?;
    let mut parts = spec.split('/');
    let (host, port) = parts.next()?.split_once(':')?;
    let (database, user) = (parts.next()?, parts.next()?);
    let mut profile = ConnectionProfile::sql_login(
        var,
        host,
        user,
        SecretRef {
            provider: SecretProvider::Environment,
            key: password.into(),
        },
    );
    profile.port = port.parse().ok()?;
    profile.database = Some(database.into());
    profile.database_type = kind;
    profile.encrypt = false;
    profile.trust_server_certificate = true;
    // The check has to work on a connection that allows nothing else.
    profile.block_all_but_select = true;
    let side = Side::new(profile, services.queries.clone(), MaskingRules::default())?;
    // Oracle reads the login's own schema; the others every user schema.
    let schemas = if side.dialect == Dialect::Oracle {
        vec![user.to_ascii_uppercase()]
    } else {
        Vec::new()
    };
    Some(Server { side, schemas })
}

fn servers() -> Vec<Server> {
    let services = Services::new();
    let all = [
        ("SQLLY_PROOF_MSSQL", DatabaseType::SqlServer),
        ("SQLLY_PROOF_PG", DatabaseType::Postgres),
        ("SQLLY_PROOF_MYSQL", DatabaseType::MySql),
        ("SQLLY_PROOF_ORACLE", DatabaseType::Oracle),
    ];
    all.into_iter()
        .filter_map(|(var, kind)| {
            let password = if kind == DatabaseType::Oracle {
                "SQLLY_PROOF_ORACLE_PASSWORD"
            } else {
                "SQLLY_PROOF_PASSWORD"
            };
            server(&services, var, password, kind)
        })
        .collect()
}

impl Server {
    async fn exec(&self, sql: &str) {
        if let Err(error) = self.try_exec(sql).await {
            let start: String = sql.chars().take(400).collect();
            panic!("{:?}: {error}\n{start}", self.side.dialect);
        }
    }

    async fn try_exec(&self, sql: &str) -> Result<(), String> {
        let mut writer = (*self.side.profile).clone();
        writer.block_all_but_select = false;
        Side::new(writer, self.side.queries.clone(), MaskingRules::default())
            .expect("a supported engine")
            .stream(
                "migration-proof-live-setup",
                sql,
                &CancellationToken::new(),
                &mut Throttle::new(0),
                |_| Ok(()),
            )
            .await
            .map_err(|error| error.to_string())
    }

    fn endpoint(&self) -> Endpoint {
        Endpoint {
            connection: self.side.profile.name.clone(),
            database: self.side.profile.database.clone(),
            schemas: self.schemas.clone(),
        }
    }

    async fn drop_tables(&self) {
        for table in ["mp_live_child", "mp_live"] {
            let _ = self.try_exec(&format!("DROP TABLE {table}")).await;
        }
    }

    async fn create(&self) {
        self.drop_tables().await;
        let columns = match self.side.dialect {
            Dialect::SqlServer => {
                "id int IDENTITY(1,1) NOT NULL PRIMARY KEY, amount decimal(28,10), qty bigint, note nvarchar(200), body nvarchar(max), tag nchar(5), born date, seen datetime2(6), moment datetimeoffset(6), ratio float, flag bit, code uniqueidentifier, bytes varbinary(50), UNIQUE (qty)"
            }
            Dialect::Postgres => {
                "id serial NOT NULL PRIMARY KEY, amount numeric(28,10), qty bigint, note varchar(200), body text, tag char(5), born date, seen timestamp(6), moment timestamptz(6), ratio double precision, flag boolean, code uuid, bytes bytea, UNIQUE (qty)"
            }
            Dialect::MySql => {
                "id int NOT NULL AUTO_INCREMENT PRIMARY KEY, amount decimal(28,10), qty bigint, note varchar(200), body longtext, tag char(5), born date, seen datetime(6), moment timestamp(6) NULL, ratio double, flag tinyint(1), code char(36), bytes varbinary(50), UNIQUE (qty)"
            }
            Dialect::Oracle => {
                "id NUMBER(10) PRIMARY KEY, amount NUMBER(28,10), qty NUMBER(19), note NVARCHAR2(200), body NCLOB, tag NCHAR(5), born DATE, seen TIMESTAMP(6), moment TIMESTAMP(6) WITH LOCAL TIME ZONE, ratio BINARY_DOUBLE, flag NUMBER(1), code RAW(16), bytes RAW(50), UNIQUE (qty)"
            }
            Dialect::Sqlite => unreachable!("not a server"),
        };
        let extra = if self.side.dialect == Dialect::MySql {
            " CHARACTER SET utf8mb4"
        } else {
            ""
        };
        self.exec(&format!("CREATE TABLE mp_live ({columns}){extra}"))
            .await;
        self.exec(
            "CREATE TABLE mp_live_child (parent int NOT NULL, line int NOT NULL, PRIMARY KEY (parent, line), FOREIGN KEY (parent) REFERENCES mp_live (id))",
        )
        .await;
        let ids: Vec<i64> = (1..=ROWS).collect();
        for chunk in ids.chunks(50) {
            let rows: Vec<String> = chunk
                .iter()
                .map(|id| {
                    let values: Vec<String> = (0..COLUMNS.len())
                        .map(|at| self.literal(&value(*id, at)))
                        .collect();
                    format!("({id}, {})", values.join(", "))
                })
                .collect();
            let insert = format!(
                "INSERT INTO mp_live (id, {}) VALUES {}",
                COLUMNS.join(", "),
                rows.join(", ")
            );
            self.exec(&match self.side.dialect {
                Dialect::SqlServer => format!(
                    "SET IDENTITY_INSERT mp_live ON; {insert}; SET IDENTITY_INSERT mp_live OFF"
                ),
                _ => insert,
            })
            .await;
        }
        self.exec("INSERT INTO mp_live_child (parent, line) SELECT id, 1 FROM mp_live")
            .await;
    }

    fn literal(&self, value: &Value) -> String {
        let dialect = self.side.dialect;
        let quoted = |s: &str| s.replace('\'', "''");
        match value {
            Value::Null => "NULL".into(),
            Value::Number(n) => n.clone(),
            Value::Text(s) => match dialect {
                Dialect::SqlServer | Dialect::Oracle => format!("N'{}'", quoted(s)),
                _ => format!("'{}'", quoted(s)),
            },
            // Far past every preview limit and Oracle's 4,000-byte strings.
            Value::Long(last) => match dialect {
                Dialect::SqlServer => {
                    format!("REPLICATE(CONVERT(nvarchar(max), N'abc'), 5000) + N'{last}'")
                }
                Dialect::Oracle => {
                    let part = "TO_NCLOB(RPAD('abc', 3000, 'abc'))";
                    format!("{} || N'{last}'", [part; 5].join(" || "))
                }
                _ => format!("CONCAT(REPEAT('abc', 5000), '{last}')"),
            },
            Value::Date(s) => match dialect {
                Dialect::SqlServer | Dialect::MySql => format!("'{s}'"),
                _ => format!("DATE '{s}'"),
            },
            Value::Stamp(s) => match dialect {
                Dialect::SqlServer | Dialect::MySql => format!("'{s}'"),
                _ => format!("TIMESTAMP '{s}'"),
            },
            Value::Instant(s) => match dialect {
                Dialect::SqlServer => format!("'{s} +00:00'"),
                Dialect::MySql => format!("CONVERT_TZ('{s}', '+00:00', @@session.time_zone)"),
                Dialect::Oracle => format!("TIMESTAMP '{s} +00:00'"),
                _ => format!("TIMESTAMPTZ '{s}+00'"),
            },
            Value::Flag(on) => match dialect {
                Dialect::Postgres => on.to_string(),
                _ => i32::from(*on).to_string(),
            },
            Value::Uuid(s) => match dialect {
                Dialect::Oracle => format!("HEXTORAW('{}')", s.replace('-', "")),
                _ => format!("'{s}'"),
            },
            Value::Bytes(hex) => match dialect {
                Dialect::SqlServer => format!("0x{hex}"),
                Dialect::Postgres => format!("'\\x{hex}'"),
                Dialect::MySql => format!("X'{hex}'"),
                _ => format!("HEXTORAW('{hex}')"),
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
enum Value {
    Null,
    Number(String),
    Text(String),
    /// 15,000 characters, then this one.
    Long(char),
    Date(String),
    Stamp(String),
    Instant(String),
    Flag(bool),
    Uuid(String),
    Bytes(String),
}

/// All but the key.
const COLUMNS: [&str; 12] = [
    "amount", "qty", "note", "body", "tag", "born", "seen", "moment", "ratio", "flag", "code",
    "bytes",
];

/// The value every server gets for a column (index into [`COLUMNS`]) of a row.
/// The first rows hold the edges; every seventh cell is NULL, except in the
/// unique column, where SQL Server allows only one.
fn value(id: i64, column: usize) -> Value {
    if COLUMNS[column] != "qty" && (id + column as i64) % 7 == 0 {
        return Value::Null;
    }
    let pick = |edges: &[&str], other: String| {
        edges
            .get(usize::try_from(id - 1).unwrap_or(usize::MAX))
            .map_or(other, |edge| (*edge).to_string())
    };
    match COLUMNS[column] {
        "amount" => Value::Number(pick(
            &[
                "0",
                "0.0000000001",
                "-0.0000000001",
                "999999999999999999.9999999999",
                "-999999999999999999.9999999999",
                "0.5",
                "-0.5",
                "10",
                "100.10",
            ],
            format!("{}.{:04}", id * 37 - 5000, id),
        )),
        "qty" => Value::Number(pick(
            &["-9223372036854775808", "9223372036854775807", "0", "-1"],
            (id * 1000).to_string(),
        )),
        "note" => Value::Text(pick(
            &[
                "plain",
                "it's quoted",
                "Zürich žluťoučký",
                "日本語テキスト",
                "emoji 😀 end",
                "trailing space ",
                " leading",
                "tab\tand\nline",
                "e\u{301} combining",
            ],
            format!("note {id}"),
        )),
        "body" if id % 20 == 1 => Value::Long('x'),
        "body" => Value::Text(format!("body {id}")),
        "tag" => Value::Text(["A", "BB", "CCCCC"][(id % 3) as usize].into()),
        "born" => Value::Date(pick(
            &["1753-01-01", "9999-12-31", "1900-02-28", "2024-02-29"],
            format!("2020-{:02}-{:02}", id % 12 + 1, id % 28 + 1),
        )),
        "seen" => Value::Stamp(pick(
            &[
                "1753-01-01 00:00:00.000000",
                "9999-12-31 23:59:59.999999",
                "1999-12-31 23:59:59.500000",
                "2024-02-29 12:00:00.000001",
            ],
            format!(
                "2021-{:02}-11 08:{:02}:07.{:06}",
                id % 12 + 1,
                id % 60,
                id * 7
            ),
        )),
        "moment" => Value::Instant(pick(
            &[
                "1970-01-02 00:00:00.000000",
                "2037-12-31 23:59:59.999999",
                "2024-03-31 01:30:00.000000",
                "2024-10-27 00:30:00.000000",
                "2024-10-27 01:30:00.000000",
            ],
            format!("2022-{:02}-15 {:02}:30:00.{:06}", id % 12 + 1, id % 24, id),
        )),
        "ratio" => Value::Number(pick(
            &["0", "0.1", "-1.5", "1e100", "1e-100", "123456789.123456789"],
            format!("{id}.25"),
        )),
        "flag" => Value::Flag(id % 2 == 0),
        "code" => Value::Uuid(format!("0f1e2d3c-4b5a-6978-8796-a5b4c3d2{id:04x}")),
        _ => Value::Bytes(pick(&["00", "ff00ff", "0a0d"], format!("{id:08x}00"))),
    }
}

/// Another value that differs from it by as little as the column can show.
fn nudged(id: i64, column: usize) -> Value {
    match value(id, column) {
        Value::Null => value(id + 1, column),
        Value::Number(n) if COLUMNS[column] == "amount" => {
            // The tenth decimal.
            let mut padded = if n.contains('.') { n } else { format!("{n}.") };
            while padded.len() - padded.find('.').unwrap_or(0) < 10 {
                padded.push('0');
            }
            Value::Number(padded + "3")
        }
        Value::Number(n) if COLUMNS[column] == "qty" => {
            Value::Number((n.parse::<i64>().expect("qty") + 1).to_string())
        }
        Value::Number(n) => Value::Number(format!("{n}000001")),
        Value::Text(s) if COLUMNS[column] == "tag" => Value::Text(s.to_lowercase()),
        Value::Text(s) => Value::Text(s + " "),
        Value::Long(_) => Value::Long('y'),
        Value::Date(s) => Value::Date(s.replace("2020-", "2019-")),
        Value::Stamp(s) => Value::Stamp(format!("{}9", &s[..s.len() - 1])),
        Value::Instant(s) => Value::Instant(format!("{}9", &s[..s.len() - 1])),
        Value::Flag(on) => Value::Flag(!on),
        Value::Uuid(s) => Value::Uuid(s.replace("0f1e", "0f1f")),
        Value::Bytes(hex) => Value::Bytes(hex + "00"),
    }
}

/// A login that may not see whether Oracle redacts values never gets a match on
/// its own; the tests of everything else accept that. What it does without is
/// tested in `hard`.
fn accept_redaction(plan: &mut Plan, source: &Server, target: &Server) {
    use sqlly_services::datacompare::proof::doubt::{DoubtAbout, acceptances};
    let keys = acceptances(
        DoubtAbout::Redaction,
        &source.side.profile,
        &target.side.profile,
    );
    plan.set_accepted(&keys, true);
}

async fn check(source: &Server, target: &Server, edit: impl FnOnce(&mut Plan)) -> Report {
    check_tables("mp_live", 2, source, target, edit).await
}

async fn check_tables(
    prefix: &str,
    tables: usize,
    source: &Server,
    target: &Server,
    edit: impl FnOnce(&mut Plan),
) -> Report {
    let mut plan = draft_plan(
        (&source.side, source.endpoint()),
        (&target.side, target.endpoint()),
        &CancellationToken::new(),
    )
    .await
    .expect("read both catalogs");
    // Whatever else lives in the databases is not part of this test.
    plan.tables
        .retain(|pair| pair.source.table.to_lowercase().starts_with(prefix));
    assert_eq!(plan.tables.len(), tables, "{:?}", plan.source_left_out);
    plan.limits.rows_per_range = 60;
    accept_redaction(&mut plan, source, target);
    edit(&mut plan);
    plan.validate().expect("a valid plan");
    run(
        plan,
        source.side.clone(),
        target.side.clone(),
        Checkpoint::none(),
        Earlier::default(),
        CancellationToken::new(),
        Arc::new(|_| {}),
    )
    .await
    .expect("the run")
}

fn planned(
    report: &Report,
) -> impl Iterator<Item = &sqlly_services::datacompare::proof::report::TableReport> {
    report
        .tables
        .iter()
        .filter(|table| table.source.is_some() && table.target.is_some())
}

#[tokio::test(flavor = "multi_thread")]
async fn copies_match_and_planted_differences_are_found() {
    let servers = servers();
    if servers.len() < 2 {
        eprintln!("skipping: fewer than two SQLLY_PROOF_* servers are set");
        return;
    }
    for server in &servers {
        server.create().await;
    }

    for source in &servers {
        for target in &servers {
            let (a, b) = (source.side.dialect, target.side.dialect);
            if a == b {
                continue;
            }
            for server_checksums in [true, false] {
                let report = check(source, target, |plan| {
                    plan.server_checksums = server_checksums;
                })
                .await;
                for table in planned(&report) {
                    assert_eq!(
                        table.verdict,
                        Verdict::Matched,
                        "{a:?} -> {b:?}, checksums {server_checksums}: {table:#?}"
                    );
                    if !server_checksums {
                        assert_eq!(table.ranges_by_checksum, 0);
                    }
                    println!(
                        "{a:?} -> {b:?}: {:?} matched, {} of {} ranges by checksum",
                        table.source, table.ranges_by_checksum, table.ranges
                    );
                }
                assert_eq!(report.structure_status, StructureStatus::Checked);
                // The copies wrote their own ids, so PostgreSQL did not advance
                // its sequence: a real migration trap. The Oracle table has no
                // automatic number (the login may not create sequences).
                let wanted = match b {
                    Dialect::Postgres => Some(FindingKind::AutomaticNumberBehind),
                    Dialect::Oracle => Some(FindingKind::AutomaticNumberMissing),
                    _ => None,
                };
                let expected = usize::from(wanted.is_some());
                for finding in report.structure.iter().filter(|f| f.is_problem()) {
                    assert_eq!(Some(finding.kind), wanted, "{a:?} -> {b:?}: {finding:?}");
                }
                assert_eq!(
                    report.structure.iter().filter(|f| f.is_problem()).count(),
                    expected,
                    "{a:?} -> {b:?}: {:#?}",
                    report.structure
                );
            }
        }
    }

    // One changed cell per column, each in its own row past the edge values,
    // plus a row missing and a row too many.
    let planted: Vec<i64> = (0..COLUMNS.len() as i64)
        .map(|at| 100 + at * 20 + 1)
        .collect();
    for (target_at, target) in servers.iter().enumerate() {
        for (column, id) in planted.iter().enumerate() {
            target
                .exec(&format!(
                    "UPDATE mp_live SET {} = {} WHERE id = {id}",
                    COLUMNS[column],
                    target.literal(&nudged(*id, column))
                ))
                .await;
        }
        target
            .exec("DELETE FROM mp_live_child WHERE parent = 377")
            .await;
        target.exec("DELETE FROM mp_live WHERE id = 377").await;
        target
            .exec("INSERT INTO mp_live_child (parent, line) VALUES (5, 2)")
            .await;

        for source in servers.iter().skip(target_at + 1) {
            let (a, b) = (source.side.dialect, target.side.dialect);
            for server_checksums in [true, false] {
                let report = check(source, target, |plan| {
                    plan.server_checksums = server_checksums;
                })
                .await;
                assert_eq!(report.outcome, Outcome::Different);
                let mut tables: Vec<_> = planned(&report).collect();
                tables.sort_by_key(|t| t.source.as_ref().map(|s| s.table.len()));
                let context = format!("{a:?} -> {b:?}, checksums {server_checksums}");
                assert_eq!(tables[0].counts.missing, 1, "{context}: {:#?}", tables[0]);
                assert_eq!(tables[0].counts.extra, 0, "{context}: {:#?}", tables[0]);
                assert_eq!(tables[1].counts.missing, 1, "{context}: {:#?}", tables[1]);
                assert_eq!(tables[1].counts.extra, 1, "{context}: {:#?}", tables[1]);
                let mut found: Vec<String> = tables[0]
                    .examples
                    .iter()
                    .flat_map(|e| e.cells.iter().map(|c| c.column.to_lowercase()))
                    .collect();
                found.sort();
                let mut wanted: Vec<String> = COLUMNS.iter().map(ToString::to_string).collect();
                wanted.sort();
                assert_eq!(found, wanted, "{context}: {:#?}", tables[0].examples);
                assert_eq!(tables[0].counts.changed, COLUMNS.len() as u64, "{context}");
            }
        }
        // Every later target is compared with untouched sources only.
        target.create().await;
    }
    for server in &servers {
        server.drop_tables().await;
    }
}

/// Every type a server can hash, on every pair: the servers must agree with
/// each other, and one changed row must still be found.
#[tokio::test(flavor = "multi_thread")]
async fn server_checksums_agree_and_still_find_a_change() {
    const HASHED: &str = "amount, qty, note, born, seen, moment, flag";
    let servers = servers();
    if servers.len() < 2 {
        eprintln!("skipping: fewer than two SQLLY_PROOF_* servers are set");
        return;
    }
    for server in &servers {
        server.create().await;
        let _ = server.try_exec("DROP TABLE mp_sums").await;
        server
            .exec(&match server.side.dialect {
                Dialect::SqlServer => format!(
                    "SELECT ISNULL(CONVERT(int, id), 0) AS id, {HASHED} INTO mp_sums FROM mp_live"
                ),
                // It would convert national text before hashing it, so such
                // columns are always read.
                Dialect::Oracle => format!(
                    "CREATE TABLE mp_sums AS SELECT id, {} FROM mp_live",
                    HASHED.replace("note", "TO_CHAR(note) AS note")
                ),
                _ => format!("CREATE TABLE mp_sums AS SELECT id, {HASHED} FROM mp_live"),
            })
            .await;
        server
            .exec("ALTER TABLE mp_sums ADD PRIMARY KEY (id)")
            .await;
        server.drop_tables().await;
    }
    for changed in [false, true] {
        for source in &servers {
            for target in &servers {
                let (a, b) = (source.side.dialect, target.side.dialect);
                if a == b {
                    continue;
                }
                if changed {
                    target
                        .exec("UPDATE mp_sums SET qty = qty + 1 WHERE id = 200")
                        .await;
                }
                let report = check_tables("mp_sums", 1, source, target, |_| {}).await;
                let table = planned(&report).next().expect("mp_sums");
                println!(
                    "{a:?} -> {b:?}, changed {changed}: {} of {} ranges by checksum",
                    table.ranges_by_checksum, table.ranges
                );
                assert!(table.ranges_by_checksum > 0, "{a:?} -> {b:?}: {table:#?}");
                assert_eq!(table.counts.changed, u64::from(changed), "{table:#?}");
                let wanted = if changed {
                    Verdict::Different
                } else {
                    Verdict::Matched
                };
                assert_eq!(table.verdict, wanted, "{a:?} -> {b:?}: {table:#?}");
                if changed {
                    target
                        .exec("UPDATE mp_sums SET qty = qty - 1 WHERE id = 200")
                        .await;
                }
            }
        }
    }
    for server in &servers {
        server.exec("DROP TABLE mp_sums").await;
    }
}

/// Oracle keeps empty text as NULL. A strict check reports it; the tolerance
/// accepts it and says how many values it changed.
#[tokio::test(flavor = "multi_thread")]
async fn oracle_empty_text_needs_its_tolerance() {
    let servers = servers();
    let find = |dialect| servers.iter().find(|s| s.side.dialect == dialect);
    let (Some(oracle), Some(pg)) = (find(Dialect::Oracle), find(Dialect::Postgres)) else {
        eprintln!("skipping: SQLLY_PROOF_ORACLE and SQLLY_PROOF_PG are both needed");
        return;
    };
    for (server, text) in [(oracle, "VARCHAR2(20)"), (pg, "text")] {
        let _ = server.try_exec("DROP TABLE mp_empty").await;
        server
            .exec(&format!(
                "CREATE TABLE mp_empty (id int PRIMARY KEY, note {text})"
            ))
            .await;
        server
            .exec("INSERT INTO mp_empty (id, note) VALUES (1, ''), (2, 'x')")
            .await;
    }
    for tolerant in [false, true] {
        let mut plan = draft_plan(
            (&pg.side, pg.endpoint()),
            (&oracle.side, oracle.endpoint()),
            &CancellationToken::new(),
        )
        .await
        .expect("read both catalogs");
        plan.tables
            .retain(|pair| pair.source.table.eq_ignore_ascii_case("mp_empty"));
        plan.tolerances.empty_text_is_null = tolerant;
        accept_redaction(&mut plan, pg, oracle);
        let report = run(
            plan,
            pg.side.clone(),
            oracle.side.clone(),
            Checkpoint::none(),
            Earlier::default(),
            CancellationToken::new(),
            Arc::new(|_| {}),
        )
        .await
        .expect("the run");
        let table = planned(&report).next().expect("mp_empty");
        if tolerant {
            assert_eq!(table.verdict, Verdict::Matched, "{table:#?}");
            assert_eq!(table.columns.iter().map(|c| c.tolerated).sum::<u64>(), 1);
        } else {
            assert_eq!(table.verdict, Verdict::Different);
            assert_eq!(table.counts.changed, 1);
        }
    }
    for server in [oracle, pg] {
        server.exec("DROP TABLE mp_empty").await;
    }
}

/// Every server can tell an untouched table from one written to, so an earlier
/// result is kept for the first and never for the second.
#[tokio::test(flavor = "multi_thread")]
async fn writes_between_two_runs_are_noticed() {
    let servers = servers();
    if servers.len() < 2 {
        eprintln!("skipping: fewer than two SQLLY_PROOF_* servers are set");
        return;
    }
    for server in &servers {
        server.create().await;
    }
    let dir = tempfile::tempdir().unwrap();
    for (at, source) in servers.iter().enumerate() {
        let target = &servers[(at + 1) % servers.len()];
        let context = format!("{:?} -> {:?}", source.side.dialect, target.side.dialect);
        let mut plan = draft_plan(
            (&source.side, source.endpoint()),
            (&target.side, target.endpoint()),
            &CancellationToken::new(),
        )
        .await
        .expect("read both catalogs");
        plan.tables
            .retain(|pair| pair.source.table.eq_ignore_ascii_case("mp_live"));
        accept_redaction(&mut plan, source, target);
        let path = dir.path().join(format!("{at}.jsonl"));
        let check = async |existing| {
            let header = Header::new(plan.fingerprint(), "a".into(), "b".into());
            let (checkpoint, earlier) =
                Checkpoint::open(&path, &header, "t", existing).expect("progress file");
            let report = run(
                plan.clone(),
                source.side.clone(),
                target.side.clone(),
                checkpoint,
                earlier,
                CancellationToken::new(),
                Arc::new(|_| {}),
            )
            .await
            .expect("the run");
            planned(&report).next().expect("mp_live").clone()
        };

        let first = check(Existing::Refuse).await;
        assert_eq!(first.verdict, Verdict::Matched, "{context}: {first:#?}");
        assert_eq!(first.source_activity, Activity::Quiet, "{context}: source");
        assert_eq!(first.target_activity, Activity::Quiet, "{context}: target");
        assert!(check(Existing::Resume).await.from_earlier_run, "{context}");

        // The number of rows stays the same.
        for (server, note) in [(target, "late"), (source, "later")] {
            server
                .exec(&format!(
                    "UPDATE mp_live SET note = '{note}' WHERE id = 150"
                ))
                .await;
            let after = check(Existing::Resume).await;
            assert!(!after.from_earlier_run, "{context}: {note}");
            assert_eq!(after.verdict, Verdict::Different, "{context}: {note}");
        }
        println!("{context}: writes noticed on both sides");
        source.create().await;
        target.create().await;
    }
    for server in &servers {
        server.drop_tables().await;
    }
}
