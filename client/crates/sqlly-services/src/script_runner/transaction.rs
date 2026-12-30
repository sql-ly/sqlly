//! What can and cannot run as one transaction. Everything here is decided
//! from the script's text, before anything runs, so a script that could not
//! be rolled back is refused instead of half kept.

use sqlly_core::{ConnectionKind, ConnectionProfile, DatabaseType, DisplayMessage};
use sqlly_lang::sqllex::{ScriptUnit, StrictLexer};
use sqlly_lang::sqlmodel::Dialect;

/// Whether SQLLY can run a whole script as one transaction on this engine.
pub fn supports_single_transaction(db: DatabaseType) -> bool {
    matches!(
        db.connection_kind(),
        ConnectionKind::Tds
            | ConnectionKind::PostgresWire
            | ConnectionKind::MySqlWire
            | ConnectionKind::SqliteFile
            | ConnectionKind::HranaHttp
            | ConnectionKind::DuckDbFile
            | ConnectionKind::OracleNet
            | ConnectionKind::RedshiftWire
    )
}

/// Why the script cannot run as one transaction on this connection, if it
/// cannot.
pub fn single_transaction_refusal(
    profile: &ConnectionProfile,
    units: &[ScriptUnit],
) -> Option<DisplayMessage> {
    let db = profile.database_type;
    let engine = db.display_name();
    if !supports_single_transaction(db) {
        return Some(
            DisplayMessage::new(
                "services.script_runner.single_engine_unsupported",
                format!(
                    "SQLly cannot run a script as one transaction on {engine}: what has run cannot be rolled back. Run it without the single transaction."
                ),
            )
            .with_arg("engine_name", engine),
        );
    }
    if profile.auto_wrap_rollback {
        return Some(DisplayMessage::new(
            "services.script_runner.single_rollback_connection",
            "This connection rolls back every statement it runs, so a script cannot run on it as one transaction.",
        ));
    }
    units.iter().find_map(|unit| {
        statements(db, &unit.text)
            .into_iter()
            .find_map(|statement| refusal(db, unit, &statement))
    })
}

/// Whether `sql` could have committed before it was cut off. Narrower than
/// [`may_end_transaction`] on SQL Server, where the server can be asked after
/// every batch that ran to its end but not after an interrupted one.
pub fn may_hide_commit(db: DatabaseType, sql: &str) -> bool {
    if db.connection_kind() != ConnectionKind::Tds {
        return may_end_transaction(db, sql);
    }
    let upper = sql.to_ascii_uppercase();
    if ["COMMIT", "ROLLBACK", "EXEC"]
        .iter()
        .any(|word| upper.contains(word))
    {
        return true;
    }
    // A batch may call a procedure by its name alone.
    !read_statement(db, sql).starts_with_any(&[
        "INSERT",
        "UPDATE",
        "DELETE",
        "MERGE",
        "SELECT",
        "WITH",
        "CREATE",
        "ALTER",
        "DROP",
        "TRUNCATE",
        "SET",
        "DECLARE",
        "IF",
        "WHILE",
        "BEGIN",
        "PRINT",
        "USE",
        "GRANT",
        "REVOKE",
        "DENY",
        "WAITFOR",
        "RAISERROR",
        "THROW",
        "DBCC",
        "BULK",
        "SAVE",
    ])
}

/// Whether running this statement can end the transaction it runs in without
/// saying so in its text: a procedure may contain a `COMMIT`.
pub fn may_end_transaction(db: DatabaseType, sql: &str) -> bool {
    match db.connection_kind() {
        ConnectionKind::Tds => true,
        ConnectionKind::MySqlWire => statements(db, sql)
            .iter()
            .any(|s| s.starts_with_any(&["CALL", "EXECUTE"])),
        ConnectionKind::OracleNet => statements(db, sql).iter().any(|s| {
            !s.starts_with_any(&[
                "INSERT",
                "UPDATE",
                "DELETE",
                "MERGE",
                "SELECT",
                "WITH",
                "LOCK",
                "SAVEPOINT",
            ])
        }),
        _ => false,
    }
}

