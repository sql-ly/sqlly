//! Whether a tab's session finds other tables under a name than a new one
//! does. The tab keeps its session between runs, while rows are edited in a
//! session of their own that knows nothing of its temporary tables or its
//! `search_path`. What the connection itself sets, in its startup SQL or on the
//! server, both sessions have.

use sqlly_core::ConnectionProfile;
use sqlly_lang::sqllex::{StrictLexer, Token, TokenKind, split_statements};
use sqlly_lang::sqlmodel::{ConnectionKind, DatabaseType, Dialect};
use sqlly_lang::sqlparse::{UseKind, parse};

use super::ResultsView;

fn is_word(token: Option<&Token<'_>>, words: &[&str]) -> bool {
    token.is_some_and(|token| {
        token.is_word()
            && !token.ident_quoted()
            && words
                .iter()
                .any(|word| token.text.eq_ignore_ascii_case(word))
    })
}

/// Whether `sql` leaves the session with names of its own.
fn gives_own_names(sql: &str, db: DatabaseType) -> bool {
    let kind = db.connection_kind();
    let postgres = kind == ConnectionKind::PostgresWire;
    if !postgres && !matches!(kind, ConnectionKind::MySqlWire | ConnectionKind::Tds) {
        return false;
    }
    const TEMP: [&str; 2] = ["temp", "temporary"];
    const AFTER_INTO: [&str; 12] = [
        "from",
        "where",
        "group",
        "having",
        "window",
        "union",
        "intersect",
        "except",
        "order",
        "limit",
        "offset",
        "fetch",
    ];
    let dialect = db.family();
    split_statements(sql, dialect).into_iter().any(|statement| {
        let mut tokens = StrictLexer::tokenize(statement.text, dialect);
        tokens.retain(|t| !matches!(t.kind, TokenKind::Comment(_) | TokenKind::Whitespace));
        let is = |at: usize, words: &[&str]| is_word(tokens.get(at), words);
        if kind == ConnectionKind::Tds {
            // Another user can have another default schema. Not the `WITH
            // EXECUTE AS OWNER` of a procedure.
            return is(0, &["setuser"])
                || (0..tokens.len()).any(|at| {
                    is(at, &["exec", "execute"])
                        && is(at + 1, &["as"])
                        && is(at + 2, &["user", "login"])
                });
        }
        // `CREATE OR REPLACE TEMPORARY`, `CREATE LOCAL TEMP`; not a table
        // that is called `temp`.
        let between = (1..tokens.len())
            .take_while(|at| is(*at, &["or", "replace", "local", "global"]))
            .count();
        let creates = is(0, &["create"]) && is(1 + between, &TEMP);
        let in_temp = is(0, &["create"]) && (2..7).any(|at| is(at, &["pg_temp"]));
        // The session goes on in another database, and nothing says so.
        let goes_elsewhere = db == DatabaseType::CockroachDb
            && (is(0, &["use"]) || is(0, &["set"]) && is(1, &["database"]));
        if creates || !postgres {
            return creates;
        }
        // `SELECT … INTO TEMP [TABLE] name`
        let into = !is(0, &["insert", "merge"])
            && (0..tokens.len()).any(|at| {
                let temp = at + 1 + usize::from(is(at + 1, &["local", "global"]));
                let inserts = at > 0 && is(at - 1, &["insert", "merge"]);
                is(at, &["into"])
                    && !inserts
                    && is(temp, &TEMP)
                    && tokens.get(temp + 1).is_some_and(Token::is_word)
                    && !is(temp + 1, &AFTER_INTO)
            });
        let scoped = usize::from(is(1, &["session", "local"]) && !is(2, &["authorization"]));
        let quoted = tokens
            .get(1 + scoped)
            .is_some_and(|t| t.ident_quoted() && t.ident_text() == "search_path");
        let sets = is(0, &["set"])
            && (quoted || is(1 + scoped, &["role", "schema", "session", "search_path"]));
        // `SELECT set_config('search_path', …)`.
        let configures = (0..tokens.len()).any(|at| is(at, &["set_config"]))
            && statement.text.to_ascii_lowercase().contains("search_path")
            && !is(0, &["create", "alter"]);
        into || in_temp || goes_elsewhere || sets || configures
    })
}

/// A schema in front of every table says which one is meant. Not on MySQL,
/// where a temporary table also hides the one named in full, nor on
/// CockroachDB, where the database can be another one.
fn names_every_schema(sql: &str, db: DatabaseType) -> bool {
    let dialect = db.family();
    if db == DatabaseType::CockroachDb || !matches!(dialect, Dialect::Postgres | Dialect::SqlServer)
    {
        return false;
    }
    let names = parse(sql, dialect).references;
    let mut tables = names
        .iter()
        .filter(|name| name.use_kind == UseKind::TableSource)
        .peekable();
    tables.peek().is_some() && tables.all(|name| name.reference.namespace.is_some())
}

impl ResultsView {
    /// Before each run of the tab, with a connection it goes to. The mark
    /// stays: the session of a tab outlives a change of connection.
    pub(crate) fn note_session_names(&mut self, profile: &ConnectionProfile, sql: &str) {
        let connection = without_database(profile);
        if gives_own_names(sql, profile.database_type) && !self.own_names.contains(&connection) {
            self.own_names.push(connection);
        }
    }

    /// Whether the table these rows are from may be another one for the
    /// session that edits them.
    pub(crate) fn names_may_differ(&self) -> bool {
        if self.own_names.is_empty() {
            return false;
        }
        let (Some(from), Some(sql)) = (self.rows_came_from(), &self.query_sql) else {
            return false;
        };
        self.own_names.contains(&without_database(from))
            && !names_every_schema(sql, from.database_type)
    }
}