/// SQLLY commits each Oracle statement as it runs unless it began the
/// transaction itself: the line of a `ROLLBACK` that therefore undoes
/// nothing.
pub(super) fn ineffective_rollback(db: DatabaseType, unit: &ScriptUnit) -> Option<DisplayMessage> {
    if db.connection_kind() != ConnectionKind::OracleNet {
        return None;
    }
    let statement = statements(db, &unit.text)
        .into_iter()
        .find(|s| s.starts_with_any(&["ROLLBACK"]))?;
    let line = unit.start_line + statement.line;
    Some(
        DisplayMessage::new(
            "services.script_runner.oracle_rollback_ignored",
            format!(
                "The ROLLBACK on line {line} undid nothing: SQLly commits each Oracle statement as it runs. To be able to undo the script, run it as a single transaction."
            ),
        )
        .with_arg("line", line.to_string()),
    )
}

fn refusal(db: DatabaseType, unit: &ScriptUnit, statement: &Statement) -> Option<DisplayMessage> {
    let kind = db.connection_kind();
    let engine = db.display_name();
    let line = unit.start_line + statement.line;
    if kind != ConnectionKind::Tds && controls_transaction(kind, statement) {
        let name = statement.head(1);
        return Some(
            DisplayMessage::new(
                "services.script_runner.single_own_transaction",
                format!(
                    "The script controls its own transaction ({name} on line {line}), so it cannot also run as one transaction. Remove that statement, or run the script without the single transaction."
                ),
            )
            .with_arg("statement", name)
            .with_arg("line", line.to_string()),
        );
    }
    if commits_by_itself(db, statement) {
        let name = statement.head(2);
        return Some(
            DisplayMessage::new(
                "services.script_runner.single_commits_by_itself",
                format!(
                    "{name} on line {line} can commit the transaction by itself on {engine}, so this script could not be rolled back. Run it without the single transaction."
                ),
            )
            .with_arg("statement", name)
            .with_arg("line", line.to_string())
            .with_arg("engine_name", engine),
        );
    }
    if matches!(kind, ConnectionKind::SqliteFile | ConnectionKind::HranaHttp)
        && let Some(pragma) = pragma_set(&unit.text)
        && ["foreign_keys", "journal_mode"].contains(&pragma.as_str())
    {
        return Some(
            DisplayMessage::new(
                "services.script_runner.single_foreign_keys",
                format!(
                    "PRAGMA {pragma} on line {line} changes nothing inside a transaction. Remove the line if the database already has the right setting, or run the script without the single transaction."
                ),
            )
            .with_arg("pragma", pragma.clone())
            .with_arg("line", line.to_string()),
        );
    }
    None
}

/// The lowercase name of the pragma a statement sets; `None` when it only
/// reads one or is no pragma. `PRAGMA x = 0`, `PRAGMA main.x('off')` and
/// `PRAGMA "x"(0)` all set it.
fn pragma_set(text: &str) -> Option<String> {
    let tokens: Vec<_> = StrictLexer::tokenize(text, Dialect::Sqlite)
        .into_iter()
        .filter(|t| !t.is_trivia())
        .collect();
    let mut rest = tokens.as_slice();
    if !rest.first()?.text.eq_ignore_ascii_case("pragma") {
        return None;
    }
    rest = &rest[1..];
    if rest.get(1).is_some_and(|t| t.text == ".") {
        rest = &rest[2..];
    }
    let name = rest.first()?.text;
    let sets = rest.get(1).is_some_and(|t| matches!(t.text, "=" | "("));
    sets.then(|| {
        name.trim_matches(['"', '\'', '`', '[', ']'])
            .to_ascii_lowercase()
    })
}

/// What a statement for MySQL or MariaDB may do to the data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Effect {
    /// Nothing: a transaction command, a setting of the session, or a read
    /// that names no table and calls nothing.
    Nothing,
    /// It only reads, but a view or a function it uses may write.
    Read,
    /// Everything not known to be one of the others.
    Change,
}

pub(super) fn effect(sql: &str) -> Effect {
    // The server runs what is in these comments, and the SQL mode decides
    // whether a backslash keeps a string open.
    if sql.contains("/*!") || sql.contains("/*M!") || sql.contains('\\') {
        return Effect::Change;
    }
    let words: Vec<String> = StrictLexer::tokenize(sql, Dialect::MySql)
        .into_iter()
        .filter(|t| !t.is_trivia() && t.text != ";")
        .map(|t| t.text.to_ascii_lowercase())
        .collect();
    let word = |at: usize| words.get(at).map_or("", String::as_str);
    let first = words.iter().position(|w| w != "(").unwrap_or(0);
    match word(first) {
        "" | "commit" | "rollback" | "savepoint" | "release" | "use" => return Effect::Nothing,
        "begin" if plain_begin(&words) => return Effect::Nothing,
        "start" if word(1) == "transaction" => return Effect::Nothing,
        "select" | "with" | "table" | "values" | "show" | "describe" | "desc" | "explain" => {}
        "set" => {
            let lasts = ["global", "persist", "password", "role"];
            if words.iter().any(|w| lasts.iter().any(|l| w.contains(l))) {
                return Effect::Change;
            }
        }
        _ => return Effect::Change,
    }
    let changes = |at: usize| match word(at) {
        // FOR UPDATE and FOR SHARE lock, NEXT VALUE FOR counts on.
        "into" | "for" | "lock" | "update" | "delete" | "call" | "analyze" | "nextval" => true,
        // Both are functions too.
        "insert" | "replace" => word(at + 1) != "(",
        _ => false,
    };
    if (0..words.len()).any(changes) {
        return Effect::Change;
    }
    let names_something = [
        "(", "from", "table", "view", "values", "explain", "desc", "describe",
    ];
    if words.iter().any(|w| names_something.contains(&w.as_str())) {
        Effect::Read
    } else {
        Effect::Nothing
    }
}

/// `BEGIN` or `BEGIN WORK`. MariaDB's `BEGIN NOT ATOMIC …` is a block of
/// statements and begins no transaction.
fn plain_begin(words: &[String]) -> bool {
    match words {
        [_] => true,
        [_, second] => second.eq_ignore_ascii_case("work"),
        _ => false,
    }
}

/// Whether a script on Redshift has a transaction open, as far as its text
/// says: the server has no function that tells.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LeftOpen {
    No,
    Yes,
    /// Something that may commit ran inside the transaction.
    Unclear,
}

impl LeftOpen {
    pub(super) fn after(self, sql: &str, succeeded: bool) -> Self {
        let db = DatabaseType::Redshift;
        let statement = read_statement(db, sql);
        if controls_transaction(ConnectionKind::RedshiftWire, &statement) {
            return match statement.starts_with_any(&["BEGIN", "START"]) {
                true if succeeded => Self::Yes,
                true => self,
                // A COMMIT that fails ends the transaction too.
                false => Self::No,
            };
        }
        if succeeded && self == Self::Yes && commits_by_itself(db, &statement) {
            return Self::Unclear;
        }
        self
    }
}

/// What running a statement does to the changes a MySQL or MariaDB script has
/// not committed yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Settles {
    No,
    /// None is waiting any more.
    Yes,
    /// That depends on the session: ask the server.
    Perhaps,
}

pub(super) fn settles(db: DatabaseType, sql: &str) -> Settles {
    let statement = read_statement(db, sql);
    let ends = controls_transaction(ConnectionKind::MySqlWire, &statement);
    let begins_none = statement.is(0, "BEGIN") && !plain_begin(&statement.words);
    if ends && !begins_none && statement.starts_with_any(&["COMMIT", "ROLLBACK", "BEGIN", "START"])
    {
        return Settles::Yes;
    }
    if !commits_by_itself(db, &statement) {
        return Settles::No;
    }
    let schema_change = [
        "CREATE", "ALTER", "DROP", "TRUNCATE", "RENAME", "GRANT", "REVOKE",
    ];
    if statement.starts_with_any(&schema_change) {
        Settles::Yes
    } else {
        Settles::Perhaps
    }
}

/// Whether `sql` is a COMMIT (PostgreSQL also calls it END) and nothing else.
/// `COMMIT PREPARED` is about another transaction.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn is_commit_alone(db: DatabaseType, sql: &str) -> bool {
    let statement = read_statement(db, sql);
    let mut words = statement.words.iter().map(String::as_str).peekable();
    if !matches!(words.next(), Some("COMMIT" | "END")) {
        return false;
    }
    words.next_if(|word| matches!(*word, "WORK" | "TRANSACTION"));
    let rest: Vec<&str> = words.collect();
    matches!(rest[..], [] | ["AND", "CHAIN"] | ["AND", "NO", "CHAIN"])
}