/// A `USE` changes the database of the rows, but not the session.
fn without_database(profile: &ConnectionProfile) -> String {
    let mut profile = profile.clone();
    profile.database = None;
    profile.pool_identity()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_changed_session_has_names_of_its_own() {
        use DatabaseType::{CockroachDb, MySql, Postgres, SqlServer};
        for (db, sql) in [
            (Postgres, "SET search_path TO sales"),
            (Postgres, "set local search_path = sales, public"),
            (Postgres, "SELECT set_config('search_path', 'sales', false)"),
            (Postgres, "SET \"search_path\" TO sales"),
            (Postgres, "SET SCHEMA 'sales'"),
            (Postgres, "SET ROLE clerk"),
            (Postgres, "SET SESSION AUTHORIZATION clerk"),
            (Postgres, "SELECT 1; CREATE TEMP TABLE t (id int)"),
            (Postgres, "CREATE LOCAL TEMPORARY TABLE t AS SELECT 1 AS id"),
            (Postgres, "SELECT id INTO TEMP TABLE t FROM sales.t"),
            (Postgres, "SELECT id INTO TEMPORARY t FROM sales.t"),
            (Postgres, "SELECT id INTO LOCAL TEMP t FROM sales.t"),
            (Postgres, "CREATE OR REPLACE TEMP VIEW t AS SELECT 1 AS id"),
            (Postgres, "CREATE TABLE IF NOT EXISTS pg_temp.t (id int)"),
            (CockroachDb, "USE other"),
            (CockroachDb, "SET database = other"),
            (MySql, "CREATE TEMPORARY TABLE t (id int)"),
            (MySql, "create or replace temporary table t (id int)"),
            (SqlServer, "EXECUTE AS USER = 'clerk'"),
            (
                SqlServer,
                "SELECT 1 exec as login = 'clerk' SELECT * FROM T",
            ),
        ] {
            assert!(gives_own_names(sql, db), "{sql}");
        }
        for (db, sql) in [
            (Postgres, "SELECT temp FROM weather"),
            (Postgres, "SELECT 'SET search_path TO sales' AS a"),
            (Postgres, "SHOW search_path"),
            (Postgres, "SET statement_timeout = 0"),
            (Postgres, "ALTER ROLE clerk SET search_path = sales"),
            (Postgres, "CREATE TABLE t (id int)"),
            (Postgres, "INSERT INTO temp SELECT * FROM t"),
            (Postgres, "INSERT INTO t temporary SELECT 1"),
            (
                Postgres,
                "WITH a AS (SELECT 1) INSERT INTO temp SELECT * FROM a",
            ),
            (
                Postgres,
                "MERGE INTO temp t USING u ON t.id = u.id WHEN MATCHED THEN DELETE",
            ),
            (Postgres, "SELECT id INTO temp FROM t"),
            (Postgres, "CREATE TABLE temp (id int)"),
            (Postgres, "CREATE INDEX temp ON t (id)"),
            (Postgres, "CREATE VIEW temporary AS SELECT 1 AS id"),
            (MySql, "CREATE TABLE temp (id int)"),
            (MySql, "CREATE INDEX temp ON t (id)"),
            (MySql, "CREATE OR REPLACE VIEW temporary AS SELECT 1 AS id"),
            (MySql, "SELECT * FROM t"),
            (SqlServer, "SELECT * INTO #t FROM dbo.T"),
            (
                SqlServer,
                "CREATE PROCEDURE p WITH EXECUTE AS OWNER AS SELECT 1",
            ),
            (
                SqlServer,
                "SELECT 'EXECUTE AS USER' AS a -- EXECUTE AS USER = 'clerk'",
            ),
            (Postgres, "SELECT 1 -- SET search_path TO sales"),
        ] {
            assert!(!gives_own_names(sql, db), "{sql}");
        }
    }

    #[test]
    fn a_schema_in_front_settles_the_name_except_on_mysql() {
        use DatabaseType::{MySql, Postgres};
        assert!(names_every_schema("SELECT * FROM sales.t", Postgres));
        assert!(!names_every_schema("SELECT * FROM t", Postgres));
        assert!(!names_every_schema(
            "SELECT a.id FROM sales.t a JOIN u ON u.id = a.id",
            Postgres
        ));
        assert!(!names_every_schema("SELECT * FROM shop.t", MySql));
        assert!(!names_every_schema(
            "SELECT * FROM public.t",
            DatabaseType::CockroachDb
        ));
        assert!(names_every_schema(
            "SELECT * FROM dbo.T",
            DatabaseType::SqlServer
        ));
    }

    /// A `search_path` of the connection is also the one of the session that
    /// edits, so only what the tab runs counts.
    #[gpui::test]
    fn only_what_the_tab_runs_marks_its_rows(cx: &mut gpui::TestAppContext) {
        let secret = sqlly_core::SecretRef::empty_in_memory();
        let mut profile = ConnectionProfile::sql_login("shop", "db", "app", secret);
        profile.database_type = DatabaseType::Postgres;
        profile.startup_sql = Some("SET search_path TO sales; SET ROLE clerk".into());
        let mut other = profile.clone();
        other.server = "other".into();
        cx.update(gpui_component::init);
        let (results, cx) = cx.add_window_view(|_, cx| ResultsView::new(cx));
        results.update(cx, |view, cx| {
            let mut runs = |profile: &ConnectionProfile, sql: &str| {
                view.set_query_sql(sql, cx);
                view.note_session_names(profile, sql);
                view.fk_label_profile = Some(profile.clone());
                view.names_may_differ()
            };
            assert!(!runs(&profile, "SELECT * FROM t"));
            assert!(runs(&profile, "SET search_path TO hr; SELECT * FROM t"));
            assert!(runs(&profile, "SELECT * FROM t"));
            assert!(!runs(&profile, "SELECT * FROM sales.t"));
            // Another connection has a session of its own, this one keeps its.
            assert!(!runs(&other, "SELECT * FROM t"));
            assert!(runs(&profile, "SELECT * FROM t"));
        });
    }
}