fn controls_transaction(kind: ConnectionKind, s: &Statement) -> bool {
    match s.words.first().map(String::as_str) {
        Some("COMMIT") => true,
        // Back to a savepoint stays inside the transaction.
        Some("ROLLBACK") => !s.words.iter().take(3).any(|w| w == "TO"),
        Some("BEGIN") => kind != ConnectionKind::OracleNet,
        Some("START") => s.is(1, "TRANSACTION"),
        Some("END" | "ABORT") => matches!(
            kind,
            ConnectionKind::PostgresWire
                | ConnectionKind::RedshiftWire
                | ConnectionKind::SqliteFile
                | ConnectionKind::HranaHttp
                | ConnectionKind::DuckDbFile
        ),
        Some("PREPARE") => kind == ConnectionKind::PostgresWire && s.is(1, "TRANSACTION"),
        Some("XA") => kind == ConnectionKind::MySqlWire,
        _ => false,
    }
}

fn commits_by_itself(db: DatabaseType, s: &Statement) -> bool {
    let temporary = |at: usize| s.is(at, "TEMPORARY") || s.is(at, "TEMP");
    match db.connection_kind() {
        ConnectionKind::MySqlWire => match s.words.first().map(String::as_str) {
            Some("CREATE") => !(temporary(1) || (s.is(1, "OR") && temporary(3))),
            Some("DROP") => !temporary(1) && !s.is(1, "PREPARE"),
            Some(
                "ALTER" | "RENAME" | "TRUNCATE" | "GRANT" | "REVOKE" | "ANALYZE" | "OPTIMIZE"
                | "REPAIR" | "CHECK" | "CACHE" | "FLUSH" | "RESET" | "INSTALL" | "UNINSTALL"
                | "IMPORT" | "STOP" | "CHANGE" | "START",
            ) => true,
            Some("LOCK") => s.is(1, "TABLES") || s.is(1, "TABLE"),
            Some("LOAD") => s.is(1, "INDEX"),
            Some("SET") => s.is(1, "PASSWORD") || s.words.iter().any(|w| w == "AUTOCOMMIT"),
            _ => false,
        },
        ConnectionKind::OracleNet => match s.words.first().map(String::as_str) {
            Some("CREATE" | "DROP") => {
                !(s.is(1, "PRIVATE") && s.is(2, "TEMPORARY"))
                    // `DROP TABLE ora$ptt_…` is DDL without the word PRIVATE.
                    && !(s.is(0, "DROP") && s.words.get(2).is_some_and(|w| w.starts_with("ORA$PTT_")))
            }
            Some("ALTER") => !(s.is(1, "SESSION") || s.is(1, "SYSTEM")),
            Some(
                "TRUNCATE" | "RENAME" | "GRANT" | "REVOKE" | "ANALYZE" | "AUDIT" | "NOAUDIT"
                | "COMMENT" | "PURGE" | "FLASHBACK" | "ASSOCIATE" | "DISASSOCIATE" | "ADMINISTER",
            ) => true,
            _ => false,
        },
        // A procedure there may commit or truncate, and nothing would tell.
        ConnectionKind::RedshiftWire => s.starts_with_any(&["TRUNCATE", "CALL"]),
        // YugabyteDB runs each schema change in a transaction of its own.
        ConnectionKind::PostgresWire if db == DatabaseType::YugabyteDb => {
            match s.words.first().map(String::as_str) {
                Some("CREATE" | "DROP") => !temporary(1),
                Some("ALTER" | "TRUNCATE" | "GRANT" | "REVOKE" | "COMMENT" | "REINDEX") => true,
                Some("REFRESH") => true,
                _ => false,
            }
        }
        _ => false,
    }
}

/// The words of one statement, uppercased, without comments, strings, quoted
/// names and `@variables`.
struct Statement {
    /// Lines between the start of the unit and the first word.
    line: u32,
    words: Vec<String>,
}

impl Statement {
    fn is(&self, at: usize, word: &str) -> bool {
        self.words.get(at).is_some_and(|w| w == word)
    }

    fn starts_with_any(&self, words: &[&str]) -> bool {
        self.words
            .first()
            .is_some_and(|w| words.contains(&w.as_str()))
    }

    fn head(&self, words: usize) -> String {
        self.words
            .iter()
            .take(words)
            .cloned()
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// Words looked at in one statement; `SET` lists are the only long ones.
const WORDS_READ: usize = 64;

/// The statements the server will see in one unit: one, except for Oracle,
/// whose units keep their SQL*Plus lines (`PROMPT …`).
fn statements(db: DatabaseType, text: &str) -> Vec<Statement> {
    if db.connection_kind() != ConnectionKind::OracleNet {
        return vec![read_statement(db, text)];
    }
    sqlly_lang::sqllex::oracle_script::script_units(text)
        .iter()
        .filter_map(|unit| {
            let start = unit.tokens.first()?.span.start;
            let end = unit.tokens.last()?.span.end;
            let mut statement = read_statement(db, &text[start..end]);
            statement.line += newlines(&text[..start]);
            Some(statement)
        })
        .collect()
}

fn newlines(text: &str) -> u32 {
    text.matches('\n').count() as u32
}

fn read_statement(db: DatabaseType, text: &str) -> Statement {
    let mysql = db.connection_kind() == ConnectionKind::MySqlWire;
    let mut words = Vec::new();
    let mut first = None;
    let mut at = 0;
    while at < text.len() && words.len() < WORDS_READ {
        let rest = &text[at..];
        let Some(ch) = rest.chars().next() else {
            break;
        };
        let skip_past = |open: usize, close: &str| {
            rest[open..]
                .find(close)
                .map_or(rest.len(), |i| open + i + close.len())
        };
        let dashes = rest
            .strip_prefix("--")
            .is_some_and(|after| db.dashes_open_comment(after.chars().next()));
        at += if dashes || (mysql && ch == '#') {
            skip_past(1, "\n")
        } else if mysql && (rest.starts_with("/*!") || rest.starts_with("/*M!")) {
            // MySQL and MariaDB run what is in these, after a version number.
            let open = rest.find('!').unwrap_or(0) + 1;
            open + rest[open..].bytes().take_while(u8::is_ascii_digit).count()
        } else if rest.starts_with("/*") {
            skip_past(2, "*/")
        } else if matches!(ch, '\'' | '"' | '`') {
            skip_past(1, &ch.to_string())
        } else if ch == '[' {
            skip_past(1, "]")
        } else if ch.is_alphabetic() || ch == '_' {
            let len = rest
                .find(|c: char| !(c.is_alphanumeric() || matches!(c, '_' | '$' | '#')))
                .unwrap_or(rest.len());
            let variable = text[..at].ends_with('@') && !text[..at].ends_with("@@");
            if !variable {
                first.get_or_insert(at);
                words.push(rest[..len].to_uppercase());
            }
            len
        } else {
            // Digits are read whole, so `1e5` leaves no word behind.
            let digits = rest
                .find(|c: char| !c.is_alphanumeric())
                .unwrap_or(rest.len());
            digits.max(ch.len_utf8())
        };
    }
    Statement {
        line: newlines(&text[..first.unwrap_or(0)]),
        words,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_lang::sqllex::StreamSplitter;

    fn refused(db: DatabaseType, sql: &str) -> Option<String> {
        let mut profile = ConnectionProfile::sql_login(
            "t",
            "localhost",
            "u",
            sqlly_core::SecretRef::empty_in_memory(),
        );
        profile.database_type = db;
        let mut splitter = StreamSplitter::new(db.family()).for_database(db);
        let mut units = Vec::new();
        splitter.push(sql, &mut units);
        splitter.finish(&mut units).expect(sql);
        single_transaction_refusal(&profile, &units).map(|m| m.fallback().to_string())
    }

    #[test]
    fn a_commit_is_told_from_what_only_looks_like_one() {
        let commit = |sql: &str| is_commit_alone(DatabaseType::Postgres, sql);
        for sql in [
            "COMMIT",
            "commit;",
            "End",
            "-- done\n/* now */ COMMIT WORK;",
            "COMMIT TRANSACTION AND CHAIN;",
            "END WORK AND NO CHAIN",
        ] {
            assert!(commit(sql), "{sql}");
        }
        for sql in [
            "COMMIT PREPARED 'x'",
            "COMMIT; INSERT INTO t VALUES (1)",
            "INSERT INTO t VALUES (1); COMMIT",
            "ABORT",
            "ROLLBACK",
            "DO $$ BEGIN NULL; END $$",
            "SELECT CASE WHEN true THEN 1 END",
            "-- COMMIT",
            "",
        ] {
            assert!(!commit(sql), "{sql}");
        }
    }

    #[test]
    fn engines_without_a_rollback_are_refused() {
        for db in DatabaseType::ALL {
            let answer = refused(db, "SELECT 1;");
            assert_eq!(answer.is_none(), supports_single_transaction(db), "{db:?}");
        }
        for db in [
            DatabaseType::ClickHouse,
            DatabaseType::Redis,
            DatabaseType::Kusto,
            DatabaseType::Lance,
            DatabaseType::Snowflake,
        ] {
            assert!(!supports_single_transaction(db), "{db:?}");
        }
    }

    #[test]
    fn a_connection_that_rolls_everything_back_is_refused() {
        let mut profile = ConnectionProfile::sql_login(
            "t",
            "localhost",
            "u",
            sqlly_core::SecretRef::empty_in_memory(),
        );
        profile.auto_wrap_rollback = true;
        assert!(single_transaction_refusal(&profile, &[]).is_some());
    }

    #[test]
    fn a_script_with_its_own_transaction_is_refused_by_line() {
        for (db, sql, expect) in [
            (
                DatabaseType::Postgres,
                "INSERT INTO t VALUES (1);\n\n-- save\nCOMMIT;",
                "COMMIT on line 4",
            ),
            (
                DatabaseType::Sqlite,
                "PRAGMA user_version=2;\nBEGIN TRANSACTION;\nEND;",
                "BEGIN on line 2",
            ),
            (DatabaseType::DuckDb, "ABORT;", "ABORT on line 1"),
            (DatabaseType::MySql, "START TRANSACTION;", "START on line 1"),
            (
                DatabaseType::Oracle,
                "INSERT INTO t VALUES (1);\nPROMPT x\nROLLBACK;",
                "ROLLBACK on line 3",
            ),
        ] {
            let answer = refused(db, sql).expect(sql);
            assert!(answer.contains(expect), "{answer}");
        }
        for (db, sql) in [
            (
                DatabaseType::Postgres,
                "SAVEPOINT a; ROLLBACK TO a; ROLLBACK WORK TO SAVEPOINT a; RELEASE a;",
            ),
            (DatabaseType::Oracle, "BEGIN NULL; END;\n/\nSAVEPOINT a;"),
            (DatabaseType::SqlServer, "BEGIN TRAN\nCOMMIT\nGO\nSELECT 1"),
            (DatabaseType::Postgres, "SELECT 'x; COMMIT;' AS \"commit\";"),
        ] {
            assert_eq!(refused(db, sql), None, "{sql}");
        }
    }

    #[test]
    fn statements_that_commit_by_themselves_are_refused() {
        for (db, sql, expect) in [
            (
                DatabaseType::MySql,
                "INSERT INTO t VALUES (1);\nCREATE TABLE x (a INT);",
                "CREATE TABLE on line 2",
            ),
            (
                DatabaseType::MariaDb,
                "/*!50001 CREATE VIEW v AS SELECT 1 */;",
                "CREATE VIEW on line 1",
            ),
            (DatabaseType::TiDb, "# x\nalter table t add b int;", "ALTER"),
            (
                DatabaseType::MySql,
                "SET @a = 1, SESSION autocommit = 0;",
                "SET",
            ),
            (DatabaseType::MySql, "LOCK TABLES t WRITE;", "LOCK TABLES"),
            (
                DatabaseType::Oracle,
                "INSERT INTO t VALUES (1);\nTRUNCATE TABLE t;",
                "TRUNCATE TABLE on line 2",
            ),
            (
                DatabaseType::Oracle,
                "CREATE OR REPLACE PROCEDURE p IS BEGIN NULL; END;\n/",
                "CREATE OR",
            ),
            (DatabaseType::Redshift, "TRUNCATE t;", "TRUNCATE"),
            (DatabaseType::YugabyteDb, "CREATE TABLE t(a int);", "CREATE"),
        ] {
            let answer = refused(db, sql).expect(sql);
            assert!(answer.contains(expect), "{answer}");
        }
        for (db, sql) in [
            (
                DatabaseType::MySql,
                "PREPARE p FROM 'SELECT 1'; DROP PREPARE p; CREATE TEMPORARY TABLE x (a INT); DROP TEMPORARY TABLE x; SET @autocommit = 1; SET NAMES utf8mb4;",
            ),
            (
                DatabaseType::Oracle,
                "ALTER SESSION SET CURRENT_SCHEMA = x;\nCREATE PRIVATE TEMPORARY TABLE ora$ptt_a (a NUMBER);\nDROP TABLE ora$ptt_a;",
            ),
            (DatabaseType::Postgres, "CREATE TABLE t(a int); TRUNCATE t;"),
            (DatabaseType::Sqlite, "CREATE TABLE t(a); DROP TABLE t;"),
        ] {
            assert_eq!(refused(db, sql), None, "{sql}");
        }
    }

    #[test]
    fn sqlite_foreign_key_switches_are_refused() {
        assert!(refused(DatabaseType::Sqlite, "PRAGMA foreign_keys=OFF;").is_some());
        assert!(refused(DatabaseType::LibSql, "PRAGMA main.foreign_keys = ON;").is_some());
        assert_eq!(refused(DatabaseType::Sqlite, "PRAGMA foreign_keys;"), None);
        assert_eq!(
            refused(DatabaseType::Sqlite, "PRAGMA user_version=3;"),
            None
        );
    }

    #[test]
    fn every_way_to_set_a_pragma_the_transaction_ignores_is_refused() {
        for sql in [
            "PRAGMA foreign_keys=0;",
            "PRAGMA foreign_keys = 1;",
            "PRAGMA foreign_keys='off';",
            "PRAGMA foreign_keys=OFF;",
            "PRAGMA main.foreign_keys(0);",
            "PRAGMA \"foreign_keys\"(0);",
            "pragma/* x */Foreign_Keys/* y */=/* z */0;",
            "-- note\nPRAGMA journal_mode=WAL;",
        ] {
            for db in [DatabaseType::Sqlite, DatabaseType::LibSql] {
                let answer = refused(db, sql).expect(sql);
                assert!(
                    answer.contains("changes nothing inside a transaction"),
                    "{answer}"
                );
            }
        }
        for sql in [
            "PRAGMA foreign_keys;",
            "PRAGMA main.foreign_keys;",
            "PRAGMA journal_mode;",
            "PRAGMA foreign_key_check(t);",
            // Made for use inside a transaction.
            "PRAGMA defer_foreign_keys=1;",
            "PRAGMA user_version=3;",
        ] {
            assert_eq!(refused(DatabaseType::Sqlite, sql), None, "{sql}");
        }
    }

    #[test]
    fn what_a_mysql_statement_may_do() {
        for sql in [
            "SELECT 1",
            "SELECT @@version, 'from x', `from`",
            "SHOW WARNINGS",
            "SET autocommit = 0",
            "SET NAMES utf8mb4",
            "BEGIN",
            "/* x */ begin work;",
            "START TRANSACTION READ ONLY",
            "ROLLBACK TO a",
            "USE shop",
        ] {
            assert_eq!(effect(sql), Effect::Nothing, "{sql}");
        }
        for sql in [
            "SELECT * FROM v",
            "SELECT archive_orders()",
            "SELECT shop.count (1)",
            "SELECT 5--f()",
            "SELECT 1 UNION SELECT a FROM v",
            "TABLE v",
            "(SELECT 1) UNION (SELECT COUNT(*) FROM t)",
            "WITH x (a) AS (SELECT MAX(a) FROM t) SELECT a FROM x;",
            "SELECT REPLACE(s, 'update', 'f(x)'), INSERT(s, 1, 1, ''), `update` FROM `insert` -- INTO x\n",
            "SHOW CREATE TABLE t",
            "EXPLAIN SELECT 1",
            "DESC v",
            "SET @x = (SELECT COUNT(*) FROM t)",
            "SET @x = f()",
        ] {
            assert_eq!(effect(sql), Effect::Read, "{sql}");
        }
        for sql in [
            "SELECT * FROM t FOR UPDATE",
            "SELECT * FROM t LOCK IN SHARE MODE",
            "SELECT 1 INTO OUTFILE '/tmp/x'",
            "SELECT 1 INTO @x",
            "SELECT NEXT VALUE FOR s",
            "SELECT s.nextval",
            "SELECT 1 /*! , f() */",
            "SELECT 1 /*M! , f() */",
            // With NO_BACKSLASH_ESCAPES the string ends at the backslash.
            r"SELECT 'a\'; DELETE FROM t; -- '",
            "WITH x AS (SELECT 1) DELETE FROM t",
            "EXPLAIN ANALYZE SELECT 1",
            "SET GLOBAL max_connections = 5",
            "SET @@global.max_connections = 5",
            "SET PERSIST max_connections = 5",
            "SET PASSWORD = 'x'",
            "BEGIN NOT ATOMIC DELETE FROM t; END",
            "START REPLICA",
            "CALL p()",
            "DO f()",
            "INSERT INTO t VALUES (1)",
            "XA START 'x'",
        ] {
            assert_eq!(effect(sql), Effect::Change, "{sql}");
        }
    }

    #[test]
    fn redshift_transactions_are_followed_in_the_text() {
        let left = |script: &[(&str, bool)]| {
            script
                .iter()
                .fold(LeftOpen::No, |state, (sql, ok)| state.after(sql, *ok))
        };
        for (script, expected) in [
            (vec![("INSERT INTO t VALUES (1)", true)], LeftOpen::No),
            (
                vec![("-- x\nBEGIN", true), ("INSERT INTO t VALUES (1)", true)],
                LeftOpen::Yes,
            ),
            (vec![("START TRANSACTION", true)], LeftOpen::Yes),
            (vec![("BEGIN", false)], LeftOpen::No),
            (vec![("BEGIN", true), ("END", true)], LeftOpen::No),
            (vec![("BEGIN", true), ("COMMIT", false)], LeftOpen::No),
            (vec![("BEGIN", true), ("ABORT", true)], LeftOpen::No),
            (vec![("BEGIN", true), ("CALL p()", true)], LeftOpen::Unclear),
            (
                vec![("BEGIN", true), ("TRUNCATE t", true)],
                LeftOpen::Unclear,
            ),
            (vec![("BEGIN", true), ("CALL p()", false)], LeftOpen::Yes),
            (vec![("CALL p()", true)], LeftOpen::No),
            (
                vec![("BEGIN", true), ("CALL p()", true), ("COMMIT", true)],
                LeftOpen::No,
            ),
            (
                vec![(
                    "CREATE PROCEDURE p() AS $$ BEGIN END $$ LANGUAGE plpgsql",
                    true,
                )],
                LeftOpen::No,
            ),
        ] {
            assert_eq!(left(&script), expected, "{script:?}");
        }
    }

    #[test]
    fn what_settles_a_transaction() {
        use DatabaseType::{MariaDb, MySql};
        for (sql, expected) in [
            ("COMMIT", Settles::Yes),
            ("ROLLBACK", Settles::Yes),
            ("ROLLBACK TO a", Settles::No),
            // Commits what came before it.
            ("START TRANSACTION", Settles::Yes),
            ("CREATE TABLE x (a INT)", Settles::Yes),
            ("CREATE TEMPORARY TABLE x (a INT)", Settles::No),
            // Only when it was off before.
            ("SET autocommit=1", Settles::Perhaps),
            ("INSERT INTO t VALUES (1)", Settles::No),
            ("XA START 'x'", Settles::No),
            ("BEGIN /* x */ WORK", Settles::Yes),
            (
                "BEGIN NOT ATOMIC INSERT INTO t VALUES (1); END",
                Settles::No,
            ),
            ("SET @a = 5--1, autocommit = 1", Settles::Perhaps),
            ("DROP PREPARE p", Settles::No),
        ] {
            assert_eq!(settles(MySql, sql), expected, "{sql}");
            assert_eq!(settles(MariaDb, sql), expected, "{sql}");
        }
    }

    #[test]
    fn calls_may_end_the_transaction() {
        assert!(may_end_transaction(DatabaseType::MySql, "/* x */ call p()"));
        assert!(!may_end_transaction(
            DatabaseType::MySql,
            "INSERT INTO `call` VALUES (1)"
        ));
        assert!(may_end_transaction(DatabaseType::Oracle, "BEGIN p; END;"));
        assert!(!may_end_transaction(
            DatabaseType::Oracle,
            "UPDATE t SET a = 1"
        ));
        assert!(may_end_transaction(DatabaseType::SqlServer, "SELECT 1"));
        assert!(!may_end_transaction(DatabaseType::Postgres, "CALL p()"));
    }
}
